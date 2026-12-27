//! Runs in the network driver for every packet that arrives: game packets go
//! straight to the worker that owns the queue, everything else goes to Linux.
#![no_std]
#![no_main]

use aya_ebpf::bindings::xdp_action::XDP_PASS;
use aya_ebpf::macros::{map, xdp};
use aya_ebpf::maps::XskMap;
use aya_ebpf::programs::XdpContext;

const SERVER_PORT: u16 = 4433;

/// The AF_XDP socket of each queue, filled by the server.
#[map]
static SOCKETS: XskMap = XskMap::with_max_entries(64, 0);

#[xdp]
pub fn canvas(ctx: XdpContext) -> u32 {
    if is_game_packet(&ctx) != Some(true) {
        return XDP_PASS;
    }
    let queue = unsafe { (*ctx.ctx).rx_queue_index };
    // Without a socket for this queue, the packet goes to Linux.
    SOCKETS.redirect(queue, XDP_PASS as u64).unwrap_or(XDP_PASS)
}

/// UDP over plain IPv4 to our port, with or without a VLAN tag.
#[inline(always)]
fn is_game_packet(ctx: &XdpContext) -> Option<bool> {
    let mut ip = 14;
    let mut protocol: [u8; 2] = read(ctx, 12)?;
    if protocol == [0x81, 0x00] {
        protocol = read(ctx, 16)?;
        ip = 18;
    }
    // 0x45: IPv4 with a header of 20 bytes.
    if protocol != [0x08, 0x00] || read::<u8>(ctx, ip)? != 0x45 || read::<u8>(ctx, ip + 9)? != 17 {
        return Some(false);
    }
    let fragment = u16::from_be_bytes(read(ctx, ip + 6)?) & 0x3fff;
    let port = u16::from_be_bytes(read(ctx, ip + 22)?);
    Some(fragment == 0 && port == SERVER_PORT)
}

/// The kernel refuses programs that read without checking the end first.
#[inline(always)]
fn read<T: Copy>(ctx: &XdpContext, offset: usize) -> Option<T> {
    let start = ctx.data() + offset;
    if start + size_of::<T>() > ctx.data_end() {
        return None;
    }
    Some(unsafe { (start as *const T).read_unaligned() })
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[unsafe(link_section = "license")]
#[unsafe(no_mangle)]
static LICENSE: [u8; 13] = *b"Dual MIT/GPL\0";
