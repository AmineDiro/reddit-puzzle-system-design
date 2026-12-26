use quinn_proto::{ClientConfig, TransportConfig};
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

pub fn client_config() -> ClientConfig {
    let mut crypto = rustls::ClientConfig::builder()
        .with_safe_defaults()
        .with_custom_certificate_verifier(Arc::new(RecklessVerifier))
        .with_no_client_auth();
    crypto.alpn_protocols = vec![b"h3".to_vec()];

    let mut config = ClientConfig::new(Arc::new(crypto));

    let mut transport = TransportConfig::default();
    // 1 min timeout
    transport.max_idle_timeout(Some(std::time::Duration::from_secs(60).try_into().unwrap()));

    // Idle clients must survive quiet periods. Only sent when nothing else is.
    transport.keep_alive_interval(Some(std::time::Duration::from_secs(20)));

    // Small windows save memory: the default receive window is 16 MB (!).
    // Only snapshots use streams, and they are read as soon as data comes in.
    transport.receive_window((256u32 * 1024).into());
    transport.stream_receive_window((128u32 * 1024).into());
    transport.send_window(4096);
    transport.max_concurrent_bidi_streams(0u32.into());
    transport.max_concurrent_uni_streams(4u32.into());

    // Datagram buffers — enough for a few broadcast chunks.
    transport.datagram_receive_buffer_size(Some(8192));
    transport.datagram_send_buffer_size(1024);

    config.transport_config(Arc::new(transport));

    config
}
