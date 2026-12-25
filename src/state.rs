//! Run history: a JSON index of recent runs plus per-run log files.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use crate::config;

/// Serializes the read-modify-write of the run index within this process.
///
/// Deliberately a `std::sync::Mutex`: making this async would force
/// `append_run` async, which would ripple through `finalize` and
/// `executor::run` for the sake of a sub-millisecond critical section.
static RUNS_LOCK: Mutex<()> = Mutex::new(());

/// Records whose last write to the index failed — a full disk, typically —
/// keyed by run id. [`load_runs`] lays them over what is on disk, so a run
/// that finished (or was cancelled) while nothing could be written still
/// reads as finished in this process instead of `running` forever, and the
/// next write that lands persists them.
static UNSAVED: LazyLock<Mutex<HashMap<String, RunRecord>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn keep_unsaved(records: impl IntoIterator<Item = RunRecord>) {
    let mut unsaved = UNSAVED.lock().unwrap_or_else(|e| e.into_inner());
    for record in records {
        unsaved.insert(record.id.clone(), record);
    }
}

/// One recorded execution of a project (git pull + command).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    /// Unique run id (also the log file basename).
    pub id: String,
    /// Project this run belongs to.
    pub project_id: String,
    /// RFC3339 start time.
    pub started_at: String,
    /// RFC3339 finish time (set when the run completes).
    pub finished_at: Option<String>,
    /// `running`, `success`, or `failed`.
    pub status: String,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Short summary (e.g. last line of output or an error message).
    pub message: String,
    /// Full sha of the commit this run deployed, when one could be determined.
    ///
    /// Absent on runs recorded before the field existed, and on runs that never
    /// reached a checkout (a failed clone, say) — hence an Option rather than an
    /// empty string.
    #[serde(default)]
    pub commit: Option<String>,
    /// The author of the deployed commit (`git log -1 --format=%an`), or the
    /// pushed commit's author when the run is still in flight. Absent on runs
    /// recorded before the field existed and on runs that never reached a
    /// checkout.
    #[serde(default)]
    pub author: Option<String>,
    /// What started the run, for display: `push by alice`, `merge by alice`,
    /// `workflow_dispatch by alice`, `webhook`, `web UI`, `cli`. Absent on
    /// runs recorded before the field existed.
    #[serde(default)]
    pub triggered_by: Option<String>,
    /// Whether the run's final Telegram message got through. Absent when no
    /// notifier ran (notifications off or unusable) and on runs recorded before
    /// the field existed.
    #[serde(default)]
    pub telegram: Option<TelegramDelivery>,
    /// The run id a rollback run rolled the project back to. Absent on normal
    /// runs and on runs recorded before rollbacks existed.
    #[serde(default)]
    pub rollback_to: Option<String>,
    /// The branch this run deployed — which of the project's branch targets
    /// it ran. Absent on runs recorded before branch targets existed; read
    /// those as the project's primary branch.
    #[serde(default)]
    pub branch: Option<String>,
}

/// Outcome of a run's final Telegram notification.
///
/// Kept on the [`RunRecord`] because the run page stops polling the log the
/// moment a run leaves `running` — which is before the `# telegram:` note is
/// written — so the record is the only place the outcome is reliably visible.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramDelivery {
    /// Whether Telegram accepted the message.
    pub sent: bool,
    /// Why it was not sent, token-free. Empty when it was.
    pub detail: String,
}

/// Path to the runs index JSON file.
pub fn runs_path() -> PathBuf {
    config::state_dir().join("runs.json")
}

/// Directory where per-run log files live.
pub fn runs_log_dir() -> PathBuf {
    config::log_dir().join("runs")
}

/// Path of the log file for a specific run.
pub fn run_log_path(run_id: &str) -> PathBuf {
    runs_log_dir().join(format!("{run_id}.log"))
}

/// Load the run index (newest first). Returns an empty vec when missing.
///
/// A file that fails to parse is moved aside to `runs.json.corrupt` rather than
/// silently discarded, so the history is recoverable by hand.
pub fn load_runs() -> Vec<RunRecord> {
    let mut runs = load_saved_runs();
    let unsaved = UNSAVED.lock().unwrap_or_else(|e| e.into_inner());
    if !unsaved.is_empty() {
        for record in unsaved.values() {
            upsert_run(&mut runs, record.clone());
        }
        runs.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    }
    runs
}

/// The index as it is on disk, without records still waiting to be written.
fn load_saved_runs() -> Vec<RunRecord> {
    let path = runs_path();
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    match serde_json::from_str::<Vec<RunRecord>>(&text) {
        Ok(mut runs) => {
            runs.sort_by(|a, b| b.started_at.cmp(&a.started_at));
            runs
        }
        Err(error) => {
            let salvage = path.with_extension("json.corrupt");
            eprintln!(
                "webhookr: run history at {} is unreadable ({error}); moving it to {}",
                path.display(),
                salvage.display()
            );
            let _ = fs::rename(&path, &salvage);
            Vec::new()
        }
    }
}

/// Persist the run index (newest first, capped).
///
/// Callers must already hold [`RUNS_LOCK`]: `std::sync::Mutex` is not
/// reentrant, so taking it here would deadlock the read-modify-write paths.
fn save_runs_inner(runs: &[RunRecord]) -> Result<()> {
    let mut sorted = runs.to_vec();
    sorted.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    sorted.truncate(500);
    let text = serde_json::to_string_pretty(&sorted)?;
    config::write_atomic(&runs_path(), &text, false)?;
    // `runs` came from `load_runs`, so it carried every unsaved record too.
    UNSAVED.lock().unwrap_or_else(|e| e.into_inner()).clear();
    Ok(())
}

/// Append (or replace) a run record in the index, keyed by run id.
///
/// The whole load-modify-save runs under [`RUNS_LOCK`], so concurrent runs in
/// this process cannot lose each other's records.
pub fn append_run(record: RunRecord) -> Result<()> {
    let _guard = RUNS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut runs = load_runs();
    upsert_run(&mut runs, record.clone());
    save_runs_inner(&runs).inspect_err(|_| keep_unsaved([record]))
}

/// Drop any record with this id, then add this one. Pure, so the
/// replace-by-id contract (the primitive the Telegram-outcome update rides
/// on) can be tested without pointing the global state dir at a fixture.
fn upsert_run(runs: &mut Vec<RunRecord>, record: RunRecord) {
    runs.retain(|r| r.id != record.id);
    runs.push(record);
}

/// Close out runs left `running` by a crashed or restarted daemon.
///
/// Called once at startup. A CLI run that is genuinely still in flight will be
/// marked here too, but that self-heals: its own `finalize` overwrites the
/// record by id when it finishes.
pub fn mark_interrupted_runs() -> Result<()> {
    let _guard = RUNS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut runs = load_runs();
    let mut changed = Vec::new();
    for run in runs.iter_mut().filter(|r| r.status == "running") {
        run.status = "interrupted".to_string();
        run.finished_at = Some(crate::util::now_iso());
        run.message = "daemon restarted while this run was in flight".to_string();
        changed.push(run.clone());
    }
    if !changed.is_empty() {
        save_runs_inner(&runs).inspect_err(|_| keep_unsaved(changed))?;
    }
    Ok(())
}

/// Force-close one run as `cancelled` when no in-flight process owns it.
///
/// For a run this daemon did not start (a CLI run in another process, or a
/// record orphaned by a crash before `mark_interrupted_runs` saw it) there is
/// no cancel signal to trip, so the only thing a web-UI cancel can do is close
/// the record. A genuinely still-running CLI run self-heals: its own
/// `finalize` overwrites the record by id when it finishes.
pub fn force_cancel_run(run_id: &str) -> Result<()> {
    let _guard = RUNS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut runs = load_runs();
    let mut changed = Vec::new();
    for run in runs.iter_mut().filter(|r| r.id == run_id && r.status == "running") {
        run.status = "cancelled".to_string();
        run.finished_at = Some(crate::util::now_iso());
        run.message = "cancelled from the web UI (run started elsewhere or was orphaned)"
            .to_string();
        changed.push(run.clone());
    }
    if !changed.is_empty() {
        save_runs_inner(&runs).inspect_err(|_| keep_unsaved(changed))?;
    }
    Ok(())
}

/// Latest run for a project (if any).
pub fn latest_run(project_id: &str) -> Option<RunRecord> {
    load_runs().into_iter().find(|r| r.project_id == project_id)
}

/// The newest run of every project, keyed by project id.
pub fn latest_by_project() -> HashMap<String, RunRecord> {
    let mut latest = HashMap::new();
    // `load_runs` is newest-first, so the first entry seen per project wins.
    for run in load_runs() {
        latest.entry(run.project_id.clone()).or_insert(run);
    }
    latest
}

/// Read a run's log file into a string (empty if missing).
pub fn read_run_log(run_id: &str) -> String {
    fs::read_to_string(run_log_path(run_id)).unwrap_or_default()
}

/// Read at most the last `max_bytes` of a run's log.
///
/// Polling clients call this every couple of seconds, so reading the whole file
/// each time is wasteful once a `docker build` has produced megabytes. When the
/// file is longer than `max_bytes` the first (probably partial) line is dropped
/// and a marker is prepended, which also guarantees the result starts on a
/// UTF-8 boundary.
pub fn read_run_log_tail(run_id: &str, max_bytes: u64) -> String {
    let path = run_log_path(run_id);
    let Ok(mut file) = fs::File::open(&path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len <= max_bytes {
        let mut text = String::new();
        let _ = file.read_to_string(&mut text);
        return text;
    }

    if file.seek(SeekFrom::Start(len - max_bytes)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity(max_bytes as usize);
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    // Drop through the first newline: that line is truncated, and doing so
    // also lands us on a character boundary.
    let start = buf.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
    let tail = String::from_utf8_lossy(&buf[start..]);
    format!("[... earlier output truncated ...]\n{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, message: &str) -> RunRecord {
        RunRecord {
            id: id.into(),
            project_id: "site".into(),
            started_at: "2026-09-01T00:00:00Z".into(),
            finished_at: Some("2026-09-01T00:00:42Z".into()),
            status: "success".into(),
            duration_ms: 42_000,
            message: message.into(),
            commit: None,
            author: None,
            triggered_by: None,
            telegram: None,
            rollback_to: None,
            branch: None,
        }
    }

    #[test]
    fn appending_replaces_the_record_with_the_same_id() {
        let mut runs = vec![record("run-0", "other"), record("run-1", "first attempt")];

        // The shape the Telegram-outcome update produces: the same run id,
        // reposted with the delivery filled in.
        let mut updated = record("run-1", "first attempt");
        updated.telegram = Some(TelegramDelivery {
            sent: false,
            detail: "HTTP 401 Unauthorized".into(),
        });
        upsert_run(&mut runs, updated);

        assert_eq!(runs.len(), 2, "a repost must not duplicate the row");
        let run_one = runs.iter().find(|r| r.id == "run-1").unwrap();
        assert!(
            run_one
                .telegram
                .as_ref()
                .is_some_and(|delivery| !delivery.sent),
            "the replacement must be the one kept: {run_one:?}"
        );
    }

    #[test]
    fn records_from_before_the_telegram_field_still_parse() {
        let legacy = r#"[{
            "id": "legacy123",
            "project_id": "site",
            "started_at": "2026-08-01T00:00:00Z",
            "finished_at": null,
            "status": "success",
            "duration_ms": 1000,
            "message": "deployed",
            "commit": null
        }]"#;
        let runs: Vec<RunRecord> =
            serde_json::from_str(legacy).expect("an old history must still load");
        assert_eq!(runs.len(), 1);
        assert!(runs[0].telegram.is_none());
        assert!(runs[0].triggered_by.is_none());

        // And it survives the round trip with the new field along.
        let rewritten = serde_json::to_string(&runs).unwrap();
        assert!(rewritten.contains(r#""telegram":null"#), "{rewritten}");
    }
}
