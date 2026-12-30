use crate::canvas::Canvas;
use crate::const_settings::{MASTER_BATCH_DRAIN, SAVE_INTERVAL};
use crate::disk::Disk;
use crate::paint::PixelWrite;
use crate::spsc::SpscRingBuffer;
use crate::updates::{Publisher, UpdateLog};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct MasterCore {
    workers: Vec<Arc<SpscRingBuffer<PixelWrite>>>,
    canvas: Canvas,
    publisher: Publisher,
    broadcast_interval: Duration,
    /// Where the canvas is saved, if anywhere.
    disk: Option<Disk>,
}

impl MasterCore {
    /// Continues with the canvas on `disk`, or starts with a blank one.
    pub fn new(
        workers: Vec<Arc<SpscRingBuffer<PixelWrite>>>,
        disk: Option<Disk>,
        updates: Arc<UpdateLog>,
        broadcast_interval_ms: u64,
    ) -> Self {
        let mut canvas = Canvas::new();
        if let Some(disk) = &disk {
            canvas.load(disk.pixels());
        }
        Self {
            workers,
            canvas,
            publisher: Publisher::new(updates, broadcast_interval_ms),
            broadcast_interval: Duration::from_millis(broadcast_interval_ms),
            disk,
        }
    }

    pub fn run(mut self, core_id: usize) {
        // Pin to physical core using core_affinity
        if core_affinity::set_for_current(core_affinity::CoreId { id: core_id }) {
            // Successfully pinned
        }
        let mut last_broadcast = Instant::now();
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
