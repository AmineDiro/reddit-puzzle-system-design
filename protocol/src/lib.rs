//! The wire format shared by server and clients, version 2.
//!
//! Live updates travel in unreliable QUIC datagrams. Every delta datagram has
//! the next number of one sequence, so a client notices a lost one and asks to
//! catch up with a resync datagram. The answer travels on a reliable
//! unidirectional stream: the latest color of every pixel that changed since,
//! or the whole canvas. It says which deltas it already contains.
//!
//! All integers are little-endian.
//!
//! ```text
//! delta      [0x02]         [sequence: u32] [(index: u24, color: u8)...]
//! heartbeat  [0x10]         [next sequence: u32]
//! canvas     [next sequence: u32] [0x00] [RLE runs: (length: u8, color: u8)...]
//! pixels     [next sequence: u32] [0x01] [(index: u24, color: u8)...]
//! resync     [first missing sequence: u32]
//! paint      [x: u16] [y: u16] [color: u8]
//! ```
//!
//! The two messages of a client differ in length.

mod tracker;

pub use tracker::Tracker;

pub const HEADER_LEN: usize = 5;
pub const ENTRY_LEN: usize = 4;
const DELTA: u8 = 0x02;
const HEARTBEAT: u8 = 0x10;

/// Start of a stream: the first delta it does not contain, and what follows.
pub const CANVAS: u8 = 0;
pub const PIXELS: u8 = 1;

pub fn stream_header(next: u32, content: u8) -> [u8; HEADER_LEN] {
    let [a, b, c, d] = next.to_le_bytes();
    [a, b, c, d, content]
}

/// Append a changed pixel to a delta. Canvases can have up to 2^24 pixels.
pub fn write_entry(index: u32, color: u8, out: &mut Vec<u8>) {
    out.extend_from_slice(&(index | (color as u32) << 24).to_le_bytes());
}

/// Decode the `(index, color)` entries of a delta.
pub fn read_entries(entries: &[u8]) -> impl Iterator<Item = (u32, u8)> {
    entries
        .chunks_exact(ENTRY_LEN)
        .map(|e| (u32::from_le_bytes([e[0], e[1], e[2], 0]), e[3]))
}

/// A datagram from the server.
#[derive(Debug, PartialEq)]
pub enum Message<'a> {
    Delta {
        sequence: u32,
        entries: &'a [u8],
    },
    /// Nothing was sent since; reveals the loss of the last deltas.
    Heartbeat {
        next: u32,
    },
}

pub fn parse(datagram: &[u8]) -> Option<Message<'_>> {
    let (header, entries) = datagram.split_first_chunk::<HEADER_LEN>()?;
    let number = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    match header[0] {
        HEARTBEAT if entries.is_empty() => Some(Message::Heartbeat { next: number }),
        DELTA if !entries.is_empty() && entries.len().is_multiple_of(ENTRY_LEN) => {
            Some(Message::Delta {
                sequence: number,
                entries,
            })
        }
        _ => None,
    }
}

pub fn heartbeat(next: u32) -> [u8; HEADER_LEN] {
    header(HEARTBEAT, next)
}

pub fn delta_header(sequence: u32) -> [u8; HEADER_LEN] {
    header(DELTA, sequence)
}

fn header(tag: u8, number: u32) -> [u8; HEADER_LEN] {
    let [a, b, c, d] = number.to_le_bytes();
    [tag, a, b, c, d]
}

/// Ask for the deltas from number `first` on.
pub fn encode_resync(first: u32) -> [u8; 4] {
    first.to_le_bytes()
}

pub fn decode_resync(datagram: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(datagram.try_into().ok()?))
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
        let mut entry = Vec::new();
        write_entry(0x01_0203, 9, &mut entry);
        assert_eq!(entry, [3, 2, 1, 9]);
        assert_eq!(delta_header(258), [2, 2, 1, 0, 0]);
        assert_eq!(heartbeat(1), [16, 1, 0, 0, 0]);
    }

    #[test]
    fn every_color_and_the_extreme_indices_round_trip() {
        let mut pixels = Vec::new();
        for index in [0, 1, 255, 256, 65_535, 65_536, 999_999, (1 << 24) - 1] {
            pixels.extend((0..=255).map(|color| (index, color)));
        }
        let mut out = Vec::new();
        for &(index, color) in &pixels {
            write_entry(index, color, &mut out);
        }
        assert_eq!(read_entries(&out).collect::<Vec<_>>(), pixels);
    }

    #[test]
    fn parses_only_whole_messages() {
        let mut datagram = delta_header(7).to_vec();
        assert_eq!(parse(&datagram), None);
        write_entry(5, 6, &mut datagram);
        let Some(Message::Delta { sequence, entries }) = parse(&datagram) else {
            panic!("not a delta");
        };
        assert_eq!(sequence, 7);
        assert_eq!(read_entries(entries).collect::<Vec<_>>(), [(5, 6)]);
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
        assert_eq!(decode_paint(&encode_resync(7)), None);
        assert_eq!(decode_resync(&encode_resync(258)), Some(258));
        assert_eq!(decode_resync(&encode_paint(1, 2, 3)), None);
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
