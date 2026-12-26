// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/BlockingDuplexByteStream.kt).

/// A blocking, ordered, full-duplex byte stream. Writes may be split or coalesced arbitrarily.
pub trait DuplexStream: Send + Sync {
    fn send(&self, data: &[u8]) -> std::io::Result<()>;
    /// Ok(None): the timeout passed. Ok(Some(empty)): the peer ended its output.
    fn recv(&self, max_bytes: usize, timeout_millis: u64) -> std::io::Result<Option<Vec<u8>>>;
    /// Idempotent; unblocks a pending recv.
    fn close(&self);
}
