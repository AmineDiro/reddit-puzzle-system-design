use crate::const_settings::{
    DGRAM_MAX_SEND_SIZE, MAX_CONNECTIONS_PER_WORKER, QUIC_DGRAM_QUEUE_LEN, QUIC_IDLE_TIMEOUT_MS,
    QUIC_INITIAL_MAX_DATA, QUIC_INITIAL_MAX_STREAM_DATA_BIDI_LOCAL,
    QUIC_INITIAL_MAX_STREAM_DATA_BIDI_REMOTE, QUIC_INITIAL_MAX_STREAM_DATA_UNI,
    QUIC_INITIAL_MAX_STREAMS_BIDI, QUIC_INITIAL_MAX_STREAMS_UNI,
};
use quiche::{Connection, RecvInfo};
use rand::Rng;
use rustc_hash::FxHashMap;
use std::net::SocketAddr;

#[repr(C, packed)]
pub struct PixelDatagram {
    pub x: u16,
    pub y: u16,
    pub color: u8,
}

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct SourceConnectionId(pub Vec<u8>);

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct DestinationConnectionId(pub Vec<u8>);

pub struct TransportState {
    // Map of QUIC Source Connection ID -> Active Connection (Thread local)
    pub connections: FxHashMap<SourceConnectionId, (u32, Connection, DestinationConnectionId)>,
    pub cid_map: FxHashMap<DestinationConnectionId, SourceConnectionId>,
    pub free_user_ids: Vec<u32>,

    // Quiche backend config
    pub config: quiche::Config,

    /// Scratch space for parsing pixel datagrams to avoid per-packet allocations.
    pub pixels_scratch: Vec<PixelDatagram>,

    /// Datagrams received that are not a paint request.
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

        let free_user_ids: Vec<u32> = (0..MAX_CONNECTIONS_PER_WORKER as u32).collect();

        Self {
            connections: FxHashMap::with_capacity_and_hasher(
                MAX_CONNECTIONS_PER_WORKER,
                Default::default(),
            ),
            cid_map: FxHashMap::with_capacity_and_hasher(
                MAX_CONNECTIONS_PER_WORKER,
                Default::default(),
            ),
            free_user_ids,
            config,
            pixels_scratch: Vec::with_capacity(128), // Plenty for any single QUIC packet
            malformed_datagrams: 0,
        }
    }

    pub fn accept_connection(
        &mut self,
        scid: &[u8],
        dcid: &[u8],
        odcid: Option<&[u8]>,
        local: SocketAddr,
        peer: SocketAddr,
    ) -> Result<(), quiche::Error> {
        if self.free_user_ids.is_empty() {
            {
                #[cfg(feature = "debug-logs")]
                println!("Worker at capacity, rejecting connection from {:?}", peer);
            }
            return Err(quiche::Error::Done);
        }

        let scid_val = quiche::ConnectionId::from_ref(scid);
        let odcid_val = odcid.map(quiche::ConnectionId::from_ref);
        let conn = quiche::accept(&scid_val, odcid_val.as_ref(), local, peer, &mut self.config)?;

        let user_id = self.free_user_ids.pop().unwrap();

        #[cfg(feature = "debug-logs")]
        println!(
            "Accepted new QUIC connection ID: {:?} (user_id: {})",
            scid_val, user_id
        );

        self.connections.insert(
            SourceConnectionId(scid.to_vec()),
            (user_id, conn, DestinationConnectionId(dcid.to_vec())),
        );
        Ok(())
    }

    fn resolve_connection_id(
        &mut self,
        dcid: &[u8],
        ty: quiche::Type,
        local: SocketAddr,
        peer: SocketAddr,
    ) -> Option<SourceConnectionId> {
        let process_id = self
            .cid_map
            .get(&DestinationConnectionId(dcid.to_vec()))
            .map_or_else(|| SourceConnectionId(dcid.to_vec()), |id| id.clone());

        if self.connections.contains_key(&process_id) {
            return Some(process_id);
        }

        if ty != quiche::Type::Initial {
            return None;
        }

        // else new connection has arrived, accept it
        let mut scid = [0; quiche::MAX_CONN_ID_LEN];
        rand::thread_rng().fill(&mut scid);

        match self.accept_connection(&scid[..], dcid, None, local, peer) {
            Ok(_) => {
                let source_cid = SourceConnectionId(scid.to_vec());
                self.cid_map
                    .insert(DestinationConnectionId(dcid.to_vec()), source_cid.clone());
                Some(source_cid)
            }
            Err(_e) => {
                #[cfg(feature = "debug-logs")]
                println!("Failed to accept connection: {:?}", _e);
                None
            }
        }
    }

    fn process_datagrams_internal(
        conn: &mut Connection,
        scratch: &mut Vec<PixelDatagram>,
        malformed: &mut u64,
    ) {
        scratch.clear();
        if !conn.is_established() {
            return;
        }

        let mut dgram_buf = [0; DGRAM_MAX_SEND_SIZE];
        while let Ok(len) = conn.dgram_recv(&mut dgram_buf) {
            if len == std::mem::size_of::<PixelDatagram>() {
                scratch.push(PixelDatagram {
                    x: u16::from_ne_bytes([dgram_buf[0], dgram_buf[1]]),
                    y: u16::from_ne_bytes([dgram_buf[2], dgram_buf[3]]),
                    color: dgram_buf[4],
                });
            } else {
                *malformed += 1;
                #[cfg(feature = "debug-logs")]
                println!(
                    "Received datagram of incorrect size: {} (expected {})",
                    len,
                    std::mem::size_of::<PixelDatagram>()
                );
            }
        }
    }

    pub fn handle_incoming(
        &mut self,
        buf: &mut [u8],
        peer: SocketAddr,
        local: SocketAddr,
    ) -> Option<(u32, &[PixelDatagram])> {
        let hdr = quiche::Header::from_slice(buf, quiche::MAX_CONN_ID_LEN).ok()?;

        let process_id = self.resolve_connection_id(&hdr.dcid[..], hdr.ty, local, peer)?;

        let tuple = self.connections.get_mut(&process_id)?;
        let user_id = tuple.0;
        let conn = &mut tuple.1;
        let scratch = &mut self.pixels_scratch;

        let recv_info = RecvInfo {
            from: peer,
            to: local,
        };
        let _ = conn.recv(buf, recv_info);

        Self::process_datagrams_internal(conn, scratch, &mut self.malformed_datagrams);

        if scratch.is_empty() {
            None
        } else {
            #[cfg(feature = "debug-logs")]
            println!("Received {} pixels from {:?}", scratch.len(), peer);
            Some((user_id, scratch))
        }
    }

    /// Drop closed connections and return their user ids to the pool, telling
    /// `forget` about each one first.
    pub fn cleanup_connections(&mut self, mut forget: impl FnMut(u32)) {
        let mut freed_ids = Vec::new();
        let mut freed_dcids = Vec::new();

        self.connections.retain(|_, (id, conn, dcid)| {
            if conn.is_closed() {
                forget(*id);
                freed_ids.push(*id);
                freed_dcids.push(dcid.clone());
                false
            } else {
                true
            }
        });

        for dcid in freed_dcids {
            self.cid_map.remove(&dcid);
        }

        self.free_user_ids.extend(freed_ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::const_settings::BROADCAST_CHUNK_SIZE;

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
        let scid = vec![port as u8; cid_len];
        let scid = quiche::ConnectionId::from_ref(&scid);
        let (client, server_addr) = (addr(1, port), addr(2, 4433));
        let mut conn = quiche::connect(None, &scid, client, server_addr, &mut config).unwrap();
        for _ in 0..10 {
            exchange(server, &mut conn, client, server_addr);
        }
        assert!(conn.is_established());
        conn
    }

    fn exchange(
        server: &mut TransportState,
        conn: &mut Connection,
        client: SocketAddr,
        server_addr: SocketAddr,
    ) {
        let mut buf = [0; 1500];
        while let Ok((len, _)) = conn.send(&mut buf) {
            server.handle_incoming(&mut buf[..len], client, server_addr);
        }
        for (_, peer, _) in server.connections.values_mut() {
            while let Ok((len, info)) = peer.send(&mut buf) {
                if info.to == client {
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
        for (_, conn, _) in server.connections.values_mut() {
            assert_eq!(conn.dgram_send(&chunk), Ok(()));
        }
        exchange(&mut server, &mut client, addr(1, 1000), addr(2, 4433));
        let mut buf = [0; 1500];
        assert_eq!(client.dgram_recv(&mut buf), Ok(BROADCAST_CHUNK_SIZE));
    }

    #[test]
    fn closed_connections_free_their_id() {
        let mut server = server();
        let mut client = connect(&mut server, 1000, 8);
        let free = server.free_user_ids.len();
        client.close(true, 0, b"").unwrap();
        exchange(&mut server, &mut client, addr(1, 1000), addr(2, 4433));
        // The server drains before it forgets the connection.
        for (_, conn, _) in server.connections.values_mut() {
            assert!(conn.is_draining());
            std::thread::sleep(conn.timeout().unwrap());
            conn.on_timeout();
        }
        let mut forgotten = Vec::new();
        server.cleanup_connections(|id| forgotten.push(id));
        assert_eq!(forgotten.len(), 1);
        assert_eq!(server.free_user_ids.len(), free + 1);
        assert!(server.connections.is_empty() && server.cid_map.is_empty());
    }
}
