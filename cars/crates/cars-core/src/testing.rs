// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::{DuplexStream, NO_TIMEOUT_MILLIS};

#[derive(Default)]
struct PipeState {
    bytes: VecDeque<u8>,
    writer_closed: bool,
    reader_closed: bool,
}

#[derive(Default)]
struct Pipe {
    state: Mutex<PipeState>,
    changed: Condvar,
}

struct PipeEnd {
    inbound: Arc<Pipe>,
    outbound: Arc<Pipe>,
}

fn broken_pipe(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::BrokenPipe, message.to_owned())
}

impl DuplexStream for PipeEnd {
    fn send(&self, data: &[u8]) -> std::io::Result<()> {
        let mut state = self.outbound.state.lock();
        if state.writer_closed {
            return Err(broken_pipe("stream closed"));
        }
        if state.reader_closed {
            return Err(broken_pipe("peer closed"));
        }
        state.bytes.extend(data);
        self.outbound.changed.notify_all();
        Ok(())
    }

    fn recv(&self, max_bytes: usize, timeout_millis: u64) -> std::io::Result<Option<Vec<u8>>> {
        let deadline = if timeout_millis == NO_TIMEOUT_MILLIS {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(timeout_millis))
        };
        let mut state = self.inbound.state.lock();
        loop {
            if state.reader_closed {
                return Err(broken_pipe("stream closed"));
            }
            if !state.bytes.is_empty() {
                if max_bytes == 0 {
                    return Ok(None);
                }
                let count = max_bytes.min(state.bytes.len());
                return Ok(Some(state.bytes.drain(..count).collect()));
            }
            if state.writer_closed {
                return Ok(Some(Vec::new()));
            }
            match deadline {
                Some(deadline) => {
                    if self.inbound.changed.wait_until(&mut state, deadline).timed_out()
                        && state.bytes.is_empty()
                        && !state.writer_closed
                        && !state.reader_closed
                    {
                        return Ok(None);
                    }
                }
                None => self.inbound.changed.wait(&mut state),
            }
        }
    }

    fn close(&self) {
        {
            let mut outbound = self.outbound.state.lock();
            outbound.writer_closed = true;
            self.outbound.changed.notify_all();
        }
        let mut inbound = self.inbound.state.lock();
        inbound.reader_closed = true;
        self.inbound.changed.notify_all();
    }
}

/// Two connected in-memory streams: bytes sent on one are received on the other. Closing one end makes
/// the other receive end of stream and fail its sends.
pub fn duplex_pair() -> (Arc<dyn DuplexStream>, Arc<dyn DuplexStream>) {
    let a_to_b = Arc::new(Pipe::default());
    let b_to_a = Arc::new(Pipe::default());
    let a = PipeEnd {
        inbound: Arc::clone(&b_to_a),
        outbound: Arc::clone(&a_to_b),
    };
    let b = PipeEnd {
        inbound: a_to_b,
        outbound: b_to_a,
    };
    (Arc::new(a), Arc::new(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn bytes_flow_both_ways_in_order() {
        let (a, b) = duplex_pair();
        a.send(b"hello ").unwrap();
        a.send(b"world").unwrap();
        b.send(b"back").unwrap();
        assert_eq!(b.recv(64, 100).unwrap(), Some(b"hello world".to_vec()));
        assert_eq!(a.recv(2, 100).unwrap(), Some(b"ba".to_vec()));
        assert_eq!(a.recv(64, 100).unwrap(), Some(b"ck".to_vec()));
    }

    #[test]
    fn recv_times_out_with_none() {
        let (a, _b) = duplex_pair();
        let started = Instant::now();
        assert_eq!(a.recv(16, 50).unwrap(), None);
        assert!(started.elapsed() >= Duration::from_millis(45));
        assert_eq!(a.recv(16, 0).unwrap(), None);
    }

    #[test]
    fn a_zero_byte_read_is_never_mistaken_for_end_of_stream() {
        let (a, b) = duplex_pair();
        a.send(b"data").unwrap();
        assert_eq!(b.recv(0, 100).unwrap(), None);
        assert_eq!(b.recv(64, 100).unwrap(), Some(b"data".to_vec()));
    }

    #[test]
    fn peer_close_is_end_of_stream_after_pending_bytes() {
        let (a, b) = duplex_pair();
        a.send(b"last").unwrap();
        a.close();
        assert_eq!(b.recv(64, 100).unwrap(), Some(b"last".to_vec()));
        assert_eq!(b.recv(64, 100).unwrap(), Some(Vec::new()));
        assert!(b.send(b"x").is_err());
        assert!(a.send(b"x").is_err());
    }

    #[test]
    fn close_unblocks_a_pending_recv() {
        let (a, _b) = duplex_pair();
        let reader = Arc::clone(&a);
        let handle = std::thread::spawn(move || reader.recv(16, NO_TIMEOUT_MILLIS));
        std::thread::sleep(Duration::from_millis(50));
        a.close();
        a.close();
        assert!(handle.join().unwrap().is_err());
    }

    #[test]
    fn blocked_recv_wakes_on_send() {
        let (a, b) = duplex_pair();
        let reader = Arc::clone(&b);
        let handle = std::thread::spawn(move || reader.recv(16, 5_000));
        std::thread::sleep(Duration::from_millis(20));
        a.send(b"ping").unwrap();
        assert_eq!(handle.join().unwrap().unwrap(), Some(b"ping".to_vec()));
    }
}
