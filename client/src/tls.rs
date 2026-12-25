use crate::socket::BufferArgs;
use quinn::ClientConfig;
use quinn::crypto::rustls::QuicClientConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error, SignatureScheme};
use std::sync::Arc;

/// Accepts any certificate: the benchmark server signs its own. The handshake
/// signature is still checked, as the default verifier did before.
#[derive(Debug)]
struct RecklessVerifier(Arc<CryptoProvider>);

impl ServerCertVerifier for RecklessVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

pub fn build_optimized_config(buffers: &BufferArgs) -> ClientConfig {
    // Deprecated for lacking post-quantum key exchange, which is what we want:
    // the handshake must cost the same as before the Quinn upgrade.
    #[allow(deprecated)]
    let provider = Arc::new(ring::default_provider());
    let mut crypto = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("ring supports TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(RecklessVerifier(provider)))
        .with_no_client_auth();
    crypto.alpn_protocols = vec![b"h3".to_vec()];

    let crypto = QuicClientConfig::try_from(crypto).expect("TLS 1.3 is enabled");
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

    // Datagram buffers — enough for a few broadcast chunks.
    transport.datagram_receive_buffer_size(Some(buffers.quic_rcvbuf));
    transport.datagram_send_buffer_size(buffers.quic_sndbuf);

    config.transport_config(Arc::new(transport));

    config
}
