use crate::canvas::Canvas;
use crate::const_settings::MASTER_BATCH_DRAIN;
use crate::spsc::SpscRingBuffer;
use crate::updates::{Publisher, UpdateLog};
#[cfg(target_os = "linux")]
use crate::{const_settings::SAVE_INTERVAL, disk::Disk};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub struct PixelWrite {
    pub x: u16,
    pub y: u16,
    pub color: u8,
}

#[inline(always)]
pub fn rle_compress(src: &[u8], dst: &mut [u8]) -> usize {
    if src.is_empty() {
        return 0;
    }
    let mut src_idx = 0;
    let mut dst_idx = 0;
    let len = src.len();

    while src_idx < len {
        let color = src[src_idx];
        let mut count = 1;
        src_idx += 1;

        // SIMD optimization for x86_64
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("avx2") {
                unsafe {
                    use std::arch::x86_64::*;
                    let color_vec = _mm256_set1_epi8(color as i8);
                    while src_idx + 32 <= len && count + 32 <= 255 {
                        let chunk = _mm256_loadu_si256(src.as_ptr().add(src_idx) as *const __m256i);
                        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, color_vec)) as u32;
                        if mask == 0xFFFFFFFF {
                            count += 32;
                            src_idx += 32;
                        } else {
                            let matching = (!mask).trailing_zeros() as usize;
                            count += matching;
                            src_idx += matching;
                            break;
                        }
                    }
                }
            } else if is_x86_feature_detected!("sse2") {
                unsafe {
                    use std::arch::x86_64::*;
                    let color_vec = _mm_set1_epi8(color as i8);
                    while src_idx + 16 <= len && count + 16 <= 255 {
                        let chunk = _mm_loadu_si128(src.as_ptr().add(src_idx) as *const __m128i);
                        let mask = _mm_movemask_epi8(_mm_cmpeq_epi8(chunk, color_vec)) as u32;
                        if mask == 0xFFFF {
                            count += 16;
                            src_idx += 16;
                        } else {
                            let matching = (!mask).trailing_zeros() as usize;
                            count += matching;
                            src_idx += matching;
                            break;
                        }
                    }
                }
            }
        }

        while src_idx < len && src[src_idx] == color && count < 255 {
            count += 1;
            src_idx += 1;
        }

        dst[dst_idx] = count as u8;
        dst[dst_idx + 1] = color;
        dst_idx += 2;
    }
    dst_idx
}

pub struct MasterCore {
    workers: Vec<Arc<SpscRingBuffer<PixelWrite>>>,
    pub canvas: Canvas,
    publisher: Publisher,
    broadcast_interval: Duration,
    /// Where the canvas is saved, if anywhere.
    #[cfg(target_os = "linux")]
    pub disk: Option<Disk>,
}

impl MasterCore {
    pub fn new(
        workers: Vec<Arc<SpscRingBuffer<PixelWrite>>>,
        canvas: Canvas,
        updates: Arc<UpdateLog>,
        broadcast_interval_ms: u64,
    ) -> Self {
        Self {
            workers,
            canvas,
            publisher: Publisher::new(updates, broadcast_interval_ms),
            broadcast_interval: Duration::from_millis(broadcast_interval_ms),
            #[cfg(target_os = "linux")]
            disk: None,
        }
    }

    pub fn run(mut self, core_id: usize) {
        // Pin to physical core using core_affinity
        if core_affinity::set_for_current(core_affinity::CoreId { id: core_id }) {
            // Successfully pinned
        }
        let mut last_broadcast = Instant::now();
        #[cfg(target_os = "linux")]
        let mut last_save = last_broadcast;

        loop {
            for worker_queue in &self.workers {
                // Batch drain to minimize lock duration effectively
                for _ in 0..MASTER_BATCH_DRAIN {
                    if let Some(pixel) = worker_queue.pop() {
                        self.canvas
                            .set_pixel(pixel.x as usize, pixel.y as usize, pixel.color);
                    } else {
                        break;
                    }
                }
            }

            let now = Instant::now();
            if now - last_broadcast >= self.broadcast_interval {
                self.publisher.publish(&mut self.canvas);
                last_broadcast = now;
            }
            #[cfg(target_os = "linux")]
            if let Some(disk) = &mut self.disk
                && now - last_save >= SAVE_INTERVAL
            {
                disk.save(self.canvas.pixels());
                last_save = now;
            }

            std::hint::spin_loop();
        }
    }
}
