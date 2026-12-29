//! Keeps the canvas in a file, so that it survives a restart.
//!
//! Every pixel is one byte and valid on its own. If the power fails in the
//! middle of a write, each pixel has its old or its new color, and both are
//! fine. So there is no log and no checksum: we write the whole canvas over
//! the old one, with a single request.
//!
//! The master never waits for the disk. `O_DIRECT` lets the disk read our
//! buffer itself (DMA), `O_DSYNC` reports a write only when it is safe, and
//! io_uring tells us so in shared memory.

use crate::const_settings::CANVAS_SIZE;
use io_uring::{IoUring, opcode, types};
use std::fs::{self, File, OpenOptions};
use std::io::{Error, ErrorKind, Result, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// `O_DIRECT` needs whole blocks: in memory, and in the file.
const BLOCK: usize = 4096;
const FILE_SIZE: usize = CANVAS_SIZE.next_multiple_of(BLOCK);

#[repr(align(4096))]
struct Buffer([u8; FILE_SIZE]);

pub struct Disk {
    ring: IoUring,
    file: File,
    /// What the file contains, or will contain after the write on its way. The
    /// disk reads it, so it must not change before that write is done.
    buffer: Box<Buffer>,
    writing: bool,
    failed: bool,
}

impl Disk {
    /// Open the file, or create it with a blank canvas.
    pub fn open(path: &Path) -> Result<Self> {
        if !path.exists() {
            // Give it all its blocks now: later writes only replace them.
            let mut file = File::create(path)?;
            file.write_all(&vec![0; FILE_SIZE])?;
            file.sync_all()?;
        }
        let bytes = fs::read(path)?;
        if bytes.len() != FILE_SIZE {
            let problem = format!("it has {} bytes, not {FILE_SIZE}", bytes.len());
            return Err(Error::new(ErrorKind::InvalidData, problem));
        }
        // SAFETY: zeros are a valid buffer. This way it never is on the stack.
        let mut buffer: Box<Buffer> = unsafe { Box::new_zeroed().assume_init() };
        buffer.0.copy_from_slice(&bytes);

        let file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_DIRECT | libc::O_DSYNC)
            .open(path)?;
        let ring = IoUring::new(2)?;
        let memory = libc::iovec {
            iov_base: buffer.0.as_mut_ptr().cast(),
            iov_len: FILE_SIZE,
        };
        // SAFETY: the kernel keeps these pages until the ring is gone.
        unsafe { ring.submitter().register_buffers(&[memory])? };
        Ok(Self {
            ring,
            file,
            buffer,
            writing: false,
            failed: false,
        })
    }

    /// The canvas in the file.
    pub fn pixels(&self) -> &[u8] {
        &self.buffer.0[..CANVAS_SIZE]
    }

    /// Start to write `pixels`, unless the file has them already or the last
    /// write is not done. Never waits.
    pub fn save(&mut self, pixels: &[u8]) {
        if self.is_writing() || (!self.failed && self.pixels() == pixels) {
            return;
        }
        self.buffer.0[..CANVAS_SIZE].copy_from_slice(pixels);
        let fd = types::Fd(self.file.as_raw_fd());
        let write = opcode::WriteFixed::new(fd, self.buffer.0.as_ptr(), FILE_SIZE as u32, 0);
        // SAFETY: the buffer does not change before the write is done.
        unsafe { self.ring.submission().push(&write.build()) }.expect("one write at a time");
        self.writing = true;
        if let Err(e) = self.ring.submit() {
            // It stays in the ring, and `is_writing` hands it over again.
            eprintln!("Cannot start to save the canvas: {e}");
        }
    }

    /// Is a write on its way? Reads shared memory, that is no system call.
    pub fn is_writing(&mut self) -> bool {
        if let Some(done) = self.ring.completion().next() {
            self.writing = false;
            self.failed = done.result() != FILE_SIZE as i32;
            if self.failed {
                eprintln!("Cannot save the canvas: result {}", done.result());
            }
        }
        if !self.ring.submission().is_empty() {
            let _ = self.ring.submit();
        }
        self.writing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn path(name: &str) -> PathBuf {
        // Not /tmp: that may be in memory, without O_DIRECT.
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("test-{name}.canvas"));
        let _ = fs::remove_file(&path);
        path
    }

    fn wait(disk: &mut Disk) {
        let start = Instant::now();
        while disk.is_writing() {
            assert!(start.elapsed() < Duration::from_secs(10), "never done");
        }
        assert!(!disk.failed);
    }

    #[test]
    fn the_canvas_survives() {
        let path = path("survives");
        let mut disk = Disk::open(&path).unwrap();
        assert_eq!(disk.pixels(), vec![0; CANVAS_SIZE]);
        for round in 1..=3 {
            let pixels: Vec<u8> = (0..CANVAS_SIZE).map(|i| (i * round) as u8).collect();
            disk.save(&pixels);
            wait(&mut disk);
            assert_eq!(Disk::open(&path).unwrap().pixels(), pixels);
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn writes_only_changes_and_one_at_a_time() {
        let path = path("changes");
        let mut disk = Disk::open(&path).unwrap();
        disk.save(&vec![0; CANVAS_SIZE]);
        assert!(!disk.writing);
        disk.save(&vec![1; CANVAS_SIZE]);
        assert!(disk.writing);
        wait(&mut disk);
        // A failed write is repeated, even if nothing has changed since.
        disk.failed = true;
        disk.save(&vec![1; CANVAS_SIZE]);
        assert!(disk.writing);
        wait(&mut disk);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn never_overwrites_another_file() {
        let path = path("other");
        fs::write(&path, "something else").unwrap();
        assert!(Disk::open(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"something else");
        fs::remove_file(path).unwrap();
    }
}
