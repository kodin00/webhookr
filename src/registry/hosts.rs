//! One marked line in `/etc/hosts`, pointing the registry's name at loopback.
//!
//! Pulls on this server then work while DNS still has an old address, and on
//! networks whose router does not send traffic for the public IP back in.
//!
//! Only appends and marker-matched deletes are used, never a rewrite of the
//! whole file, so other lines cannot be lost to a race or a half-done write.

use super::install::System;
use crate::host::Log;
use anyhow::{Context, Result};
use std::path::Path;

const MARKER: &str = "# webhookr registry";

fn line(hostname: &str) -> String {
    format!("127.0.0.1 {hostname} {MARKER}")
}

fn is_ours(text: &str) -> bool {
    text.trim_end().ends_with(MARKER)
}

/// Whether the file already has exactly the line we want and no other of ours.
pub fn is_set(contents: &str, hostname: &str) -> bool {
    let wanted = line(hostname);
    let mut ours = contents.lines().filter(|l| is_ours(l));
    ours.next().is_some_and(|l| l.trim_end() == wanted) && ours.next().is_none()
}

/// A line someone else wrote for the same name. The first match wins in
/// lookups, so ours may have no effect.
fn foreign_entry(contents: &str, hostname: &str) -> bool {
    contents.lines().filter(|l| !is_ours(l)).any(|l| {
        let entry = l.split('#').next().unwrap_or_default();
        entry
            .split_whitespace()
            .skip(1)
            .any(|name| name == hostname)
    })
}

/// Add or update our line.
pub fn set(system: &dyn System, path: &Path, hostname: &str, log: Log) -> Result<()> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if foreign_entry(&contents, hostname) {
        log(&format!(
            "{} already has an entry for {hostname}; it is left alone",
            path.display()
        ));
    }
    if is_set(&contents, hostname) {
        return Ok(());
    }
    remove(system, path, log)?;
    let mut addition = String::new();
    if !contents.is_empty() && !contents.ends_with('\n') {
        addition.push('\n');
    }
    addition.push_str(&line(hostname));
    addition.push('\n');
    let target = path.to_string_lossy();
    system
        // tee echoes its input, which is not worth showing.
        .privileged("tee", &["-a", &target], Some(addition.as_bytes()), &|_| {})
        .with_context(|| format!("failed to add {hostname} to {target}"))
}

/// Remove our line, if there is one.
pub fn remove(system: &dyn System, path: &Path, log: Log) -> Result<()> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    if !contents.lines().any(is_ours) {
        return Ok(());
    }
    let target = path.to_string_lossy();
    let expression = format!("/{MARKER}[[:space:]]*$/d");
    system
        .privileged("sed", &["-i", &expression, &target], None, log)
        .with_context(|| format!("failed to remove the registry line from {target}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_marked_line_counts_as_set() {
        let host = "registry.example.com";
        assert!(is_set(
            "127.0.0.1 localhost\n127.0.0.1 registry.example.com # webhookr registry\n",
            host
        ));
        assert!(!is_set("127.0.0.1 registry.example.com\n", host));
        assert!(!is_set(
            "127.0.0.1 old.example.com # webhookr registry\n",
            host
        ));
        // A leftover next to the right line still has to be cleaned up.
        assert!(!is_set(
            "127.0.0.1 registry.example.com # webhookr registry\n127.0.0.1 old.example.com # webhookr registry\n",
            host
        ));
    }

    #[test]
    fn foreign_entries_are_noticed_but_comments_are_not() {
        let host = "registry.example.com";
        assert!(foreign_entry("10.0.0.5 a registry.example.com\n", host));
        assert!(!foreign_entry("# 10.0.0.5 registry.example.com\n", host));
        assert!(!foreign_entry(
            "127.0.0.1 registry.example.com # webhookr registry\n",
            host
        ));
    }
}
