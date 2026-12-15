//! VPS disk-space inspection and cache cleanup.
//!
//! Deploys that build Docker images accumulate BuildKit build cache, dangling
//! `<none>` images, stopped containers, unused networks, and old per-run log
//! files. On a small VPS those quietly fill the disk until a deploy fails (see
//! [`crate::disk`]).
//!
//! Every cleanup action here is deliberately non-destructive to running
//! workloads: **running containers and Docker volumes are never touched**.
//! Passing `all_images = true` extends image pruning from dangling images to
//! all unused images (anything not referenced by an existing container), which
//! reclaims more space at the cost of re-pulling or rebuilding on the next
//! deploy.

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{bail, Result};
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::config;
use crate::disk::{self, FilesystemSpace};
use crate::state::{self, RunRecord};

/// Number of most recent run log files preserved when pruning webhookr's own
/// run logs. Currently-running runs are always kept regardless of this cap.
pub const KEEP_RECENT_RUN_LOGS: usize = 50;

/// Timeout for read-only `docker system df` inspection.
const DOCKER_INSPECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Timeout for each `docker ... prune` command. Large build caches can take a
/// couple of minutes to reclaim on busy VPS disks.
const DOCKER_PRUNE_TIMEOUT: Duration = Duration::from_secs(300);

/// Prevents overlapping cache-cleanup runs (e.g. double-clicking the Web UI
/// button) from racing each other on the Docker daemon.
static CLEAR_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Which caches to clear during a [`clear`] run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearOptions {
    /// Prune Docker / BuildKit build cache (`docker builder prune --all --force`).
    pub build_cache: bool,
    /// Prune stopped Docker containers (`docker container prune --force`).
    pub unused_containers: bool,
    /// Prune unused Docker images (`docker image prune --force`, or `--all`
    /// when [`Self::all_images`] is also set).
    pub unused_images: bool,
    /// When `true` (and [`Self::unused_images`] is `true`), remove *all* images
    /// not referenced by any container rather than only dangling `<none>`
    /// images.
    pub all_images: bool,
    /// Prune unused Docker networks (`docker network prune --force`).
    pub unused_networks: bool,
    /// Prune orphaned and old webhookr run log files (keeping active runs and
    /// the newest [`KEEP_RECENT_RUN_LOGS`] runs).
    pub run_logs: bool,
}

impl Default for ClearOptions {
    fn default() -> Self {
        Self {
            build_cache: true,
            unused_containers: true,
            unused_images: true,
            all_images: false,
            unused_networks: true,
            run_logs: true,
        }
    }
}

impl ClearOptions {
    /// Standard cleanup plus all unused tagged Docker images (`--all`).
    pub fn aggressive() -> Self {
        Self {
            all_images: true,
            ..Self::default()
        }
    }

    /// Only Docker build cache.
    pub fn build_cache_only() -> Self {
        Self {
            build_cache: true,
            unused_containers: false,
            unused_images: false,
            all_images: false,
            unused_networks: false,
            run_logs: false,
        }
    }

    /// Only Docker caches/resources (no webhookr run-log cleanup).
    pub fn docker_only(all_images: bool) -> Self {
        Self {
            build_cache: true,
            unused_containers: true,
            unused_images: true,
            all_images,
            unused_networks: true,
            run_logs: false,
        }
    }

    /// Only webhookr's old/orphaned run logs (no Docker commands).
    pub fn logs_only() -> Self {
        Self {
            build_cache: false,
            unused_containers: false,
            unused_images: false,
            all_images: false,
            unused_networks: false,
            run_logs: true,
        }
    }

    /// Whether at least one cleanup target is enabled.
    pub fn any_enabled(&self) -> bool {
        self.build_cache
            || self.unused_containers
            || self.unused_images
            || self.unused_networks
            || self.run_logs
    }

    /// Whether any Docker-backed cleanup target is enabled.
    pub fn touches_docker(&self) -> bool {
        self.build_cache || self.unused_containers || self.unused_images || self.unused_networks
    }
}

/// One row from `docker system df --format '{{json .}}'`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerUsageRow {
    pub kind: String,
    pub total_count: String,
    pub active: String,
    pub size: String,
    pub reclaimable: String,
    pub reclaimable_bytes: Option<u64>,
}

/// Summary of webhookr's local run log directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunLogsUsage {
    pub total_files: usize,
    pub total_bytes: u64,
    pub reclaimable_files: usize,
    pub reclaimable_bytes: u64,
}

/// Read-only snapshot of disk space, Docker usage, and webhookr run logs.
#[derive(Debug, Clone)]
pub struct CacheSnapshot {
    pub filesystems: Vec<FilesystemSpace>,
    pub docker_available: bool,
    pub docker_error: Option<String>,
    pub docker_rows: Vec<DockerUsageRow>,
    pub run_logs: RunLogsUsage,
}

impl CacheSnapshot {
    /// Best-effort estimate of total reclaimable bytes across Docker
    /// (excluding Local Volumes, which webhookr never prunes) and old run logs.
    pub fn estimated_reclaimable_bytes(&self) -> u64 {
        let docker_bytes: u64 = self
            .docker_rows
            .iter()
            .filter(|row| !row.kind.eq_ignore_ascii_case("Local Volumes"))
            .filter_map(|row| row.reclaimable_bytes)
            .sum();
        docker_bytes.saturating_add(self.run_logs.reclaimable_bytes)
    }
}

/// Outcome of one cleanup step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepStatus {
    Cleaned,
    Skipped,
    Failed,
}

/// Result of a single cleanup step inside [`ClearReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepResult {
    pub label: String,
    pub status: StepStatus,
    pub reclaimed_bytes: u64,
    pub detail: String,
}

/// Full report returned by [`clear`].
#[derive(Debug, Clone)]
pub struct ClearReport {
    pub steps: Vec<StepResult>,
    pub total_reclaimed_bytes: u64,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
}

impl ClearReport {
    /// Whether any step failed.
    pub fn has_failures(&self) -> bool {
        self.steps.iter().any(|s| s.status == StepStatus::Failed)
    }

    /// One-line summary suitable for alerts and banners.
    pub fn summary(&self) -> String {
        let cleaned = self
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Cleaned)
            .count();
        let failed = self
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Failed)
            .count();
        let mut msg = format!(
            "Reclaimed {} across {} cleanup step(s)",
            disk::human_bytes(self.total_reclaimed_bytes),
            cleaned
        );
        if failed > 0 {
            msg.push_str(&format!(" ({failed} failed)"));
        }
        if let (Some(before), Some(after)) = (self.free_before, self.free_after) {
            msg.push_str(&format!(
                ". Free disk space: {} -> {}",
                disk::human_bytes(before),
                disk::human_bytes(after)
            ));
        }
        msg
    }
}

/// Inspect current filesystem free space, Docker disk usage, and webhookr run
/// log usage without modifying anything.
pub async fn inspect() -> CacheSnapshot {
    let filesystems = disk::monitored_filesystems();
    let runs = state::load_runs();
    let run_logs = inspect_run_logs(&state::runs_log_dir(), &runs);
    let (docker_available, docker_error, docker_rows) = inspect_docker().await;

    CacheSnapshot {
        filesystems,
        docker_available,
        docker_error,
        docker_rows,
        run_logs,
    }
}

/// Fast local-only inspection (filesystem free space + webhookr run logs, no
/// Docker subprocess). Used for rendering pages synchronously without blocking
/// on the Docker daemon.
pub fn inspect_local() -> (Vec<FilesystemSpace>, RunLogsUsage) {
    let filesystems = disk::monitored_filesystems();
    let runs = state::load_runs();
    let run_logs = inspect_run_logs(&state::runs_log_dir(), &runs);
    (filesystems, run_logs)
}

/// Clear the selected caches and return a per-step breakdown of reclaimed
/// space. Never removes running containers or Docker volumes.
pub async fn clear(opts: &ClearOptions) -> Result<ClearReport> {
    if !opts.any_enabled() {
        bail!("select at least one cache target to clear");
    }

    let Ok(_guard) = CLEAR_LOCK.try_lock() else {
        bail!("a cache cleanup is already running — wait for it to finish");
    };

    let free_before = primary_free_bytes();
    let mut steps = Vec::new();

    // Check Docker availability once if any Docker target is requested so we
    // don't repeat the same "docker not found" / "daemon unreachable" error
    // four times when Docker isn't installed or running.
    let docker_probe = if opts.touches_docker() {
        probe_docker().await
    } else {
        DockerProbe::Ready
    };

    if opts.build_cache {
        steps.push(match &docker_probe {
            DockerProbe::Ready => {
                run_docker_prune(
                    "Docker build cache",
                    &["builder", "prune", "--all", "--force"],
                )
                .await
            }
            DockerProbe::Missing => skipped_step("Docker build cache", "docker not found on PATH"),
            DockerProbe::DaemonError(err) => failed_step("Docker build cache", err),
        });
    }

    if opts.unused_containers {
        steps.push(match &docker_probe {
            DockerProbe::Ready => {
                run_docker_prune("Stopped containers", &["container", "prune", "--force"]).await
            }
            DockerProbe::Missing => skipped_step("Stopped containers", "docker not found on PATH"),
            DockerProbe::DaemonError(err) => failed_step("Stopped containers", err),
        });
    }

    if opts.unused_images {
        let (label, args): (&str, &[&str]) = if opts.all_images {
            (
                "All unused Docker images",
                &["image", "prune", "--all", "--force"],
            )
        } else {
            ("Dangling Docker images", &["image", "prune", "--force"])
        };
        steps.push(match &docker_probe {
            DockerProbe::Ready => run_docker_prune(label, args).await,
            DockerProbe::Missing => skipped_step(label, "docker not found on PATH"),
            DockerProbe::DaemonError(err) => failed_step(label, err),
        });
    }

    if opts.unused_networks {
        steps.push(match &docker_probe {
            DockerProbe::Ready => {
                run_docker_prune("Unused Docker networks", &["network", "prune", "--force"]).await
            }
            DockerProbe::Missing => {
                skipped_step("Unused Docker networks", "docker not found on PATH")
            }
            DockerProbe::DaemonError(err) => failed_step("Unused Docker networks", err),
        });
    }

    if opts.run_logs {
        let runs = state::load_runs();
        steps.push(clean_run_logs(&state::runs_log_dir(), &runs));
    }

    let total_reclaimed_bytes = steps
        .iter()
        .map(|s| s.reclaimed_bytes)
        .fold(0u64, u64::saturating_add);
    let free_after = primary_free_bytes();

    Ok(ClearReport {
        steps,
        total_reclaimed_bytes,
        free_before,
        free_after,
    })
}

fn primary_free_bytes() -> Option<u64> {
    let docker = Path::new("/var/lib/docker");
    if docker.exists() {
        disk::available_bytes(docker).or_else(|| disk::available_bytes(&config::state_dir()))
    } else {
        disk::available_bytes(&config::state_dir())
    }
}

fn skipped_step(label: &str, detail: &str) -> StepResult {
    StepResult {
        label: label.to_string(),
        status: StepStatus::Skipped,
        reclaimed_bytes: 0,
        detail: detail.to_string(),
    }
}

fn failed_step(label: &str, detail: &str) -> StepResult {
    StepResult {
        label: label.to_string(),
        status: StepStatus::Failed,
        reclaimed_bytes: 0,
        detail: detail.to_string(),
    }
}

enum DockerProbe {
    Ready,
    Missing,
    DaemonError(String),
}

async fn probe_docker() -> DockerProbe {
    let future = Command::new("docker")
        .args(["info", "--format", "{{.ID}}"])
        .stdin(Stdio::null())
        .output();

    match tokio::time::timeout(DOCKER_INSPECT_TIMEOUT, future).await {
        Ok(Ok(out)) if out.status.success() => DockerProbe::Ready,
        Ok(Ok(out)) => DockerProbe::DaemonError(first_meaningful_line(
            &String::from_utf8_lossy(&out.stderr),
            &String::from_utf8_lossy(&out.stdout),
            "docker daemon is not reachable",
        )),
        Ok(Err(e)) if e.kind() == ErrorKind::NotFound => DockerProbe::Missing,
        Ok(Err(e)) => DockerProbe::DaemonError(format!("could not invoke docker: {e}")),
        Err(_) => DockerProbe::DaemonError("timed out contacting the docker daemon".to_string()),
    }
}

async fn inspect_docker() -> (bool, Option<String>, Vec<DockerUsageRow>) {
    let future = Command::new("docker")
        .args(["system", "df", "--format", "{{json .}}"])
        .stdin(Stdio::null())
        .output();

    match tokio::time::timeout(DOCKER_INSPECT_TIMEOUT, future).await {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let rows = parse_docker_df_json(&stdout);
            (true, None, rows)
        }
        Ok(Ok(out)) => {
            let msg = first_meaningful_line(
                &String::from_utf8_lossy(&out.stderr),
                &String::from_utf8_lossy(&out.stdout),
                "docker system df failed",
            );
            (false, Some(msg), Vec::new())
        }
        Ok(Err(e)) if e.kind() == ErrorKind::NotFound => (
            false,
            Some("docker not found on PATH".to_string()),
            Vec::new(),
        ),
        Ok(Err(e)) => (
            false,
            Some(format!("could not invoke docker: {e}")),
            Vec::new(),
        ),
        Err(_) => (
            false,
            Some("timed out running `docker system df`".to_string()),
            Vec::new(),
        ),
    }
}

async fn run_docker_prune(label: &str, args: &[&str]) -> StepResult {
    let future = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output();

    match tokio::time::timeout(DOCKER_PRUNE_TIMEOUT, future).await {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = format!("{stdout}\n{stderr}");
            let reclaimed = parse_reclaimed_bytes(&combined).unwrap_or(0);
            let detail = summarize_prune_output(&stdout, reclaimed, args[0] == "network");
            StepResult {
                label: label.to_string(),
                status: StepStatus::Cleaned,
                reclaimed_bytes: reclaimed,
                detail,
            }
        }
        Ok(Ok(out)) => failed_step(
            label,
            &first_meaningful_line(
                &String::from_utf8_lossy(&out.stderr),
                &String::from_utf8_lossy(&out.stdout),
                &format!("docker {} failed", args.join(" ")),
            ),
        ),
        Ok(Err(e)) if e.kind() == ErrorKind::NotFound => {
            skipped_step(label, "docker not found on PATH")
        }
        Ok(Err(e)) => failed_step(label, &format!("could not invoke docker: {e}")),
        Err(_) => failed_step(
            label,
            &format!(
                "timed out after {}s",
                DOCKER_PRUNE_TIMEOUT.as_secs()
            ),
        ),
    }
}

fn summarize_prune_output(stdout: &str, reclaimed: u64, is_network: bool) -> String {
    if is_network {
        let deleted = count_deleted_items(stdout, "Deleted Networks:");
        return match deleted {
            0 => "no unused networks".to_string(),
            1 => "removed 1 unused network".to_string(),
            n => format!("removed {n} unused networks"),
        };
    }
    if reclaimed > 0 {
        format!("reclaimed {}", disk::human_bytes(reclaimed))
    } else {
        "nothing to reclaim".to_string()
    }
}

/// Count non-empty lines following a Docker section header such as
/// `Deleted Networks:` until a blank line or another `Total...:` line.
fn count_deleted_items(output: &str, header: &str) -> usize {
    let mut in_section = false;
    let mut count = 0;
    for raw in output.lines() {
        let line = raw.trim();
        if !in_section {
            if line.eq_ignore_ascii_case(header) {
                in_section = true;
            }
            continue;
        }
        if line.is_empty() || line.starts_with("Total") {
            break;
        }
        count += 1;
    }
    count
}

fn first_meaningful_line(stderr: &str, stdout: &str, fallback: &str) -> String {
    stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

// ----- Docker JSON / size parsers (pure) ---------------------------------

#[derive(Deserialize)]
struct RawDockerDfRow {
    #[serde(rename = "Type", default)]
    kind: String,
    #[serde(rename = "TotalCount", default)]
    total_count: String,
    #[serde(rename = "Active", default)]
    active: String,
    #[serde(rename = "Size", default)]
    size: String,
    #[serde(rename = "Reclaimable", default)]
    reclaimable: String,
}

/// Parse `docker system df --format '{{json .}}'` output (NDJSON or JSON array).
pub fn parse_docker_df_json(output: &str) -> Vec<DockerUsageRow> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let raw_rows: Vec<RawDockerDfRow> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed).unwrap_or_default()
    } else {
        trimmed
            .lines()
            .filter_map(|line| serde_json::from_str::<RawDockerDfRow>(line.trim()).ok())
            .collect()
    };

    raw_rows
        .into_iter()
        .filter(|r| !r.kind.is_empty())
        .map(|r| {
            // Reclaimable looks like `"1.23GB (45%)"` or `"0B"`.
            let size_token = r.reclaimable.split('(').next().unwrap_or("").trim();
            let reclaimable_bytes = parse_docker_size(size_token);
            DockerUsageRow {
                kind: r.kind,
                total_count: r.total_count,
                active: r.active,
                size: r.size,
                reclaimable: r.reclaimable,
                reclaimable_bytes,
            }
        })
        .collect()
}

/// Extract the reclaimed byte count from `docker ... prune` output.
///
/// Handles both `"Total reclaimed space: 1.42GB"` (container/image/system/modern
/// builder prune) and `"Total:  1.42GB"` (older BuildKit builder prune).
pub fn parse_reclaimed_bytes(output: &str) -> Option<u64> {
    for line in output.lines().rev() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Total reclaimed space:")
            .or_else(|| trimmed.strip_prefix("Total:"))
        {
            if let Some(bytes) = parse_docker_size(rest.trim()) {
                return Some(bytes);
            }
        }
    }
    None
}

/// Parse a Docker human-readable byte size (e.g. `"0B"`, `"412.5MB"`,
/// `"1.423GB"`, `"512 KiB"`).
///
/// Docker's `go-units.HumanSize` emits SI units (`kB`, `MB`, `GB`, `TB`), while
/// binary units (`KiB`, `MiB`, `GiB`, `TiB`) are also accepted.
pub fn parse_docker_size(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }

    let split_at = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num_part, unit_part) = s.split_at(split_at);
    let value: f64 = num_part.trim().parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }

    let multiplier: f64 = match unit_part.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "kb" | "k" => 1_000.0,
        "mb" | "m" => 1_000_000.0,
        "gb" | "g" => 1_000_000_000.0,
        "tb" | "t" => 1_000_000_000_000.0,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };

    Some((value * multiplier).round() as u64)
}

// ----- Webhookr run-log cleanup ------------------------------------------

/// Run ids whose log files must be kept: every currently running run, plus the
/// newest [`KEEP_RECENT_RUN_LOGS`] runs from the index.
fn protected_run_ids(runs: &[RunRecord]) -> HashSet<&str> {
    let mut keep = HashSet::new();
    for run in runs.iter().take(KEEP_RECENT_RUN_LOGS) {
        keep.insert(run.id.as_str());
    }
    for run in runs.iter().filter(|r| r.status == "running") {
        keep.insert(run.id.as_str());
    }
    keep
}

/// Inspect webhookr's per-run log directory without deleting anything.
pub fn inspect_run_logs(log_dir: &Path, runs: &[RunRecord]) -> RunLogsUsage {
    let Ok(entries) = fs::read_dir(log_dir) else {
        return RunLogsUsage::default();
    };
    let keep = protected_run_ids(runs);
    let mut usage = RunLogsUsage::default();

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("log") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let size = meta.len();
        usage.total_files += 1;
        usage.total_bytes = usage.total_bytes.saturating_add(size);

        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if !keep.contains(stem) {
            usage.reclaimable_files += 1;
            usage.reclaimable_bytes = usage.reclaimable_bytes.saturating_add(size);
        }
    }

    usage
}

/// Delete orphaned and old `.log` files in `log_dir`, preserving active runs
/// and the newest [`KEEP_RECENT_RUN_LOGS`] runs.
pub fn clean_run_logs(log_dir: &Path, runs: &[RunRecord]) -> StepResult {
    const LABEL: &str = "Old webhookr run logs";
    let entries = match fs::read_dir(log_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return StepResult {
                label: LABEL.to_string(),
                status: StepStatus::Cleaned,
                reclaimed_bytes: 0,
                detail: "no log files to clean".to_string(),
            };
        }
        Err(e) => return failed_step(LABEL, &format!("could not read log dir: {e}")),
    };

    let keep = protected_run_ids(runs);
    let mut removed_files = 0usize;
    let mut reclaimed_bytes = 0u64;
    let mut errors = 0usize;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("log") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if keep.contains(stem) {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                removed_files += 1;
                reclaimed_bytes = reclaimed_bytes.saturating_add(meta.len());
            }
            Err(_) => {
                errors += 1;
            }
        }
    }

    let detail = if removed_files == 0 && errors == 0 {
        "nothing to clean".to_string()
    } else if errors > 0 {
        format!(
            "removed {removed_files} file(s) ({}), {errors} failed",
            disk::human_bytes(reclaimed_bytes)
        )
    } else {
        format!(
            "removed {removed_files} file(s) ({})",
            disk::human_bytes(reclaimed_bytes)
        )
    };

    StepResult {
        label: LABEL.to_string(),
        status: if errors > 0 && removed_files == 0 {
            StepStatus::Failed
        } else {
            StepStatus::Cleaned
        },
        reclaimed_bytes,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_run(id: &str, status: &str) -> RunRecord {
        RunRecord {
            id: id.into(),
            project_id: "app".into(),
            started_at: "2026-09-01T00:00:00Z".into(),
            finished_at: (status != "running").then(|| "2026-09-01T00:01:00Z".into()),
            status: status.into(),
            duration_ms: 1000,
            message: "ok".into(),
            commit: None,
            author: None,
            triggered_by: None,
            telegram: None,
            rollback_to: None,
            branch: None,
        }
    }

    #[test]
    fn parses_docker_sizes_in_decimal_and_binary_units() {
        assert_eq!(parse_docker_size("0B"), Some(0));
        assert_eq!(parse_docker_size("512B"), Some(512));
        assert_eq!(parse_docker_size("12.5kB"), Some(12_500));
        assert_eq!(parse_docker_size("412.5MB"), Some(412_500_000));
        assert_eq!(parse_docker_size("1.423GB"), Some(1_423_000_000));
        assert_eq!(parse_docker_size("2 GiB"), Some(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_docker_size("512KiB"), Some(512 * 1024));
        assert_eq!(parse_docker_size(""), None);
        assert_eq!(parse_docker_size("not-a-size"), None);
    }

    #[test]
    fn extracts_reclaimed_bytes_from_docker_prune_outputs() {
        let modern = "\
Deleted Images:
deleted: sha256:abc

Total reclaimed space: 642.5MB
";
        assert_eq!(parse_reclaimed_bytes(modern), Some(642_500_000));

        let legacy_buildkit = "\
ID\t\t\t\t\t\tRECLAIMABLE\tSIZE\t\tLAST ACCESSED
abc123\t\t\t\t\t\ttrue\t\t1.2GB\t\t3 days ago
Total:\t1.2GB
";
        assert_eq!(parse_reclaimed_bytes(legacy_buildkit), Some(1_200_000_000));
        assert_eq!(parse_reclaimed_bytes("Total reclaimed space: 0B\n"), Some(0));
        assert_eq!(parse_reclaimed_bytes("Deleted Networks:\napp_net\n"), None);
    }

    #[test]
    fn parses_docker_system_df_ndjson_and_array() {
        let ndjson = r#"
{"Active":"2","Reclaimable":"1.5GB (50%)","Size":"3GB","TotalCount":"4","Type":"Images"}
{"Active":"2","Reclaimable":"0B (0%)","Size":"10MB","TotalCount":"2","Type":"Containers"}
{"Active":"1","Reclaimable":"500MB (50%)","Size":"1GB","TotalCount":"2","Type":"Local Volumes"}
{"Active":"0","Reclaimable":"2.5GB","Size":"2.5GB","TotalCount":"18","Type":"Build Cache"}
"#;
        let rows = parse_docker_df_json(ndjson);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].kind, "Images");
        assert_eq!(rows[0].reclaimable_bytes, Some(1_500_000_000));
        assert_eq!(rows[3].kind, "Build Cache");
        assert_eq!(rows[3].reclaimable_bytes, Some(2_500_000_000));

        // Estimated reclaimable ignores Local Volumes because webhookr never prunes them.
        let snap = CacheSnapshot {
            filesystems: Vec::new(),
            docker_available: true,
            docker_error: None,
            docker_rows: rows,
            run_logs: RunLogsUsage {
                total_files: 10,
                total_bytes: 20_000,
                reclaimable_files: 3,
                reclaimable_bytes: 5_000,
            },
        };
        assert_eq!(
            snap.estimated_reclaimable_bytes(),
            1_500_000_000 + 2_500_000_000 + 5_000
        );

        let array_json = r#"[{"Active":"0","Reclaimable":"100MB","Size":"100MB","TotalCount":"1","Type":"Build Cache"}]"#;
        let arr_rows = parse_docker_df_json(array_json);
        assert_eq!(arr_rows.len(), 1);
        assert_eq!(arr_rows[0].reclaimable_bytes, Some(100_000_000));
    }

    #[test]
    fn counts_deleted_networks_accurately() {
        let out = "Deleted Networks:\nnet_a\nnet_b\n\n";
        assert_eq!(count_deleted_items(out, "Deleted Networks:"), 2);
        assert_eq!(count_deleted_items("", "Deleted Networks:"), 0);
    }

    #[test]
    fn run_log_cleanup_keeps_active_and_recent_and_deletes_orphans_and_old() {
        let dir = std::env::temp_dir().join(format!(
            "webhookr-cache-logs-{}",
            crate::util::new_run_id()
        ));
        fs::create_dir_all(&dir).unwrap();

        // Build 55 finished runs (newest first) plus one older still-running run.
        let mut runs: Vec<RunRecord> = (0..55)
            .map(|i| fake_run(&format!("run-{i:03}"), "success"))
            .collect();
        runs.push(fake_run("run-active-old", "running"));

        // Write log files for:
        // - newest run (kept)
        // - 52nd finished run (beyond KEEP_RECENT_RUN_LOGS -> deleted)
        // - older still-running run (kept even though index >= 50)
        // - orphaned log not in runs.json (deleted)
        // - non-.log file (untouched)
        fs::write(dir.join("run-000.log"), "recent-log").unwrap();
        fs::write(dir.join("run-052.log"), "old-finished-log").unwrap();
        fs::write(dir.join("run-active-old.log"), "active-log").unwrap();
        fs::write(dir.join("orphan-999.log"), "orphaned-log-bytes").unwrap();
        fs::write(dir.join("README.txt"), "not a log").unwrap();

        let before = inspect_run_logs(&dir, &runs);
        assert_eq!(before.total_files, 4);
        assert_eq!(before.reclaimable_files, 2);
        assert_eq!(
            before.reclaimable_bytes,
            ("old-finished-log".len() + "orphaned-log-bytes".len()) as u64
        );

        let result = clean_run_logs(&dir, &runs);
        assert_eq!(result.status, StepStatus::Cleaned);
        assert_eq!(result.reclaimed_bytes, before.reclaimable_bytes);

        assert!(dir.join("run-000.log").exists());
        assert!(dir.join("run-active-old.log").exists());
        assert!(dir.join("README.txt").exists());
        assert!(!dir.join("run-052.log").exists());
        assert!(!dir.join("orphan-999.log").exists());

        let after = inspect_run_logs(&dir, &runs);
        assert_eq!(after.total_files, 2);
        assert_eq!(after.reclaimable_files, 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn clear_refuses_when_no_targets_selected() {
        let opts = ClearOptions {
            build_cache: false,
            unused_containers: false,
            unused_images: false,
            all_images: false,
            unused_networks: false,
            run_logs: false,
        };
        let err = clear(&opts).await.unwrap_err();
        assert!(err.to_string().contains("at least one"));
    }
}
