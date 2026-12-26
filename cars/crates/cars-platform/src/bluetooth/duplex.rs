// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/BluetoothRfcommDuplexStream.kt) and ChairPlay (io/github/numberonebot/chairplay/bluetooth/RfcommStreams.kt).

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use cars_core::time::nano_time;
use cars_core::{Diag, DuplexStream};
use parking_lot::{Condvar, Mutex};

use super::RfcommLink;

const READ_CHUNK_BYTES: usize = 8_192;
const MAX_PENDING_BYTES: usize = 65_536;
const CLOSE_JOIN_MILLIS: u64 = 1_000;
const NANOS_PER_MILLISECOND: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    ReadFailed,
    WriteFailed,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Operation::Read => "READ",
            Operation::Write => "WRITE",
        }
    }
}

impl Reason {
    fn name(self) -> &'static str {
        match self {
            Reason::ReadFailed => "READ_FAILED",
            Reason::WriteFailed => "WRITE_FAILED",
        }
    }
}

/// A classified RFCOMM transport failure. It travels inside an `io::Error`; [`stream_error`] recovers it.
#[derive(Clone, Debug)]
pub struct BluetoothRfcommStreamError {
    pub operation: Operation,
    pub reason: Reason,
    cause: Option<Arc<io::Error>>,
}

impl BluetoothRfcommStreamError {
    fn new(operation: Operation, reason: Reason, cause: io::Error) -> Self {
        Self {
            operation,
            reason,
            cause: Some(Arc::new(cause)),
        }
    }

    pub fn cause(&self) -> Option<&io::Error> {
        self.cause.as_deref()
    }
}

impl fmt::Display for BluetoothRfcommStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Bluetooth RFCOMM {} failed: {}",
            self.operation.name().to_lowercase(),
            self.reason.name().to_lowercase()
        )
    }
}

impl std::error::Error for BluetoothRfcommStreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
            .as_deref()
            .map(|cause| cause as &(dyn std::error::Error + 'static))
    }
}

pub fn stream_error(error: &io::Error) -> Option<&BluetoothRfcommStreamError> {
    error.get_ref()?.downcast_ref::<BluetoothRfcommStreamError>()
}

fn to_io_error(error: &BluetoothRfcommStreamError) -> io::Error {
    let kind = error.cause().map_or(io::ErrorKind::Other, io::Error::kind);
    io::Error::new(kind, error.clone())
}

fn closed_error() -> io::Error {
    io::Error::other("Bluetooth RFCOMM stream is closed")
}

fn error_class(error: &(dyn std::error::Error + 'static)) -> String {
    match error.downcast_ref::<io::Error>() {
        Some(io_error) => format!("{:?}", io_error.kind()),
        None => "Error".to_string(),
    }
}

/// DiPlay's iAP2 byte stream over this link; closing the stream closes the link, once.
pub fn to_duplex_stream(link: Box<dyn RfcommLink>, on_diagnostic: Diag) -> io::Result<Arc<dyn DuplexStream>> {
    Ok(Arc::new(BluetoothRfcommDuplexStream::new(link, on_diagnostic)?))
}

#[derive(Default)]
struct State {
    pending: VecDeque<Vec<u8>>,
    pending_bytes: usize,
    peer_ended: bool,
    closed: bool,
    socket_close_started: bool,
    failure: Option<BluetoothRfcommStreamError>,
    received_bytes: u64,
    reader_exited: bool,
}

struct Inner {
    link: Arc<dyn RfcommLink>,
    on_diagnostic: Diag,
    state: Mutex<State>,
    changed: Condvar,
    send_lock: Mutex<()>,
    read_calls: AtomicU64,
}

/// A bounded [`DuplexStream`] over an already-open RFCOMM link.
///
/// The link's read has no per-call timeout, so one reader thread performs the blocking reads.
/// [`close`](DuplexStream::close) closes the owned link, which unblocks that reader.
pub struct BluetoothRfcommDuplexStream {
    inner: Arc<Inner>,
    reader: Mutex<Option<JoinHandle<()>>>,
}

struct ReaderExit<'a>(&'a Inner);

impl Drop for ReaderExit<'_> {
    fn drop(&mut self) {
        self.0.state.lock().reader_exited = true;
        self.0.changed.notify_all();
    }
}

impl BluetoothRfcommDuplexStream {
    pub fn new(link: Box<dyn RfcommLink>, on_diagnostic: Diag) -> io::Result<Self> {
        let inner = Arc::new(Inner {
            link: Arc::from(link),
            on_diagnostic,
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            send_lock: Mutex::new(()),
            read_calls: AtomicU64::new(0),
        });
        inner.report("Bluetooth RFCOMM streams ready input=true output=true");
        let reader_inner = inner.clone();
        let reader = std::thread::Builder::new()
            .name("xcertplay-bluetooth-rfcomm-reader".to_string())
            .spawn(move || reader_inner.read_loop());
        match reader {
            Ok(handle) => Ok(Self {
                inner,
                reader: Mutex::new(Some(handle)),
            }),
            Err(error) => {
                inner.close_socket_once();
                Err(error)
            }
        }
    }

    /// Bytes the peer has delivered so far; zero for as long as nothing answers.
    pub fn bytes_received(&self) -> u64 {
        self.inner.state.lock().received_bytes
    }

    /// Closes the owned link and waits briefly for the reader to leave its blocking read.
    pub fn close_checked(&self) -> io::Result<()> {
        {
            let mut state = self.inner.state.lock();
            if state.closed {
                return Ok(());
            }
            state.closed = true;
            self.inner.changed.notify_all();
        }

        self.inner.close_socket_once();
        let Some(handle) = self.reader.lock().take() else {
            return Ok(());
        };
        if handle.thread().id() == std::thread::current().id() {
            return Ok(());
        }
        let deadline = nano_time().saturating_add(CLOSE_JOIN_MILLIS * NANOS_PER_MILLISECOND);
        let mut state = self.inner.state.lock();
        while !state.reader_exited {
            let remaining = deadline.saturating_sub(nano_time());
            if remaining == 0 {
                return Err(io::Error::other("Bluetooth RFCOMM reader did not stop after close"));
            }
            self.inner.changed.wait_for(&mut state, Duration::from_nanos(remaining));
        }
        drop(state);
        let _ = handle.join();
        Ok(())
    }
}

impl Drop for BluetoothRfcommDuplexStream {
    fn drop(&mut self) {
        let _ = self.close_checked();
    }
}

impl DuplexStream for BluetoothRfcommDuplexStream {
    fn send(&self, data: &[u8]) -> io::Result<()> {
        let inner = &self.inner;
        let _send = inner.send_lock.lock();
        {
            let state = inner.state.lock();
            if let Some(failure) = &state.failure {
                return Err(to_io_error(failure));
            }
            if state.closed {
                return Err(closed_error());
            }
        }
        inner.link.write_all(data).map_err(|error| {
            inner.fail(BluetoothRfcommStreamError::new(
                Operation::Write,
                Reason::WriteFailed,
                error,
            ))
        })
    }

    fn recv(&self, max_bytes: usize, timeout_millis: u64) -> io::Result<Option<Vec<u8>>> {
        if max_bytes == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "maxBytes must be positive"));
        }

        let now = nano_time();
        let deadline = now.saturating_add(timeout_millis.saturating_mul(NANOS_PER_MILLISECOND));
        let mut state = self.inner.state.lock();
        loop {
            if let Some(chunk) = self.inner.take_pending(&mut state, max_bytes) {
                return Ok(Some(chunk));
            }
            if let Some(failure) = &state.failure {
                return Err(to_io_error(failure));
            }
            if state.peer_ended || state.closed {
                return Ok(Some(Vec::new()));
            }

            let remaining = deadline.saturating_sub(nano_time());
            if remaining == 0 {
                return Ok(None);
            }
            self.inner.changed.wait_for(&mut state, Duration::from_nanos(remaining));
        }
    }

    fn close(&self) {
        if let Err(error) = self.close_checked() {
            tracing::warn!("{error}");
        }
    }
}

impl Inner {
    fn read_loop(&self) {
        let _exit = ReaderExit(self);
        if let Some(failure) = self.read_until_end() {
            self.report_read_terminal("FAILED");
            self.fail(failure);
        }
        self.close_socket_once();
    }

    fn read_until_end(&self) -> Option<BluetoothRfcommStreamError> {
        loop {
            let read_size = {
                let mut state = self.state.lock();
                while !state.closed && state.failure.is_none() && state.pending_bytes >= MAX_PENDING_BYTES {
                    self.changed.wait(&mut state);
                }
                if state.closed || state.failure.is_some() {
                    return None;
                }
                READ_CHUNK_BYTES.min(MAX_PENDING_BYTES - state.pending_bytes)
            };

            let mut buffer = vec![0u8; read_size];
            self.read_calls.fetch_add(1, Ordering::Relaxed);
            let result = catch_unwind(AssertUnwindSafe(|| self.link.read(&mut buffer)))
                .unwrap_or_else(|_| Err(io::Error::other("RFCOMM link read panicked")));
            match result {
                Ok(0) => {
                    if !self.is_stopping() {
                        self.report_read_terminal("ENDED");
                    }
                    self.state.lock().peer_ended = true;
                    self.changed.notify_all();
                    return None;
                }
                Ok(count) => {
                    let mut state = self.state.lock();
                    if state.closed {
                        return None;
                    }
                    let count = count.min(buffer.len());
                    // Right-size short reads: a truncated Vec keeps its whole allocation, which
                    // would let tiny frames defeat MAX_PENDING_BYTES.
                    let chunk = if count < buffer.len() {
                        buffer[..count].to_vec()
                    } else {
                        buffer
                    };
                    state.received_bytes += count as u64;
                    state.pending.push_back(chunk);
                    state.pending_bytes += count;
                    self.changed.notify_all();
                }
                Err(error) => {
                    return if self.is_stopping() {
                        None
                    } else {
                        Some(BluetoothRfcommStreamError::new(
                            Operation::Read,
                            Reason::ReadFailed,
                            error,
                        ))
                    };
                }
            }
        }
    }

    fn take_pending(&self, state: &mut State, max_bytes: usize) -> Option<Vec<u8>> {
        let mut chunk = state.pending.pop_front()?;
        state.pending_bytes -= chunk.len();
        if chunk.len() <= max_bytes {
            self.changed.notify_all();
            return Some(chunk);
        }

        let tail = chunk.split_off(max_bytes);
        state.pending_bytes += tail.len();
        state.pending.push_front(tail);
        self.changed.notify_all();
        Some(chunk)
    }

    fn fail(&self, error: BluetoothRfcommStreamError) -> io::Error {
        {
            let mut state = self.state.lock();
            if let Some(failure) = &state.failure {
                return to_io_error(failure);
            }
            // Closing a link intentionally unblocks both read and write. Such a write
            // error during bootstrap handoff is cancellation, not a new transport failure.
            if state.closed {
                return closed_error();
            }
            state.failure = Some(error.clone());
            self.changed.notify_all();
        }
        self.report_failure(&error);
        self.close_socket_once();
        to_io_error(&error)
    }

    fn report_failure(&self, error: &BluetoothRfcommStreamError) {
        let cause = error.cause();
        let cause_class = cause.map_or_else(|| "none".to_string(), |cause| format!("{:?}", cause.kind()));
        let nested_class = cause
            .and_then(std::error::Error::source)
            .map_or_else(|| "none".to_string(), error_class);
        self.report(&format!(
            "Bluetooth RFCOMM stream result=FAILED operation={} reason={} failureClass=BluetoothRfcommStreamException \
             causeClass={cause_class} nestedCauseClass={nested_class}",
            error.operation.name(),
            error.reason.name(),
        ));
    }

    fn report_read_terminal(&self, result: &str) {
        let received_bytes = self.state.lock().received_bytes;
        self.report(&format!(
            "Bluetooth RFCOMM reader result={result} beforeFirstByte={} readCalls={} receivedBytes={received_bytes}",
            received_bytes == 0,
            self.read_calls.load(Ordering::Relaxed),
        ));
    }

    fn report(&self, message: &str) {
        let _ = catch_unwind(AssertUnwindSafe(|| (self.on_diagnostic)(message)));
    }

    fn close_socket_once(&self) {
        {
            let mut state = self.state.lock();
            if state.socket_close_started {
                return;
            }
            state.socket_close_started = true;
        }
        self.link.close();
    }

    fn is_stopping(&self) -> bool {
        let state = self.state.lock();
        state.closed || state.failure.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct Gate {
        set: Mutex<bool>,
        changed: Condvar,
    }

    impl Gate {
        fn set(&self) {
            *self.set.lock() = true;
            self.changed.notify_all();
        }

        fn is_set(&self) -> bool {
            *self.set.lock()
        }

        fn wait(&self, timeout: Duration) -> bool {
            let deadline = std::time::Instant::now() + timeout;
            let mut set = self.set.lock();
            while !*set {
                if self.changed.wait_until(&mut set, deadline).timed_out() {
                    return *set;
                }
            }
            true
        }
    }

    enum Tail {
        Eof,
        Block,
        Stuck,
        Panic,
        Fail(io::ErrorKind, &'static str),
    }

    enum WriteMode {
        Record,
        Fail(io::ErrorKind, &'static str),
        Block,
    }

    struct FakeLink {
        payload: Mutex<(Vec<u8>, usize)>,
        tail: Tail,
        write_mode: WriteMode,
        read_calls: AtomicUsize,
        read_limit: AtomicUsize,
        closes: AtomicUsize,
        read_entered: Gate,
        release: Gate,
        write_entered: Gate,
        ninth_read: Gate,
        closed: Gate,
        written: Mutex<Vec<u8>>,
    }

    impl FakeLink {
        fn new(payload: &[u8], tail: Tail, write_mode: WriteMode) -> Arc<Self> {
            Arc::new(Self {
                payload: Mutex::new((payload.to_vec(), 0)),
                tail,
                write_mode,
                read_calls: AtomicUsize::new(0),
                read_limit: AtomicUsize::new(usize::MAX),
                closes: AtomicUsize::new(0),
                read_entered: Gate::default(),
                release: Gate::default(),
                write_entered: Gate::default(),
                ninth_read: Gate::default(),
                closed: Gate::default(),
                written: Mutex::new(Vec::new()),
            })
        }

        fn silent() -> Arc<Self> {
            Self::new(&[], Tail::Block, WriteMode::Record)
        }
    }

    struct SharedLink(Arc<FakeLink>);

    impl RfcommLink for SharedLink {
        fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
            let link = &self.0;
            let calls = link.read_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if calls == 9 {
                link.ninth_read.set();
            }
            link.read_entered.set();
            {
                let mut payload = link.payload.lock();
                let (data, position) = &mut *payload;
                if *position < data.len() {
                    let count = buf
                        .len()
                        .min(data.len() - *position)
                        .min(link.read_limit.load(Ordering::SeqCst));
                    buf[..count].copy_from_slice(&data[*position..*position + count]);
                    *position += count;
                    return Ok(count);
                }
            }
            match &link.tail {
                Tail::Eof => Ok(0),
                Tail::Fail(kind, message) => Err(io::Error::new(*kind, *message)),
                Tail::Block => {
                    link.closed.wait(Duration::from_secs(30));
                    Err(io::Error::other("closed by owner"))
                }
                Tail::Stuck => {
                    link.release.wait(Duration::from_secs(30));
                    Err(io::Error::other("released by test"))
                }
                Tail::Panic => panic!("fake link read panicked"),
            }
        }

        fn write_all(&self, data: &[u8]) -> io::Result<()> {
            let link = &self.0;
            match &link.write_mode {
                WriteMode::Record => {
                    link.written.lock().extend_from_slice(data);
                    Ok(())
                }
                WriteMode::Fail(kind, message) => Err(io::Error::new(*kind, *message)),
                WriteMode::Block => {
                    link.write_entered.set();
                    link.closed.wait(Duration::from_secs(30));
                    Err(io::Error::other("output closed by owner"))
                }
            }
        }

        fn close(&self) {
            self.0.closes.fetch_add(1, Ordering::SeqCst);
            self.0.closed.set();
        }
    }

    fn lines() -> (Arc<Mutex<Vec<String>>>, Diag) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        (lines, Arc::new(move |line: &str| sink.lock().push(line.to_string())))
    }

    fn open(link: &Arc<FakeLink>, diag: Diag) -> BluetoothRfcommDuplexStream {
        BluetoothRfcommDuplexStream::new(Box::new(SharedLink(link.clone())), diag).unwrap()
    }

    fn any_line(lines: &Mutex<Vec<String>>, needle: &str) -> bool {
        lines.lock().iter().any(|line| line.contains(needle))
    }

    fn joined(lines: &Mutex<Vec<String>>) -> String {
        lines.lock().join("\n")
    }

    const SHORT: Duration = Duration::from_secs(2);

    #[test]
    fn bytes_received_stays_zero_until_the_peer_delivers_something() {
        let silent_link = FakeLink::silent();
        let silent = open(&silent_link, cars_core::no_diag());
        assert_eq!(silent.recv(16, 50).unwrap(), None);
        assert_eq!(silent.bytes_received(), 0);
        silent.close();

        let answering_link = FakeLink::new(&[1, 2, 3], Tail::Eof, WriteMode::Record);
        let answering = open(&answering_link, cars_core::no_diag());
        assert_eq!(answering.recv(16, 2_000).unwrap(), Some(vec![1, 2, 3]));
        assert_eq!(answering.bytes_received(), 3);
        answering.close();
    }

    #[test]
    fn reader_io_failure_before_first_byte_is_explicit_and_link_is_closed_once() {
        let link = FakeLink::new(
            &[],
            Tail::Fail(io::ErrorKind::Other, "private Bluetooth address"),
            WriteMode::Record,
        );
        let (lines, diag) = lines();
        let stream = open(&link, diag);

        let failure = stream.recv(32, 2_000).unwrap_err();
        stream.close();

        let classified = stream_error(&failure).unwrap();
        assert_eq!(classified.operation, Operation::Read);
        assert_eq!(classified.reason, Reason::ReadFailed);
        assert_eq!(classified.cause().unwrap().to_string(), "private Bluetooth address");
        assert_eq!(link.closes.load(Ordering::SeqCst), 1);
        assert!(any_line(
            &lines,
            "reader result=FAILED beforeFirstByte=true readCalls=1 receivedBytes=0"
        ));
        assert!(any_line(&lines, "operation=READ reason=READ_FAILED"));
        assert!(!joined(&lines).contains("private"));
        assert!(!failure.to_string().contains("private"));
    }

    #[test]
    fn vendor_reader_failure_keeps_its_kind_without_leaking_its_message() {
        let link = FakeLink::new(
            &[],
            Tail::Fail(io::ErrorKind::InvalidData, "vendor stream payload / phone identifier"),
            WriteMode::Record,
        );
        let (lines, diag) = lines();
        let stream = open(&link, diag);

        let failure = stream.recv(32, 2_000).unwrap_err();
        stream.close();

        assert_eq!(failure.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            stream_error(&failure).unwrap().cause().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(link.closes.load(Ordering::SeqCst), 1);
        assert!(any_line(&lines, "causeClass=InvalidData"));
        assert!(!joined(&lines).contains("phone identifier"));
    }

    #[test]
    fn closing_unblocks_reader_and_does_not_misclassify_cancellation_as_failure() {
        let link = FakeLink::silent();
        let (lines, diag) = lines();
        let stream = open(&link, diag);
        assert!(link.read_entered.wait(SHORT), "reader did not enter its blocking read");

        stream.close();
        stream.close();

        assert_eq!(link.closes.load(Ordering::SeqCst), 1);
        assert_eq!(stream.recv(32, 0).unwrap(), Some(Vec::new()));
        assert!(!any_line(&lines, "FAILED"));
        assert!(!any_line(&lines, "result=ENDED"));
    }

    #[test]
    fn early_eof_is_distinguished_from_read_failure_and_timeout() {
        let link = FakeLink::new(&[], Tail::Eof, WriteMode::Record);
        let (lines, diag) = lines();
        let stream = open(&link, diag);

        assert_eq!(stream.recv(32, 2_000).unwrap(), Some(Vec::new()));
        stream.close();

        assert_eq!(link.closes.load(Ordering::SeqCst), 1);
        assert!(any_line(&lines, "reader result=ENDED beforeFirstByte=true"));
        assert!(!any_line(&lines, "FAILED"));
    }

    #[test]
    fn output_failure_preserves_cause_and_reader_cancellation_does_not_report_another_failure() {
        let link = FakeLink::new(
            &[],
            Tail::Block,
            WriteMode::Fail(io::ErrorKind::Other, "private output failure"),
        );
        let (lines, diag) = lines();
        let stream = open(&link, diag);
        assert!(link.read_entered.wait(SHORT));

        let failure = stream.send(&[1]).unwrap_err();
        stream.close();

        let classified = stream_error(&failure).unwrap();
        assert_eq!(classified.operation, Operation::Write);
        assert_eq!(classified.reason, Reason::WriteFailed);
        assert_eq!(classified.cause().unwrap().to_string(), "private output failure");
        assert_eq!(link.closes.load(Ordering::SeqCst), 1);
        assert_eq!(
            lines
                .lock()
                .iter()
                .filter(|line| line.contains("result=FAILED"))
                .count(),
            1
        );
        assert!(!joined(&lines).contains("private"));
    }

    #[test]
    fn closing_during_blocked_write_exits_sender_without_artificial_transport_failure() {
        let link = FakeLink::new(&[], Tail::Block, WriteMode::Block);
        let (lines, diag) = lines();
        let stream = Arc::new(open(&link, diag));
        assert!(link.read_entered.wait(SHORT));
        let completed = Arc::new(Gate::default());
        let result: Arc<Mutex<Option<io::Result<()>>>> = Arc::new(Mutex::new(None));
        let sender = {
            let (stream, completed, result) = (stream.clone(), completed.clone(), result.clone());
            std::thread::spawn(move || {
                *result.lock() = Some(stream.send(&[1, 2, 3]));
                completed.set();
            })
        };
        assert!(link.write_entered.wait(SHORT), "sender did not enter blocking output");

        stream.close();

        assert!(completed.wait(SHORT), "link close did not unblock sender");
        let result = result.lock().take().unwrap();
        let error = result.unwrap_err();
        assert!(stream_error(&error).is_none());
        assert_eq!(error.to_string(), "Bluetooth RFCOMM stream is closed");
        assert_eq!(link.closes.load(Ordering::SeqCst), 1);
        assert!(!any_line(&lines, "FAILED"));
        stream.close();
        sender.join().unwrap();
    }

    #[test]
    fn draining_a_full_queue_resumes_the_blocked_reader_without_losing_bytes() {
        let payload: Vec<u8> = (0..65_536 + 123).map(|index| (index % 251) as u8).collect();
        let link = FakeLink::new(&payload, Tail::Eof, WriteMode::Record);
        let stream = open(&link, cars_core::no_diag());

        let deadline = std::time::Instant::now() + SHORT;
        while stream.inner.state.lock().pending_bytes != MAX_PENDING_BYTES {
            assert!(
                std::time::Instant::now() < deadline,
                "reader did not enqueue the full buffer"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(!link.ninth_read.is_set(), "reader exceeded the bounded queue");

        let mut received = Vec::new();
        received.extend(stream.recv(64, 2_000).unwrap().unwrap());
        assert!(
            link.ninth_read.wait(SHORT),
            "reader remained blocked after recv freed capacity"
        );
        loop {
            let chunk = stream
                .recv(8_192, 2_000)
                .unwrap()
                .expect("queued RFCOMM bytes were stalled");
            if chunk.is_empty() {
                break;
            }
            received.extend(chunk);
        }
        assert_eq!(received, payload);
        stream.close();
    }

    #[test]
    fn tiny_frames_cannot_defeat_the_pending_memory_bound() {
        let payload = vec![7u8; MAX_PENDING_BYTES + 1_000];
        let link = FakeLink::new(&payload, Tail::Eof, WriteMode::Record);
        link.read_limit.store(1, Ordering::SeqCst);
        let stream = open(&link, cars_core::no_diag());

        let deadline = std::time::Instant::now() + SHORT;
        while stream.inner.state.lock().pending_bytes != MAX_PENDING_BYTES {
            assert!(std::time::Instant::now() < deadline, "reader did not fill the queue");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(50));

        {
            let state = stream.inner.state.lock();
            let allocated: usize = state.pending.iter().map(Vec::capacity).sum();
            assert_eq!(state.pending_bytes, MAX_PENDING_BYTES);
            assert!(
                allocated <= MAX_PENDING_BYTES * 2,
                "queued allocations ({allocated} bytes) exceed twice the byte bound"
            );
        }
        stream.close();
    }

    #[test]
    fn a_panicking_link_read_fails_the_stream_instead_of_hanging_recv() {
        let link = FakeLink::new(&[], Tail::Panic, WriteMode::Record);
        let (lines, diag) = lines();
        let stream = open(&link, diag);

        let error = stream.recv(32, 2_000).unwrap_err();
        let failure = stream_error(&error).expect("typed stream error");
        assert_eq!(failure.operation.name(), "READ");
        assert_eq!(failure.reason.name(), "READ_FAILED");
        stream.close();
        assert!(any_line(&lines, "reason=READ_FAILED"));
        assert_eq!(link.closes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn close_checked_joins_the_reader_thread() {
        let link = FakeLink::silent();
        let stream = open(&link, cars_core::no_diag());
        assert!(link.read_entered.wait(SHORT));

        stream.close_checked().unwrap();

        assert!(stream.inner.state.lock().reader_exited);
        assert!(stream.reader.lock().is_none());
    }

    #[test]
    fn close_checked_reports_a_reader_that_ignores_the_close() {
        let link = FakeLink::new(&[], Tail::Stuck, WriteMode::Record);
        let stream = open(&link, cars_core::no_diag());
        assert!(link.read_entered.wait(SHORT));

        let started = std::time::Instant::now();
        let error = stream.close_checked().unwrap_err();

        assert!(error.to_string().contains("did not stop"));
        assert!(started.elapsed() >= Duration::from_millis(CLOSE_JOIN_MILLIS / 2));
        assert!(!stream.inner.state.lock().reader_exited);

        link.release.set();
        let deadline = std::time::Instant::now() + SHORT;
        while !stream.inner.state.lock().reader_exited {
            assert!(
                std::time::Instant::now() < deadline,
                "reader never exited after release"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn recv_splits_a_chunk_larger_than_max_bytes_and_keeps_the_tail() {
        let link = FakeLink::new(&[1, 2, 3, 4, 5], Tail::Eof, WriteMode::Record);
        let stream = open(&link, cars_core::no_diag());

        assert_eq!(stream.recv(2, 2_000).unwrap(), Some(vec![1, 2]));
        assert_eq!(stream.recv(2, 2_000).unwrap(), Some(vec![3, 4]));
        assert_eq!(stream.recv(2, 2_000).unwrap(), Some(vec![5]));
        assert_eq!(stream.recv(2, 2_000).unwrap(), Some(Vec::new()));
        assert_eq!(stream.bytes_received(), 5);
        stream.close();
    }

    #[test]
    fn recv_rejects_zero_max_bytes() {
        let link = FakeLink::silent();
        let stream = open(&link, cars_core::no_diag());

        let error = stream.recv(0, 10).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), "maxBytes must be positive");
        stream.close();
    }

    #[test]
    fn send_writes_through_and_fails_once_closed() {
        let link = FakeLink::silent();
        let stream = open(&link, cars_core::no_diag());
        assert!(link.read_entered.wait(SHORT));

        stream.send(&[1, 2]).unwrap();
        stream.send(&[3]).unwrap();
        stream.close();
        let error = stream.send(&[4]).unwrap_err();

        assert_eq!(*link.written.lock(), vec![1, 2, 3]);
        assert_eq!(error.to_string(), "Bluetooth RFCOMM stream is closed");
        assert_eq!(link.closes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failure_is_rethrown_by_later_calls() {
        let link = FakeLink::new(&[], Tail::Block, WriteMode::Fail(io::ErrorKind::BrokenPipe, "pipe"));
        let stream = open(&link, cars_core::no_diag());
        assert!(link.read_entered.wait(SHORT));

        let first = stream.send(&[1]).unwrap_err();
        let second = stream.send(&[2]).unwrap_err();
        let third = stream.recv(8, 10).unwrap_err();

        for error in [first, second, third] {
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            assert_eq!(stream_error(&error).unwrap().operation, Operation::Write);
        }
        stream.close();
    }

    #[test]
    fn a_panicking_diagnostic_callback_cannot_break_the_stream() {
        let link = FakeLink::new(&[9], Tail::Eof, WriteMode::Record);
        let stream = open(&link, Arc::new(|_: &str| panic!("diagnostic callback")));

        assert_eq!(stream.recv(8, 2_000).unwrap(), Some(vec![9]));
        assert_eq!(stream.recv(8, 2_000).unwrap(), Some(Vec::new()));
        stream.close();
        assert_eq!(link.closes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn to_duplex_stream_closes_the_link_when_the_stream_closes() {
        let link = FakeLink::silent();
        let stream = to_duplex_stream(Box::new(SharedLink(link.clone())), cars_core::no_diag()).unwrap();
        assert!(link.read_entered.wait(SHORT));

        stream.close();

        assert_eq!(link.closes.load(Ordering::SeqCst), 1);
    }
}
