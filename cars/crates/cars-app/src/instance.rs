// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/InstanceLock.kt, io/github/numberonebot/chairplay/OneCopy.kt).

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const LOCK_FILE: &str = "cars.lock";
const POLL: Duration = Duration::from_millis(200);

/// One cars at a time: a second run would take the iPhone from the running one and end its session. The lock is a
/// file lock, so the system lets go of it when a run ends, however it ends.
#[derive(Debug)]
pub(crate) struct InstanceLock {
    _file: File,
}

#[derive(Debug)]
pub(crate) enum Acquired {
    Held(InstanceLock),
    Busy(PathBuf),
}

impl InstanceLock {
    /// Takes the lock in `dir`. While another run holds it, calls `on_wait` once and waits at most `wait` for it to
    /// let go, so a run started while the previous one still ends its session goes on once that one is gone.
    pub(crate) fn acquire(dir: &Path, wait: Duration, on_wait: impl FnOnce()) -> io::Result<Acquired> {
        let path = dir.join(LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        let deadline = Instant::now() + wait;
        let mut on_wait = Some(on_wait);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Acquired::Held(Self { _file: file })),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => return Err(error),
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(Acquired::Busy(path));
            }
            if let Some(on_wait) = on_wait.take() {
                on_wait();
            }
            std::thread::sleep(POLL.min(deadline - now));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::stores::tests::TempDir;

    fn held(acquired: Acquired) -> InstanceLock {
        match acquired {
            Acquired::Held(lock) => lock,
            Acquired::Busy(path) => panic!("{} is busy", path.display()),
        }
    }

    #[test]
    fn the_first_run_takes_the_lock_without_waiting() {
        let dir = TempDir::new();
        let mut waited = false;
        let _lock = held(InstanceLock::acquire(dir.path(), Duration::from_secs(1), || waited = true).unwrap());
        assert!(!waited);
        assert!(dir.path().join(LOCK_FILE).exists());
    }

    #[test]
    fn a_second_run_is_refused_while_the_first_holds_the_lock() {
        let dir = TempDir::new();
        let _first = held(InstanceLock::acquire(dir.path(), Duration::ZERO, || {}).unwrap());
        let started = Instant::now();
        let mut waited = false;
        let second = InstanceLock::acquire(dir.path(), Duration::from_millis(300), || waited = true).unwrap();
        assert!(matches!(second, Acquired::Busy(path) if path == dir.path().join(LOCK_FILE)));
        assert!(waited);
        assert!(started.elapsed() >= Duration::from_millis(300));
    }

    #[test]
    fn a_second_run_goes_on_once_the_first_lets_go() {
        let dir = TempDir::new();
        let first = held(InstanceLock::acquire(dir.path(), Duration::ZERO, || {}).unwrap());
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let path = dir.path().to_owned();
        let second = std::thread::spawn(move || {
            let acquired = InstanceLock::acquire(&path, Duration::from_secs(5), || waiting_tx.send(()).unwrap());
            acquired_tx.send(()).unwrap();
            held(acquired.unwrap())
        });
        waiting_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(acquired_rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(first);
        acquired_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(second.join().unwrap());
    }
}
