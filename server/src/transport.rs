use crate::cid::Cid;
use crate::connections::{Connections, Session};
use crate::const_settings::{
    DGRAM_MAX_SEND_SIZE, MAX_CONNECTIONS_PER_WORKER, QUIC_DGRAM_QUEUE_LEN, QUIC_IDLE_TIMEOUT_MS,
    QUIC_INITIAL_MAX_DATA, QUIC_INITIAL_MAX_STREAM_DATA_BIDI_LOCAL,
    QUIC_INITIAL_MAX_STREAM_DATA_BIDI_REMOTE, QUIC_INITIAL_MAX_STREAM_DATA_UNI,
    QUIC_INITIAL_MAX_STREAMS_BIDI, QUIC_INITIAL_MAX_STREAMS_UNI,
};
use crate::master::PixelWrite;
use quiche::{Connection, RecvInfo};
use rand::Rng;
use std::net::SocketAddr;
use std::sync::Arc;

pub struct TransportState {
    pub connections: Connections,

    // Quiche backend config
    pub config: quiche::Config,

    /// Scratch space for parsing pixel datagrams to avoid per-packet allocations.
    pub pixels_scratch: Vec<PixelWrite>,

    /// Users waiting for a snapshot. May hold users who are gone.
    pub awaiting_snapshot: Vec<u32>,

    /// Datagrams received that are neither a paint nor a snapshot request.
    pub malformed_datagrams: u64,
}

impl Default for TransportState {
    fn default() -> Self {
        Self::new()
    }
}

impl TransportState {
    /// Uses the certificate that `main` created in the working directory.
    pub fn new() -> Self {
        Self::with_certificate("cert.crt", "key.key")
    }

    fn with_certificate(cert: &str, key: &str) -> Self {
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
            connections: Connections::new(MAX_CONNECTIONS_PER_WORKER),
            config,
            pixels_scratch: Vec::with_capacity(128), // Plenty for any single QUIC packet
            awaiting_snapshot: Vec::new(),
            malformed_datagrams: 0,
        }
    }

    /// Accept a connection whose first packet is addressed to `dcid`. Returns
    /// its user id.
    fn accept_connection(&mut self, dcid: Cid, local: SocketAddr, peer: SocketAddr) -> Option<u32> {
        if self.connections.is_full() {
            #[cfg(feature = "debug-logs")]
            println!("Worker at capacity, rejecting connection from {:?}", peer);
            return None;
        }
        let mut scid = [0; quiche::MAX_CONN_ID_LEN];
        rand::thread_rng().fill(&mut scid);
        let id = quiche::ConnectionId::from_ref(&scid);
        let conn = quiche::accept(&id, None, local, peer, &mut self.config).ok()?;
        self.connections.insert(conn, [Cid::new(&scid)?, dcid])
    }

    /// The user a packet belongs to; an initial packet may bring a new one.
    fn find_or_accept(
        &mut self,
        dcid: &[u8],
        ty: quiche::Type,
        local: SocketAddr,
        peer: SocketAddr,
    ) -> Option<u32> {
        let dcid = Cid::new(dcid)?;
        match self.connections.find(&dcid) {
            None if ty == quiche::Type::Initial => self.accept_connection(dcid, local, peer),
            known => known,
        }
    }

    /// Collect the paints a client sent. Returns whether it needs a snapshot
    /// that has not been requested yet.
    fn process_datagrams_internal(
        session: &mut Session,
        is_new: bool,
        scratch: &mut Vec<PixelWrite>,
        malformed: &mut u64,
    ) -> bool {
        scratch.clear();
        let conn = &mut session.conn;
        if !conn.is_established() {
            return false;
        }
        let mut needs_snapshot = is_new;

        let mut dgram_buf = [0; DGRAM_MAX_SEND_SIZE];
        while let Ok(len) = conn.dgram_recv(&mut dgram_buf) {
            if let Some((x, y, color)) = protocol::decode_paint(&dgram_buf[..len]) {
                scratch.push(PixelWrite { x, y, color });
            } else if dgram_buf[..len] == protocol::RESYNC {
                needs_snapshot = true;
            } else {
                *malformed += 1;
                #[cfg(feature = "debug-logs")]
                println!("Received a malformed datagram of {} bytes", len);
            }
        }
        needs_snapshot && session.snapshot.want()
    }

    /// Give `snapshot` to everyone who waits for one. Returns to how many.
    pub fn offer_snapshot(&mut self, snapshot: &Arc<[u8]>) -> u64 {
        let mut count = 0;
        for user_id in self.awaiting_snapshot.drain(..) {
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
    ) -> Option<(u32, &[PixelWrite])> {
        let hdr = quiche::Header::from_slice(buf, quiche::MAX_CONN_ID_LEN).ok()?;

        let user_id = self.find_or_accept(&hdr.dcid, hdr.ty, local, peer)?;
        let session = self.connections.get_mut(user_id)?;
        let scratch = &mut self.pixels_scratch;

        let recv_info = RecvInfo {
            from: peer,
            to: local,
        };
        let _ = session.conn.recv(buf, recv_info);
        let is_new = session.conn.is_established() && !session.greeted;
        session.greeted |= is_new;

        if Self::process_datagrams_internal(session, is_new, scratch, &mut self.malformed_datagrams)
        {
            self.awaiting_snapshot.push(user_id);
        }
        self.connections.established += is_new as usize;
        // Even without paints there may be something to acknowledge.
        self.connections.mark_ready(user_id);

        if scratch.is_empty() {
            None
        } else {
            #[cfg(feature = "debug-logs")]
            println!("Received {} pixels from {:?}", scratch.len(), peer);
            Some((user_id, scratch))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::Canvas;
    use crate::const_settings::{BROADCAST_CHUNK_SIZE, CANVAS_SIZE};
    use crate::updates::{Publisher, UpdateLog};
    use protocol::{Encoding, Message, Tracker};
    use rand::{SeedableRng, rngs::StdRng};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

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
        TransportState::with_certificate(cert.to_str().unwrap(), key.to_str().unwrap())
    }

    /// Complete a handshake in memory with a client using `cid_len`-byte ids.
    fn connect(server: &mut TransportState, port: u16, cid_len: usize) -> Connection {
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
        conn: &mut Connection,
        client: SocketAddr,
        server_addr: SocketAddr,
        mut lost: impl FnMut() -> bool,
    ) {
        let mut buf = [0; 1500];
        while let Ok((len, _)) = conn.send(&mut buf) {
            server.handle_incoming(&mut buf[..len], client, server_addr);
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
    fn a_connection_that_starts_with_garbage_gets_a_deadline() {
        let mut server = server();
        let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        config.set_application_protos(&[b"x"]).unwrap();
        let id = quiche::ConnectionId::from_ref(&[1; 8]);
        let (client, local) = (addr(1, 1000), addr(2, 4433));
        let mut conn = quiche::connect(None, &id, client, local, &mut config).unwrap();
        let mut packet = [0; 1500];
        let (len, _) = conn.send(&mut packet).unwrap();
        packet[len - 1] ^= 1; // breaks the authentication tag
        server.handle_incoming(&mut packet[..len], client, local);
        // The answer is a close, after which a timer ends the connection.
        let session = server.connections.get_mut(0).unwrap();
        while session.conn.send(&mut packet).is_ok() {}
        server.connections.schedule(0);
        assert!(server.connections.next_deadline().is_some());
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
        server.connections.schedule(0);
        // The server drains before it forgets the connection.
        let mut forgotten = Vec::new();
        assert!(server.connections.get_mut(0).unwrap().conn.is_draining());
        server
            .connections
            .fire_timers(Instant::now(), |id| forgotten.push(id));
        assert!(forgotten.is_empty());
        let end = server.connections.next_deadline().unwrap();
        std::thread::sleep(end - Instant::now());
        server
            .connections
            .fire_timers(Instant::now(), |id| forgotten.push(id));
        assert_eq!(forgotten, [0]);
        assert!(server.connections.is_empty());
        assert_eq!(server.connections.established, 0);
        assert_eq!(server.connections.next_deadline(), None);
    }

    /// Every kind of recovery at once: the snapshot on joining, lost deltas,
    /// a lost last delta, and lost pieces of a stream larger than its window.
    #[test]
    fn a_client_converges_despite_packet_loss() {
        let mut rng = StdRng::seed_from_u64(1);
        let mut server = server();
        let log = Arc::new(UpdateLog::default());
        let mut publisher = Publisher::new(log.clone(), Encoding::Compact, 100);
        let mut canvas = Canvas::new();
        for _ in 0..60_000 {
            let (x, y) = (rng.gen_range(0..1000), rng.gen_range(0..1000));
            canvas.set_pixel(x, y, rng.r#gen());
        }
        publisher.publish(&mut canvas); // before the client joins

        let mut client = connect(&mut server, 1000, 8);
        assert_eq!(server.awaiting_snapshot, [0]);
        let mut replica = vec![0; CANVAS_SIZE];
        let mut tracker: Tracker<Vec<(u32, u8)>> = Tracker::new(0);
        let (mut streams, mut snapshots, mut losses) = (HashMap::new(), 0, 0);
        let (mut seen, mut updates, mut buf) = (1, Vec::new(), vec![0; 65_536]);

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
                log.request_snapshot();
            }
            publisher.publish(&mut canvas);
            log.since(seen, &mut updates);
            for update in updates.drain(..) {
                seen = update.version;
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

            let mut apply = |entries: Vec<(u32, u8)>, replica: &mut Vec<u8>| {
                entries
                    .iter()
                    .for_each(|&(i, color)| replica[i as usize] = color)
            };
            while let Ok(len) = client.dgram_recv(&mut buf) {
                match protocol::parse(&buf[..len]).unwrap() {
                    Message::Delta {
                        sequence,
                        encoding,
                        entries,
                    } => {
                        let entries = encoding.read(entries).collect();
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
                    let (next, runs) = data.split_first_chunk().unwrap();
                    let next = u32::from_le_bytes(*next);
                    snapshots += 1;
                    if tracker.accepts(next) {
                        protocol::decode_runs(runs, &mut replica).unwrap();
                        tracker.snapshot(now_ms, next, |e| apply(e, &mut replica));
                    }
                    break;
                }
            }
            if tracker.should_request(now_ms) {
                client.dgram_send(&protocol::RESYNC).unwrap();
            }
        }
        assert!(
            losses > 0 && snapshots > 1,
            "{losses} losses, {snapshots} snapshots"
        );
        assert_eq!(server.malformed_datagrams, 0);
    }
}
