//! Sends canvas snapshots on QUIC streams, as far as flow control allows.

use quiche::Connection;
use std::sync::Arc;

/// What one connection still needs. A client gets its first snapshot unasked,
/// and another one if it misses deltas that are too old to send again.
#[derive(Default)]
pub struct SnapshotSender {
    wanted: bool,
    current: Option<Transfer>,
    /// Streams used so far.
    streams: u64,
}

struct Transfer {
    stream: u64,
    data: Arc<[u8]>,
    sent: usize,
}

impl SnapshotSender {
    pub fn is_pending(&self) -> bool {
        self.wanted || self.current.is_some()
    }

    /// The client needs a snapshot. Returns whether that is news: a request
    /// is pointless while one is waiting or on its way.
    pub fn want(&mut self) -> bool {
        if self.is_pending() {
            return false;
        }
        self.wanted = true;
        true
    }

    /// Start sending `data`, if a snapshot is wanted.
    pub fn offer(&mut self, data: &Arc<[u8]>) -> bool {
        if !std::mem::take(&mut self.wanted) {
            return false;
        }
        self.current = Some(Transfer {
            // Unidirectional streams of a server are 3, 7, 11, ...
            stream: 4 * self.streams + 3,
            data: data.clone(),
            sent: 0,
        });
        self.streams += 1;
        true
    }

    /// Hand the connection as much as it takes now. Call again after packets
    /// from the client, which may have opened the window.
    #[inline]
    pub fn advance(&mut self, conn: &mut Connection) {
        while let Some(transfer) = &mut self.current {
            let rest = &transfer.data[transfer.sent..];
            match conn.stream_send(transfer.stream, rest, true) {
                Ok(sent) if sent < rest.len() && sent > 0 => transfer.sent += sent,
                Ok(sent) if sent == rest.len() => self.current = None,
                // Out of window, or too many open streams: wait.
                Ok(_) | Err(quiche::Error::Done | quiche::Error::StreamLimit) => return,
                // The client does not want it or is gone.
                Err(_) => self.current = None,
            }
        }
    }
}
