//! Deploy secrets: named environment values injected into deploys.
//!
//! A project's secrets are `KEY=VALUE` pairs kept **outside** `config.json` in
//! `config_dir()/secrets.json`, so a config export or share can never drag the
//! values along, and the file can be `0600` without the config's readability
//! contract. Values are injected into deploy commands and Compose invocations
//! and are never written to any log: output from a run that injects secrets is
//! redacted on the way to the log (see [`Redactor`]).
//!
//! The webhook HMAC secret (`ProjectConfig::secret`, `webhookr key`) is an
//! unrelated field and never lives in this store.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// Serializes in-process secret-store mutations. Held only across synchronous
/// file I/O, never across an `.await` — the same discipline as
/// [`crate::config::CONFIG_LOCK`].
static SECRETS_LOCK: Mutex<()> = Mutex::new(());

/// Path to the secret store.
pub fn secrets_path() -> PathBuf {
    crate::config::config_dir().join("secrets.json")
}

/// One stored secret value.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SecretEntry {
    pub value: String,
    /// Where this value came from: set by hand, or last written by an Infisical
    /// import. Drives import semantics (manual values are never overwritten)
    /// and the source badge in the UI.
    #[serde(default)]
    pub source: SecretSource,
    /// RFC 3339 UTC timestamp of the last write.
    pub updated_at: String,
}

/// Where a secret value came from.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SecretSource {
    #[default]
    Manual,
    Infisical,
}

/// The result of one Infisical import, kept on the project so the CLI and the
/// web UI can show what the last sync did (and when it last failed).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ImportInfo {
    /// RFC 3339 UTC timestamp of the import attempt.
    pub at: String,
    /// Number of keys written.
    pub imported: usize,
    /// Number of previously-Infisical keys deleted because the source no
    /// longer returns them.
    pub removed: usize,
    /// Per-key reasons a fetched key was not imported.
    #[serde(default)]
    pub skipped: Vec<String>,
    /// The error when the import could not fetch at all. `None` on success.
    #[serde(default)]
    pub error: Option<String>,
}

/// The secrets of one project.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ProjectSecrets {
    /// Stored values keyed by name.
    #[serde(default)]
    pub entries: BTreeMap<String, SecretEntry>,
    /// The most recent import attempt, successful or not.
    #[serde(default)]
    pub last_import: Option<ImportInfo>,
}

/// The whole secret store: projects keyed by id.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SecretStore {
    #[serde(default)]
    pub projects: BTreeMap<String, ProjectSecrets>,
}

impl SecretStore {
    // The per-entry methods below are the CLI/web API surface (spec
    // sections 6-7), which lands on top of this commit.
    #[allow(dead_code)]
    /// A project's secrets, when it has any.
    pub fn project(&self, id: &str) -> Option<&ProjectSecrets> {
        self.projects.get(id)
    }

    /// Store one value, validating the name and stamping `updated_at`.
    // CLI/web API surface (spec sections 6-7).
    #[allow(dead_code)]
    pub fn set(
        &mut self,
        project: &str,
        key: &str,
        value: &str,
        source: SecretSource,
    ) -> Result<()> {
        validate_key(key)?;
        let entry = SecretEntry {
            value: value.to_string(),
            source,
            updated_at: crate::util::now_iso(),
        };
        self.projects
            .entry(project.to_string())
            .or_default()
            .entries
            .insert(key.to_string(), entry);
        Ok(())
    }

    /// Remove one value. `true` when it existed.
    // CLI/web API surface (spec sections 6-7).
    #[allow(dead_code)]
    pub fn unset(&mut self, project: &str, key: &str) -> bool {
        self.projects
            .get_mut(project)
            .map(|secrets| secrets.entries.remove(key).is_some())
            .unwrap_or(false)
    }

    /// The project's secrets as `(key, value)` pairs sorted by key, ready to
    /// become environment variables.
    pub fn env_for(&self, project: &str) -> Vec<(String, String)> {
        self.projects
            .get(project)
            .map(|secrets| {
                secrets
                    .entries
                    .iter()
                    .map(|(key, entry)| (key.clone(), entry.value.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Drop a project's secrets entirely. Called when the project is deleted;
    /// removing an id with no secrets is a no-op.
    pub fn remove_project(&mut self, project: &str) {
        self.projects.remove(project);
    }
}

/// A secret name: `^[A-Za-z_][A-Za-z0-9_]*$`, 1..=256 characters, and never
/// prefixed with `WEBHOOKR_` (case-insensitive) — that prefix belongs to
/// webhookr's own injected variables (`WEBHOOKR_BRANCH`, …).
pub fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() {
        bail!("secret name must not be empty");
    }
    if key.len() > 256 {
        bail!("secret name must be at most 256 characters");
    }
    let valid = key
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        bail!(
            "secret name must be letters, digits and '_' starting with a letter or '_' \
             (an environment variable name)"
        );
    }
    if key.to_ascii_lowercase().starts_with("webhookr_") {
        bail!("secret names must not start with \"WEBHOOKR_\" — that prefix is reserved");
    }
    Ok(())
}

/// Load the store from disk. A missing file is an empty store.
pub fn load() -> Result<SecretStore> {
    let path = secrets_path();
    if !path.exists() {
        return Ok(SecretStore::default());
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read secret store at {}", path.display()))?;
    serde_json::from_str(&text)
        .with_context(|| format!("failed to parse secret store at {}", path.display()))
}

/// Persist the store: atomic (temp file in the same directory, then rename)
/// and `0600` on unix, so values are never briefly world-readable on disk.
pub fn save(store: &SecretStore) -> Result<()> {
    let text = serde_json::to_string_pretty(store)?;
    crate::config::write_atomic(&secrets_path(), &text, true)
}

/// Load, mutate and persist the store while holding [`SECRETS_LOCK`], so two
/// concurrent callers cannot lose an edit. If `f` returns `Err`, nothing is
/// written. `f` is synchronous by design: never hold this guard across an
/// `.await`.
pub fn update<T>(f: impl FnOnce(&mut SecretStore) -> Result<T>) -> Result<T> {
    let _guard = SECRETS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = load()?;
    let out = f(&mut store)?;
    save(&store)?;
    Ok(out)
}

/// A project's stored pairs, or none when the store cannot be read. Reads are
/// the only fallible part of injection, and a deploy must never fail because
/// the store is unreadable — the run log already says what was injected.
pub fn env_for_project(project_id: &str) -> Vec<(String, String)> {
    load()
        .map(|store| store.env_for(project_id))
        .unwrap_or_default()
}

/// Merge one fetched batch into a project's secrets.
///
/// A fetched name that fails [`validate_key`] is skipped with a reason. A name
/// stored with source [`SecretSource::Manual`] is never overwritten and is
/// skipped as `KEY: manual value kept`. Everything else is upserted with
/// source [`SecretSource::Infisical`]. Previously-Infisical keys the fetch no
/// longer returns are deleted and counted in `removed`; manual keys always
/// survive. The result is recorded as the project's `last_import`.
pub fn apply_import(
    secrets: &mut ProjectSecrets,
    fetched: Vec<(String, String)>,
    now: &str,
) -> ImportInfo {
    let mut imported = 0usize;
    let mut removed = 0usize;
    let mut skipped: Vec<String> = Vec::new();
    let mut next: BTreeMap<String, SecretEntry> = BTreeMap::new();

    for (key, value) in fetched {
        if let Err(_error) = validate_key(&key) {
            skipped.push(format!("{key}: invalid name"));
            continue;
        }
        if secrets.entries.get(&key).map(|e| e.source) == Some(SecretSource::Manual) {
            skipped.push(format!("{key}: manual value kept"));
            if let Some(existing) = secrets.entries.get(&key) {
                next.insert(key, existing.clone());
            }
            continue;
        }
        next.insert(
            key,
            SecretEntry {
                value,
                source: SecretSource::Infisical,
                updated_at: now.to_string(),
            },
        );
        imported += 1;
    }

    // Carry the untouched manual values over, and drop Infisical values the
    // fetch no longer returns.
    for (key, entry) in &secrets.entries {
        match entry.source {
            SecretSource::Manual => {
                next.entry(key.clone()).or_insert_with(|| entry.clone());
            }
            SecretSource::Infisical => {
                if !next.contains_key(key) {
                    removed += 1;
                }
            }
        }
    }

    let info = ImportInfo {
        at: now.to_string(),
        imported,
        removed,
        skipped,
        error: None,
    };
    secrets.entries = next;
    secrets.last_import = Some(info.clone());
    info
}

/// Replaces known secret values in text bound for the run log.
///
/// A value shorter than 4 characters is never registered — a one- or
/// two-character "secret" would redact half of every log line without
/// protecting anything. A multi-line value also registers each of its trimmed
/// lines, because a line-at-a-time redactor can only ever see one line of a
/// value that spans lines.
#[derive(Debug, Clone)]
pub struct Redactor {
    /// Needle values, longest first (set in [`Redactor::new`]).
    needles: Vec<String>,
}

impl Redactor {
    pub fn new<'a>(values: impl IntoIterator<Item = &'a str>) -> Self {
        let mut needles: Vec<String> = Vec::new();
        for value in values {
            if value.chars().count() < 4 {
                continue;
            }
            if !needles.contains(&value.to_string()) {
                needles.push(value.to_string());
            }
            if value.contains('\n') {
                for line in value.lines() {
                    let line = line.trim();
                    if line.chars().count() >= 4 && !needles.contains(&line.to_string()) {
                        needles.push(line.to_string());
                    }
                }
            }
        }
        // Longest first, so a needle that contains another replaces the whole
        // thing instead of leaving a partial value behind.
        needles.sort_by_key(|needle| std::cmp::Reverse(needle.chars().count()));
        Self { needles }
    }

    /// Whether there is anything to redact. Callers skip the (costlier)
    /// piped-output path when this is true.
    pub fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }

    /// Replace every occurrence of every registered value with `[redacted]`.
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_string();
        for needle in &self.needles {
            if out.contains(needle.as_str()) {
                out = out.replace(needle.as_str(), "[redacted]");
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_import, load, save, secrets_path, validate_key, ImportInfo, ProjectSecrets, Redactor,
        SecretEntry, SecretSource, SecretStore,
    };

    #[test]
    fn key_names_follow_env_var_rules() {
        assert!(validate_key("MY_VAR").is_ok());
        assert!(validate_key("_private").is_ok());
        assert!(validate_key("a").is_ok());
        assert!(validate_key("A1_2B").is_ok());

        // Not an environment-variable name.
        for bad in ["lower-case", "1ABC", "has space", "dot.name", "", "KEY="] {
            assert!(validate_key(bad).is_err(), "{bad:?} must be refused");
        }
        // The error names the key's flaw, as the spec's example shows.
        let error = validate_key("lower-case").unwrap_err().to_string();
        assert!(error.contains("environment variable"), "{error}");

        // Reserved prefix, either spelling.
        assert!(validate_key("WEBHOOKR_BRANCH").is_err());
        assert!(validate_key("webhookr_custom").is_err());

        // Too long.
        let long = "A".repeat(257);
        assert!(validate_key(&long).is_err());
        assert!(validate_key(&"A".repeat(256)).is_ok());
    }

    #[test]
    fn set_unset_and_env_for_round_trip() {
        let mut store = SecretStore::default();

        assert!(store.project("site").is_none());
        assert!(store.env_for("site").is_empty());

        store
            .set("site", "DB_PASS", "hunter2", SecretSource::Manual)
            .unwrap();
        store
            .set("site", "API_TOKEN", "tok-1234", SecretSource::Infisical)
            .unwrap();
        assert!(store
            .set("site", "bad-name", "x", SecretSource::Manual)
            .is_err());
        assert!(
            store
                .set("site", "WEBHOOKR_BRANCH", "x", SecretSource::Manual)
                .is_err(),
            "the reserved prefix is refused through set() too"
        );

        // Sorted by key, values intact, source and timestamps recorded.
        let pairs = store.env_for("site");
        assert_eq!(
            pairs,
            vec![
                ("API_TOKEN".to_string(), "tok-1234".to_string()),
                ("DB_PASS".to_string(), "hunter2".to_string()),
            ]
        );
        let project = store.project("site").unwrap();
        assert_eq!(project.entries["DB_PASS"].source, SecretSource::Manual);
        assert_eq!(project.entries["API_TOKEN"].source, SecretSource::Infisical);
        assert!(
            project.entries["DB_PASS"].updated_at.ends_with('Z'),
            "updated_at is RFC 3339 UTC"
        );

        // Overwriting updates the stamp and source, not the key order.
        store
            .set("site", "DB_PASS", "new-value", SecretSource::Infisical)
            .unwrap();
        assert_eq!(store.env_for("site")[1].1, "new-value");
        assert_eq!(
            store.project("site").unwrap().entries["DB_PASS"].source,
            SecretSource::Infisical
        );

        // unset answers whether anything was removed.
        assert!(store.unset("site", "DB_PASS"));
        assert!(!store.unset("site", "DB_PASS"));
        assert!(!store.unset("other", "DB_PASS"));
        assert_eq!(store.env_for("site").len(), 1);

        // remove_project drops the whole block, and is idempotent.
        store.remove_project("site");
        assert!(store.project("site").is_none());
        store.remove_project("site");
    }

    #[test]
    fn import_keeps_manual_values_and_removes_stale_infisical_ones() {
        let now = "2026-12-10T00:00:00Z";
        let mut secrets = ProjectSecrets::default();
        secrets.entries.insert(
            "KEPT_MANUAL".into(),
            SecretEntry {
                value: "by-hand".into(),
                source: SecretSource::Manual,
                updated_at: "2026-01-01T00:00:00Z".into(),
            },
        );
        secrets.entries.insert(
            "STALE".into(),
            SecretEntry {
                value: "old".into(),
                source: SecretSource::Infisical,
                updated_at: "2026-01-01T00:00:00Z".into(),
            },
        );
        secrets.entries.insert(
            "UPDATED".into(),
            SecretEntry {
                value: "old".into(),
                source: SecretSource::Infisical,
                updated_at: "2026-01-01T00:00:00Z".into(),
            },
        );

        let fetched = vec![
            ("UPDATED".to_string(), "new".to_string()),
            ("lower-case".to_string(), "bad".to_string()),
            ("KEPT_MANUAL".to_string(), "from-infisical".to_string()),
            ("FRESH".to_string(), "new-value".to_string()),
        ];
        let info = apply_import(&mut secrets, fetched, now);

        assert_eq!(info.imported, 2, "UPDATED and FRESH written");
        assert_eq!(info.removed, 1, "STALE dropped");
        assert_eq!(
            info.skipped,
            vec![
                "lower-case: invalid name".to_string(),
                "KEPT_MANUAL: manual value kept".to_string(),
            ]
        );
        assert_eq!(info.error, None);

        // The store state after the import.
        let entries = &secrets.entries;
        assert_eq!(entries["KEPT_MANUAL"].value, "by-hand", "manual wins");
        assert_eq!(entries["KEPT_MANUAL"].source, SecretSource::Manual);
        assert_eq!(
            entries["KEPT_MANUAL"].updated_at, "2026-01-01T00:00:00Z",
            "untouched"
        );
        assert_eq!(entries["UPDATED"].value, "new");
        assert_eq!(entries["UPDATED"].source, SecretSource::Infisical);
        assert_eq!(entries["FRESH"].value, "new-value");
        assert!(
            !entries.contains_key("STALE"),
            "stale infisical key removed"
        );
        assert_eq!(entries.len(), 3);

        // The result is recorded as the project's last import.
        assert_eq!(secrets.last_import, Some(info));
    }

    #[test]
    fn import_of_an_empty_batch_still_cleans_up() {
        let mut secrets = ProjectSecrets::default();
        secrets.entries.insert(
            "GONE".into(),
            SecretEntry {
                value: "old".into(),
                source: SecretSource::Infisical,
                updated_at: "2026-01-01T00:00:00Z".into(),
            },
        );
        let info = apply_import(&mut secrets, Vec::new(), "2026-12-10T00:00:00Z");
        assert_eq!(
            info,
            ImportInfo {
                at: "2026-12-10T00:00:00Z".into(),
                imported: 0,
                removed: 1,
                skipped: Vec::new(),
                error: None,
            }
        );
        assert!(secrets.entries.is_empty());
    }

    #[test]
    fn redactor_ignores_short_values_and_redacts_longest_first() {
        // Nothing long enough: nothing to redact.
        let empty = Redactor::new(["ab", "cd"]);
        assert!(empty.is_empty());
        assert_eq!(empty.redact("token=ab cd"), "token=ab cd");

        let redactor = Redactor::new(["super-secret-value", "secret", "x"]);
        assert!(!redactor.is_empty());
        // "x" is too short to register; "secret" (6 chars) is registered but
        // "super-secret-value" is replaced first, so no partial value leaks.
        assert_eq!(
            redactor.redact("Bearer super-secret-value and secret"),
            "Bearer [redacted] and [redacted]"
        );
        // Every occurrence, not just the first.
        assert_eq!(
            redactor.redact("secret in secret\nsecret"),
            "[redacted] in [redacted]\n[redacted]"
        );
    }

    #[test]
    fn redactor_registers_each_line_of_a_multi_line_value() {
        // A redactor runs per log line, so a value spanning lines can only be
        // caught through its individual lines.
        let redactor = Redactor::new(["first-line-here\nsecond-line-there"]);
        assert_eq!(
            redactor.redact("before first-line-here after"),
            "before [redacted] after"
        );
        assert_eq!(redactor.redact("second-line-there!"), "[redacted]!");
        // And the whole value too, when the text handed to `redact` spans
        // lines itself: the whole-value needle is longest, so it wins.
        assert_eq!(
            redactor.redact("first-line-here\nsecond-line-there\n"),
            "[redacted]\n"
        );

        // Trimmed lines shorter than 4 characters are still not registered.
        let short = Redactor::new(["ab\nlong-enough-value"]);
        assert_eq!(short.redact("ab"), "ab");
        assert_eq!(short.redact("long-enough-value"), "[redacted]");
    }

    /// Save/load round trip: the file lands with mode 0600 on unix and reads
    /// back as the same store.
    ///
    /// `config::config_dir()` is redirected through the process-wide
    /// `WEBHOOKR_CONFIG_DIR`, so this takes the shared lock every
    /// env-redirecting test holds.
    #[test]
    fn store_round_trips_through_disk_with_owner_only_mode() {
        let _config_dir = crate::util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct UnsetConfigDir;
        impl Drop for UnsetConfigDir {
            fn drop(&mut self) {
                std::env::remove_var("WEBHOOKR_CONFIG_DIR");
            }
        }

        let root =
            std::env::temp_dir().join(format!("webhookr-secrets-{}", crate::util::new_run_id()));
        std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
        let _unset = UnsetConfigDir;

        // Missing file: an empty store, no error.
        assert_eq!(load().unwrap(), SecretStore::default());

        let mut store = SecretStore::default();
        store
            .set("site", "DB_PASS", "hunter2", SecretSource::Manual)
            .unwrap();
        store
            .set("site", "API_TOKEN", "tok-1234", SecretSource::Infisical)
            .unwrap();
        save(&store).unwrap();

        let path = secrets_path();
        assert!(path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "the store must be owner-only");
        }

        let loaded = load().unwrap();
        assert_eq!(loaded, store);
        assert_eq!(loaded.env_for("site").len(), 2);

        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `update` applies the mutation and persists it; an `Err` from the
    /// closure writes nothing.
    #[test]
    fn update_persists_success_and_rolls_back_on_error() {
        let _config_dir = crate::util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct UnsetConfigDir;
        impl Drop for UnsetConfigDir {
            fn drop(&mut self) {
                std::env::remove_var("WEBHOOKR_CONFIG_DIR");
            }
        }

        let root = std::env::temp_dir().join(format!(
            "webhookr-secrets-upd-{}",
            crate::util::new_run_id()
        ));
        std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
        let _unset = UnsetConfigDir;

        super::update(|store| -> anyhow::Result<()> {
            store.set("site", "DB_PASS", "hunter2", SecretSource::Manual)?;
            Ok(())
        })
        .unwrap();
        assert!(load().unwrap().project("site").is_some());

        // A failing closure leaves the previous store on disk.
        let error = super::update(|store| -> anyhow::Result<()> {
            store.set("site", "API_TOKEN", "tok-1234", SecretSource::Manual)?;
            anyhow::bail!("validation failed after the mutation");
        })
        .unwrap_err();
        assert!(error.to_string().contains("validation failed"));
        let store = load().unwrap();
        assert!(!store
            .project("site")
            .unwrap()
            .entries
            .contains_key("API_TOKEN"));

        std::fs::remove_dir_all(&root).unwrap();
    }
}
