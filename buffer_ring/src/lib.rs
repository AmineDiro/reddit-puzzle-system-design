//! Receive buffers shared with the kernel through a provided buffer ring.
//!
//! The kernel takes buffers from the ring as packets arrive and the owner puts
//! them back with two memory writes, without a submission entry or completion.
//! Payloads are still copied from the socket into these buffers.
#![cfg(target_os = "linux")]

use io_uring::IoUring;
use io_uring::types::BufRingEntry;
use std::io;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU16, Ordering};

/// Anonymous, zeroed, page-aligned memory.
struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
}

impl Mapping {
    fn new(len: usize) -> io::Result<Self> {
        // SAFETY: a new private mapping, not tied to any existing memory.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(ptr.cast()).expect("mmap never returns null");
        Ok(Self { ptr, len })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: exactly the mapping made in `new`.
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

pub struct BufferRing {
    entries: Mapping,
    data: Mapping,
    count: u16,
    size: usize,
    /// Next free position. Wraps around; the kernel masks it by `count`.
    tail: u16,
}

impl BufferRing {
    /// Register `count` buffers (a power of two) of `size` bytes as `group`.
    ///
    /// # Safety
    /// `ring` must be dropped before the returned value: the kernel writes to
    /// its memory for as long as the ring exists.
    pub unsafe fn register(
        ring: &IoUring,
        group: u16,
        count: u16,
        size: usize,
    ) -> io::Result<Self> {
        assert!(count.is_power_of_two());
        let mut this = Self {
            entries: Mapping::new(count as usize * size_of::<BufRingEntry>())?,
            data: Mapping::new(count as usize * size)?,
            count,
            size,
            tail: 0,
        };
        let addr = this.entries.ptr.as_ptr() as u64;
        // SAFETY: page-aligned room for `count` entries that outlives the ring.
        unsafe {
            ring.submitter()
                .register_buf_ring_with_flags(addr, count, group, 0)?;
        }
        for id in 0..count {
            this.put(id);
        }
        this.publish();
        Ok(this)
    }

    /// Contents of a buffer the kernel has filled and handed over.
    pub fn get(&self, id: u16, len: usize) -> &[u8] {
        assert!(id < self.count && len <= self.size);
        // SAFETY: in bounds, and initialized since the mapping is zeroed. The
        // kernel does not write to it before `put`, which needs `&mut self`.
        unsafe {
            let start = self.data.ptr.add(id as usize * self.size);
            std::slice::from_raw_parts(start.as_ptr(), len)
        }
    }

    /// Like `get`, for packets that are decrypted in place.
    pub fn get_mut(&mut self, id: u16, len: usize) -> &mut [u8] {
        assert!(id < self.count && len <= self.size);
        // SAFETY: as in `get`, and `&mut self` makes the access exclusive.
        unsafe {
            let start = self.data.ptr.add(id as usize * self.size);
            std::slice::from_raw_parts_mut(start.as_ptr(), len)
        }
    }

    /// Give a buffer back. The kernel sees it after `publish`.
    pub fn put(&mut self, id: u16) {
        assert!(id < self.count);
        let slot = (self.tail & (self.count - 1)) as usize;
        // SAFETY: both offsets are in bounds. The kernel only reads entries
        // below the published tail, and this one is above it.
        unsafe {
            let addr = self.data.ptr.add(id as usize * self.size);
            let entry = &mut *self.entries.ptr.cast::<BufRingEntry>().add(slot).as_ptr();
            entry.set_addr(addr.as_ptr() as u64);
            entry.set_len(self.size as u32);
            entry.set_bid(id);
        }
        self.tail = self.tail.wrapping_add(1);
    }

    /// Make all returned buffers available to the kernel.
    pub fn publish(&mut self) {
        let entries = self.entries.ptr.cast::<BufRingEntry>().as_ptr();
        // SAFETY: the tail lies in the first entry's reserved field and is
        // shared with the kernel, hence atomic. Release makes the entries
        // written before visible first.
        unsafe {
            let tail = BufRingEntry::tail(entries).cast::<AtomicU16>();
            (*tail).store(self.tail, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use io_uring::{cqueue, opcode, types::Fd};
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;

    /// More packets than buffers, so every buffer is used several times and
    /// the positions in the ring wrap around.
    #[test]
    fn buffers_are_received_into_and_reused() {
        let mut ring = IoUring::new(8).unwrap();
        // SAFETY: `buffers` is declared after `ring` but outlives its use: the
        // receive below has ended and nothing else is submitted.
        let mut buffers = unsafe { BufferRing::register(&ring, 3, 4, 64) }.unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.connect(receiver.local_addr().unwrap()).unwrap();

        let mut used = [0; 4];
        for n in 0..40u8 {
            sender.send(&[n; 10]).unwrap();
            let receive = opcode::Recv::new(Fd(receiver.as_raw_fd()), std::ptr::null_mut(), 64)
                .buf_group(3)
                .build()
                .flags(io_uring::squeue::Flags::BUFFER_SELECT);
            // SAFETY: the operation only refers to the registered buffers.
            unsafe { ring.submission().push(&receive) }.unwrap();
            ring.submit_and_wait(1).unwrap();
            let done = ring.completion().next().unwrap();
            assert_eq!(done.result(), 10);
            let id = cqueue::buffer_select(done.flags()).unwrap();
            assert_eq!(buffers.get(id, 10), [n; 10]);
            used[id as usize] += 1;
            buffers.put(id);
            buffers.publish();
        }
        assert_eq!(used, [10; 4]);
    }

    #[test]
    fn running_out_of_buffers_is_reported() {
        let mut ring = IoUring::new(8).unwrap();
        // SAFETY: as above.
        let mut buffers = unsafe { BufferRing::register(&ring, 0, 1, 64) }.unwrap();
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.connect(receiver.local_addr().unwrap()).unwrap();
        let mut receive = || {
            sender.send(b"x").unwrap();
            let entry = opcode::Recv::new(Fd(receiver.as_raw_fd()), std::ptr::null_mut(), 64)
                .buf_group(0)
                .build()
                .flags(io_uring::squeue::Flags::BUFFER_SELECT);
            // SAFETY: as above.
            unsafe { ring.submission().push(&entry) }.unwrap();
            ring.submit_and_wait(1).unwrap();
            ring.completion().next().unwrap().result()
        };
        assert_eq!(receive(), 1);
        assert_eq!(receive(), -libc::ENOBUFS);
        buffers.put(0);
        buffers.publish();
        assert_eq!(receive(), 1);
    }
}
