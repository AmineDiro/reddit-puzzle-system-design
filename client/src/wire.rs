//! The original wire format, as seen by a client.
//!
//! Broadcast datagrams carry no type tag: a delta chunk (5-byte entries) and a
//! chunk of a run-length encoded canvas look alike. Deltas can still be told
//! apart in practice, because the server emits them in strictly increasing
//! index order and every index is on the canvas. RLE chunks carry no offset,
//! so once one is lost the canvas cannot be rebuilt.

use bytes::Bytes;

const CANVAS_WIDTH: u32 = 1000;
const CANVAS_SIZE: u32 = 1_000_000;
const ENTRY_SIZE: usize = 5;

/// One small allocation per paint: measured cheaper than carving paints out of
/// a shared block, which needs reference counting.
pub fn encode_paint((x, y, color): (u16, u16, u8)) -> Bytes {
    let mut buf = [0u8; ENTRY_SIZE];
    buf[0..2].copy_from_slice(&x.to_ne_bytes());
    buf[2..4].copy_from_slice(&y.to_ne_bytes());
    buf[4] = color;
    Bytes::copy_from_slice(&buf)
}

pub fn pixel_index((x, y, _): (u16, u16, u8)) -> u32 {
    y as u32 * CANVAS_WIDTH + x as u32
}

/// The `(index, color)` entries of a delta chunk, or `None` for anything else.
pub fn delta_entries(datagram: &[u8]) -> Option<impl Iterator<Item = (u32, u8)>> {
    let entries = || {
        datagram.chunks_exact(ENTRY_SIZE).map(|entry| {
            let index = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
            (index, entry[4])
        })
    };
    let is_delta = !datagram.is_empty()
        && datagram.len().is_multiple_of(ENTRY_SIZE)
        && entries().all(|(index, _)| index < CANVAS_SIZE)
        && entries()
            .zip(entries().skip(1))
            .all(|((a, _), (b, _))| a < b);
    is_delta.then(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(entries: &[(u32, u8)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (index, color) in entries {
            out.extend_from_slice(&index.to_le_bytes());
            out.push(*color);
        }
        out
    }

    #[test]
    fn encodes_paints_in_native_order() {
        let paint = encode_paint((999, 7, 9));
        assert_eq!(u16::from_ne_bytes([paint[0], paint[1]]), 999);
        assert_eq!(u16::from_ne_bytes([paint[2], paint[3]]), 7);
        assert_eq!((paint[4], paint.len()), (9, 5));
    }

    #[test]
    fn recognizes_deltas() {
        let entries = [(3, 9), (500, 0), (999_999, 255)];
        let decoded: Vec<_> = delta_entries(&delta(&entries)).unwrap().collect();
        assert_eq!(decoded, entries);
    }

    #[test]
    fn rejects_other_datagrams() {
        assert!(delta_entries(&[]).is_none());
        assert!(delta_entries(&[1, 2, 3]).is_none());
        assert!(delta_entries(&delta(&[(1_000_000, 1)])).is_none());
        assert!(delta_entries(&delta(&[(5, 1), (4, 1)])).is_none());
        // A blank canvas in RLE: runs of 255 zeros.
        assert!(delta_entries(&[255, 0].repeat(600)).is_none());
    }
}
