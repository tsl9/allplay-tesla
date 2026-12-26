// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::sync::atomic::{AtomicU64, Ordering};

/// A process-unique identity token, replacing Kotlin `Any()` identities. Never 0.
pub fn next() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    #[test]
    fn tokens_are_unique_and_increasing() {
        let first = super::next();
        let second = super::next();
        assert!(first > 0);
        assert!(second > first);
    }
}
