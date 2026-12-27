//! The headers around a QUIC packet: Ethernet, IPv4 and UDP. Linux used to
//! read and write them for us.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

const IP_AND_UDP: usize = 20 + 8;

/// The Ethernet header for packets to one player, with a VLAN tag if the
/// player's packets have one. It is theirs with the two addresses swapped, so
/// we never have to look up an address.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Link {
    header: [u8; 18],
    len: u8,
}

impl Link {
    /// Bytes before the QUIC packet.
    pub fn headers(&self) -> usize {
        self.len as usize + IP_AND_UDP
    }
}

pub struct Received<'a> {
    pub link: Link,
    pub from: SocketAddr,
    pub to: SocketAddr,
    pub payload: &'a mut [u8],
}

/// Split a frame that passed the filter in `xdp-filter`: UDP, and an IPv4
/// header of 20 bytes. The checksums are not looked at: QUIC's encryption
/// already finds every changed byte.
pub fn parse(frame: &mut [u8]) -> Option<Received<'_>> {
    let len = if frame.get(12..14)? == [0x81, 0x00] {
        18
    } else {
        14
    };
    let (ethernet, rest) = frame.split_at_mut_checked(len)?;
    let mut link = Link {
        len: len as u8,
        ..Default::default()
    };
    link.header[..6].copy_from_slice(&ethernet[6..12]);
    link.header[6..12].copy_from_slice(&ethernet[..6]);
    link.header[12..len].copy_from_slice(&ethernet[12..]);

    let (h, payload) = rest.split_at_mut_checked(IP_AND_UDP)?;
    let address = |ip: usize, port: usize| {
        let ip = Ipv4Addr::new(h[ip], h[ip + 1], h[ip + 2], h[ip + 3]);
        SocketAddrV4::new(ip, u16::from_be_bytes([h[port], h[port + 1]])).into()
    };
    // Short frames are padded: the length in the UDP header is the true one.
    let length = u16::from_be_bytes([h[24], h[25]]) as usize;
    Some(Received {
        link,
        from: address(12, 20),
        to: address(16, 22),
        payload: payload.get_mut(..length.checked_sub(8)?)?,
    })
}

/// Write the headers in front of the payload that `frame` already has.
pub fn write_headers(frame: &mut [u8], link: &Link, from: SocketAddrV4, to: SocketAddrV4) {
    let (ethernet, rest) = frame.split_at_mut(link.len as usize);
    ethernet.copy_from_slice(&link.header[..link.len as usize]);

    let total = rest.len() as u16;
    let (ip, udp) = rest.split_at_mut(20);
    // Version and header size, then: do not fragment, 64 hops, UDP.
    ip[..12].copy_from_slice(&[0x45, 0, 0, 0, 0, 0, 0x40, 0, 64, 17, 0, 0]);
    ip[2..4].copy_from_slice(&total.to_be_bytes());
    ip[12..16].copy_from_slice(&from.ip().octets());
    ip[16..20].copy_from_slice(&to.ip().octets());
    let sum = checksum(ip, 0);
    ip[10..12].copy_from_slice(&sum.to_ne_bytes());

    udp[..2].copy_from_slice(&from.port().to_be_bytes());
    udp[2..4].copy_from_slice(&to.port().to_be_bytes());
    udp[4..6].copy_from_slice(&(total - 20).to_be_bytes());
    udp[6..8].fill(0);
    // It also covers the addresses, the protocol and the length.
    let covered = sum_words(&ip[12..20]) + (17u16.to_be() as u32) + ((total - 20).to_be() as u32);
    // Zero would mean: no checksum.
    let sum = match checksum(udp, covered) {
        0 => 0xffff,
        sum => sum,
    };
    udp[6..8].copy_from_slice(&sum.to_ne_bytes());
}

/// The checksum of IP and UDP, in the byte order of memory.
fn checksum(bytes: &[u8], start: u32) -> u16 {
    let mut sum = start + sum_words(bytes);
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// The compiler turns this into SIMD. A packet is too short to overflow it.
fn sum_words(bytes: &[u8]) -> u32 {
    let (words, last) = bytes.as_chunks::<2>();
    let sum: u32 = words.iter().map(|w| u16::from_ne_bytes(*w) as u32).sum();
    match last {
        [last] => sum + u16::from_ne_bytes([*last, 0]) as u32,
        _ => sum,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 50_000);
    const SERVER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 4433);

    fn link(vlan: bool) -> Link {
        let mut header = [0; 18];
        header[..12].copy_from_slice(&[1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2]);
        let end: &[u8] = if vlan {
            &[0x81, 0, 5, 0xa4, 8, 0]
        } else {
            &[8, 0]
        };
        header[12..12 + end.len()].copy_from_slice(end);
        Link {
            header,
            len: 12 + end.len() as u8,
        }
    }

    fn frame(link: &Link, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0; link.headers()];
        frame.extend(payload);
        write_headers(&mut frame, link, PLAYER, SERVER);
        frame
    }

    #[test]
    fn what_is_written_can_be_read() {
        for vlan in [false, true] {
            let link = link(vlan);
            for payload in [&b"odd"[..], b"even", b""] {
                let mut frame = frame(&link, payload);
                frame.resize(60, 9); // padding
                let got = parse(&mut frame).unwrap();
                assert_eq!((got.from, got.to), (PLAYER.into(), SERVER.into()));
                assert_eq!(got.payload, payload);
                // The answer goes back to where it came from.
                assert_eq!(got.link.header[..6], link.header[6..12]);
                assert_eq!(got.link.header[6..12], link.header[..6]);
                assert_eq!(got.link.header[12..], link.header[12..]);
            }
        }
    }

    #[test]
    fn checksums_are_right() {
        // The example of RFC 1071.
        let bytes = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(checksum(&bytes, 0).to_ne_bytes(), [0x22, 0x0d]);

        // Everything together, with its checksum, has the checksum 0.
        let frame = frame(&link(false), b"seven b");
        let (ip, udp) = frame[14..].split_at(20);
        assert_eq!(checksum(ip, 0), 0);
        let mut covered = ip[12..20].to_vec();
        covered.extend([0, 17, 0, udp.len() as u8]);
        covered.extend(udp);
        assert_eq!(checksum(&covered, 0), 0);
    }

    #[test]
    fn broken_frames_are_refused() {
        let good = frame(&link(false), b"payload");
        for len in 0..good.len() {
            assert!(parse(&mut good[..len].to_vec()).is_none(), "{len}");
        }
        let mut short = good.clone();
        short[14 + 24..14 + 26].copy_from_slice(&7u16.to_be_bytes());
        assert!(parse(&mut short).is_none());
    }
}
