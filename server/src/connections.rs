//! The connections of one worker, in a table indexed by user id.
//!
//! One hash lookup turns the id in a packet into a slot. Everything else,
//! including the passes over all connections, uses the slots directly.

use crate::cid::Cid;
use crate::snapshot::SnapshotSender;
use quiche::Connection;
use rustc_hash::FxHashMap;

pub struct Session {
    pub conn: Connection,
    pub snapshot: SnapshotSender,
    /// The handshake is done and the first snapshot was requested.
    pub greeted: bool,
    /// The connection id we chose, and the one the client used before that.
    ids: [Cid; 2],
}

pub struct Connections {
    /// Boxed: a slot is one pointer, and sessions never move.
    slots: Vec<Option<Box<Session>>>,
    /// Slots below `slots.len()` that are empty.
    free: Vec<u32>,
    by_id: FxHashMap<Cid, u32>,
    capacity: usize,
}

impl Connections {
    pub fn new(capacity: usize) -> Self {
        Self {
            slots: Vec::with_capacity(capacity),
            free: Vec::new(),
            by_id: FxHashMap::with_capacity_and_hasher(2 * capacity, Default::default()),
            capacity,
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_full(&self) -> bool {
        self.len() == self.capacity
    }

    /// Add a connection known by both ids. Returns its user id, or `None` if
    /// the table is full.
    pub fn insert(&mut self, conn: Connection, ids: [Cid; 2]) -> Option<u32> {
        if self.is_full() {
            return None;
        }
        let session = Some(Box::new(Session {
            conn,
            snapshot: SnapshotSender::default(),
            greeted: false,
            ids,
        }));
        let slot = match self.free.pop() {
            Some(slot) => {
                self.slots[slot as usize] = session;
                slot
            }
            None => {
                self.slots.push(session);
                self.slots.len() as u32 - 1
            }
        };
        for id in ids {
            self.by_id.insert(id, slot);
        }
        Some(slot)
    }

    #[inline]
    pub fn find(&self, id: &Cid) -> Option<u32> {
        self.by_id.get(id).copied()
    }

    #[inline]
    pub fn get_mut(&mut self, slot: u32) -> Option<&mut Session> {
        self.slots.get_mut(slot as usize)?.as_deref_mut()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (u32, &mut Session)> {
        let slots = self.slots.iter_mut().enumerate();
        slots.filter_map(|(slot, session)| Some((slot as u32, session.as_deref_mut()?)))
    }

    pub fn remove(&mut self, slot: u32) {
        let Some(session) = self.slots.get_mut(slot as usize).and_then(Option::take) else {
            return;
        };
        for id in session.ids {
            // Another connection may have claimed the id a client chose.
            if self.by_id.get(&id) == Some(&slot) {
                self.by_id.remove(&id);
            }
        }
        self.free.push(slot);
    }

    /// Remove closed connections, telling `forget` about each one.
    pub fn remove_closed(&mut self, mut forget: impl FnMut(u32)) {
        for slot in 0..self.slots.len() as u32 {
            if self.get_mut(slot).is_some_and(|s| s.conn.is_closed()) {
                forget(slot);
                self.remove(slot);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cid(n: u8) -> Cid {
        Cid::new(&[n; 8]).unwrap()
    }

    fn connection() -> Connection {
        let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        config.set_application_protos(&[b"test"]).unwrap();
        let id = quiche::ConnectionId::from_ref(&[1; 8]);
        let addr = "127.0.0.1:1".parse().unwrap();
        quiche::connect(None, &id, addr, addr, &mut config).unwrap()
    }

    #[test]
    fn slots_are_found_and_reused() {
        let mut table = Connections::new(2);
        let a = table.insert(connection(), [cid(1), cid(2)]).unwrap();
        let b = table.insert(connection(), [cid(3), cid(4)]).unwrap();
        assert_eq!(
            (table.find(&cid(1)), table.find(&cid(2))),
            (Some(a), Some(a))
        );
        assert_eq!(table.find(&cid(4)), Some(b));
        assert!(table.is_full());
        assert_eq!(table.insert(connection(), [cid(5), cid(6)]), None);
        assert_eq!(table.find(&cid(5)), None);

        table.remove(a);
        table.remove(a); // no effect
        assert_eq!(
            (table.len(), table.find(&cid(1)), table.find(&cid(2))),
            (1, None, None)
        );
        assert!(table.get_mut(a).is_none());
        assert_eq!(
            table.iter_mut().map(|(slot, _)| slot).collect::<Vec<_>>(),
            [b]
        );
        assert_eq!(table.insert(connection(), [cid(5), cid(6)]), Some(a));
        assert_eq!(table.find(&cid(5)), Some(a));
    }

    #[test]
    fn a_claimed_id_survives_its_first_owner() {
        let mut table = Connections::new(2);
        let a = table.insert(connection(), [cid(1), cid(9)]).unwrap();
        let b = table.insert(connection(), [cid(2), cid(9)]).unwrap();
        table.remove(a);
        assert_eq!(table.find(&cid(9)), Some(b));
    }
}
