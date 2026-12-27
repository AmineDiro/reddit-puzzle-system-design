//! Direct access to the network card with AF_XDP: packets go from the card into
//! our memory and back, past the network code of Linux. See docs/AF_XDP.md.

use crate::const_settings::{NIC_FRAMES, NIC_KICK_EVERY};
use crate::packet::{self, Link};
use aya::maps::{Map, MapData, XskMap};
use aya::programs::{Xdp, XdpMode};
use aya::{Ebpf, include_bytes_aligned};
use std::error::Error;
use std::ffi::CString;
use std::net::SocketAddrV4;
use xdp::nic::NicIndex;
use xdp::slab::{HeapSlab, Slab};
use xdp::socket::{XdpSocket, XdpSocketBuilder};
use xdp::umem::{FrameSize, UmemCfgBuilder};
use xdp::{Packet, RingConfigBuilder, Umem, WakableRings};

/// The program in the network driver that gives us the game packets. Linux
/// removes it when the server ends.
pub struct Filter {
    card: NicIndex,
    /// The list of sockets in the kernel. Each worker enters its own.
    sockets_id: u32,
    _program: Ebpf,
}

impl Filter {
    /// Load it into `interface`, which gets one queue for each worker.
    pub fn load(interface: &str, workers: u32) -> Result<Self, Box<dyn Error>> {
        let card = NicIndex::lookup_by_name(&CString::new(interface)?)?
            .ok_or(format!("there is no network interface {interface}"))?;
        let mut queues = card.queue_counts()?;
        if queues.rx_count() != workers || queues.tx_count() != workers {
            queues.set_rx_and_tx(workers);
            card.set_queue_counts(&queues)
                .map_err(|e| format!("{interface} cannot have {workers} queues: {e}"))?;
        }

        let mut ebpf = Ebpf::load(include_bytes_aligned!("xdp-filter.o"))?;
        let Some(Map::XskMap(sockets)) = ebpf.map("SOCKETS") else {
            return Err("the filter has no list of sockets".into());
        };
        let sockets_id = sockets.info()?.id();
        let program: &mut Xdp = ebpf.program_mut("canvas").ok_or("no filter")?.try_into()?;
        program.load()?;
        program.attach(interface, XdpMode::default())?;
        Ok(Self {
            card,
            sockets_id,
            _program: ebpf,
        })
    }
}

/// One queue of the card, owned by one worker.
///
/// All packets are in frames of 2 KB in memory shared with the card. Half of
/// them are for receiving: we hand them to the card, it fills them, we hand
/// them back. The other half is for sending.
pub struct Nic {
    umem: Umem,
    rings: WakableRings,
    socket: XdpSocket,
    received: HeapSlab,
    /// Written, but the card does not know about them yet.
    unsent: HeapSlab,
    /// Frames for sending that are not free.
    sending: usize,
    /// Frames to hand back to the card.
    empty: usize,
}

impl Nic {
    /// Its memory is close to the core that calls this.
    pub fn open(filter: &Filter, queue: u32) -> Result<Self, Box<dyn Error>> {
        let mut umem = Umem::map(
            UmemCfgBuilder {
                frame_size: FrameSize::TwoK,
                frame_count: 2 * NIC_FRAMES,
                ..Default::default()
            }
            .build()?,
        )?;
        let mut builder = XdpSocketBuilder::new()?;
        let (mut rings, flags) = builder.build_wakable_rings(
            &umem,
            RingConfigBuilder {
                rx_count: NIC_FRAMES,
                tx_count: NIC_FRAMES,
                fill_count: NIC_FRAMES,
                completion_count: NIC_FRAMES,
            }
            .build()?,
        )?;
        // SAFETY: the memory lives as long as the socket, here and below: they
        // are in the same struct.
        unsafe {
            rings
                .fill_ring
                .enqueue(&mut umem, NIC_FRAMES as usize, false)?
        };
        let socket = builder.bind(filter.card, queue, flags)?;
        let list = Map::XskMap(MapData::from_id(filter.sockets_id)?);
        XskMap::try_from(list)?.set(queue, socket.raw_fd(), 0)?;
        Ok(Self {
            umem,
            rings,
            socket,
            received: HeapSlab::with_capacity(NIC_FRAMES as usize),
            unsent: HeapSlab::with_capacity(NIC_KICK_EVERY),
            sending: 0,
            empty: 0,
        })
    }

    /// Does the card read and write our memory, or does Linux copy?
    pub fn is_zero_copy(&self) -> bool {
        const XDP_OPTIONS: libc::c_int = 8;
        let (mut options, mut len) = (0u32, 4);
        let options_ptr = (&raw mut options).cast();
        // SAFETY: the kernel writes at most `len` bytes.
        unsafe {
            libc::getsockopt(
                self.socket.raw_fd(),
                libc::SOL_XDP,
                XDP_OPTIONS,
                options_ptr,
                &mut len,
            )
        };
        options & 1 != 0
    }

    /// Take all packets that have arrived. Returns how many.
    pub fn receive(&mut self) -> usize {
        let rx = self.rings.rx_ring.as_mut().unwrap();
        unsafe { rx.recv(&self.umem, &mut self.received) }
    }

    /// The next of them. Give it back with `done`.
    pub fn take(&mut self) -> Option<Packet> {
        self.received.pop_back()
    }

    pub fn done(&mut self, packet: Packet) {
        self.umem.free_packet(packet);
        self.empty += 1;
    }

    /// An empty frame to write a packet into, unless all are on their way.
    pub fn frame(&mut self) -> Option<Packet> {
        if self.sending == NIC_FRAMES as usize {
            return None;
        }
        let mut frame = unsafe { self.umem.alloc() }?;
        frame.adjust_tail(frame.capacity() as i32).ok()?;
        self.sending += 1;
        Some(frame)
    }

    /// Give back a frame that was not needed.
    pub fn unused(&mut self, frame: Packet) {
        self.umem.free_packet(frame);
        self.sending -= 1;
    }

    /// Send the `len` bytes that are in `frame` after room for the headers.
    pub fn send(
        &mut self,
        mut frame: Packet,
        len: usize,
        link: &Link,
        from: SocketAddrV4,
        to: SocketAddrV4,
    ) {
        let extra = frame.len() - link.headers() - len;
        frame.adjust_tail(-(extra as i32)).unwrap();
        packet::write_headers(&mut frame, link, from, to);
        self.unsent.push_front(frame);
        if self.unsent.len() == NIC_KICK_EVERY {
            self.flush();
        }
    }

    /// Hand the written packets over to the card, and take back sent ones.
    pub fn flush(&mut self) {
        let sent = NIC_FRAMES as usize;
        self.sending -= self.rings.completion_ring.dequeue(&mut self.umem, sent);
        // There is always room: the ring has as many places as we have frames.
        let tx = self.rings.tx_ring.as_mut().unwrap();
        let _ = unsafe { tx.send(&mut self.unsent, false) };
        if self.sending > 0 {
            // Wake up the driver. If it is busy, it hears it the next time.
            unsafe {
                libc::sendto(
                    self.socket.raw_fd(),
                    std::ptr::null(),
                    0,
                    libc::MSG_DONTWAIT,
                    std::ptr::null(),
                    0,
                )
            };
        }
    }

    /// Hand the frames we are done with back to the card, to receive more.
    pub fn refill(&mut self) {
        if self.empty > 0 {
            let _ = unsafe {
                self.rings
                    .fill_ring
                    .enqueue(&mut self.umem, self.empty, true)
            };
            self.empty = 0;
        }
    }

    /// Packets that were lost because we were too slow.
    pub fn lost(&self) -> u64 {
        self.socket
            .statistics()
            .map_or(0, |s| s.rx_dropped + s.rx_ring_full)
    }
}
