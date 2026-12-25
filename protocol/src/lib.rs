//! The wire format shared by server and clients, version 2.
//!
//! Live updates travel in unreliable QUIC datagrams. Every delta datagram has
//! the next number of one sequence, so a client notices a lost one. A snapshot
//! travels on a reliable unidirectional stream and says which numbers it
//! already contains; a client asks for one with a `RESYNC` datagram.
//!
//! All integers are little-endian.
//!
//! ```text
//! delta      [encoding: u8] [sequence: u32] [entries...]
//! heartbeat  [0x10]         [next sequence: u32]
//! snapshot   [next sequence: u32] [RLE runs: (length: u8, color: u8)...]
//! runs       [0x20] [RLE runs...]
//! RESYNC     [0xff]
//! paint      [x: u16] [y: u16] [color: u8]
//! ```

mod tracker;

pub use tracker::Tracker;

pub const HEADER_LEN: usize = 5;
pub const RESYNC: [u8; 1] = [0xff];
const HEARTBEAT: u8 = 0x10;
/// Starts a piece of a periodic full canvas in a datagram. It has no number,
/// so clients that follow the sequence ignore it.
pub const RUNS: u8 = 0x20;

/// How a changed pixel is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Encoding {
    /// 5 bytes: `u32` index, 8-bit color.
    Wide = 1,
    /// 4 bytes: 24-bit index, 8-bit color. All 256 colors, canvases up to
    /// 16.7 million pixels.
    Compact = 2,
    /// 3 bytes: 20-bit index, 4-bit color. Only the 16 lowest colors, canvases
    /// up to 1,048,576 pixels.
    Palette16 = 3,
}

impl Encoding {
    pub const ALL: [Self; 3] = [Self::Wide, Self::Compact, Self::Palette16];

    pub const fn entry_size(self) -> usize {
        match self {
            Self::Wide => 5,
            Self::Compact => 4,
            Self::Palette16 => 3,
        }
    }

    /// Whether this encoding can represent the pixel without loss.
    pub const fn fits(self, index: u32, color: u8) -> bool {
        match self {
            Self::Wide => true,
            Self::Compact => index < 1 << 24,
            Self::Palette16 => index < 1 << 20 && color < 16,
        }
    }

    /// Append one entry. The pixel must fit, see `fits`.
    #[inline]
    pub fn write(self, index: u32, color: u8, out: &mut Vec<u8>) {
        debug_assert!(self.fits(index, color), "{index} {color} in {self:?}");
        match self {
            Self::Wide => {
                out.extend_from_slice(&index.to_le_bytes());
                out.push(color);
            }
            Self::Compact => {
                out.extend_from_slice(&(index | (color as u32) << 24).to_le_bytes());
            }
            Self::Palette16 => {
                let packed = index | (color as u32) << 20;
                out.extend_from_slice(&packed.to_le_bytes()[..3]);
            }
        }
    }

    /// Decode the `(index, color)` entries of a delta.
    #[inline]
    pub fn read(self, entries: &[u8]) -> impl Iterator<Item = (u32, u8)> {
        entries
            .chunks_exact(self.entry_size())
            .map(move |entry| match self {
                Self::Wide => {
                    let index = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
                    (index, entry[4])
                }
                Self::Compact => {
                    let index = u32::from_le_bytes([entry[0], entry[1], entry[2], 0]);
                    (index, entry[3])
                }
                Self::Palette16 => {
                    let packed = u32::from_le_bytes([entry[0], entry[1], entry[2], 0]);
                    (packed & 0xf_ffff, (packed >> 20) as u8)
                }
            })
    }

    fn from_tag(tag: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|e| *e as u8 == tag)
    }
}

/// A datagram from the server.
#[derive(Debug, PartialEq)]
pub enum Message<'a> {
    Delta {
        sequence: u32,
        encoding: Encoding,
        entries: &'a [u8],
    },
    /// Nothing was sent since; reveals the loss of the last deltas.
    Heartbeat { next: u32 },
}

pub fn parse(datagram: &[u8]) -> Option<Message<'_>> {
    let (header, entries) = datagram.split_first_chunk::<HEADER_LEN>()?;
    let number = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    if header[0] == HEARTBEAT {
        return entries
            .is_empty()
            .then_some(Message::Heartbeat { next: number });
    }
    let encoding = Encoding::from_tag(header[0])?;
    let whole = !entries.is_empty() && entries.len().is_multiple_of(encoding.entry_size());
    whole.then_some(Message::Delta {
        sequence: number,
        encoding,
        entries,
    })
}

pub fn heartbeat(next: u32) -> [u8; HEADER_LEN] {
    header(HEARTBEAT, next)
}

pub fn delta_header(encoding: Encoding, sequence: u32) -> [u8; HEADER_LEN] {
    header(encoding as u8, sequence)
}

fn header(tag: u8, number: u32) -> [u8; HEADER_LEN] {
    let [a, b, c, d] = number.to_le_bytes();
    [tag, a, b, c, d]
}

/// A paint request, from client to server.
pub fn encode_paint(x: u16, y: u16, color: u8) -> [u8; 5] {
    let ([a, b], [c, d]) = (x.to_le_bytes(), y.to_le_bytes());
    [a, b, c, d, color]
}

pub fn decode_paint(datagram: &[u8]) -> Option<(u16, u16, u8)> {
    let &[a, b, c, d, color] = datagram else {
        return None;
    };
    Some((
        u16::from_le_bytes([a, b]),
        u16::from_le_bytes([c, d]),
        color,
    ))
}

/// Fill `canvas` from RLE runs. Fails unless they cover it exactly.
pub fn decode_runs(runs: &[u8], canvas: &mut [u8]) -> Result<(), &'static str> {
    if !runs.len().is_multiple_of(2) {
        return Err("half a run");
    }
    let mut rest = canvas;
    for run in runs.chunks_exact(2) {
        let (filled, after) = rest
            .split_at_mut_checked(run[0] as usize)
            .ok_or("too many pixels")?;
        filled.fill(run[1]);
        rest = after;
    }
    if rest.is_empty() {
        Ok(())
    } else {
        Err("too few pixels")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_bytes() {
        let bytes = |encoding: Encoding, index, color| {
            let mut out = Vec::new();
            encoding.write(index, color, &mut out);
            out
        };
        assert_eq!(bytes(Encoding::Wide, 0x0102_0304, 9), [4, 3, 2, 1, 9]);
        assert_eq!(bytes(Encoding::Compact, 0x01_0203, 9), [3, 2, 1, 9]);
        assert_eq!(
            bytes(Encoding::Palette16, 0xa_bcde, 0xf),
            [0xde, 0xbc, 0xfa]
        );
        assert_eq!(delta_header(Encoding::Compact, 258), [2, 2, 1, 0, 0]);
        assert_eq!(heartbeat(1), [16, 1, 0, 0, 0]);
    }

    #[test]
    fn every_color_and_the_extreme_indices_round_trip() {
        for encoding in Encoding::ALL {
            let mut pixels = Vec::new();
            for index in [0, 1, 255, 256, 65_535, 65_536, 999_999, (1 << 20) - 1] {
                for color in 0..=255 {
                    if encoding.fits(index, color) {
                        pixels.push((index, color));
                    }
                }
            }
            let colors = if encoding == Encoding::Palette16 {
                16
            } else {
                256
            };
            assert_eq!(pixels.len(), 8 * colors);
            let mut out = Vec::new();
            for &(index, color) in &pixels {
                encoding.write(index, color, &mut out);
            }
            assert_eq!(out.len(), pixels.len() * encoding.entry_size());
            assert_eq!(encoding.read(&out).collect::<Vec<_>>(), pixels);
        }
    }

    #[test]
    fn limits() {
        assert!(Encoding::Compact.fits((1 << 24) - 1, 255));
        assert!(!Encoding::Compact.fits(1 << 24, 0));
        assert!(!Encoding::Palette16.fits(0, 16));
        assert!(!Encoding::Palette16.fits(1 << 20, 0));
    }

    #[test]
    fn parses_only_whole_messages() {
        let mut datagram = delta_header(Encoding::Compact, 7).to_vec();
        assert_eq!(parse(&datagram), None);
        Encoding::Compact.write(5, 6, &mut datagram);
        let Some(Message::Delta {
            sequence,
            encoding,
            entries,
        }) = parse(&datagram)
        else {
            panic!("not a delta");
        };
        assert_eq!(sequence, 7);
        assert_eq!(encoding.read(entries).collect::<Vec<_>>(), [(5, 6)]);
        assert_eq!(parse(&datagram[..datagram.len() - 1]), None);
        assert_eq!(parse(&heartbeat(9)), Some(Message::Heartbeat { next: 9 }));
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[77, 0, 0, 0, 0, 1, 2, 3, 4]), None);
    }

    #[test]
    fn paints_round_trip() {
        assert_eq!(encode_paint(258, 3, 9), [2, 1, 3, 0, 9]);
        assert_eq!(
            decode_paint(&encode_paint(999, 500, 255)),
            Some((999, 500, 255))
        );
        assert_eq!(decode_paint(&RESYNC), None);
        assert_eq!(decode_paint(&[0; 6]), None);
    }

    #[test]
    fn runs_must_cover_the_canvas() {
        let mut canvas = [9; 5];
        assert_eq!(decode_runs(&[2, 1, 3, 4], &mut canvas), Ok(()));
        assert_eq!(canvas, [1, 1, 4, 4, 4]);
        for bad in [&[2, 1][..], &[6, 1], &[2, 1, 3]] {
            assert!(decode_runs(bad, &mut canvas).is_err());
        }
    }
}
