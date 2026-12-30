use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicUsize, Ordering};

// https://docs.rs/crossbeam-utils/latest/src/crossbeam_utils/cache_padded.rs.html#148-150
#[repr(align(64))]
struct CachePadded<T>(T);

/// A queue of up to `N` items for one writer and one reader, without a lock.
pub struct SpscRingBuffer<T, const N: usize> {
    tail: CachePadded<AtomicUsize>, // Written by the writer
    head: CachePadded<AtomicUsize>, // Written by the reader
    buffer: [UnsafeCell<MaybeUninit<T>>; N],
}

// Ensure the struct is safely sendable and shareable based on `T` properties
unsafe impl<T: Send, const N: usize> Send for SpscRingBuffer<T, N> {}
unsafe impl<T: Send, const N: usize> Sync for SpscRingBuffer<T, N> {}

impl<T, const N: usize> SpscRingBuffer<T, N> {
    pub fn new() -> Self {
        const { assert!(N.is_power_of_two()) };
        let buffer =
            unsafe { MaybeUninit::<[UnsafeCell<MaybeUninit<T>>; N]>::uninit().assume_init() };

        Self {
            tail: CachePadded(AtomicUsize::new(0)),
            head: CachePadded(AtomicUsize::new(0)),
            buffer,
        }
    }

    #[inline(always)]
    pub fn push(&self, value: T) -> Result<(), T> {
        let current_tail = self.tail.0.load(Ordering::Relaxed);
        let next_tail = current_tail.wrapping_add(1);

        // Strict boundary check. We use wrapping arithmetic correctly.
        if current_tail.wrapping_sub(self.head.0.load(Ordering::Acquire)) >= N {
            // Buffer is full
            return Err(value);
        }

        let index = current_tail & (N - 1); // power of two modulo

        unsafe {
            (*self.buffer[index].get()).write(value);
        }

        // Matches the Acquire load in pop
        self.tail.0.store(next_tail, Ordering::Release);
        Ok(())
    }

    /// Number of queued items. Approximate when read by a third thread.
    pub fn len(&self) -> usize {
        let head = self.head.0.load(Ordering::Acquire);
        let tail = self.tail.0.load(Ordering::Acquire);
        tail.wrapping_sub(head).min(N)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    pub fn pop(&self) -> Option<T> {
        let current_head = self.head.0.load(Ordering::Relaxed);
        if current_head == self.tail.0.load(Ordering::Acquire) {
            // Buffer is empty
            return None;
        }

        let index = current_head & (N - 1);
        let value = unsafe { (*self.buffer[index].get()).assume_init_read() };

        // Matches the Release store of Head in push
        self.head
            .0
            .store(current_head.wrapping_add(1), Ordering::Release);

        Some(value)
    }
}

impl<T, const N: usize> Drop for SpscRingBuffer<T, N> {
    fn drop(&mut self) {
        while self.pop().is_some() {}
    }
}

impl<T, const N: usize> Default for SpscRingBuffer<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spsc_ring_buffer() {
        let buffer = SpscRingBuffer::<usize, 8>::new();
        assert_eq!(buffer.pop(), None);
        assert!(buffer.push(42).is_ok());
        assert_eq!(buffer.pop(), Some(42));
        assert_eq!(buffer.pop(), None);
    }

    #[test]
    fn test_spsc_ring_buffer_full() {
        let buffer = SpscRingBuffer::<usize, 8>::new();
        for i in 0..8 {
            assert!(buffer.push(i).is_ok());
        }
        assert!(buffer.push(8).is_err());
        assert_eq!(buffer.pop(), Some(0));
        assert!(buffer.push(8).is_ok());
        assert!(buffer.push(8 + 1).is_err());

        for i in 1..=8 {
            assert_eq!(buffer.pop(), Some(i));
        }
        assert_eq!(buffer.pop(), None);
    }

    #[test]
    fn drops_what_nobody_took() {
        let item = std::sync::Arc::new(());
        let buffer = SpscRingBuffer::<_, 8>::new();
        for _ in 0..3 {
            assert!(buffer.push(item.clone()).is_ok());
        }
        drop(buffer.pop());
        drop(buffer);
        assert_eq!(std::sync::Arc::strong_count(&item), 1);
    }
}
