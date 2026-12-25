//! QUIC connection ids as plain values, so looking one up never allocates.

use quiche::MAX_CONN_ID_LEN;
use std::hash::{Hash, Hasher};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cid {
    len: u8,
    /// Zero beyond `len`, so comparing whole arrays is correct.
    bytes: [u8; MAX_CONN_ID_LEN],
}

impl Cid {
    /// `None` if longer than QUIC version 1 allows.
    #[inline]
    pub fn new(id: &[u8]) -> Option<Self> {
        let mut bytes = [0; MAX_CONN_ID_LEN];
        bytes.get_mut(..id.len())?.copy_from_slice(id);
        Some(Self {
            len: id.len() as u8,
            bytes,
        })
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

impl Hash for Cid {
    /// Whole words instead of one byte at a time.
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (words, rest) = self.bytes.as_chunks::<8>();
        for word in words {
            state.write_u64(u64::from_ne_bytes(*word));
        }
        for &byte in rest {
            state.write_u8(byte);
        }
        state.write_u8(self.len);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_differ_by_content_and_length() {
        let ids: HashSet<Cid> = [&[][..], &[0], &[0, 0], &[1], &[1, 0], &[7; 20]]
            .iter()
            .map(|id| Cid::new(id).unwrap())
            .collect();
        assert_eq!(ids.len(), 6);
        assert_eq!(Cid::new(&[1, 2, 3]), Cid::new(&[1, 2, 3]));
        assert_eq!(Cid::new(&[1, 2, 3]).unwrap().as_slice(), [1, 2, 3]);
    }

    #[test]
    fn too_long_ids_are_refused() {
        assert!(Cid::new(&[0; MAX_CONN_ID_LEN]).is_some());
        assert!(Cid::new(&[0; MAX_CONN_ID_LEN + 1]).is_none());
    }
}
