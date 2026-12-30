use crate::connections::{Connections, Session, slot_of};
use crate::const_settings::{
    DGRAM_MAX_SEND_SIZE, MAX_CATCH_UP_BYTES_PER_UPDATE, MAX_SNAPSHOT_BYTES_PER_UPDATE,
    QUIC_DGRAM_QUEUE_LEN, QUIC_IDLE_TIMEOUT_MS, QUIC_INITIAL_MAX_DATA,
    QUIC_INITIAL_MAX_STREAM_DATA_BIDI_LOCAL, QUIC_INITIAL_MAX_STREAM_DATA_BIDI_REMOTE,
    QUIC_INITIAL_MAX_STREAM_DATA_UNI, QUIC_INITIAL_MAX_STREAMS_BIDI, QUIC_INITIAL_MAX_STREAMS_UNI,
};
use crate::hot_lines;
use crate::packet::Link;
use crate::paint::PixelWrite;
use crate::updates::{Update, merge};
use quiche::RecvInfo;
use rustc_hash::FxHashMap;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;

pub struct TransportState {
    pub connections: Connections,

    // Quiche backend config
    pub config: quiche::Config,

    /// Scratch space for parsing pixel datagrams to avoid per-packet allocations.
    pub pixels_scratch: Vec<PixelWrite>,

    /// Users waiting for a snapshot, first come first served. May hold users
    /// who are gone.
    pub awaiting_snapshot: VecDeque<u32>,

    /// The same for users who miss some deltas.
    pub awaiting_catch_up: VecDeque<u32>,
    /// Size of the last snapshot.
    snapshot_len: usize,

    /// Datagrams received that are neither a paint nor a resync.
    pub malformed_datagrams: u64,

    /// First packets of clients that came when the table was full.
    pub refused_packets: u64,
}

impl TransportState {
    /// Uses the certificate that `main` created in the working directory.
    pub fn new(max_clients: usize) -> Self {
        Self::with_certificate("cert.crt", "key.key", max_clients)
    }

    fn with_certificate(cert: &str, key: &str, max_clients: usize) -> Self {
        let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();

        // Load WebTransport configurations
        config
            .set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
            .unwrap();

        // Without it, a client that vanishes would hold its user id forever.
        config.set_max_idle_timeout(QUIC_IDLE_TIMEOUT_MS);
        config.set_initial_max_data(QUIC_INITIAL_MAX_DATA);
        config.set_initial_max_stream_data_bidi_local(QUIC_INITIAL_MAX_STREAM_DATA_BIDI_LOCAL);
        config.set_initial_max_stream_data_bidi_remote(QUIC_INITIAL_MAX_STREAM_DATA_BIDI_REMOTE);
        config.set_initial_max_stream_data_uni(QUIC_INITIAL_MAX_STREAM_DATA_UNI);
        config.set_initial_max_streams_bidi(QUIC_INITIAL_MAX_STREAMS_BIDI);
        config.set_initial_max_streams_uni(QUIC_INITIAL_MAX_STREAMS_UNI);
        config.set_disable_active_migration(true);

        // Required for WebTransport / Datagrams
        config.enable_dgram(true, QUIC_DGRAM_QUEUE_LEN, QUIC_DGRAM_QUEUE_LEN);

        config.load_cert_chain_from_pem_file(cert).unwrap();
        config.load_priv_key_from_pem_file(key).unwrap();

        Self {
            connections: Connections::new(max_clients),
            config,
            pixels_scratch: Vec::with_capacity(128), // Plenty for any single QUIC packet
            awaiting_snapshot: VecDeque::new(),
            awaiting_catch_up: VecDeque::new(),
            snapshot_len: 0,
            malformed_datagrams: 0,
            refused_packets: 0,
        }
    }

    /// Accept a connection whose first packet is addressed to `dcid`. Returns
    /// its user id.
    fn accept_connection(
        &mut self,
        dcid: &[u8],
        local: SocketAddr,
        peer: SocketAddr,
    ) -> Option<u32> {
        // No answer: that is the cheapest, and the client gives up by itself.
        if self.connections.is_full() {
            self.refused_packets += 1;
            return None;
        }
        let id = self.connections.next_id();
        let scid = quiche::ConnectionId::from_ref(&id);
        let conn = quiche::accept(&scid, None, local, peer, &mut self.config).ok()?;
        self.connections.insert(conn, id, dcid.to_vec())
    }

    /// Start to load the session that a packet belongs to into the cache.
    #[inline]
    pub fn prefetch(&self, payload: &[u8]) {
        // A short header: one byte, then the id that we chose.
        if let Some((first, rest)) = payload.split_first()
            && first & 0x80 == 0
            && let Some(id) = rest.first_chunk()
        {
            self.connections.prefetch(slot_of(id), hot_lines::RECEIVE);
        }
    }

    /// The user a packet belongs to; an initial packet may bring a new one.
    fn find_or_accept(
        &mut self,
        dcid: &[u8],
        ty: quiche::Type,
        local: SocketAddr,
        peer: SocketAddr,
    ) -> Option<u32> {
        match self.connections.find(dcid) {
            None if ty == quiche::Type::Initial => self.accept_connection(dcid, local, peer),
            known => known,
        }
    }

    /// Collect the paints a client sent, and note what it misses.
    fn process_datagrams_internal(
        session: &mut Session,
        scratch: &mut Vec<PixelWrite>,
        malformed: &mut u64,
    ) {
        scratch.clear();
        let conn = &mut session.conn;
        if !conn.is_established() {
            return;
        }

        let mut dgram_buf = [0; DGRAM_MAX_SEND_SIZE];
        while let Ok(len) = conn.dgram_recv(&mut dgram_buf) {
            if let Some((x, y, color)) = protocol::decode_paint(&dgram_buf[..len]) {
                scratch.push(PixelWrite { x, y, color });
            } else if let Some(first) = protocol::decode_resync(&dgram_buf[..len]) {
                session.missing = Some(first);
            } else {
                *malformed += 1;
            }
        }
    }

    /// Bring those who miss some deltas to the end of `updates`, as far as the
    /// limit allows. Who misses older ones, or so many that the canvas is
    /// smaller, waits for a snapshot instead. Returns how many caught up.
    pub fn catch_up(&mut self, updates: &[Arc<Update>]) -> u64 {
        // Many miss the same updates.
        let mut merged = FxHashMap::default();
        let (mut bytes, mut count) = (0, 0);
        while bytes < MAX_CATCH_UP_BYTES_PER_UPDATE {
            let Some(user_id) = self.awaiting_catch_up.pop_front() else {
                break;
            };
            let Some(session) = self.connections.get_mut(user_id) else {
                continue;
            };
            let Some(first) = session.missing.take() else {
                continue;
            };
            session.snapshot.want();
            let pixels = merged.entry(first).or_insert_with(|| merge(updates, first));
            match pixels {
                Some(pixels) if pixels.len() <= self.snapshot_len => {
                    session.snapshot.offer(pixels);
                    self.connections.mark_ready(user_id);
                    bytes += pixels.len();
                    count += 1;
                }
                _ => self.awaiting_snapshot.push_back(user_id),
            }
        }
        count
    }

    /// Give `snapshot` to those who wait for one, as many as the limit allows
    /// but at least one. Returns to how many.
    pub fn offer_snapshot(&mut self, snapshot: &Arc<[u8]>) -> u64 {
        self.snapshot_len = snapshot.len();
        let most = (MAX_SNAPSHOT_BYTES_PER_UPDATE / snapshot.len()).max(1) as u64;
        let mut count = 0;
        while count < most {
            let Some(user_id) = self.awaiting_snapshot.pop_front() else {
                break;
            };
            if let Some(session) = self.connections.get_mut(user_id) {
                count += session.snapshot.offer(snapshot) as u64;
                self.connections.mark_ready(user_id);
            }
        }
        count
    }

    pub fn handle_incoming(
        &mut self,
        buf: &mut [u8],
        peer: SocketAddr,
        local: SocketAddr,
        link: Link,
    ) -> Option<(u32, &[PixelWrite])> {
        let hdr = quiche::Header::from_slice(buf, quiche::MAX_CONN_ID_LEN).ok()?;

        let user_id = self.find_or_accept(&hdr.dcid, hdr.ty, local, peer)?;
        let session = self.connections.get_mut(user_id)?;
        session.link = link;
        let scratch = &mut self.pixels_scratch;

        let recv_info = RecvInfo {
            from: peer,
            to: local,
        };
        let received = session.conn.recv(buf, recv_info);

        let known_missing = session.missing;
        Self::process_datagrams_internal(session, scratch, &mut self.malformed_datagrams);
        if session.conn.is_established() && !std::mem::replace(&mut session.greeted, true) {
            session.snapshot.want();
            self.awaiting_snapshot.push_back(user_id);
        }
        // What is on its way already brings everything that is missing.
        if session.snapshot.is_pending() {
            session.missing = None;
        } else if known_missing.is_none() && session.missing.is_some() {
            self.awaiting_catch_up.push_back(user_id);
        }
        if received.is_ok() && scratch.is_empty() && session.is_idle() {
            // Only an acknowledgement, as almost always. If it was more, our
            // answer leaves with the next update.
            self.connections.served(user_id);
        } else {
            self.connections.mark_ready(user_id);
        }

        if scratch.is_empty() {
            None
        } else {
            Some((user_id, scratch))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::Canvas;
    use crate::const_settings::{BROADCAST_CHUNK_SIZE, CANVAS_SIZE};
    use crate::updates::Publisher;
    use protocol::{Message, Tracker};
    use rand::{Rng, SeedableRng, rngs::StdRng};
    use std::collections::HashMap;
    use std::time::Duration;

    fn addr(last: u8, port: u16) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, last], port))
    }

    fn server() -> TransportState {
        let dir = std::env::temp_dir().join(format!("canvas-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.crt"), dir.join("key.key"));
        // Tests run in parallel: write the pair only once.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let pair = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            std::fs::write(&cert, pair.cert.pem()).unwrap();
            std::fs::write(&key, pair.key_pair.serialize_pem()).unwrap();
        });
        TransportState::with_certificate(cert.to_str().unwrap(), key.to_str().unwrap(), 3)
    }

    /// Complete a handshake in memory with a client using `cid_len`-byte ids.
    fn connect(server: &mut TransportState, port: u16, cid_len: usize) -> quiche::Connection {
        let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        config
            .set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
            .unwrap();
        config.verify_peer(false);
        config.enable_dgram(true, 100, 100);
        config.set_initial_max_data(256 * 1024);
        config.set_initial_max_stream_data_uni(128 * 1024);
        config.set_initial_max_streams_uni(4);
        let scid = vec![port as u8; cid_len];
        let scid = quiche::ConnectionId::from_ref(&scid);
        let (client, server_addr) = (addr(1, port), addr(2, 4433));
        let mut conn = quiche::connect(None, &scid, client, server_addr, &mut config).unwrap();
        for _ in 0..10 {
            exchange(server, &mut conn, client, server_addr, || false);
        }
        assert!(conn.is_established());
        conn
    }

    fn exchange(
        server: &mut TransportState,
        conn: &mut quiche::Connection,
        client: SocketAddr,
        server_addr: SocketAddr,
        mut lost: impl FnMut() -> bool,
    ) {
        let mut buf = [0; 1500];
        while let Ok((len, _)) = conn.send(&mut buf) {
            server.handle_incoming(&mut buf[..len], client, server_addr, Link::default());
        }
        for (_, session) in server.connections.iter_mut() {
            session.snapshot.advance(&mut session.conn);
            while let Ok((len, info)) = session.conn.send(&mut buf) {
                if info.to == client && !lost() {
                    let info = RecvInfo {
                        from: server_addr,
                        to: client,
                    };
                    let _ = conn.recv(&mut buf[..len], info);
                }
            }
        }
    }

    #[test]
    fn idle_only_when_the_client_has_the_whole_canvas() {
        let mut server = server();
        let mut client = connect(&mut server, 1000, 8);
        let (me, local) = (addr(1, 1000), addr(2, 4433));
        assert!(!server.connections.get_mut(0).unwrap().is_idle());
        server.offer_snapshot(&vec![7; 3000].into());
        // All packets with the canvas get lost.
        exchange(&mut server, &mut client, me, local, || true);
        assert!(!server.connections.get_mut(0).unwrap().is_idle());
        // They are sent again after a timeout.
        for _ in 0..100 {
            if server.connections.get_mut(0).unwrap().is_idle() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            server.connections.served(0);
            server.connections.run_timers(std::time::Instant::now());
            exchange(&mut server, &mut client, me, local, || false);
            exchange(&mut server, &mut client, me, local, || false);
        }
        assert!(server.connections.get_mut(0).unwrap().is_idle());
        let mut canvas = [0; 4000];
        let mut len = 0;
        while let Ok((n, _)) = client.stream_recv(3, &mut canvas[len..]) {
            len += n;
        }
        assert_eq!(len, 3000);
    }

    #[test]
    fn broadcast_chunks_fit_into_a_datagram() {
        let mut server = server();
        let mut client = connect(&mut server, 1000, quiche::MAX_CONN_ID_LEN);
        let chunk = [9; BROADCAST_CHUNK_SIZE];
        for (_, session) in server.connections.iter_mut() {
            assert_eq!(session.conn.dgram_send(&chunk), Ok(()));
        }
        exchange(
            &mut server,
            &mut client,
            addr(1, 1000),
            addr(2, 4433),
            || false,
        );
        let mut buf = [0; 1500];
        assert_eq!(client.dgram_recv(&mut buf), Ok(BROADCAST_CHUNK_SIZE));
    }

    #[test]
    fn snapshots_per_update_are_limited() {
        let mut server = server();
        let _clients = [1000, 1001, 1002].map(|port| connect(&mut server, port, 8));
        assert_eq!(server.awaiting_snapshot, [0, 1, 2]);
        let half: Arc<[u8]> = vec![0; MAX_SNAPSHOT_BYTES_PER_UPDATE / 2].into();
        assert_eq!(server.offer_snapshot(&half), 2);
        assert_eq!(server.awaiting_snapshot, [2]);
        let huge: Arc<[u8]> = vec![0; MAX_SNAPSHOT_BYTES_PER_UPDATE * 2].into();
        assert_eq!(server.offer_snapshot(&huge), 1);
        assert_eq!(server.offer_snapshot(&huge), 0);
    }

    #[test]
    fn clients_beyond_the_limit_are_refused() {
        let mut server = server();
        let _clients = [1000, 1001, 1002].map(|port| connect(&mut server, port, 8));
        let id = quiche::ConnectionId::from_ref(&[9; 8]);
        let (client, local) = (addr(1, 1003), addr(2, 4433));
        let mut conn = quiche::connect(None, &id, client, local, &mut server.config).unwrap();
        let mut buf = [0; 1500];
        let (len, _) = conn.send(&mut buf).unwrap();
        server.handle_incoming(&mut buf[..len], client, local, Link::default());
        assert_eq!((server.connections.len(), server.refused_packets), (3, 1));
    }

    #[test]
    fn closed_connections_free_their_id() {
        let mut server = server();
        let mut client = connect(&mut server, 1000, 8);
        assert_eq!(server.connections.len(), 1);
        client.close(true, 0, b"").unwrap();
        exchange(
            &mut server,
            &mut client,
            addr(1, 1000),
            addr(2, 4433),
            || false,
        );
        // The server drains before it forgets the connection.
        for (_, session) in server.connections.iter_mut() {
            let conn = &mut session.conn;
            assert!(conn.is_draining());
            std::thread::sleep(conn.timeout().unwrap());
            conn.on_timeout();
        }
        assert!(server.connections.served(0));
        assert!(server.connections.is_empty());
    }

    /// Every kind of recovery at once: the snapshot on joining, lost deltas,
    /// a lost last delta, and lost pieces of a stream larger than its window.
    #[test]
    fn a_client_converges_despite_packet_loss() {
        let mut rng = StdRng::seed_from_u64(1);
        let mut server = server();
        let mut publisher = Publisher::new(100);
        let mut updates = publisher.subscribe();
        let mut canvas = Canvas::new();
        for _ in 0..60_000 {
            let (x, y) = (rng.gen_range(0..1000), rng.gen_range(0..1000));
            canvas.set_pixel(x, y, rng.r#gen());
        }
        publisher.publish(&mut canvas);
        let before = updates.take(); // before the client joins
        updates.keep(before);

        let mut client = connect(&mut server, 1000, 8);
        assert_eq!(server.awaiting_snapshot, [0]);
        let mut replica = vec![0; CANVAS_SIZE];
        let mut tracker: Tracker<Vec<(u32, u8)>> = Tracker::new(0);
        let (mut streams, mut snapshots, mut losses) = (HashMap::new(), 0, 0);
        let (mut caught_up, mut buf) = (0, vec![0; 65_536]);

        // Paint for 100 rounds, then let the client catch up. Tracker time
        // runs faster than real time, which QUIC needs for its own timers.
        for round in 0.. {
            assert!(round < 5_000, "the client did not converge");
            let now_ms = round * 20;
            if round < 100 {
                for _ in 0..500 {
                    let (x, y) = (rng.gen_range(0..1000), rng.gen_range(0..1000));
                    canvas.set_pixel(x, y, rng.r#gen());
                }
            } else if tracker.is_synced() && replica == canvas.pixels() {
                break;
            }
            if !server.awaiting_snapshot.is_empty() {
                updates.request_snapshot();
            }
            publisher.publish(&mut canvas);
            let new = updates.take();
            for update in &new {
                let session = server.connections.get_mut(0).unwrap();
                for datagram in update
                    .deltas
                    .datagrams()
                    .chain(update.heartbeat.as_ref().map(|h| &h[..]))
                {
                    let _ = session.conn.dgram_send(datagram);
                }
                if let Some(snapshot) = &update.snapshot {
                    server.offer_snapshot(snapshot);
                }
            }
            // At the end the server has forgotten what the client misses.
            updates.keep(new);
            let recent = updates.recent();
            let forgotten = if round < 60 { 0 } else { recent.len() - 1 };
            caught_up += server.catch_up(&recent[forgotten..]);
            exchange(
                &mut server,
                &mut client,
                addr(1, 1000),
                addr(2, 4433),
                || {
                    let lost = rng.gen_bool(0.05);
                    losses += lost as u32;
                    lost
                },
            );
            std::thread::sleep(Duration::from_millis(1));
            for conn in [
                &mut client,
                &mut server.connections.get_mut(0).unwrap().conn,
            ] {
                if conn.timeout() == Some(Duration::ZERO) {
                    conn.on_timeout();
                }
            }

            let apply = |entries: Vec<(u32, u8)>, replica: &mut Vec<u8>| {
                entries
                    .iter()
                    .for_each(|&(i, color)| replica[i as usize] = color)
            };
            while let Ok(len) = client.dgram_recv(&mut buf) {
                match protocol::parse(&buf[..len]).unwrap() {
                    Message::Delta { sequence, entries } => {
                        let entries = protocol::read_entries(entries).collect();
                        tracker.delta(now_ms, sequence, entries, |e| apply(e, &mut replica));
                    }
                    Message::Heartbeat { next } => tracker.heartbeat(now_ms, next),
                }
            }
            for id in client.readable() {
                let data: &mut Vec<u8> = streams.entry(id).or_default();
                while let Ok((len, finished)) = client.stream_recv(id, &mut buf) {
                    data.extend_from_slice(&buf[..len]);
                    if !finished {
                        continue;
                    }
                    let (next, rest) = data.split_first_chunk().unwrap();
                    let next = u32::from_le_bytes(*next);
                    snapshots += 1;
                    if tracker.accepts(next) {
                        match rest[0] {
                            protocol::CANVAS => {
                                protocol::decode_runs(&rest[1..], &mut replica).unwrap()
                            }
                            _ => apply(protocol::read_entries(&rest[1..]).collect(), &mut replica),
                        }
                        tracker.snapshot(now_ms, next, |e| apply(e, &mut replica));
                    }
                    break;
                }
            }
            if let Some(first) = tracker.request(now_ms) {
                client.dgram_send(&protocol::encode_resync(first)).unwrap();
            }
        }
        assert!(
            losses > 0 && caught_up > 0 && snapshots > caught_up + 1,
            "{losses} losses, {caught_up} caught up, {snapshots} streams"
        );
        assert_eq!(server.malformed_datagrams, 0);
    }
}
