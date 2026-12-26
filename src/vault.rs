//! Encrypted storage for server-level credentials (Cloudflare API token,
//! tunnel token, registry event token).
//!
//! Values live in `config_dir()/vault.json`, sealed with ChaCha20-Poly1305
//! under a random key in `state_dir()/vault.key` (both `0600`). Keeping the key
//! out of the config directory means a copied or backed-up config directory
//! does not carry usable credentials. It does **not** protect against someone
//! who can already read files as this user: the daemon has to be able to
//! decrypt unattended, so the key is on the same host.

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use chacha20poly1305::{
    aead::{Aead, Generate, KeyInit, Payload},
    ChaCha20Poly1305, Key, Nonce,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Cloudflare API token (Tunnel edit, DNS edit, Zone read).
pub const CLOUDFLARE_API_TOKEN: &str = "cloudflare_api_token";
/// Connector token of the managed tunnel.
pub const TUNNEL_TOKEN: &str = "tunnel_token";
/// Bearer token Zot presents when it posts push events to the daemon.
pub const REGISTRY_EVENT_TOKEN: &str = "registry_event_token";

static VAULT_LOCK: Mutex<()> = Mutex::new(());

const NONCE_LEN: usize = 12;

fn vault_path() -> PathBuf {
    crate::config::config_dir().join("vault.json")
}

fn key_path() -> PathBuf {
    crate::config::state_dir().join("vault.key")
}

/// Store (or replace) one credential.
pub fn set(name: &str, value: &str) -> Result<()> {
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _file = crate::config::lock_across_processes(&vault_path());
    let mut entries = load()?;
    // A missing key with sealed entries present must not be papered over with
    // a fresh one: that would silently orphan every other credential.
    let key = match read_key()? {
        Some(key) => key,
        None if entries.is_empty() => create_key()?,
        None => bail!("{} is missing; the stored credentials cannot be decrypted. Delete {} and enter them again", key_path().display(), vault_path().display()),
    };
    entries.insert(name.to_string(), seal(&key, name, value)?);
    save(&entries)
}

/// Read one credential. `None` when it was never stored.
pub fn get(name: &str) -> Result<Option<String>> {
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let entries = load()?;
    let Some(sealed) = entries.get(name) else {
        return Ok(None);
    };
    let key = read_key()?.with_context(|| {
        format!(
            "{} is missing; enter the credentials again",
            key_path().display()
        )
    })?;
    open(&key, name, sealed).map(Some)
}

/// Forget one credential. `true` when it existed.
pub fn remove(name: &str) -> Result<bool> {
    let _guard = VAULT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _file = crate::config::lock_across_processes(&vault_path());
    let mut entries = load()?;
    let existed = entries.remove(name).is_some();
    if existed {
        save(&entries)?;
    }
    Ok(existed)
}

/// The credential name is bound as associated data, so a sealed value cannot
/// be moved to another name.
fn seal(key: &Key, name: &str, value: &str) -> Result<String> {
    let nonce = Nonce::generate();
    let sealed = ChaCha20Poly1305::new(key)
        .encrypt(
            &nonce,
            Payload {
                msg: value.as_bytes(),
                aad: name.as_bytes(),
            },
        )
        .map_err(|_| anyhow!("failed to encrypt {name}"))?;
    let mut out = nonce.to_vec();
    out.extend(sealed);
    Ok(STANDARD.encode(out))
}

fn open(key: &Key, name: &str, sealed: &str) -> Result<String> {
    let raw = STANDARD
        .decode(sealed)
        .with_context(|| format!("stored {name} is corrupt"))?;
    if raw.len() <= NONCE_LEN {
        bail!("stored {name} is corrupt");
    }
    let (nonce, body) = raw.split_at(NONCE_LEN);
    let nonce = Nonce::try_from(nonce).map_err(|_| anyhow!("stored {name} is corrupt"))?;
    let plain = ChaCha20Poly1305::new(key)
        .decrypt(
            &nonce,
            Payload {
                msg: body,
                aad: name.as_bytes(),
            },
        )
        .map_err(|_| anyhow!("stored {name} could not be decrypted; enter it again"))?;
    String::from_utf8(plain).with_context(|| format!("stored {name} is corrupt"))
}

fn load() -> Result<BTreeMap<String, String>> {
    let path = vault_path();
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("failed to parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn save(entries: &BTreeMap<String, String>) -> Result<()> {
    write_private(&vault_path(), &serde_json::to_vec_pretty(entries)?)
}

fn read_key() -> Result<Option<Key>> {
    let path = key_path();
    match fs::read(&path) {
        Ok(raw) => match Key::try_from(raw.as_slice()) {
            Ok(key) => Ok(Some(key)),
            Err(_) => bail!("{} is not a valid key", path.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn create_key() -> Result<Key> {
    let key = Key::generate();
    write_private(&key_path(), &key)?;
    Ok(key)
}

/// Write a file that only this user can read, replacing it atomically. The
/// mode is set at creation, so the contents are never briefly world-readable.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent directory")?;
    fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let tmp = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&tmp)
        .and_then(|mut file| {
            file.write_all(contents)?;
            file.sync_all()
        })
        .and_then(|_| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_values_round_trip_and_hide_the_plaintext() {
        let key = Key::generate();
        let sealed = seal(&key, "a", "hunter2").unwrap();
        assert!(!sealed.contains("hunter2"));
        assert_ne!(sealed, seal(&key, "a", "hunter2").unwrap());
        assert_eq!(open(&key, "a", &sealed).unwrap(), "hunter2");
    }

    #[test]
    fn a_wrong_key_a_moved_value_or_garbage_is_refused() {
        let key = Key::generate();
        let other = Key::generate();
        let sealed = seal(&key, "a", "v").unwrap();
        assert!(open(&other, "a", &sealed).is_err());
        assert!(open(&key, "b", &sealed).is_err());
        assert!(open(&key, "a", "AAAA").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn private_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("webhookr-vault-{}", uuid::Uuid::new_v4()));
        let path = dir.join("f");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
