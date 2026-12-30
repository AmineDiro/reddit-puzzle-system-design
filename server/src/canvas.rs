use crate::const_settings::{CANVAS_HEIGHT, CANVAS_SIZE, CANVAS_WIDTH};

pub type Pixels = Box<[u8; CANVAS_SIZE]>;

/// A blank canvas, allocated on the heap without passing over the stack.
fn blank() -> Pixels {
    vec![0; CANVAS_SIZE].into_boxed_slice().try_into().unwrap()
}

/// The authoritative canvas. Only the master writes to it.
pub struct Canvas {
    pixels: Pixels,
    /// The state clients have been told about.
    published: Pixels,
    /// Where the two may differ. An index can appear twice.
    changed: Vec<u32>,
}

impl Default for Canvas {
    fn default() -> Self {
        Self::new()
    }
}

impl Canvas {
    pub fn new() -> Self {
        Self {
            pixels: blank(),
            published: blank(),
            changed: Vec::new(),
        }
    }

    /// Continue with a saved canvas.
    pub fn load(&mut self, pixels: &[u8]) {
        self.pixels.copy_from_slice(pixels);
        self.published.copy_from_slice(pixels);
    }

    #[inline(always)]
    pub fn set_pixel(&mut self, x: usize, y: usize, color: u8) {
        if x >= CANVAS_WIDTH || y >= CANVAS_HEIGHT {
            return;
        }
        let index = y * CANVAS_WIDTH + x;
        let old = std::mem::replace(&mut self.pixels[index], color);
        if old == self.published[index] && old != color {
            self.changed.push(index as u32);
        }
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels[..]
    }

    /// The `(index, color)` of every pixel that differs from the last call.
    pub fn take_changes(&mut self) -> impl Iterator<Item = (u32, u8)> {
        let (pixels, published) = (&self.pixels, &mut self.published);
        self.changed.drain(..).filter_map(|index| {
            let new = pixels[index as usize];
            let old = std::mem::replace(&mut published[index as usize], new);
            (old != new).then_some((index, new))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_net_changes_are_reported_once() {
        let mut canvas = Canvas::new();
        canvas.set_pixel(1, 0, 5);
        canvas.set_pixel(1, 0, 6);
        canvas.set_pixel(2, 0, 7);
        canvas.set_pixel(2, 0, 0); // back to what clients know
        canvas.set_pixel(3, 1, 8);
        canvas.set_pixel(3, 1, 0);
        canvas.set_pixel(3, 1, 9);
        canvas.set_pixel(CANVAS_WIDTH, 0, 1); // ignored
        canvas.set_pixel(4, 0, 0); // no change
        let changes: Vec<_> = canvas.take_changes().collect();
        assert_eq!(changes, [(1, 6), (CANVAS_WIDTH as u32 + 3, 9)]);
        assert_eq!(canvas.take_changes().count(), 0);
        canvas.set_pixel(1, 0, 0);
        assert_eq!(canvas.take_changes().collect::<Vec<_>>(), [(1, 0)]);
    }
}
