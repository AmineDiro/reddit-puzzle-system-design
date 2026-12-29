# How the server talks to the network card

On this branch the server does not use UDP sockets. It takes packets directly
from the network driver, with **AF_XDP**, and a small **eBPF** program decides
which packets it gets. This page explains both, step by step. You need no
knowledge of eBPF.

The code is in three places:

| File | What it does |
|---|---|
| `xdp-filter/src/main.rs` | the eBPF program: runs in the kernel, for every packet |
| `server/src/nic.rs` | loads that program; receives and sends packets |
| `server/src/packet.rs` | reads and writes the Ethernet, IP and UDP headers |

Contents: [1. Why](#1-why) · [2. The whole picture](#2-the-whole-picture) ·
[3. eBPF](#3-what-ebpf-is) · [4. The filter](#4-our-filter-line-by-line) ·
[5. Loading it](#5-how-the-filter-gets-into-the-kernel) ·
[6. Shared memory](#6-the-shared-memory) · [7. Four rings](#7-the-four-rings) ·
[8. Receiving](#8-the-life-of-a-received-packet) ·
[9. Sending](#9-the-life-of-a-sent-packet) · [10. The loop](#10-the-worker-loop) ·
[11. Copy or not](#11-zero-copy-or-copy) · [12. A real card](#12-on-a-real-card) ·
[13. Results](#13-results) · [14. Limits](#14-limits) · [15. Libraries](#15-the-libraries) ·
[Words](#words)

## 1. Why

With io_uring, a received packet takes this path:

```
network card
  -> driver          takes the packet from the card
  -> sk_buff         Linux allocates a structure to describe the packet
  -> IP code         checks the header, looks up the route, runs the firewall
  -> UDP code        looks up the socket, puts the packet in its queue
  -> io_uring        copies the packet into our buffer, reports it
  -> worker
```

A sent packet takes the same path in the other direction.

On our Xeon machine, one update to one player and the player's ACK cost 52,300
cycles (106,032 players, no send speed limit):

| Part | Cycles |
|---|---|
| Linux: driver, IP, UDP, io_uring | 19,600 |
| System calls | 2,600 |
| QUIC, encryption, our code | 30,100 |

AF_XDP attacks the first two lines, 22,200 cycles together. It does not remove
all of them:

- **Gone:** the IP code, the UDP code, the firewall, the socket lookup and
  io_uring. With zero copy (step 11) also the `sk_buff` and the copy.
- **Still there:** the driver and its interrupts, our filter, and one system
  call for every 32 packets sent.
- **New work for us:** the Ethernet, IP and UDP headers.

## 2. The whole picture

A network card has several **queues**. Each one is an independent list of
packets, so different cores can work without sharing anything. The card picks a
queue from the addresses and ports of a packet. All packets of one player
therefore arrive in the same queue.

```
              kernel                             |        our process
                                                 |
card queue 0 -> driver -> filter -> SOCKETS[0] --|-> socket 0 -> worker 0
card queue 1 -> driver -> filter -> SOCKETS[1] --|-> socket 1 -> worker 1
card queue 2 -> driver -> filter -> SOCKETS[2] --|-> socket 2 -> worker 2
                             |
                             +-- not a game packet: to Linux, as always (SSH, ARP, ...)
```

- The **filter** is our eBPF program. It runs inside the driver.
- **`SOCKETS`** is a table in the kernel: queue number -> socket.
- An **AF_XDP socket** is not a UDP socket. It delivers whole Ethernet frames,
  through memory that the kernel and the process share.

One queue has one socket, and one socket has one worker. This replaces
`SO_REUSEPORT`, which spread the players over the workers before.

## 3. What eBPF is

**eBPF** lets us run a small program inside the kernel, without a kernel module.

1. The program is compiled to **BPF instructions**. This is a simple machine
   language that belongs to no real CPU: eleven 64-bit registers, loads,
   stores, jumps.
2. When we load it, the **verifier** in the kernel checks every path through the
   program. It must end, and it must never read outside of its memory. If the
   verifier cannot prove that, the program is refused.
3. The kernel translates it to machine code of the real CPU. This is called
   **JIT**. After that it runs like other kernel code.
4. It is attached to a **hook**, a place in the kernel that calls such programs.

Our hook is **XDP** (eXpress Data Path). It is the earliest one for received
packets: the driver calls it before Linux has allocated anything for the packet.

An XDP program gets a pointer to the packet and returns a number, which tells the
driver what to do. We use two:

| Returned | Meaning |
|---|---|
| `XDP_PASS` (2) | continue the normal way, into Linux |
| `XDP_REDIRECT` (4) | hand the packet over to somebody else, here one of our sockets |

XDP only sees packets that **arrive**. Packets we send do not go through the
filter.

## 4. Our filter, line by line

The filter answers one question: is this packet for the game? The full source is
`xdp-filter/src/main.rs`, about 70 lines of Rust.

### The table

```rust
#[map]
static SOCKETS: XskMap = XskMap::with_max_entries(64, 0);
```

A **map** is memory in the kernel that eBPF programs and normal processes can both
use. This one has the type **XSKMAP**: each entry is an AF_XDP socket. It has 64
entries, so the server accepts at most 64 workers.

### The entry point

```rust
#[xdp]
pub fn canvas(ctx: XdpContext) -> u32 {
    if is_game_packet(&ctx) != Some(true) {
        return XDP_PASS;
    }
    let queue = unsafe { (*ctx.ctx).rx_queue_index };
    SOCKETS.redirect(queue, XDP_PASS as u64).unwrap_or(XDP_PASS)
}
```

- `ctx` describes the packet: where it starts, where it ends, and the queue it
  came from.
- `redirect` looks up `SOCKETS[queue]`. If there is a socket, it returns
  `XDP_REDIRECT`. If the entry is empty, it returns what we passed as the second
  argument: `XDP_PASS`. So the packet goes to Linux until a worker is ready.

### Reading a byte

```rust
fn read<T: Copy>(ctx: &XdpContext, offset: usize) -> Option<T> {
    let start = ctx.data() + offset;
    if start + size_of::<T>() > ctx.data_end() {
        return None;
    }
    Some(unsafe { (start as *const T).read_unaligned() })
}
```

The `if` is not optional. Without it the verifier refuses the program, because a
packet could be shorter than the place we want to read. If the packet is too
short, `None` travels up to `canvas`, and the packet goes to Linux.

### The questions

`is_game_packet` looks at these bytes:

```
byte  0       6        12     14                                  34       36
      | to    | from   | type | IPv4 header, 20 bytes             | source | destination
      | MAC   | MAC    |      | 45 ..  fragment  protocol  ...    | port   | port
      '------ Ethernet -------'                                   '------- UDP --------
```

| Question | Bytes | Why |
|---|---|---|
| Is there a VLAN tag? | 12-13 are `81 00` | The tag adds 4 bytes, so everything after it moves from 14 to 18. Our rented machines use one. |
| IPv4? | type is `08 00` | We do not support IPv6. |
| Header of 20 bytes? | first byte is `45` | 4 is the version, 5 means 5 x 4 bytes. A longer header would move the ports. |
| UDP? | protocol is 17 | |
| A whole packet? | the fragment field, without the "do not fragment" bit, is 0 | Later fragments have no ports. |
| For us? | destination port is 4433 | |

One "no" is enough, and the packet goes to Linux. That is why SSH still works.

### What the kernel gets

These are real instructions from the compiled filter
(`llvm-objdump -d server/src/xdp-filter.o`):

```
 1:  r3 = *(u32 *)(r1 + 4)        r1 is ctx. r3 = end of the packet
 2:  r2 = *(u32 *)(r1 + 0)        r2 = start of the packet
 3:  r4 = r2
 4:  r4 += 14
 5:  if r4 > r3 goto +60          shorter than an Ethernet header: exit with 2, XDP_PASS
 6:  r4 = *(u8 *)(r2 + 12)        now the verifier allows this read
...
50:  if r2 != 20753 goto +15      the port. 20753 = 0x5111; 4433 = 0x1151, bytes swapped
51:  r2 = *(u32 *)(r1 + 16)       r2 = number of the queue
52:  r1 = 0 ll                    r1 = SOCKETS, filled in when the program is loaded
54:  r3 = 2                       r3 = XDP_PASS, the answer if the entry is empty
55:  call 51                      kernel function 51: bpf_redirect_map
```

Lines 3 to 5 are the `if` from `read`. The port is compared with its bytes
swapped, because the network sends the high byte first and this CPU stores the
low byte first.

The whole filter is 66 instructions without loops. The file has 1,824 bytes. The
verifier walked through 117 instructions, all paths together.

On the laptop the filter took **12.8 ns per packet**: 15,422,787 ns for 1,200,793
packets, almost all of them game packets. The kernel measures this itself with
`sysctl kernel.bpf_stats_enabled=1`. The number includes the table lookup and the
time measurement.

## 5. How the filter gets into the kernel

**Compile.** `docker build -o server/src xdp-filter` produces
`server/src/xdp-filter.o`. It needs the nightly Rust compiler, because the BPF
target is not in the stable one, and `bpf-linker`. The result is in the repository
and `include_bytes_aligned!` puts it into the server program. So you only need to
do this after changing the filter. BPF instructions are the
same for ARM and x86, so there is one file for both. We only ran it on ARM so far.

**Load.** The main thread calls `Filter::load` in `nic.rs`:

1. Give the card as many queues as there are workers.
2. `Ebpf::load` creates the table `SOCKETS` in the kernel and writes its address
   into the program (instruction 52 above).
3. `program.load()` hands the instructions to the kernel. The verifier runs here.
4. `program.attach(...)` attaches it to the card. From now on it sees every packet,
   but the table is empty, so everything goes to Linux.

**Enter the sockets.** Each worker thread pins itself to its core and calls
`Nic::open`. This creates its socket, and writes it into `SOCKETS`. The table has a
number in the kernel, `sockets_id`. With it each worker opens its own handle to the
table. The workers share no Rust object that changes, so there is no lock.

The worker does this itself and not the main thread, because Linux takes memory
close to the core that asks for it. That matters on machines with two CPUs.

**Remove.** Nothing to do. The attachment belongs to a file descriptor of the
server. When the process ends, also with `kill -9`, Linux closes it and removes the
filter. We tested that. It needs Linux 5.9 or newer; on older ones the library
uses another way to attach, and the filter could stay.

## 6. The shared memory

Each worker has one block of memory that it shares with the kernel, called
**UMEM**. It is divided into **frames** of 2 KB. One frame holds one packet.

```
        frame 0   frame 1   frame 2                                     frame 8191
UMEM   | 2 KB    | 2 KB    | 2 KB    | ...                             | 2 KB    |    16 MB

one    | 256 bytes, reserved for the kernel | packet, up to 1,792 bytes          |
frame
```

`NIC_FRAMES` is 4,096. There are twice as many: 4,096 for receiving and 4,096 for
sending. Packets never move from one frame to another. The worker and the kernel
only tell each other **which frame** is whose turn.

A frame does not belong to one half for ever: all free frames are in one list. Two
counters in `Nic` keep the halves apart:

- `sending`: frames taken for sending that are not free again. At 4,096,
  `frame()` returns `None`, and the players who are left wait until packets are
  out.
- `empty`: received frames that we have read. We give exactly this many back to
  the kernel, so it always has its 4,096.

So sending can never take the memory away that receiving needs.

## 7. The four rings

The two sides tell each other about frames with four **rings**. A ring is an array
in shared memory with two counters: how many entries were written, and how many
were read. One side only writes, the other only reads. So a ring needs no lock and
no system call.

| Ring | Written by | Read by | An entry says | In `nic.rs` |
|---|---|---|---|---|
| **Fill** | us | kernel | this frame is empty, put a packet into it | `refill` |
| **RX** | kernel | us | this frame has a packet of this length | `receive` |
| **TX** | us | kernel | send this frame, it has this length | `flush` |
| **Completion** | kernel | us | this frame is sent, you can use it again | `flush` |

Frames go around in two circles:

```
receiving:   we --- fill ---> kernel, card writes a packet --- RX ---> we read it --+
              ^                                                                     |
              +---------------------------------------------------------------------+

sending:     we write a packet --- TX ---> card sends it --- completion ---> free --+
              ^                                                                     |
              +---------------------------------------------------------------------+
```

Each ring has 4,096 places. That is as many as there can be frames in it, so the
fill, TX and completion rings never overflow.

## 8. The life of a received packet

A player's ACK arrives:

1. The card picks a queue and writes the packet into memory. With zero copy this is
   already one of our frames.
2. The card raises an interrupt. The driver looks at its new packets, many at once.
3. For each one it runs the filter. The filter returns `XDP_REDIRECT`.
4. The kernel writes an entry into the RX ring of the socket.
5. The worker comes around and calls `nic.receive()`. It reads all new entries. No
   system call.
6. `packet::parse` splits the frame. It returns the QUIC packet, the player's
   address, our address and the `Link`, explained below.
7. `handle_incoming` gives the QUIC packet to quiche, which decrypts it in place.
8. `nic.done()` marks the frame as empty. `nic.refill()` puts it back into the
   fill ring.

`parse` does not check the checksums of IP and UDP. QUIC encrypts every packet with
a 16-byte check value, so quiche refuses a packet with a wrong bit anyway.

**If we are too slow,** the kernel runs out of empty frames and drops packets. This
happened in our first version. A worker sent an update to 6,000 close players, and
they all answered before it was done. 6,000 ACKs do not fit into 4,096 frames: a test
run lost 700,000 packets. Now a worker sends to at most 256 players
(`WORKER_SEND_AT_ONCE`) before it receives again, and loses none.

## 9. The life of a sent packet

A new update goes to a player:

1. `send_packets` takes a free frame with `nic.frame()`.
2. quiche writes the encrypted packet directly into the frame, but not at its start:
   it leaves room for the headers.
3. `packet::write_headers` fills that room:

```
| Ethernet, 14 or 18 bytes | IPv4, 20 bytes | UDP, 8 bytes | QUIC packet, from quiche |
  from the player's Link     addresses, length and checksums, from write_headers
```

4. `nic.send()` puts the frame into the list `unsent`.
5. After 32 packets, or at the end of the round, `nic.flush()` writes them all into
   the TX ring.
6. Then it calls `sendto` with no data. This is the **kick**: it tells the kernel to
   look at the TX ring. It is the only system call for sending.
7. The card sends the packets. Their frames appear in the completion ring, and the
   next `flush` makes them free.

**Where the Ethernet addresses come from.** Normally Linux finds the MAC address of
the next machine with ARP. We do not need that. The player's own packet already
came from the right neighbour. `parse` takes its Ethernet header, swaps the two MAC
addresses and stores the result as `Link` in the player's `Session`. A VLAN tag stays
in it. Every packet from the player refreshes it.

**The checksums.** Linux often lets the card calculate the UDP checksum. Here
`write_headers` does it. It adds up all bytes of the packet, two at a time.

## 10. The worker loop

This is `WorkerCore::run` in `worker.rs`, shortened:

```rust
loop {
    let late = self.handle_broadcast(&mut nic, now); // send the update to the next players
    let received = self.receive(&mut nic);  // step 8, for all new packets
    self.flush_outgoing(&mut nic);          // answers, for example to new players
    nic.flush();
    self.maintain_connections(...);         // timers, every 20 ms
    if received < WORKER_WAIT_FOR && !late { // 32
        std::thread::sleep(WORKER_MAX_WAIT); // 1 ms
    }
}
```

**Why sleep and not wait for a packet?** The ACKs of distant players arrive one by
one. If each woke the worker, each would cost a system call and a switch between
threads. In an earlier version this raised the system calls from 4,000 to 11,600 cycles
per update. The io_uring server now waits for 32 packets or 1 ms for the same reason.
Here the driver fills the RX ring without us. We just look again after 1 ms and find
all packets of that time. A packet can wait up to 1 ms longer. If 32 or more packets
arrived, the worker does not sleep.

**Why not send an update to everybody at once?** All workers get it at the same moment.
If each sends as fast as it can, the network gets the traffic of 100 ms in
a much shorter time, its queues can overflow, and packets are lost. So `handle_broadcast` spreads
one update over 80 of the 100 ms. It is called about once per millisecond and
computes how many players should have the update by now:

```
due = players of this worker x time since the start / 80 ms
```

It sends to the players between the last one it served and `due`, then returns. With
2,300 players this is about 29 per millisecond. If the worker falls behind, `due` jumps
ahead; then it does not sleep until it has caught up. The other 20 ms are a reserve. The
price: a player gets an update up to 80 ms later, 40 ms on average.

**Why a kick after 32 packets?** Without zero copy, Linux sends at most 32 packets per
kick.

## 11. Zero copy or copy

Two things depend on the driver. The kernel picks the best it can do.

**Where the filter runs**

| Mode | Where | When |
|---|---|---|
| native | in the driver, before an `sk_buff` exists | the driver supports XDP |
| generic | later, in the network code of Linux | all other drivers. Works, but saves little |

**Who writes our frames**

| Mode | Receiving | Sending |
|---|---|---|
| zero copy | the card writes directly into our frames | the card reads directly from them |
| copy | Linux copies each packet into a frame | Linux copies it into an `sk_buff` and sends that |

At the start the server prints which one it got:

```
Zero copy: false
```

- **On the laptop** we use a virtual cable (`veth`) between two network namespaces.
  The filter runs in native mode, but every packet is copied.
- **On our Xeon machines** the driver is `ixgbe`. It has code for native mode and zero
  copy, and our X540 cards print `Zero copy: true`.

## 12. On a real card

Tested on two machines with Intel X540 cards and Linux 6.8 (driver `ixgbe`).

**The problem.** Each worker needs its own queue, and each queue needs players. But
the Intel cards 82599 and X540 spread packets over **at most 16 queues**
(`IXGBE_MAX_RSS_INDICES` in the driver). With 46 workers, 30 would have no players.
The X550 can use 63.

This was no problem before: Linux could give a packet from any queue to any UDP
socket. An AF_XDP socket only gets packets from its own queue.

**The solution.** These cards also have fixed rules, **Flow Director**: "packets like
this go to queue N". A rule may look at only some bits of a port. We use the lowest 10
bits of the player's port. That gives 1,024 rules:

```
player's port, lowest 10 bits    queue
0                                0
1                                1
...
45                               45
46                               0
...
1023                             11
```

Each of the 46 queues gets 22 or 23 rules. Players have more or less random ports, so
the workers get about the same number of players.

**The order matters.** The driver deletes all these rules when an XDP program is
loaded, so they must be added after the server has started. Loading also restarts the
link, for 6 to 10 seconds, and creates new interrupts.

**Two more settings.**

- `lro off`: the card must not merge packets. The driver refuses XDP otherwise.
- `rxvlan off`: the card must not remove the VLAN tag. We need it in the frame,
  because we copy it into our answers.

**How to start.** `xdp.sh` changes the settings of the card. `ready.sh` waits for the
link, adds the rules, and lets each core handle the interrupts of its own worker's
queue:

```bash
sudo bash terraform/xdp.sh eno1 46
sudo ./server --interface eno1 --workers 46 > server.log 2>&1 &
sudo bash bench/xdp/ready.sh eno1 PRIVATE_IP_OF_THE_OTHER_MACHINE
```

`bench/remote.py --interface eno1` does all of it.

**The older 82599 card** needs frames of 4 KB: `FrameSize::FourK` in `server/src/nic.rs`.
It cuts the space in our 2 KB frames down to 1 KB. Then small packets arrive, but no QUIC
handshake does, and no player can connect. Tested on two machines: with 4 KB it works,
with zero copy.

**Two ports joined together (`bond0`):** switch one of them off and use the other, on
both machines (`ip link set enp2s0f1 down`).

Use the real card, `eno1`, also if the addresses belong to a VLAN on top of it, such
as `eno1.1444`. The numbers of queues and workers must be the same.

## 13. Results

### On real machines

Two machines, each with 2 Intel E5-2670 v3 (24 cores, 2.3 GHz) and an X540 card, zero
copy. 46 workers, players 2 to 100 ms away, one paint per player every 5 minutes. One
run each.

| 106,032 players | io_uring | AF_XDP | AF_XDP + prefetch |
|---|---|---|---|
| CPU cores used by the workers | 29.7 | 13.0 | **12.2** |
| Busiest worker | 87% | 32% | **31%** |
| Cycles per update, with its ACK | 62,500 | 27,200 | **25,400** |
| 99% of paints visible within | 300 ms | 300 ms | 300 ms |

**Prefetch:** the worker knows which player is next, and starts to load that player's
data while it still works on the one before (`server/src/hot_lines.rs`).

| Players | Busiest worker | Busiest thread of the load generator | |
|---|---|---|---|
| 130,416 | 37% | 83% | all fine |
| **140,208** | **39%** | **93%** | all fine, but the load generator is almost full |
| 149,652 | 72% | 40% | too much for the network: 4 of 9.7 Gbit/s arrived |

So we have not reached the limit of the server yet.

The card may interrupt each core at most 2,000 times per second (`coalesce500`).

### How far does a 4-core server go?

One E5-1620 v4 (4 cores, 8 threads, 82599 card, zero copy) with 1 master and 7 workers:
all threads are in use. Two more of these machines play the players, 2 to 100 ms away,
one paint per player every 5 minutes. `coalesce500`, 4 KB frames.

| Players | 50% / 99% of paints visible within | Up to date | Packets per player and second | Sent | |
|---|---|---|---|---|---|
| **79,872** | 200 / **300 ms** | 100% | 10.0 | 0.9 Gbit/s | full speed, 3 runs |
| 99,840 | 300 / 500 ms | 100% | 8.0 | 1.3 Gbit/s | later, nothing lost |
| **150,000** | 300 / **500 ms** | 100% | 5.0 | 2.6 Gbit/s | later, nothing lost |
| 200,016 | 500 / 750 ms | 100% | 3.5 | 4.4 Gbit/s | slow, but works |
| 249,984 | 750 / 1,500 ms | 89% | 4.4 | 7.9 Gbit/s | too much |
| 300,000 | 5,000 / 10,000 ms | 74% | 4.1 | 9.3 Gbit/s | broken |

One run each, except the first. With 82,368 players, 99% already took 500 ms, and the
card dropped 18,810 packets.

**Above 80,000 players the CPU is full.** A worker then comes back to a player only
after the next update is there, and quiche puts both into one packet. That is cheaper
than two packets, so the server keeps up, but paints are visible later. Up to 150,000,
each player still gets all 10 updates per second.

**After that the network gets full.** More players paint more, and everybody gets every
paint: twice the players is almost four times the traffic.

One of these machines can play about 60,000 players, after three changes: start Linux
with `mitigations=off`, use jemalloc, and compile with `lto=fat` and
`codegen-units=1`. The server keeps its protections.

### Fewer questions to quiche

After the runs above, we found that the server called `conn.send()` three times per
update: once for the packet, once to hear "nothing more", and once more after the ACK.
Each call goes through the whole connection. Now it asks only when there can be
something to send (`Session::is_idle`).

On two small Xeon machines (E5-1620 v4, 4 cores, 82599 card, zero copy) with 6 workers.
Two runs each, the averages are shown. All players had the newest canvas, and 99% of
paints were visible within 300 ms:

| Players | | Before | Now | |
|---|---|---|---|---|
| 13,824 | CPU cores used by the workers | 0.85 | 0.75 | **11% less** |
| | Cycles per update, with its ACK | 20,870 | 18,550 | 11% less |
| 41,472 | CPU cores used by the workers | 3.18 | 2.76 | **13% less** |
| | Cycles per update, with its ACK | 26,250 | 22,690 | 14% less |

With 48,384 players the load generator was full (96%). The server was at 64%.

After this change the server reads less of a session when an ACK arrives, 43 cache lines
instead of 58, so we recorded the prefetch list again. With 48,384 players and 7 workers,
two runs each:

| | Old list | New list | |
|---|---|---|---|
| Cycles per update, with its ACK | 23,780 | 23,060 | **3% less** |
| Cache misses per update | 229 | 215 | **6% less** |

| Laptop, 12,000 distant players, 2 workers | Before | Now |
|---|---|---|
| CPU cores used by the workers | 0.418 and 0.417 | 0.342 and 0.344 (**18% less**) |
| Instructions per update, with its ACK | 17,200 | 12,800 |
| Cache lines from RAM per update (simulated) | 195 | 167 |

### On the laptop

On the laptop: 12,000 players, 2 workers, copy mode. Each
version ran twice, in turns.

| Players | io_uring | AF_XDP | Difference |
|---|---|---|---|
| 2 to 100 ms away: CPU cores used by the workers | 0.513 and 0.526 | 0.421 and 0.422 | **19% less** |
| 2 to 100 ms away: CPU time per sent packet | 4.29 and 4.37 µs | 3.51 and 3.51 µs | **19% less** |
| close, all answer at once: CPU cores used by the workers | 0.545 and 0.551 | 0.391 and 0.400 | **28% less** |
| close, all answer at once: CPU time per sent packet | 4.63 and 5.01 µs | 3.33 and 3.40 µs | **30% less** |

All players had the newest canvas, and no packet was lost.

These runs sent an update to everybody at once. A later test compares that with
spreading it (step 10). The laptop ran on battery and was slower, so compare these
numbers only with each other. "Busiest" is the highest speed within 5 ms.

| Players | | At once | Spread |
|---|---|---|---|
| 2 to 100 ms away, 2 runs | packets/s at the busiest | 732,000 and 753,000 | **167,000 and 167,000** |
| | CPU cores used by the workers | 0.589 and 0.584 | 0.546 and 0.547 |
| | 50% / 99% of paints visible within | 125 / 300 ms | 150 / 300 ms |
| close, 1 run | packets/s at the busiest | 513,000 | **174,000** |
| | CPU cores used by the workers | 0.536 | 0.448 |
| | 50% / 99% of paints visible within | 75 / 125 ms | 100 / 200 ms |

The average is 120,000 packets/s. The load generator counts the delays in steps, so
they are upper bounds. No packet was lost in any run: the virtual cable has no slow
switch behind it. So this shows smaller bursts, not fewer losses.

What this does not show:

- It counts the worker threads only, not the work Linux does elsewhere for the
  packets.
- The laptop has an ARM CPU and a virtual cable. The Xeon can behave differently.
- There is no zero copy here.

To repeat it, with Docker:

```bash
sh bench/xdp/compare.sh terraform af-xdp
```

## 14. Limits

- **IPv4 only**, without IP options and without fragments. Such packets go to Linux,
  where nobody listens.
- **Needs root**, to load the filter and to change the queues.
- **The number of queues changes for the whole card,** not only for the game.
- **One worker per queue,** and at most 64.
- **`tcpdump` and `iptables` do not see game packets any more.** They sit behind the
  filter. A firewall rule for port 4433 has no effect.
- **The send buffer of Linux is gone.** We have 4,096 frames per worker. When they are
  used up, the rest of the players waits for the next round.
- **The send speed limit of Linux (`tx_maxrate`) has no effect here,** according to the
  driver source: it belongs to the normal send queues of the card, and AF_XDP uses others
  in `ixgbe`. The worker spreads updates itself (step 10), but not the full canvas for
  new players. Those are only limited to 2 MB per worker and update.
- **The Docker setups do not fit.** A Docker network gives a container one queue, so
  only one worker would get players. `bench/harness.py` does not work on this branch
  either. Use `bench/xdp/compare.sh`.

## 15. The libraries

Everything is Rust, no C.

| Library | We use it for |
|---|---|
| [`aya`](https://aya-rs.dev) | loading and attaching the filter, the table |
| `aya-ebpf` | writing the filter |
| `xdp` 0.8 | the socket, the shared memory and the rings |

What we did not take for the sockets:

| Library | Why not |
|---|---|
| `xsk-rs` | needs the C library libxdp |
| `xdpilone` | also pure Rust, but its licence (EUPL-1.2) has more conditions than MIT or Apache |

More to read: [AF_XDP in the kernel documentation](https://docs.kernel.org/networking/af_xdp.html),
[the Aya book](https://aya-rs.dev/book/).

## Words

| Word | Meaning |
|---|---|
| eBPF | a way to run small, checked programs in the kernel |
| XDP | the place in the driver where such a program sees each arriving packet |
| AF_XDP | the kind of socket that gets whole frames from there |
| verifier | the part of the kernel that checks a program before it may run |
| map | a table in the kernel, shared by eBPF programs and processes |
| XSKMAP | a map whose entries are AF_XDP sockets |
| UMEM | the memory a socket shares with the kernel |
| frame | 2 KB of it, for one packet |
| ring | a list in shared memory, written by one side and read by the other |
| kick | an empty `sendto` that tells the kernel to look at the TX ring |
| queue | one of several independent packet lists in the card |
| RSS | how a card spreads packets over its queues by itself |
| Flow Director | fixed rules in Intel cards: which packets go to which queue |
