//! The connections of one worker, in a table indexed by user id.
//!
//! One hash lookup turns the id in a packet into a slot. Everything else,
//! including the passes over all connections, uses the slots directly.

use crate::packet::Link;
use crate::snapshot::SnapshotSender;
use quiche::Connection;
use rustc_hash::FxHashMap;
use std::collections::VecDeque;
use std::ops::Range;
use std::time::Instant;

#[repr(align(64))]
pub struct Session {
    pub conn: Connection,
    /// How to reach the client.
    pub link: Link,
    pub snapshot: SnapshotSender,
    /// The client misses the deltas from this number on.
    pub missing: Option<u32>,
    /// The handshake is done and the first snapshot was requested.
    pub greeted: bool,
    /// In the ready queue already.
    queued: bool,
    /// The connection id we chose, and the one the client used before that.
    ids: [Vec<u8>; 2],
}

impl Session {
    /// Asking this connection for a packet would be in vain. That question is
    /// expensive: quiche looks at all its parts to find nothing.
    #[inline]
    pub fn is_idle(&mut self) -> bool {
        self.conn.is_established()
            && !self.conn.is_draining()
            && !self.conn.is_closed()
            && self.conn.dgram_send_queue_len() == 0
            && self.snapshot.is_done(&mut self.conn)
    }
}

pub struct Connections {
    /// Boxed: a slot is one pointer, and sessions never move.
    slots: Vec<Option<Box<Session>>>,
    /// When each slot needs a visit even if no packet comes. Apart from the
    /// sessions, so that looking for the few that are due reads little memory.
    timers: Vec<Option<Instant>>,
    /// Slots below `slots.len()` that are empty.
    free: Vec<u32>,
    by_id: FxHashMap<Vec<u8>, u32>,
    /// Connections that may have packets to send, each at most once.
    ready: VecDeque<u32>,
    capacity: usize,
}

impl Connections {
    pub fn new(capacity: usize) -> Self {
        Self {
            slots: Vec::with_capacity(capacity),
            timers: Vec::with_capacity(capacity),
            free: Vec::new(),
            ready: VecDeque::with_capacity(capacity),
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
    pub fn insert(&mut self, conn: Connection, ids: [Vec<u8>; 2]) -> Option<u32> {
        if self.is_full() {
            return None;
        }
        let session = Some(Box::new(Session {
            conn,
            link: Link::default(),
            snapshot: SnapshotSender::default(),
            missing: None,
            greeted: false,
            queued: false,
            ids: ids.clone(),
        }));
        let slot = match self.free.pop() {
            Some(slot) => {
                self.slots[slot as usize] = session;
                slot
            }
            None => {
                self.slots.push(session);
                self.timers.push(None);
                self.slots.len() as u32 - 1
            }
        };
        for id in ids {
            self.by_id.insert(id, slot);
        }
        Some(slot)
    }

    #[inline]
    pub fn find(&self, id: &[u8]) -> Option<u32> {
        self.by_id.get(id).copied()
    }

    #[inline]
    pub fn get_mut(&mut self, slot: u32) -> Option<&mut Session> {
        self.slots.get_mut(slot as usize)?.as_deref_mut()
    }

    #[cfg(test)]
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (u32, &mut Session)> {
        let slots = self.slots.iter_mut().enumerate();
        slots.filter_map(|(slot, session)| Some((slot as u32, session.as_deref_mut()?)))
    }

    /// Start to load a session into the cache. The CPU goes on meanwhile.
    #[inline]
    pub fn prefetch(&self, slot: u32, lines: &[Range<usize>]) {
        let Some(Some(session)) = self.slots.get(slot as usize) else {
            return;
        };
        let start: *const Session = &**session;
        for line in lines.iter().cloned().flatten() {
            // SAFETY: a prefetch never fails, whatever the address.
            #[cfg(target_arch = "x86_64")]
            unsafe {
                use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
                _mm_prefetch::<_MM_HINT_T0>(start.cast::<i8>().wrapping_add(line * 64))
            };
            #[cfg(not(target_arch = "x86_64"))]
            let _ = (start, line);
        }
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

    /// All user ids are below this.
    pub fn slots(&self) -> u32 {
        self.slots.len() as u32
    }

    /// The next connection to serve. It leaves the queue.
    #[inline]
    pub fn next_ready(&mut self) -> Option<u32> {
        while let Some(slot) = self.ready.pop_front() {
            // It may be gone, and its slot may even have a new user.
            if let Some(session) = self.get_mut(slot)
                && std::mem::take(&mut session.queued)
            {
                return Some(slot);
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
        self.timers[slot as usize] = None;
        self.free.push(slot);
    }

    /// Call after serving a connection: every event that moves its timer or
    /// closes it also puts it in the ready queue. Returns true if it is gone.
    pub fn served(&mut self, slot: u32) -> bool {
        let Some(session) = self.get_mut(slot) else {
            return true;
        };
        let (closed, timer) = (session.conn.is_closed(), session.conn.timeout_instant());
        self.timers[slot as usize] = timer;
        if closed {
            self.remove(slot);
        }
        closed
    }

    /// Tell the connections whose timer has expired.
    pub fn run_timers(&mut self, now: Instant) {
        for slot in 0..self.timers.len() {
            if self.timers[slot].is_some_and(|at| at <= now)
                && let Some(session) = self.get_mut(slot as u32)
            {
                session.conn.on_timeout();
                self.mark_ready(slot as u32);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cid(n: u8) -> Vec<u8> {
        vec![n; 8]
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
        let drain =
            |table: &mut Connections| std::iter::from_fn(|| table.next_ready()).collect::<Vec<_>>();
        for slot in [2, 0, 2, 9] {
            table.mark_ready(slot);
        }
        assert_eq!(drain(&mut table), [2, 0]);
        assert_eq!(drain(&mut table), []);

        table.mark_ready(3);
        for slot in 0..table.slots() {
            table.mark_ready(slot);
        }
        assert_eq!(table.next_ready(), Some(3));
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
    fn only_expired_timers_make_a_connection_ready() {
        let mut table = Connections::new(1);
        let slot = table.insert(connection(), [cid(1), cid(2)]).unwrap();
        let session = table.get_mut(slot).unwrap();
        session.conn.send(&mut [0; 1500]).unwrap();
        let resend_at = session.conn.timeout_instant().unwrap();
        assert!(!table.served(slot));

        table.run_timers(Instant::now());
        assert!(table.next_ready().is_none());
        std::thread::sleep(resend_at - Instant::now());
        table.run_timers(Instant::now());
        assert_eq!(table.next_ready(), Some(slot));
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
