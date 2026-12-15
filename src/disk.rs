//! Free-space checks, so a full disk fails a run loudly instead of wedging it.
//!
//! A deploy that fills the disk rarely dies cleanly: a build blocks on a write
//! that never succeeds, the run log stops growing, and the run history cannot
//! record the outcome — the run just sits at `running` until someone cancels
//! it. Every step therefore checks the filesystems it writes to before it
//! starts and keeps checking while it runs (see
//! [`crate::executor::exec_streams`]), and the admin UI shows a banner while
//! space is low.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Below this much free space a step is refused or stopped. Small on purpose:
/// it means "effectively full", not "getting tight", so a lean box is never
/// blocked from deploying while it still has room to.
pub const MIN_FREE_BYTES: u64 = 32 * 1024 * 1024;

/// Below this the admin UI warns, before a deploy is refused.
pub const WARN_FREE_BYTES: u64 = 1024 * 1024 * 1024;

/// How often a running step re-checks free space.
pub const CHECK_EVERY: Duration = Duration::from_secs(5);

/// Bytes an unprivileged process can still write on the filesystem holding
/// `path`. A path that does not exist yet (a checkout about to be cloned) is
/// measured at its nearest existing ancestor. `None` when it cannot be read.
pub fn available_bytes(path: &Path) -> Option<u64> {
    filesystem_bytes(path).map(|(_, avail)| avail)
}

/// `(total_bytes, available_bytes)` on the filesystem holding `path` (or its
/// nearest existing ancestor). `None` when `statvfs` cannot read it.
pub fn filesystem_bytes(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;

    let existing = path.ancestors().find(|p| p.exists())?;
    let c_path = std::ffi::CString::new(existing.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statvfs` only writes into the zeroed struct we own, and the
    // path is a valid NUL-terminated string for the duration of the call.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    // The field widths differ between Linux and macOS.
    #[allow(clippy::unnecessary_cast)]
    let total = (stat.f_blocks as u64).saturating_mul(stat.f_frsize as u64);
    #[allow(clippy::unnecessary_cast)]
    let avail = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
    Some((total, avail))
}

/// Free and total space for one monitored filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesystemSpace {
    pub path: PathBuf,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

/// Free/total space for webhookr's state dir and Docker's data root (when
/// local), deduplicated by backing filesystem device so a single-partition VPS
/// is reported once rather than twice with identical numbers.
pub fn monitored_filesystems() -> Vec<FilesystemSpace> {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;

    let mut seen_devs = HashSet::new();
    let mut out = Vec::new();
    for path in data_paths() {
        let Some(existing) = path.ancestors().find(|p| p.exists()) else {
            continue;
        };
        if let Ok(meta) = std::fs::metadata(existing) {
            if !seen_devs.insert(meta.dev()) {
                continue;
            }
        }
        if let Some((total_bytes, available_bytes)) = filesystem_bytes(&path) {
            out.push(FilesystemSpace {
                path,
                total_bytes,
                available_bytes,
            });
        }
    }
    out
}

/// The filesystems a run writes to: the step's working directory, webhookr's
/// state (run logs and history), and Docker's data root when it is local.
pub fn watched_paths(cwd: &Path) -> Vec<PathBuf> {
    let mut paths = vec![cwd.to_path_buf()];
    paths.extend(data_paths());
    paths
}

/// webhookr's state directory, plus Docker's data root when it is local.
fn data_paths() -> Vec<PathBuf> {
    let mut paths = vec![crate::config::state_dir()];
    let docker = Path::new("/var/lib/docker");
    if docker.exists() {
        paths.push(docker.to_path_buf());
    }
    paths
}

/// A message naming the first of `paths` with less than `min_free` bytes
/// free, or `None` when they all have room (or cannot be measured).
pub fn low_space(paths: &[PathBuf], min_free: u64) -> Option<String> {
    paths.iter().find_map(|path| {
        let free = available_bytes(path)?;
        (free < min_free).then(|| out_of_space_message(path, free))
    })
}

/// What the operator reads when a step is refused or stopped.
fn out_of_space_message(path: &Path, free: u64) -> String {
    format!(
        "server is out of disk space: {} free on the filesystem holding {} — free some \
         space (e.g. `webhookr clear-cache` or `docker system prune`) and run again",
        human_bytes(free),
        path.display()
    )
}

/// The admin UI's banner text while any watched filesystem is low, with
/// whether it is already below the refusal threshold.
pub fn status() -> Option<(bool, String)> {
    data_paths().iter().find_map(|path| {
        let free = available_bytes(path)?;
        if free < MIN_FREE_BYTES {
            Some((
                true,
                format!(
                    "The server is out of disk space ({} free on the filesystem holding {}). \
                     Deploys will fail until space is freed.",
                    human_bytes(free),
                    path.display()
                ),
            ))
        } else if free < WARN_FREE_BYTES {
            Some((
                false,
                format!(
                    "The server is low on disk space ({} free on the filesystem holding {}).",
                    human_bytes(free),
                    path.display()
                ),
            ))
        } else {
            None
        }
    })
}

/// Whether `error` (or anything in its cause chain) is a full disk.
pub fn is_disk_full(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(is_disk_full_io)
}

/// Whether an I/O error is a full disk (or an exhausted quota).
pub fn is_disk_full_io(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    )
}

pub fn human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_a_real_filesystem_and_a_path_not_yet_created() {
        let tmp = std::env::temp_dir();
        assert!(available_bytes(&tmp).is_some_and(|free| free > 0));
        let missing = tmp.join("webhookr-disk-missing").join("deeper");
        assert!(available_bytes(&missing).is_some());
    }

    #[test]
    fn low_space_names_the_full_filesystem() {
        let tmp = std::env::temp_dir();
        assert!(low_space(std::slice::from_ref(&tmp), 0).is_none());
        let message = low_space(&[tmp], u64::MAX).expect("nothing has u64::MAX free");
        assert!(
            message.starts_with("server is out of disk space"),
            "{message}"
        );
    }

    #[test]
    fn recognises_a_full_disk_through_context() {
        let io = std::io::Error::from(std::io::ErrorKind::StorageFull);
        let error = anyhow::Error::new(io).context("failed to write runs.json");
        assert!(is_disk_full(&error));
        assert!(!is_disk_full(&anyhow::anyhow!("something else")));
    }

    #[test]
    fn sizes_read_as_sizes() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(512 * 1024), "512 KiB");
        assert_eq!(human_bytes(20 * 1024 * 1024), "20 MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024 / 2), "1.5 GiB");
    }
}
