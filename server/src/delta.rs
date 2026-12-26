//! Turns changed pixels into numbered delta datagrams.

use crate::const_settings::BROADCAST_CHUNK_SIZE;
use protocol::{ENTRY_LEN, HEADER_LEN};

/// A full datagram: the header and as many whole entries as fit.
const DATAGRAM_LEN: usize =
    HEADER_LEN + (BROADCAST_CHUNK_SIZE - HEADER_LEN) / ENTRY_LEN * ENTRY_LEN;

/// Datagrams back to back. All but the last one have the same length.
pub struct Deltas {
    bytes: Vec<u8>,
}

impl Deltas {
    /// Encode `changes`, numbered from `next` on. Also returns the number
    /// after the last datagram.
    pub fn encode(mut next: u32, changes: impl Iterator<Item = (u32, u8)>) -> (Self, u32) {
        let mut bytes = Vec::new();
        for (index, color) in changes {
            if bytes.len().is_multiple_of(DATAGRAM_LEN) {
                bytes.extend_from_slice(&protocol::delta_header(next));
                next = next.wrapping_add(1);
            }
            protocol::write_entry(index, color, &mut bytes);
        }
        (Self { bytes }, next)
    }

    pub fn datagrams(&self) -> impl Iterator<Item = &[u8]> {
        self.bytes.chunks(DATAGRAM_LEN)
    }

    /// The number of datagrams.
    pub fn len(&self) -> usize {
        self.bytes.len().div_ceil(DATAGRAM_LEN)
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Message;

    #[test]
    fn datagrams_are_numbered_and_fit() {
        for count in [0, 1, 286, 287, 5_000] {
            let changes: Vec<(u32, u8)> = (0..count).map(|i| (i * 7, i as u8)).collect();
            let (deltas, next) = Deltas::encode(100, changes.iter().copied());
            let (mut decoded, mut expected) = (Vec::new(), 100);
            for datagram in deltas.datagrams() {
                assert!(datagram.len() <= BROADCAST_CHUNK_SIZE);
                let Some(Message::Delta { sequence, entries }) = protocol::parse(datagram) else {
                    panic!("not a delta");
                };
                assert_eq!(sequence, expected);
                expected += 1;
                decoded.extend(protocol::read_entries(entries));
            }
            assert_eq!((decoded, expected), (changes, next));
        }
    }
}
