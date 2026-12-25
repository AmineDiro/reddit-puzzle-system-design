//! The connections of one worker, in a table indexed by user id.
//!
//! One hash lookup turns the id in a packet into a slot. Everything else,
//! including the passes over all connections, uses the slots directly.

use crate::cid::Cid;
use crate::snapshot::SnapshotSender;
use quiche::Connection;
use rustc_hash::FxHashMap;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::time::Instant;

pub struct Session {
    pub conn: Connection,
    pub snapshot: SnapshotSender,
    /// The handshake is done and the first snapshot was requested.
    pub greeted: bool,
    /// In the ready queue already.
    queued: bool,
    /// The entry of this session in `deadlines` that counts.
    deadline: Option<Instant>,
    /// The connection id we chose, and the one the client used before that.
    ids: [Cid; 2],
}

pub struct Connections {
    /// Boxed: a slot is one pointer, and sessions never move.
    slots: Vec<Option<Box<Session>>>,
    /// Slots below `slots.len()` that are empty.
    free: Vec<u32>,
    by_id: FxHashMap<Cid, u32>,
    /// Connections that may have packets to send, each at most once.
    ready: VecDeque<u32>,
    /// When to look at which connection. Entries are not removed when a timer
    /// moves: a later timer is noticed when the old entry comes up.
    deadlines: BinaryHeap<Reverse<(Instant, u32)>>,
    capacity: usize,
    /// Connections that completed the handshake. Set together with `greeted`.
    pub established: usize,
}

impl Connections {
    pub fn new(capacity: usize) -> Self {
        Self {
            slots: Vec::with_capacity(capacity),
            free: Vec::new(),
            ready: VecDeque::with_capacity(capacity),
            deadlines: BinaryHeap::with_capacity(capacity),
            by_id: FxHashMap::with_capacity_and_hasher(2 * capacity, Default::default()),
            capacity,
            established: 0,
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
            queued: false,
            deadline: None,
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

    /// Something happened that may make a connection send: a packet from the
    /// client, a timeout, or new data.
    #[inline]
    pub fn mark_ready(&mut self, slot: u32) {
        if let Some(session) = self.get_mut(slot)
            && !std::mem::replace(&mut session.queued, true)
        {
            self.ready.push_back(slot);
        }
    }

    /// Queue data on every connection and mark them all ready.
    pub fn broadcast(&mut self, mut enqueue: impl FnMut(&mut Session)) {
        for (slot, session) in self.slots.iter_mut().enumerate() {
            let Some(session) = session else { continue };
            enqueue(session);
            if !std::mem::replace(&mut session.queued, true) {
                self.ready.push_back(slot as u32);
            }
        }
    }

    /// The next connection to serve. It leaves the queue.
    #[inline]
    pub fn next_ready(&mut self) -> Option<(u32, &mut Session)> {
        while let Some(slot) = self.ready.pop_front() {
            // It may be gone, and its slot may even have a new user.
            let session = self.slots[slot as usize].as_ref();
            if session.is_some_and(|session| session.queued) {
                let session = self.slots[slot as usize].as_mut().unwrap();
                session.queued = false;
                return Some((slot, session));
            }
        }
        None
    }

    /// Serve this connection first next time: it could not send everything.
    pub fn not_done(&mut self, slot: u32) {
        if let Some(session) = self.get_mut(slot) {
            session.queued = true;
            self.ready.push_front(slot);
        }
    }

    /// Note when the timer of a connection fires. Call this after sending: all
    /// other events make a connection send first.
    #[inline]
    pub fn schedule(&mut self, slot: u32) {
        let Some(session) = self.get_mut(slot) else {
            return;
        };
        let at = match session.conn.timeout_instant() {
            Some(at) => at,
            // Its first packet was garbage: remove it in the next pass.
            None if session.conn.is_closed() => Instant::now(),
            None => return,
        };
        if session.deadline.is_none_or(|current| at < current) {
            session.deadline = Some(at);
            self.deadlines.push(Reverse((at, slot)));
        }
    }

    /// The earliest time a timer may fire.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.deadlines.peek().map(|Reverse((at, _))| *at)
    }

    /// Handle the timers due at `now`. Connections that are over are removed,
    /// telling `forget` about each one. Returns how many entries came up.
    pub fn fire_timers(&mut self, now: Instant, mut forget: impl FnMut(u32)) -> u64 {
        let mut visits = 0;
        while let Some(&Reverse((at, slot))) = self.deadlines.peek()
            && at <= now
        {
            self.deadlines.pop();
            visits += 1;
            let Some(session) = self.get_mut(slot) else {
                continue;
            };
            if session.deadline != Some(at) {
                continue; // replaced by an earlier one, or of a former user
            }
            session.deadline = None;
            if session.conn.timeout_instant().is_some_and(|at| at > now) {
                self.schedule(slot); // it moved
                continue;
            }
            session.conn.on_timeout();
            if session.conn.is_closed() {
                forget(slot);
                self.remove(slot);
            } else {
                self.mark_ready(slot);
            }
        }
        visits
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
        self.established -= session.greeted as usize;
        self.free.push(slot);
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
    fn ready_connections_are_served_once_in_order() {
        let mut table = Connections::new(4);
        for n in 0..4 {
            table.insert(connection(), [cid(2 * n), cid(2 * n + 1)]);
        }
        let drain = |table: &mut Connections| {
            std::iter::from_fn(|| table.next_ready().map(|(slot, _)| slot)).collect::<Vec<_>>()
        };
        for slot in [2, 0, 2, 9] {
            table.mark_ready(slot);
        }
        assert_eq!(drain(&mut table), [2, 0]);
        assert_eq!(drain(&mut table), []);

        table.mark_ready(3);
        table.broadcast(|_| {});
        assert_eq!(table.next_ready().unwrap().0, 3);
        table.not_done(3);
        table.remove(1);
        assert_eq!(drain(&mut table), [3, 0, 2]);

        // A new user of a slot that was still queued is not served twice.
        table.mark_ready(0);
        table.remove(0);
        assert_eq!(table.insert(connection(), [cid(50), cid(51)]), Some(0));
        table.mark_ready(0);
        assert_eq!(drain(&mut table), [0]);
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
