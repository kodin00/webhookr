//! Small shared helpers.

use chrono::Utc;
use std::path::Path;
use std::process::{Command, Stdio};
use uuid::Uuid;

/// Serializes tests that redirect `config::state_dir()` through the
/// process-wide `WEBHOOKR_STATE_DIR` env var: the variable is global to the
/// process, so two such tests running in parallel (the default test harness)
/// would write into each other's directories.
#[cfg(test)]
pub(crate) static STATE_DIR_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Serializes tests that redirect `config::config_dir()` through the
/// process-wide `WEBHOOKR_CONFIG_DIR` env var — same reasoning as
/// [`STATE_DIR_TEST_LOCK`].
#[cfg(test)]
pub(crate) static CONFIG_DIR_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Current UTC timestamp as an RFC3339 string (second precision).
pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// How long ago an RFC3339 timestamp was, in the coarse form both UIs scan by:
/// `just now`, `5m ago`, `3h ago`, `2d ago`. A timestamp that does not parse
/// (a hand-edited history file) passes through untouched.
pub fn ago(iso: &str) -> String {
    let Ok(then) = chrono::DateTime::parse_from_rfc3339(iso) else {
        return iso.to_string();
    };
    let minutes = Utc::now()
        .signed_duration_since(then.to_utc())
        .num_minutes()
        .max(0);
    match minutes {
        0 => "just now".to_string(),
        1..=59 => format!("{minutes}m ago"),
        60..=1439 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1440),
    }
}

/// Generate a fresh webhook secret (32 hex chars, ~128 bits of entropy).
pub fn generate_secret() -> String {
    Uuid::new_v4().simple().to_string()
}

/// Generate a unique run id.
pub fn new_run_id() -> String {
    Uuid::new_v4().simple().to_string()
}

/// Strip ANSI escape sequences and stray carriage returns from command output.
///
/// Deploy logs come straight from `git` and `docker`, which emit colour codes
/// and progress-bar redraws. Rendered into HTML those show up as `[0m` litter,
/// so drop them before display.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => {
                // CSI sequences: ESC [ params... final-byte in @..~
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                } else {
                    // Other escapes (e.g. ESC ] ... BEL): drop to the terminator.
                    for next in chars.by_ref() {
                        if next == '\x07' || next == '\n' {
                            break;
                        }
                    }
                }
            }
            // A bare CR is a progress-bar redraw; keep CRLF line endings intact.
            '\r' if chars.peek() != Some(&'\n') => {}
            _ => out.push(ch),
        }
    }
    out
}

/// Constant-time byte comparison (does not short-circuit on length or content).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let min = a.len().min(b.len());
    for i in 0..min {
        diff |= (a[i] ^ b[i]) as usize;
    }
    diff == 0
}

/// What [`detect_git_folder`] could learn about a directory on disk. Every
/// field is `None` when it could not be determined.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetectedGitFolder {
    pub repository: Option<String>,
    pub branch: Option<String>,
    pub compose_file: Option<String>,
}

/// Strip embedded credentials from a remote URL.
///
/// `https://user:token@host/repo.git` becomes `https://host/repo.git`, so a
/// token sitting in a checkout's `.git/config` is never copied into
/// `config.json`. SSH-style remotes (`git@github.com:owner/repo.git`) carry no
/// secret and are returned unchanged.
pub fn sanitize_remote_url(raw: &str) -> String {
    let trimmed = raw.trim();
    for scheme in ["https://", "http://"] {
        if let Some(rest) = trimmed.strip_prefix(scheme) {
            let authority_end = rest.find('/').unwrap_or(rest.len());
            let (authority, tail) = rest.split_at(authority_end);
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            return format!("{scheme}{host}{tail}");
        }
    }
    trimmed.to_string()
}

/// Run `git -C <path> <args>` with no stdin/stderr, returning trimmed stdout
/// on success.
fn git_stdout(path: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Best-effort inspection of an existing checkout: its remote URL (sanitized),
/// current branch, and Compose file. Used to pre-fill the add-project forms.
pub fn detect_git_folder(path: &Path) -> DetectedGitFolder {
    if !path.is_dir() {
        return DetectedGitFolder::default();
    }

    let url = git_stdout(path, &["remote", "get-url", "origin"]).or_else(|| {
        let remotes = git_stdout(path, &["remote"])?;
        let name = remotes.lines().map(str::trim).find(|l| !l.is_empty())?;
        git_stdout(path, &["remote", "get-url", name])
    });
    let repository = url
        .map(|u| sanitize_remote_url(&u))
        .filter(|u| !u.is_empty());

    let branch = git_stdout(path, &["branch", "--show-current"]);

    let compose_file = [
        "compose.yaml",
        "compose.yml",
        "docker-compose.yml",
        "docker-compose.yaml",
    ]
    .into_iter()
    .find(|name| path.join(name).is_file())
    .map(str::to_string);

    DetectedGitFolder {
        repository,
        branch,
        compose_file,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    #[test]
    fn sanitize_remote_url_strips_embedded_credentials() {
        assert_eq!(
            sanitize_remote_url("https://ghp_secret@github.com/me/site.git"),
            "https://github.com/me/site.git"
        );
        assert_eq!(
            sanitize_remote_url("https://github.com/me/site.git"),
            "https://github.com/me/site.git"
        );
        assert_eq!(
            sanitize_remote_url("  http://user:p%40ss@example.com:8080/me/site.git\n"),
            "http://example.com:8080/me/site.git"
        );
        assert_eq!(
            sanitize_remote_url("git@github.com:me/site.git"),
            "git@github.com:me/site.git"
        );
        // An `@` after the authority belongs to the path, not userinfo.
        assert_eq!(
            sanitize_remote_url("https://example.com/a@b.git"),
            "https://example.com/a@b.git"
        );
    }

    fn git(cwd: &Path, args: &[&str]) {
        let status = StdCommand::new("git")
            .args(args)
            .current_dir(cwd)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn detect_git_folder_reads_remote_branch_and_compose_file() {
        let root = std::env::temp_dir().join(format!("webhookr-detect-{}", new_run_id()));
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-b", "trunk"]);
        git(
            &root,
            &[
                "remote",
                "add",
                "origin",
                "https://ghp_token@github.com/me/site.git",
            ],
        );
        std::fs::write(root.join("docker-compose.yml"), "services: {}\n").unwrap();
        std::fs::write(root.join("compose.yml"), "services: {}\n").unwrap();

        let found = detect_git_folder(&root);
        assert_eq!(
            found,
            DetectedGitFolder {
                repository: Some("https://github.com/me/site.git".into()),
                branch: Some("trunk".into()),
                // `compose.yml` outranks `docker-compose.yml`.
                compose_file: Some("compose.yml".into()),
            }
        );

        // A non-`origin` remote is used when there is no origin.
        git(&root, &["remote", "rename", "origin", "upstream"]);
        assert_eq!(
            detect_git_folder(&root).repository.as_deref(),
            Some("https://github.com/me/site.git")
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn detect_git_folder_tolerates_non_git_and_missing_dirs() {
        let root = std::env::temp_dir().join(format!("webhookr-detect-{}", new_run_id()));
        std::fs::create_dir_all(&root).unwrap();
        let found = detect_git_folder(&root);
        assert_eq!(found, DetectedGitFolder::default());

        assert_eq!(
            detect_git_folder(&root.join("missing")),
            DetectedGitFolder::default()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
