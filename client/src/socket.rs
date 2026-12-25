//! UDP and QUIC buffer sizes, and the sockets behind each endpoint.

use clap::Args;
use quinn::{ClientConfig, Endpoint, EndpointConfig, TokioRuntime};
use socket2::{Domain, Socket, Type};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

#[derive(Args, Clone, Copy, Debug)]
pub struct BufferArgs {
    /// Kernel receive buffer per UDP socket, in KiB. 0 keeps the system default.
    #[arg(long, default_value_t = 0)]
    pub udp_rcvbuf_kb: usize,
    /// Kernel send buffer per UDP socket, in KiB. 0 keeps the system default.
    #[arg(long, default_value_t = 0)]
    pub udp_sndbuf_kb: usize,
    /// Unread datagrams kept per connection, in bytes. The oldest are dropped.
    #[arg(long, default_value_t = 8192)]
    pub quic_rcvbuf: usize,
    /// Unsent datagrams kept per connection, in bytes. The oldest are dropped.
    #[arg(long, default_value_t = 1024)]
    pub quic_sndbuf: usize,
}

/// Effective kernel buffer sizes in bytes, which may be below the request.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Effective {
    pub rcvbuf: usize,
    pub sndbuf: usize,
}

fn bind(buffers: &BufferArgs) -> io::Result<Socket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    if buffers.udp_rcvbuf_kb > 0 {
        socket.set_recv_buffer_size(buffers.udp_rcvbuf_kb * 1024)?;
    }
    if buffers.udp_sndbuf_kb > 0 {
        socket.set_send_buffer_size(buffers.udp_sndbuf_kb * 1024)?;
    }
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)).into())?;
    Ok(socket)
}

fn effective(socket: &Socket) -> io::Result<Effective> {
    // Linux doubles the requested size for its own bookkeeping and reports the
    // doubled value; the net.core.*mem_max limits clamp silently.
    let overhead = if cfg!(target_os = "linux") { 2 } else { 1 };
    Ok(Effective {
        rcvbuf: socket.recv_buffer_size()? / overhead,
        sndbuf: socket.send_buffer_size()? / overhead,
    })
}

/// A client endpoint on its own UDP socket. Must run inside a Tokio runtime.
pub fn client_endpoint(
    buffers: &BufferArgs,
    config: ClientConfig,
) -> io::Result<(Endpoint, Effective)> {
    let socket = bind(buffers)?;
    let effective = effective(&socket)?;
    let runtime = Arc::new(TokioRuntime);
    let mut endpoint = Endpoint::new(EndpointConfig::default(), None, socket.into(), runtime)?;
    endpoint.set_default_client_config(config);
    Ok((endpoint, effective))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_buffer_sizes_are_applied() {
        let buffers = BufferArgs {
            udp_rcvbuf_kb: 64,
            udp_sndbuf_kb: 32,
            quic_rcvbuf: 0,
            quic_sndbuf: 0,
        };
        let socket = bind(&buffers).unwrap();
        let expected = Effective {
            rcvbuf: 64 * 1024,
            sndbuf: 32 * 1024,
        };
        assert_eq!(effective(&socket).unwrap(), expected);
        assert_ne!(socket.local_addr().unwrap().as_socket().unwrap().port(), 0);
    }
}
