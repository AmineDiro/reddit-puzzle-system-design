//! The network side: one plain io_uring loop around the engine.
//!
//! Every turn runs what is due, sends what is ready, then sleeps in the kernel
//! until a packet arrives or the next deadline. Sockets are connected, so a
//! receive completion only has to carry the payload.

use crate::engine::Engine;
use crate::{Shared, tls};
use buffer_ring::BufferRing;
use io_uring::types::{Fd, SubmitArgs, Timespec};
use io_uring::{IoUring, cqueue, opcode};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// Receive buffers. A datagram stays in the socket buffer while none is free.
const BUFFERS: u16 = 4096;
/// Larger than any UDP payload on a 1500-byte MTU path.
const BUFFER_SIZE: usize = 2048;
const GROUP: u16 = 0;
/// More than all receive buffers, so completions cannot overflow the queue.
const CQ_ENTRIES: u32 = 4 * BUFFERS as u32;
const MAX_WAIT: Duration = Duration::from_secs(1);

struct Worker {
    // Declared first: the ring must close before the memory it writes to goes.
    ring: IoUring,
    buffers: BufferRing,
    sockets: Vec<UdpSocket>,
    engine: Engine,
}

/// Run all clients on the current thread, forever.
pub fn run(shared: Shared) {
    let mut worker = Worker::new(shared);
    loop {
        worker.turn();
    }
}

/// A UDP socket that only talks to `server`.
fn connect(server: SocketAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_nonblocking(true)?;
    socket.connect(server)?;
    // Never fragment: QUIC discovers the path MTU itself.
    let value: libc::c_int = libc::IP_PMTUDISC_PROBE;
    // SAFETY: a valid socket, and a pointer to an int with its size.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            (&raw const value).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

impl Worker {
    fn new(shared: Shared) -> Self {
        let sockets: Vec<UdpSocket> = (0..shared.args.endpoints)
            .map(|_| connect(shared.addr).expect("no UDP socket"))
            .collect();
        let ring = IoUring::builder()
            .setup_single_issuer()
            .setup_defer_taskrun()
            .setup_cqsize(CQ_ENTRIES)
            .build(sockets.len() as u32)
            .expect("io_uring is not available");
        // SAFETY: `ring` is the first field, so it is dropped first.
        let buffers = unsafe { BufferRing::register(&ring, GROUP, BUFFERS, BUFFER_SIZE) }
            .expect("provided buffer rings need Linux 5.19");
        let mut this = Self {
            ring,
            buffers,
            engine: Engine::new(shared, tls::client_config(), sockets.len()),
            sockets,
        };
        for socket in 0..this.sockets.len() {
            this.receive(socket);
        }
        this
    }

    fn turn(&mut self) {
        let now = Instant::now();
        let more = self.engine.run_due(now);
        while let Some((socket, packet)) = self.engine.poll_transmit(now) {
            // A packet that cannot be sent is lost: QUIC's business.
            let _ = self.sockets[socket].send(&packet);
        }
        let wait = match self.engine.next_deadline() {
            _ if more => Duration::ZERO,
            Some(at) => at.saturating_duration_since(Instant::now()).min(MAX_WAIT),
            None => MAX_WAIT,
        };
        self.submit_and_wait(wait);

        let now = Instant::now();
        let completions: Vec<_> = self.ring.completion().collect();
        for cqe in completions {
            if let Some(id) = cqueue::buffer_select(cqe.flags()) {
                let len = cqe.result().max(0) as usize;
                self.engine.on_packet(now, self.buffers.get(id, len));
                self.buffers.put(id);
            }
            // The receive also ends on errors: out of buffers, or an ICMP error
            // because the server is not up. Both are temporary.
            if !cqueue::more(cqe.flags()) {
                self.receive(cqe.user_data() as usize);
            }
        }
        self.buffers.publish();
    }

    /// Receive from a socket until further notice.
    fn receive(&mut self, socket: usize) {
        let fd = Fd(self.sockets[socket].as_raw_fd());
        let sqe = opcode::RecvMulti::new(fd, GROUP)
            .build()
            .user_data(socket as u64);
        // SAFETY: the entry refers to a socket that lives as long as the ring.
        // There is room: at most one receive per socket waits here.
        unsafe { self.ring.submission().push(&sqe) }.expect("submission queue is full");
    }

    fn submit_and_wait(&mut self, wait: Duration) {
        let timeout = Timespec::from(wait);
        let args = SubmitArgs::new().timespec(&timeout);
        if let Err(e) = self.ring.submitter().submit_with_args(1, &args) {
            match e.raw_os_error() {
                Some(libc::ETIME | libc::EINTR | libc::EBUSY) => {}
                _ => panic!("io_uring wait failed: {e}"),
            }
        }
    }
}
