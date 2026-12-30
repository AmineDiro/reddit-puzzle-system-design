//! Decides whether a paint request is accepted.

use crate::const_settings::{
    CANVAS_HEIGHT, CANVAS_WIDTH, MAX_CONNECTIONS_PER_WORKER, SPSC_CAPACITY,
};
use crate::cooldown::CooldownArray;
use crate::spsc::SpscRingBuffer;
use crate::timing_wheel::TimingWheel;

#[derive(Clone, Copy)]
pub struct PixelWrite {
    pub x: u16,
    pub y: u16,
    pub color: u8,
}

/// Accepted paints, from one worker to the master.
pub type PaintQueue = SpscRingBuffer<PixelWrite, SPSC_CAPACITY>;

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Accepted,
    /// The user painted too recently.
    OnCooldown,
    /// Outside the canvas.
    Invalid,
    /// The master is behind; the user may retry right away.
    QueueFull,
}

/// The cooldowns of one worker's users.
pub struct PaintGate {
    active: CooldownArray,
    wheel: Box<TimingWheel>,
    /// Wheel bucket of each user's last cooldown.
    buckets: Vec<u16>,
}

impl PaintGate {
    pub fn new(cooldown_secs: usize) -> Self {
        Self {
            active: CooldownArray::new(),
            wheel: Box::new(TimingWheel::with_ticks(cooldown_secs)),
            buckets: vec![0; MAX_CONNECTIONS_PER_WORKER],
        }
    }

    /// Queue `pixel` for the master. Only an accepted paint starts a cooldown.
    #[inline]
    pub fn paint(&mut self, user_id: u32, pixel: PixelWrite, queue: &PaintQueue) -> Outcome {
        if self.active.is_on_cooldown(user_id) {
            return Outcome::OnCooldown;
        }
        if pixel.x as usize >= CANVAS_WIDTH || pixel.y as usize >= CANVAS_HEIGHT {
            return Outcome::Invalid;
        }
        if queue.push(pixel).is_err() {
            return Outcome::QueueFull;
        }
        self.active.set_cooldown(user_id);
        self.wheel.add_cooldown(user_id);
        self.buckets[user_id as usize] = self.wheel.current_tick as u16;
        Outcome::Accepted
    }

    /// Forget a disconnected user, so that the next one to get this id starts
    /// without a cooldown. The wheel entry has to go as well: it would end the
    /// next user's cooldown early.
    pub fn forget(&mut self, user_id: u32) {
        self.active.clear(user_id);
        let bucket = self.buckets[user_id as usize] as usize;
        self.wheel.wheel[bucket].clear(user_id);
    }

    /// Let `secs` seconds pass.
    pub fn advance(&mut self, secs: u64) {
        self.wheel.advance(secs, &mut self.active);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(x: usize, y: usize) -> PixelWrite {
        PixelWrite {
            x: x as u16,
            y: y as u16,
            color: 1,
        }
    }

    #[test]
    fn accepted_paint_starts_the_cooldown() {
        let queue = PaintQueue::new();
        let mut gate = PaintGate::new(10);
        assert_eq!(gate.paint(3, pixel(0, 0), &queue), Outcome::Accepted);
        gate.advance(9);
        assert_eq!(gate.paint(3, pixel(0, 0), &queue), Outcome::OnCooldown);
        gate.advance(1);
        assert_eq!(gate.paint(3, pixel(0, 0), &queue), Outcome::Accepted);
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn reused_id_inherits_no_cooldown() {
        let queue = PaintQueue::new();
        let mut gate = PaintGate::new(10);
        gate.paint(3, pixel(0, 0), &queue);
        gate.paint(4, pixel(0, 0), &queue);
        gate.advance(6);
        gate.forget(3);
        assert_eq!(gate.paint(3, pixel(0, 0), &queue), Outcome::Accepted);
        // The old entry would expire now; the new cooldown must not.
        gate.advance(4);
        assert_eq!(gate.paint(3, pixel(0, 0), &queue), Outcome::OnCooldown);
        assert_eq!(gate.paint(4, pixel(0, 0), &queue), Outcome::Accepted);
        gate.advance(6);
        assert_eq!(gate.paint(3, pixel(0, 0), &queue), Outcome::Accepted);
    }

    #[test]
    fn invalid_paint_costs_nothing() {
        let queue = PaintQueue::new();
        let mut gate = PaintGate::new(10);
        for bad in [pixel(CANVAS_WIDTH, 0), pixel(0, CANVAS_HEIGHT)] {
            assert_eq!(gate.paint(3, bad, &queue), Outcome::Invalid);
        }
        assert!(queue.is_empty());
        let corner = pixel(CANVAS_WIDTH - 1, CANVAS_HEIGHT - 1);
        assert_eq!(gate.paint(3, corner, &queue), Outcome::Accepted);
    }

    #[test]
    fn full_queue_costs_nothing() {
        let queue = PaintQueue::new();
        for _ in 0..SPSC_CAPACITY {
            assert!(queue.push(pixel(0, 0)).is_ok());
        }
        let mut gate = PaintGate::new(10);
        assert_eq!(gate.paint(3, pixel(1, 1), &queue), Outcome::QueueFull);
        queue.pop();
        assert_eq!(gate.paint(3, pixel(1, 1), &queue), Outcome::Accepted);
    }
}
