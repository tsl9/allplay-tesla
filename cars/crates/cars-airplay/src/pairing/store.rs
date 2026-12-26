// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/PairingStore.kt).

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;

pub type PairingSaveHook = Arc<dyn Fn(&str, &[u8]) + Send + Sync>;

/// Store of paired controllers keyed by their identifier, holding each one's long-term Ed25519 public key.
pub struct PairingStore {
    entries: Mutex<HashMap<String, Vec<u8>>>,
    on_save: Option<PairingSaveHook>,
}

impl PairingStore {
    pub fn new(on_save: Option<PairingSaveHook>) -> Self {
        Self {
            entries: Mutex::default(),
            on_save,
        }
    }

    pub fn save(&self, identifier: &str, long_term_public_key: &[u8]) {
        self.entries
            .lock()
            .insert(identifier.to_owned(), long_term_public_key.to_vec());
        if let Some(on_save) = &self.on_save {
            on_save(identifier, long_term_public_key);
        }
    }

    pub fn get(&self, identifier: &str) -> Option<Vec<u8>> {
        self.entries.lock().get(identifier).cloned()
    }

    pub fn clear(&self) {
        self.entries.lock().clear();
    }

    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_is_empty_until_a_controller_is_saved_and_again_once_cleared() {
        let store = PairingStore::new(None);
        assert!(store.is_empty());
        store.save("controller", &[1; 32]);
        assert!(!store.is_empty());
        store.clear();
        assert!(store.is_empty());
    }
}
