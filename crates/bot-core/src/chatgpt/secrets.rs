//! System credential store for ChatGPT OAuth tokens.
//!
//! Access, refresh and ID tokens are secrets. Keeping them inside
//! `credentials.json` exposes them to backup tools, indexers and antivirus
//! scanners, and rewriting that file with an atomic rename is exactly where
//! Windows file-handle contention surfaced as
//! "atomic ChatGPT credential replacement failed". The system credential
//! store (Windows Credential Manager, macOS Keychain, Linux Secret Service)
//! replaces entries atomically and never contends with those tools, so the
//! JSON file only keeps non-sensitive registration metadata.
//!
//! The keychain entry is one JSON blob per profile data directory, carrying a
//! copy of `Record::generation` so a stale blob can always be told apart from
//! a stale metadata file; the newer generation wins on load.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;

const SERVICE: &str = "com.remicat.chatgpt.credentials";

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct TokenSecrets {
    #[serde(default)]
    pub(super) access_token: Option<String>,
    #[serde(default)]
    pub(super) refresh_token: Option<String>,
    #[serde(default)]
    pub(super) id_token: Option<String>,
    /// Mirrors `Record::generation` to arbitrate stale copies.
    #[serde(default)]
    pub(super) generation: u64,
}

fn account(root: &Path) -> String {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(b"remi-cat:chatgpt:");
    hasher.update(canonical.to_string_lossy().as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
mod backend {
    use super::*;
    use std::sync::Arc;

    fn build_entry(root: &Path) -> Option<Arc<keyring::Entry>> {
        Some(Arc::new(keyring::Entry::new(SERVICE, &account(root)).ok()?))
    }

    /// The keyring mock store keeps its data inside each entry, so tests must
    /// reuse one entry per account to observe the persistence semantics of
    /// the real platform credential stores.
    #[cfg(test)]
    fn entry(root: &Path) -> Option<Arc<keyring::Entry>> {
        use std::collections::HashMap;
        use std::sync::{Mutex, Once};
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            keyring::set_default_credential_builder(keyring::mock::default_credential_builder());
        });
        static ENTRIES: Mutex<Option<HashMap<String, Arc<keyring::Entry>>>> = Mutex::new(None);
        let key = account(root);
        let mut guard = ENTRIES.lock().expect("mock entry registry");
        Some(
            guard
                .get_or_insert_with(HashMap::new)
                .entry(key)
                .or_insert_with(|| build_entry(root).expect("mock credential entry"))
                .clone(),
        )
    }

    #[cfg(not(test))]
    fn entry(root: &Path) -> Option<Arc<keyring::Entry>> {
        build_entry(root)
    }

    pub fn load(root: &Path) -> Option<TokenSecrets> {
        let raw = entry(root)?.get_password().ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn store(root: &Path, secrets: &TokenSecrets) -> bool {
        let Some(entry) = entry(root) else {
            return false;
        };
        let Ok(raw) = serde_json::to_string(secrets) else {
            return false;
        };
        entry.set_password(&raw).is_ok()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod backend {
    use super::*;

    pub fn load(_root: &Path) -> Option<TokenSecrets> {
        None
    }

    pub fn store(_root: &Path, _secrets: &TokenSecrets) -> bool {
        false
    }
}

pub(super) use backend::{load, store};
