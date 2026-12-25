use crate::canvas::{CanvasBuffer, CompressedBuffer};
use crate::const_settings::{
    BROADCAST_CHUNK_SIZE, CANVAS_HEIGHT, CANVAS_WIDTH, CONN_TIMEOUT_THROTTLE_MS,
    DGRAM_MAX_SEND_SIZE, DIFF_BUFFER_INITIAL_CAPACITY, DIFF_ENTRY_SIZE, FULL_BROADCAST_INTERVAL,
    IO_URING_BGID, IO_URING_NUM_BUFFERS, IO_URING_SQ_DEPTH, MSG_CONTROL_LEN, PKT_BUF_SIZE,
    SOCKET_RECV_BUF_SIZE, SOCKET_SEND_BUF_SIZE, TAG_INCOMING_UDP, TAG_OUTGOING_UDP, TX_CAPACITY,
    WORKER_MAX_WAIT_MS,
};
use crate::cooldown::CooldownArray;
use crate::master::PixelWrite;
use crate::spsc::SpscRingBuffer;
use crate::stats::WorkerStats;
use crate::timing_wheel::TimingWheel;
use crate::transport::TransportState;
#[cfg(target_os = "linux")]
use io_uring::{IoUring, opcode, types};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::unix::io::AsRawFd;
use std::sync::Arc;
pub struct TxItem {
    pub buf: [u8; DGRAM_MAX_SEND_SIZE],
    pub addr: libc::sockaddr_in,
    pub iov: libc::iovec,
    pub msghdr: libc::msghdr,
}

pub struct WorkerCore {
    master_queue: Arc<SpscRingBuffer<PixelWrite>>,
    cooldown_master: CooldownArray,
    timing_wheel: Box<TimingWheel>,
    port: u16,
    buffer_slab: Vec<u8>,
    transport: TransportState,
    framing: Framing,
    last_broadcast_index: usize,
    tx_items: Box<[TxItem]>,
    tx_free_indices: Vec<usize>,
    msghdr: Box<libc::msghdr>,
    last_sent_canvas: Box<[u8; crate::const_settings::CANVAS_SIZE]>,
    local_canvas: Box<CanvasBuffer>,
    local_compressed: Box<CompressedBuffer>,
    broadcast_ticks: u32,
    diff_buffer: Vec<u8>,
    last_broadcast_ms: Option<u64>,
    stats: Arc<WorkerStats>,
}

unsafe impl Send for WorkerCore {}
unsafe impl Sync for WorkerCore {}

pub struct RecvMsgFrame<'a> {
    pub peer_addr: SocketAddr,
    pub local_addr: SocketAddr,
    pub payload: &'a mut [u8],
}

pub struct Framing {
    local_port: u16,
}

impl Framing {
    pub fn new(local_port: u16) -> Self {
        Self { local_port }
    }

    pub fn parse<'a>(&self, buf: &'a mut [u8]) -> RecvMsgFrame<'a> {
        // Layout of RecvMsgMulti buffer:
        // 16 bytes: io_uring_recvmsg_out
        // namelen (padded to msghdr.msg_namelen): peer address
        // controllen (padded to msghdr.msg_controllen): ancillary data (IP_PKTINFO)
        // payloadlen: the actual data

        let namelen = u32::from_ne_bytes(buf[0..4].try_into().unwrap()) as usize;
        let controllen = u32::from_ne_bytes(buf[4..8].try_into().unwrap()) as usize;
        let payloadlen = u32::from_ne_bytes(buf[8..12].try_into().unwrap()) as usize;

        // Constants matching WorkerCore msghdr configuration
        let msg_namelen_cap = std::mem::size_of::<libc::sockaddr_in>(); // 16
        let msg_controllen_cap = MSG_CONTROL_LEN;

        let name_pos = 16;
        let control_pos = name_pos + msg_namelen_cap;
        let payload_pos = control_pos + msg_controllen_cap;

        // 1. Extract Peer Address
        let peer_addr =
            if namelen >= std::mem::size_of::<libc::sockaddr_in>() && namelen <= msg_namelen_cap {
                let sin: libc::sockaddr_in =
                    unsafe { std::ptr::read(buf[name_pos..].as_ptr() as *const _) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                let port = u16::from_be(sin.sin_port);
                SocketAddr::V4(SocketAddrV4::new(ip, port))
            } else {
                "127.0.0.1:0".parse().unwrap()
            };

        // 2. Extract Local Address (Destination IP) from IP_PKTINFO
        let mut local_ip = Ipv4Addr::UNSPECIFIED;
        if controllen > 0 && controllen <= msg_controllen_cap {
            let mut cmsg_pos = control_pos;
            let cmsg_end = control_pos + controllen;
            while cmsg_pos + std::mem::size_of::<libc::cmsghdr>() <= cmsg_end {
                let cmsg: libc::cmsghdr =
                    unsafe { std::ptr::read(buf[cmsg_pos..].as_ptr() as *const _) };
                if cmsg.cmsg_level == libc::IPPROTO_IP && cmsg.cmsg_type == libc::IP_PKTINFO {
                    let info: libc::in_pktinfo =
                        unsafe { std::ptr::read(buf[cmsg_pos + 16..].as_ptr() as *const _) };
                    local_ip = Ipv4Addr::from(u32::from_be(info.ipi_addr.s_addr));
                    break;
                }
                let len = (cmsg.cmsg_len as usize + 7) & !7;
                cmsg_pos += len;
            }
        }
        let local_addr = SocketAddr::V4(SocketAddrV4::new(local_ip, self.local_port));

        let payload = &mut buf[payload_pos..payload_pos + payloadlen];

        RecvMsgFrame {
            peer_addr,
            local_addr,
            payload,
        }
    }
}

/// Classify the outcome of queueing one datagram on a connection.
#[cfg(target_os = "linux")]
fn count_enqueue(stats: &WorkerStats, result: quiche::Result<()>) {
    match result {
        Ok(()) => stats.dgram_enqueued.inc(),
        Err(quiche::Error::Done) => stats.dgram_enqueue_queue_full.inc(),
        Err(quiche::Error::BufferTooShort) => stats.dgram_enqueue_too_large.inc(),
        Err(_) => stats.dgram_enqueue_other_error.inc(),
    }
}

/// Submit pending entries and sleep until a completion arrives, but no longer
/// than `WORKER_MAX_WAIT_MS`. Returns the number of entries submitted.
#[cfg(target_os = "linux")]
fn submit_and_wait(ring: &IoUring) -> usize {
    let timeout = types::Timespec::new().nsec(WORKER_MAX_WAIT_MS * 1_000_000);
    let args = types::SubmitArgs::new().timespec(&timeout);
    match ring.submitter().submit_with_args(1, &args) {
        Ok(submitted) => submitted,
        // Time is up, a signal, or completions to reap first: carry on.
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::ETIME | libc::EINTR | libc::EBUSY)
            ) =>
        {
            0
        }
        Err(e) => panic!("io_uring wait failed: {e}"),
    }
}

impl WorkerCore {
    pub fn new(
        master_queue: Arc<SpscRingBuffer<PixelWrite>>,
        port: u16,
        cooldown_secs: usize,
        stats: Arc<WorkerStats>,
    ) -> Self {
        let mut tx_items = Vec::with_capacity(TX_CAPACITY);
        let mut tx_free_indices = Vec::with_capacity(TX_CAPACITY);
        for i in 0..TX_CAPACITY {
            // SAFETY: TxItem is a plain-data struct (no padding that must be
            // non-zero, no Drop impl). Using zeroed() avoids constructing the
            // ~1,600-byte struct as a stack temporary before moving it into the
            // Vec, which causes a stack overflow in debug builds (65,536 iters
            // × ~1,600 bytes each quickly exhausts the 8 MB main-thread stack).
            tx_items.push(unsafe { std::mem::zeroed::<TxItem>() });
            tx_free_indices.push(i);
        }

        Self {
            master_queue,
            cooldown_master: CooldownArray::new(),
            timing_wheel: Box::new(TimingWheel::with_ticks(cooldown_secs)),
            port,
            buffer_slab: vec![0; PKT_BUF_SIZE * (IO_URING_NUM_BUFFERS as usize)],
            transport: TransportState::new(),
            framing: Framing::new(port),
            last_broadcast_index: 0,
            tx_items: tx_items.into_boxed_slice(),
            tx_free_indices,
            msghdr: Box::new(unsafe {
                let mut msghdr: libc::msghdr = std::mem::zeroed();
                msghdr.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as _;
                msghdr.msg_controllen = MSG_CONTROL_LEN as _; // Enough for IP_PKTINFO
                msghdr
            }),
            last_sent_canvas: vec![0; crate::const_settings::CANVAS_SIZE]
                .into_boxed_slice()
                .try_into()
                .unwrap(),
            local_canvas: unsafe {
                let layout = std::alloc::Layout::new::<CanvasBuffer>();
                let ptr = std::alloc::alloc_zeroed(layout) as *mut CanvasBuffer;
                Box::from_raw(ptr)
            },
            local_compressed: unsafe {
                let layout = std::alloc::Layout::new::<CompressedBuffer>();
                let ptr = std::alloc::alloc_zeroed(layout) as *mut CompressedBuffer;
                Box::from_raw(ptr)
            },
            broadcast_ticks: 0,
            diff_buffer: Vec::with_capacity(DIFF_BUFFER_INITIAL_CAPACITY),
            last_broadcast_ms: None,
            stats,
        }
    }

    pub fn run(mut self, core_id: usize) {
        if core_affinity::set_for_current(core_affinity::CoreId { id: core_id }) {
            // pinned
        }

        #[cfg(target_os = "linux")]
        self.run_linux();

        #[cfg(not(target_os = "linux"))]
        println!("Worker core only supported via io_uring on Linux.");
    }

    #[cfg(target_os = "linux")]
    fn setup_socket(&self) -> Socket {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        unsafe {
            let opt: libc::c_int = 1;
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_REUSEPORT,
                &opt as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                &opt as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }

        unsafe {
            let opt: libc::c_int = 1;
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::IPPROTO_IP,
                libc::IP_PKTINFO,
                &opt as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }

        let addr: std::net::SocketAddr = format!("0.0.0.0:{}", self.port).parse().unwrap();

        // Increase Kernel UDP buffers
        socket.set_recv_buffer_size(SOCKET_RECV_BUF_SIZE).unwrap();
        socket.set_send_buffer_size(SOCKET_SEND_BUF_SIZE).unwrap();

        socket.bind(&addr.into()).unwrap();
        socket
    }

    #[cfg(target_os = "linux")]
    fn setup_io_uring(&self) -> IoUring {
        IoUring::builder()
            // io_uring will interrupt a task running in userspace when a completion event comes in
            // for most other use cases, setting this flag will improve performance
            .setup_coop_taskrun()
            // only one thread will be submitting requests
            .setup_single_issuer()
            .build(IO_URING_SQ_DEPTH)
            .expect("Failed to create io_uring")
    }

    #[cfg(target_os = "linux")]
    fn provide_initial_buffers(&mut self, ring: &mut IoUring) {
        let provide_bufs_sqe = opcode::ProvideBuffers::new(
            self.buffer_slab.as_mut_ptr(),
            PKT_BUF_SIZE as i32,
            IO_URING_NUM_BUFFERS as u16,
            IO_URING_BGID,
            0,
        )
        .build()
        .user_data(0);

        unsafe {
            ring.submission().push(&provide_bufs_sqe).unwrap();
        }
        ring.submit_and_wait(1).unwrap();
        ring.completion().next();
    }

    #[cfg(target_os = "linux")]
    fn handle_tick(&mut self, last_tick_sec: &mut u64) {
        let now_sec = crate::time::CLOCK.now_sec();

        if now_sec > *last_tick_sec {
            // A stalled worker may have missed several ticks: catch up on all.
            self.timing_wheel
                .advance(now_sec - *last_tick_sec, &mut self.cooldown_master);
            *last_tick_sec = now_sec;
        }
    }

    #[cfg(target_os = "linux")]
    fn handle_broadcast(&mut self) {
        // We need Acquire ordering to ensure memory visibility of the canvas buffers updated by the master thread (which uses Release).
        let current_active = crate::canvas::ACTIVE_INDEX.load(std::sync::atomic::Ordering::Acquire);
        if current_active == self.last_broadcast_index {
            return;
        }

        self.last_broadcast_index = current_active;
        self.broadcast_ticks += 1;

        let now_ms = crate::time::CLOCK.now_ms();
        if let Some(last_ms) = self.last_broadcast_ms.replace(now_ms) {
            let interval = now_ms.saturating_sub(last_ms);
            self.stats.broadcast_intervals.inc();
            self.stats.broadcast_interval_ms_sum.add(interval);
            self.stats.broadcast_interval_ms_max.raise_to(interval);
        }

        if self.should_broadcast_full() {
            self.broadcast_full_canvas(current_active);
        } else {
            self.broadcast_canvas_diff(current_active);
        }
    }

    #[cfg(target_os = "linux")]
    fn should_broadcast_full(&self) -> bool {
        self.broadcast_ticks == 1 || self.broadcast_ticks % FULL_BROADCAST_INTERVAL == 0
    }

    #[cfg(target_os = "linux")]
    fn broadcast_full_canvas(&mut self, active_index: usize) {
        let (len, new_canvas) = unsafe {
            let len = crate::canvas::COMPRESSED_LENS[active_index];
            let canvas = &crate::canvas::BUFFER_POOL[active_index].data;
            (len, canvas)
        };

        // NOTE: use heap-allocated local_compressed to avoid ~2MB stack frame
        unsafe {
            self.local_compressed.data[..len]
                .copy_from_slice(&crate::canvas::COMPRESSED_BUFFER_POOL[active_index].data[..len]);
        }
        self.last_sent_canvas.copy_from_slice(new_canvas);
        self.stats.full_broadcasts.inc();
        self.stats.full_broadcast_bytes.add(len as u64);

        #[cfg(feature = "debug-logs")]
        println!(
            "Worker: broadcasting {} bytes of FULL RLE data to client",
            len
        );

        for (_, conn, _) in self.transport.connections.values_mut() {
            for chunk in self.local_compressed.data[..len].chunks(BROADCAST_CHUNK_SIZE) {
                count_enqueue(&self.stats, conn.dgram_send(chunk));
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn broadcast_canvas_diff(&mut self, active_index: usize) {
        self.diff_buffer.clear();

        // NOTE: use heap-allocated local_canvas to avoid ~1MB stack frame
        unsafe {
            self.local_canvas
                .data
                .copy_from_slice(&crate::canvas::BUFFER_POOL[active_index].data)
        };

        for (i, (&new_pixel, old_pixel)) in self
            .local_canvas
            .data
            .iter()
            .zip(self.last_sent_canvas.iter_mut())
            .enumerate()
        {
            if *old_pixel != new_pixel {
                // Changed cell: [u32 index, u8 color]
                self.diff_buffer
                    .extend_from_slice(&(i as u32).to_le_bytes());
                self.diff_buffer.push(new_pixel);
                *old_pixel = new_pixel;
            }
        }

        if self.diff_buffer.is_empty() {
            return;
        }

        let bytes = self.diff_buffer.len();
        self.stats.delta_broadcasts.inc();
        self.stats.delta_broadcast_bytes.add(bytes as u64);
        self.stats
            .delta_broadcast_updates
            .add((bytes / DIFF_ENTRY_SIZE) as u64);

        #[cfg(feature = "debug-logs")]
        println!(
            "Worker: broadcasting {} bytes of DIFF data to client",
            self.diff_buffer.len()
        );

        for (_, conn, _) in self.transport.connections.values_mut() {
            for chunk in self.diff_buffer.chunks(BROADCAST_CHUNK_SIZE) {
                count_enqueue(&self.stats, conn.dgram_send(chunk));
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn handle_incoming_cqe(&mut self, ring: &mut IoUring, flags: u32, fd_types: types::Fd) {
        let buffer_id = match io_uring::cqueue::buffer_select(flags) {
            Some(id) => id,
            None => return,
        };

        let offset = (buffer_id as usize) * PKT_BUF_SIZE;
        let buf = &mut self.buffer_slab[offset..offset + PKT_BUF_SIZE];

        let frame = self.framing.parse(buf);
        self.stats.udp_rx_packets.inc();
        self.stats.udp_rx_bytes.add(frame.payload.len() as u64);

        if let Some((user_id, pixels)) =
            self.transport
                .handle_incoming(frame.payload, frame.peer_addr, frame.local_addr)
        {
            for p in pixels {
                self.stats.pixels_received.inc();
                if !self.cooldown_master.is_on_cooldown(user_id) {
                    self.cooldown_master.set_cooldown(user_id);
                    self.timing_wheel.add_cooldown(user_id);
                    let valid = (p.x as usize) < CANVAS_WIDTH && (p.y as usize) < CANVAS_HEIGHT;
                    let pushed = self
                        .master_queue
                        .push(PixelWrite {
                            x: p.x,
                            y: p.y,
                            color: p.color,
                        })
                        .is_ok();
                    match (valid, pushed) {
                        (false, _) => self.stats.pixels_rejected_invalid.inc(),
                        (true, false) => self.stats.spsc_dropped.inc(),
                        (true, true) => self.stats.pixels_accepted.inc(),
                    }
                } else {
                    self.stats.pixels_rejected_cooldown.inc();
                }
            }
        }

        // Replenish buffer back to kernel
        let replenish_sqe = opcode::ProvideBuffers::new(
            self.buffer_slab[offset..].as_mut_ptr(),
            PKT_BUF_SIZE as i32,
            1,
            IO_URING_BGID,
            buffer_id as u16,
        )
        .build()
        .user_data(0);

        unsafe {
            if ring.submission().push(&replenish_sqe).is_err() {
                self.stats.sqes_submitted.add(ring.submit().unwrap() as u64);
                ring.submission().push(&replenish_sqe).unwrap();
            }
        }

        if !io_uring::cqueue::more(flags) {
            let recv = opcode::RecvMsgMulti::new(
                fd_types,
                self.msghdr.as_ref() as *const _,
                IO_URING_BGID,
            )
            .build()
            .user_data(TAG_INCOMING_UDP);
            unsafe {
                if ring.submission().push(&recv).is_err() {
                    ring.submit().unwrap();
                    ring.submission().push(&recv).unwrap();
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn flush_outgoing(&mut self, ring: &mut IoUring, fd_types: types::Fd) -> usize {
        let mut sqes_added = 0;
        for (_, conn, _) in self.transport.connections.values_mut() {
            self.stats.flush_visits.inc();
            if self.tx_free_indices.is_empty() {
                self.stats.tx_pool_exhausted.inc();
            }
            while let Some(idx) = self.tx_free_indices.pop() {
                let item = &mut self.tx_items[idx];
                match conn.send(&mut item.buf) {
                    Ok((len, send_info)) => {
                        self.stats.send_packets.inc();
                        let dest_addr = match send_info.to {
                            SocketAddr::V4(v4) => v4,
                            _ => {
                                self.tx_free_indices.push(idx);
                                continue;
                            }
                        };

                        item.addr.sin_family = libc::AF_INET as u16;
                        item.addr.sin_port = dest_addr.port().to_be();
                        item.addr.sin_addr.s_addr = u32::from(dest_addr.ip().clone()).to_be();

                        item.iov.iov_base = item.buf.as_mut_ptr() as *mut _;
                        item.iov.iov_len = len as _;

                        item.msghdr.msg_name = &mut item.addr as *mut _ as *mut _;
                        item.msghdr.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as _;
                        item.msghdr.msg_iov = &mut item.iov;
                        item.msghdr.msg_iovlen = 1;

                        let send_sqe = opcode::SendMsg::new(fd_types, &item.msghdr)
                            .build()
                            .user_data(TAG_OUTGOING_UDP | ((idx as u64) << 8));

                        unsafe {
                            if ring.submission().push(&send_sqe).is_err() {
                                // flush the pending items to the Linux kernel, making room for the new job, and then retry pushing it.
                                self.stats.sqes_submitted.add(ring.submit().unwrap() as u64);
                                ring.submission().push(&send_sqe).unwrap();
                            }
                        }
                        self.stats.udp_tx_packets.inc();
                        self.stats.udp_tx_bytes.add(len as u64);
                        sqes_added += 1;
                    }
                    Err(_e) => {
                        self.stats.send_done.inc();
                        self.tx_free_indices.push(idx);
                        break;
                    }
                }
            }
        }
        sqes_added
    }

    #[cfg(target_os = "linux")]
    fn maintain_connections(&mut self, last_timeout_ms: &mut u128) {
        let now_ms = crate::time::CLOCK.now_ms() as u128;

        // Throttle to every CONN_TIMEOUT_THROTTLE_MS to save massive CPU overhead on 40k+ connections
        if now_ms - *last_timeout_ms >= CONN_TIMEOUT_THROTTLE_MS {
            let mut established = 0;
            for (_, conn, _) in self.transport.connections.values_mut() {
                self.stats.timeout_visits.inc();
                conn.on_timeout();
                established += conn.is_established() as u64;
            }
            self.stats.established.set(established);

            self.transport.cleanup_connections();
            self.stats
                .connections
                .set(self.transport.connections.len() as u64);
            self.stats
                .datagrams_malformed
                .set(self.transport.malformed_datagrams);

            *last_timeout_ms = now_ms;
        }
    }

    #[cfg(target_os = "linux")]
    fn process_pending_cqes(
        &mut self,
        ring: &mut IoUring,
        fd_types: types::Fd,
        pending_cqes: &[(u64, i32, u32)],
    ) {
        for &(user_data, result, flags) in pending_cqes {
            if user_data & 0xFF == TAG_OUTGOING_UDP {
                let idx = (user_data >> 8) as usize;
                self.tx_free_indices.push(idx);
                if result < 0 {
                    self.stats.tx_errors.inc();
                }
            } else if user_data == TAG_INCOMING_UDP {
                // result is the OP specific code
                // for RecvMsgMulti it is equivalent to the return value of the read(2)
                if result >= 0 {
                    self.handle_incoming_cqe(ring, flags, fd_types);
                } else {
                    if result == -libc::ENOBUFS {
                        self.stats.rx_buffers_exhausted.inc();
                    } else {
                        self.stats.rx_errors.inc();
                    }
                    #[cfg(feature = "debug-logs")]
                    println!("CQE error in RecvMsgMulti: {}", result);

                    if !io_uring::cqueue::more(flags) {
                        let recv = opcode::RecvMsgMulti::new(
                            fd_types,
                            self.msghdr.as_ref() as *const _,
                            IO_URING_BGID,
                        )
                        .build()
                        .user_data(TAG_INCOMING_UDP);
                        unsafe {
                            if ring.submission().push(&recv).is_err() {
                                ring.submit().unwrap();
                                ring.submission().push(&recv).unwrap();
                            }
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn run_linux(&mut self) {
        let mut ring = self.setup_io_uring();
        let socket = self.setup_socket();
        let fd = socket.as_raw_fd();

        self.provide_initial_buffers(&mut ring);

        let fd_types = types::Fd(fd);
        // Initial socket receive sqe
        let recv =
            opcode::RecvMsgMulti::new(fd_types, self.msghdr.as_ref() as *const _, IO_URING_BGID)
                .build()
                .user_data(TAG_INCOMING_UDP);

        unsafe {
            ring.submission().push(&recv).unwrap();
        }
        ring.submit().unwrap();

        let mut last_tick_sec = crate::time::CLOCK.now_sec();
        let mut last_timeout_ms = crate::time::CLOCK.now_ms() as u128;

        self.last_broadcast_index =
            crate::canvas::ACTIVE_INDEX.load(std::sync::atomic::Ordering::Acquire);

        // Allocate once outside the loop — avoids a ~1 MB stack frame (Box::new
        // builds the array on the stack before moving it to the heap) every tick.
        let mut pending_cqes: Vec<(u64, i32, u32)> = Vec::with_capacity(u16::MAX as usize);

        loop {
            let submitted = submit_and_wait(&ring);
            self.stats.wakeups.inc();
            self.stats.sqes_submitted.add(submitted as u64);

            // NOTE: handle evicting users from cooldown and cleans up current cooldown array
            self.handle_tick(&mut last_tick_sec);
            self.handle_broadcast();

            let mut cqes_processed = 0;
            pending_cqes.clear();

            let mut completion = ring.completion();
            while let Some(cqe) = completion.next() {
                cqes_processed += 1;
                if pending_cqes.len() < u16::MAX as usize {
                    pending_cqes.push((cqe.user_data(), cqe.result(), cqe.flags()));
                }
            }
            drop(completion);
            self.stats.cqes.add(cqes_processed);
            self.stats.cqes_per_wakeup_max.raise_to(cqes_processed);

            self.process_pending_cqes(&mut ring, fd_types, &pending_cqes);

            // orer important here.
            // we first broadcast to all *established* connections, then we flush the pending sqes.
            // new connections accepted (but not yet established) will not receive the broadcast.
            // We accept them in process_pending_cqes and send ACK from server here
            let sqes_added = self.flush_outgoing(&mut ring, fd_types);

            if cqes_processed > 0 || sqes_added > 0 {
                ring.submission().sync(); // Wake up kernel if SQEs pending
            }

            self.maintain_connections(&mut last_timeout_ms);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn waiting_without_io_is_bounded() {
        let ring = IoUring::new(8).unwrap();
        let start = Instant::now();
        for _ in 0..5 {
            assert_eq!(submit_and_wait(&ring), 0);
        }
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(5 * WORKER_MAX_WAIT_MS as u64));
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }
}
