use crate::canvas::Canvas;
use crate::const_settings::MASTER_BATCH_DRAIN;
use crate::spsc::SpscRingBuffer;
use crate::stats::MasterStats;
use crate::updates::{Publisher, UpdateLog};
use protocol::Encoding;
use std::sync::Arc;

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
    broadcast_interval_ms: u64,
    stats: Arc<MasterStats>,
}

impl MasterCore {
    pub fn new(
        workers: Vec<Arc<SpscRingBuffer<PixelWrite>>>,
        canvas: Canvas,
        updates: Arc<UpdateLog>,
        encoding: Encoding,
        broadcast_interval_ms: u64,
        stats: Arc<MasterStats>,
    ) -> Self {
        Self {
            workers,
            canvas,
            publisher: Publisher::new(updates, encoding, broadcast_interval_ms),
            broadcast_interval_ms,
            stats,
        }
    }

    pub fn run(mut self, core_id: usize) {
        // Pin to physical core using core_affinity
        if core_affinity::set_for_current(core_affinity::CoreId { id: core_id }) {
            // Successfully pinned
        }
        // Use AtomicTime for high-performance timing without syscall overhead
        let mut last_broadcast_time = crate::time::CLOCK.now_ms();
        let broadcast_threshold_ms = self.broadcast_interval_ms;

        loop {
            for worker_queue in &self.workers {
                // Batch drain to minimize lock duration effectively
                for _ in 0..MASTER_BATCH_DRAIN {
                    if let Some(pixel) = worker_queue.pop() {
                        self.canvas
                            .set_pixel(pixel.x as usize, pixel.y as usize, pixel.color);
                        self.stats.pixels_applied.inc();
                    } else {
                        break;
                    }
                }
            }

            let now = crate::time::CLOCK.now_ms();
            if now.wrapping_sub(last_broadcast_time) >= broadcast_threshold_ms {
                if let Some(len) = self.publisher.publish(&mut self.canvas) {
                    self.stats.snapshots_encoded.inc();
                    self.stats.snapshot_encoded_bytes.add(len as u64);
                }

                let interval = now - last_broadcast_time;
                self.stats.publications.inc();
                self.stats.publication_interval_ms_sum.add(interval);
                self.stats.publication_interval_ms_max.raise_to(interval);
                last_broadcast_time = now;
            }

            std::hint::spin_loop();
        }
    }
}
