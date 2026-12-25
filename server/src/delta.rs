//! Turns changed pixels into numbered delta datagrams.

use crate::const_settings::BROADCAST_CHUNK_SIZE;
use protocol::{Encoding, HEADER_LEN};

/// Datagrams back to back. All but the last one have the same length.
#[derive(Default)]
pub struct Deltas {
    bytes: Vec<u8>,
    datagram_len: usize,
    updates: usize,
}

impl Deltas {
    /// Replace the contents with `changes`, numbered from `first` on. Returns
    /// the number after the last datagram.
    pub fn encode(
        &mut self,
        encoding: Encoding,
        first: u32,
        changes: impl Iterator<Item = (u32, u8)>,
    ) -> u32 {
        let entries = (BROADCAST_CHUNK_SIZE - HEADER_LEN) / encoding.entry_size();
        self.datagram_len = HEADER_LEN + entries * encoding.entry_size();
        self.bytes.clear();
        self.updates = 0;
        let mut next = first;
        for (index, color) in changes {
            if self.updates.is_multiple_of(entries) {
                self.bytes
                    .extend_from_slice(&protocol::delta_header(encoding, next));
                next = next.wrapping_add(1);
            }
            encoding.write(index, color, &mut self.bytes);
            self.updates += 1;
        }
        next
    }

    pub fn datagrams(&self) -> impl Iterator<Item = &[u8]> {
        self.bytes.chunks(self.datagram_len.max(1))
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Total size of the datagrams.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn updates(&self) -> usize {
        self.updates
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Message;

    #[test]
    fn datagrams_are_numbered_and_fit() {
        for encoding in Encoding::ALL {
            for count in [0, 1, 228, 229, 286, 287, 381, 382, 5_000] {
                let changes: Vec<(u32, u8)> = (0..count).map(|i| (i * 7, i as u8 % 16)).collect();
                let mut deltas = Deltas::default();
                let next = deltas.encode(encoding, 100, changes.iter().copied());
                let (mut decoded, mut sequence) = (Vec::new(), 100);
                for datagram in deltas.datagrams() {
                    assert!(datagram.len() <= BROADCAST_CHUNK_SIZE);
                    let Some(Message::Delta {
                        sequence: number,
                        encoding,
                        entries,
                    }) = protocol::parse(datagram)
                    else {
                        panic!("not a delta");
                    };
                    assert_eq!(number, sequence);
                    sequence += 1;
                    decoded.extend(encoding.read(entries));
                }
                assert_eq!((decoded, sequence), (changes, next));
                assert_eq!(deltas.updates(), count as usize);
            }
        }
    }
}
