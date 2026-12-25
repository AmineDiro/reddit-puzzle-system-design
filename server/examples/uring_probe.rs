//! Checks that this environment can run the server's io_uring operations.
//!
//! Each step performs the real operation over loopback instead of trusting the
//! kernel version, because containers often block io_uring on kernels that
//! support it. `EPERM` points at container permissions, `EINVAL`/`ENOSYS` at a
//! missing kernel feature. Exits non-zero if a required step fails.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("io_uring is Linux-only: run this inside the server container");
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
fn main() {
    let ok = linux::run();
    std::process::exit(if ok { 0 } else { 1 });
}

#[cfg(target_os = "linux")]
mod linux {
    use io_uring::types::{BufRingEntry, Fd, RecvMsgOut, SubmitArgs, Timespec};
    use io_uring::{IoUring, cqueue, opcode};
    use std::io;
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicU16, Ordering};

    const BUF_SIZE: usize = 2048;
    const ENTRIES: u16 = 8;

    pub fn run() -> bool {
        println!("arch: {}", std::env::consts::ARCH);
        let mut ok = true;
        let mut report = |name: &str, required: bool, result: io::Result<()>| {
            match &result {
                Ok(()) => println!("ok    {name}"),
                Err(e) => println!("FAIL  {name}: {e}{}", hint(e)),
            }
            ok &= result.is_ok() || !required;
        };

        report("io_uring setup", true, build().map(drop));
        report("bounded wait (EXT_ARG)", true, bounded_wait());
        report(
            "RecvMsgMulti + ProvideBuffers",
            true,
            multishot(provide_buffers),
        );
        report(
            "RecvMsgMulti + provided buffer ring",
            false,
            multishot(register_ring),
        );
        report("32 MiB socket buffers", false, socket_buffers());
        ok
    }

    fn hint(e: &io::Error) -> &'static str {
        match e.raw_os_error() {
            Some(libc::EPERM | libc::EACCES) => " (container permissions: seccomp/sysctl)",
            Some(libc::EINVAL | libc::ENOSYS) => " (kernel feature missing)",
            Some(libc::ENOMEM) => " (memlock limit)",
            _ => "",
        }
    }

    /// Same setup flags as the worker.
    fn build() -> io::Result<IoUring> {
        IoUring::builder()
            .setup_coop_taskrun()
            .setup_single_issuer()
            .build(64)
    }

    fn bounded_wait() -> io::Result<()> {
        let ring = build()?;
        let timeout = Timespec::new().nsec(1_000_000);
        match ring
            .submitter()
            .submit_with_args(1, &SubmitArgs::new().timespec(&timeout))
        {
            Err(e) if e.raw_os_error() == Some(libc::ETIME) => Ok(()),
            Err(e) => Err(e),
            Ok(_) => Err(io::Error::other("wait returned without a completion")),
        }
    }

    fn socket_buffers() -> io::Result<()> {
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
        let want = 32 * 1024 * 1024;
        socket.set_recv_buffer_size(want)?;
        // Linux reports twice the requested size and clamps silently.
        let got = socket.recv_buffer_size()? / 2;
        if got < want {
            return Err(io::Error::other(format!(
                "clamped to {} KiB by net.core.rmem_max",
                got / 1024
            )));
        }
        Ok(())
    }

    type Provide = fn(&mut IoUring, &mut [u8]) -> io::Result<()>;

    fn provide_buffers(ring: &mut IoUring, slab: &mut [u8]) -> io::Result<()> {
        let sqe =
            opcode::ProvideBuffers::new(slab.as_mut_ptr(), BUF_SIZE as i32, ENTRIES, 0, 0).build();
        // SAFETY: the slab outlives the ring in `multishot`.
        unsafe { ring.submission().push(&sqe).map_err(io::Error::other)? };
        ring.submit_and_wait(1)?;
        let cqe = ring.completion().next().expect("waited for one");
        match cqe.result() {
            r if r < 0 => Err(io::Error::from_raw_os_error(-r)),
            _ => Ok(()),
        }
    }

    fn register_ring(ring: &mut IoUring, slab: &mut [u8]) -> io::Result<()> {
        // SAFETY: a fresh zeroed anonymous mapping, page aligned as required.
        // It is leaked on purpose: the kernel may use it until the ring closes.
        let base = unsafe {
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            ptr.cast::<BufRingEntry>()
        };
        // SAFETY: `base` points to `ENTRIES` writable entries.
        unsafe {
            ring.submitter()
                .register_buf_ring_with_flags(base as u64, ENTRIES, 0, 0)?;
            for i in 0..ENTRIES as usize {
                let entry = &mut *base.add(i);
                entry.set_addr(slab[i * BUF_SIZE..].as_mut_ptr() as u64);
                entry.set_len(BUF_SIZE as u32);
                entry.set_bid(i as u16);
            }
            (*BufRingEntry::tail(base).cast::<AtomicU16>()).store(ENTRIES, Ordering::Release);
        }
        Ok(())
    }

    /// Two datagrams must complete from a single multishot submission.
    fn multishot(provide: Provide) -> io::Result<()> {
        let mut slab = vec![0u8; BUF_SIZE * ENTRIES as usize];
        // SAFETY: an all-zero msghdr is valid and means "no name, no control".
        let msghdr: libc::msghdr = unsafe { std::mem::zeroed() };
        let mut ring = build()?;
        provide(&mut ring, &mut slab)?;

        let rx = UdpSocket::bind("127.0.0.1:0")?;
        let recv = opcode::RecvMsgMulti::new(Fd(rx.as_raw_fd()), &msghdr, 0).build();
        // SAFETY: msghdr, socket and slab outlive the ring's use of them.
        unsafe { ring.submission().push(&recv).map_err(io::Error::other)? };
        ring.submit()?;

        let tx = UdpSocket::bind("127.0.0.1:0")?;
        for payload in [b"one", b"two"] {
            tx.send_to(payload, rx.local_addr()?)?;
            let timeout = Timespec::new().sec(1);
            ring.submitter()
                .submit_with_args(1, &SubmitArgs::new().timespec(&timeout))?;
            let cqe = ring.completion().next().expect("waited for one");
            if cqe.result() < 0 {
                return Err(io::Error::from_raw_os_error(-cqe.result()));
            }
            let id = cqueue::buffer_select(cqe.flags())
                .ok_or_else(|| io::Error::other("completion without a buffer"))?;
            let start = id as usize * BUF_SIZE;
            let out = RecvMsgOut::parse(&slab[start..start + BUF_SIZE], &msghdr)
                .map_err(|_| io::Error::other("malformed recvmsg buffer"))?;
            if out.payload_data() != payload {
                return Err(io::Error::other("wrong payload"));
            }
            if !cqueue::more(cqe.flags()) {
                return Err(io::Error::other("multishot receive ended early"));
            }
        }
        Ok(())
    }
}
