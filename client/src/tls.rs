use crate::Wire;
use crate::socket::BufferArgs;
use quinn::ClientConfig;
use rustls::client::{ServerCertVerified, ServerCertVerifier};
use rustls::{Certificate, Error, ServerName};
use std::sync::Arc;
use std::time::SystemTime;

#[derive(Debug)]
struct RecklessVerifier;

impl ServerCertVerifier for RecklessVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &Certificate,
        _intermediates: &[Certificate],
        _server_name: &ServerName,
        _scts: &mut dyn Iterator<Item = &[u8]>,
        _ocsp_response: &[u8],
        _now: SystemTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }
}

pub fn build_optimized_config(buffers: &BufferArgs, wire: Wire) -> ClientConfig {
    let mut crypto = rustls::ClientConfig::builder()
        .with_safe_defaults()
        .with_custom_certificate_verifier(Arc::new(RecklessVerifier))
        .with_no_client_auth();
    crypto.alpn_protocols = vec![b"h3".to_vec()];

    let mut config = ClientConfig::new(Arc::new(crypto));

    let mut transport = quinn::TransportConfig::default();
    // 1 min timeout
    transport.max_idle_timeout(Some(std::time::Duration::from_secs(60).try_into().unwrap()));

    // Idle clients must survive quiet periods. Only sent when nothing else is.
    transport.keep_alive_interval(Some(std::time::Duration::from_secs(20)));

    // Aggressively shrink windows for memory efficiency.
    // Each client only sends 5-byte pixels and receives small broadcast diffs.
    // Default receive_window is 16MB (!)
    transport.receive_window(8192u32.into());
    transport.send_window(4096);

    // Stream windows — we don't use streams at all, just datagrams.
    // Set to minimum to save memory.
    transport.stream_receive_window(0u32.into());
    transport.max_concurrent_bidi_streams(0u32.into());
    transport.max_concurrent_uni_streams(0u32.into());

    // Snapshots arrive on streams, which are read as soon as data comes in.
    if wire == Wire::V2 {
        transport.receive_window((256u32 * 1024).into());
        transport.stream_receive_window((128u32 * 1024).into());
        transport.max_concurrent_uni_streams(4u32.into());
    }

    // Datagram buffers — enough for a few broadcast chunks.
    transport.datagram_receive_buffer_size(Some(buffers.quic_rcvbuf));
    transport.datagram_send_buffer_size(buffers.quic_sndbuf);

    config.transport_config(Arc::new(transport));

    config
}
