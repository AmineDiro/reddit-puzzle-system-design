//! The network side: one plain io_uring loop around the engine.
//!
//! Every turn runs what is due, sends what is ready, then sleeps in the kernel
//! until a packet arrives or the next deadline. Sockets are connected, so a
//! receive completion only has to carry the payload.

use crate::engine::Engine;
use crate::{Shared, tls};
use io_uring::types::{Fd, SubmitArgs, Timespec};
use io_uring::{IoUring, cqueue, opcode, squeue};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// Receive buffers. A datagram stays in the socket buffer while none is free.
const BUFFERS: u16 = 4096;
/// Larger than any UDP payload on a 1500-byte MTU path.
const BUFFER_SIZE: usize = 2048;
const GROUP: u16 = 0;
const SQ_ENTRIES: u32 = 1024;
/// More than all receive buffers, so completions cannot overflow the queue.
const CQ_ENTRIES: u32 = 4 * BUFFERS as u32;
const MAX_WAIT: Duration = Duration::from_secs(1);
/// Sleep until this many packets are here or MIN_WAIT is over. Waking up for
/// each packet costs more than handling it.
const WAIT_FOR: usize = 64;
const MIN_WAIT: Duration = Duration::from_millis(1);
/// `user_data` of buffer returns. Receives carry their socket index.
const PROVIDE: u64 = u64::MAX;

struct Worker {
    // Declared first: the ring must close before the memory it writes to goes.
    ring: IoUring,
    buffers: Vec<u8>,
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
            .build(SQ_ENTRIES)
            .expect("io_uring is not available");
        let mut this = Self {
            ring,
            buffers: vec![0; BUFFERS as usize * BUFFER_SIZE],
            engine: Engine::new(shared, tls::client_config(), sockets.len()),
            sockets,
        };
        this.provide(0, BUFFERS);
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
            Some(at) => at
                .saturating_duration_since(Instant::now())
                .clamp(MIN_WAIT, MAX_WAIT),
            None => MAX_WAIT,
        };
        self.submit_and_wait(wait);

        let now = Instant::now();
        let completions: Vec<_> = self.ring.completion().collect();
        for cqe in completions {
            if cqe.user_data() == PROVIDE {
                // Only failures are reported.
                panic!("cannot provide buffers: error {}", -cqe.result());
            }
            if let Some(id) = cqueue::buffer_select(cqe.flags()) {
                let start = id as usize * BUFFER_SIZE;
                let len = cqe.result().max(0) as usize;
                self.engine
                    .on_packet(now, &self.buffers[start..start + len]);
                self.provide(id, 1);
            }
            // The receive also ends on errors: out of buffers, or an ICMP error
            // because the server is not up. Both are temporary.
            if !cqueue::more(cqe.flags()) {
                self.receive(cqe.user_data() as usize);
            }
        }
    }

    /// Receive from a socket until further notice.
    fn receive(&mut self, socket: usize) {
        let fd = Fd(self.sockets[socket].as_raw_fd());
        let sqe = opcode::RecvMulti::new(fd, GROUP)
            .build()
            .user_data(socket as u64);
        self.push(&sqe);
    }

    /// Give `count` buffers starting at `first` to the kernel.
    fn provide(&mut self, first: u16, count: u16) {
        let addr = self.buffers[first as usize * BUFFER_SIZE..].as_mut_ptr();
        let sqe = opcode::ProvideBuffers::new(addr, BUFFER_SIZE as i32, count, GROUP, first)
            .build()
            .flags(squeue::Flags::SKIP_SUCCESS)
            .user_data(PROVIDE);
        self.push(&sqe);
    }

    fn push(&mut self, sqe: &squeue::Entry) {
        // SAFETY: entries refer to the sockets and buffers, which live as long
        // as the ring. The kernel only writes to buffers we gave it.
        while unsafe { self.ring.submission().push(sqe) }.is_err() {
            self.ring.submit().expect("io_uring submission failed");
        }
    }

    fn submit_and_wait(&mut self, wait: Duration) {
        let timeout = Timespec::from(wait);
        let args = SubmitArgs::new().timespec(&timeout);
        if let Err(e) = self.ring.submitter().submit_with_args(WAIT_FOR, &args) {
            match e.raw_os_error() {
                Some(libc::ETIME | libc::EINTR | libc::EBUSY) => {}
                _ => panic!("io_uring wait failed: {e}"),
            }
        }
    }
}
