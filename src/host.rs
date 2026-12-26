//! Preparing the machine itself: OS updates, Docker, and privileged commands.
#![allow(dead_code, unused_variables)] // interface stub; owner removes this

use anyhow::{bail, Result};

/// What was found on this machine. Gathering it changes nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostInfo {
    /// `PRETTY_NAME` from os-release, e.g. `Ubuntu 24.04 LTS`.
    pub os: String,
    pub arch: String,
    /// Debian/Ubuntu family: the only one setup can manage.
    pub supported: bool,
    /// Root, or able to use sudo.
    pub can_elevate: bool,
    /// Docker server version when the daemon answers.
    pub docker: Option<String>,
    pub compose: bool,
    pub auto_updates: bool,
    pub reboot_required: bool,
}

/// Progress sink: one human-readable line at a time. Never receives secrets.
pub type Log<'a> = &'a (dyn Fn(&str) + Send + Sync);

pub fn inspect() -> HostInfo {
    HostInfo::default()
}

/// Refresh package lists and install all pending upgrades, non-interactively.
pub fn upgrade_os(log: Log) -> Result<()> {
    bail!("not implemented")
}

/// Install Docker Engine + Compose when missing; a working install is kept.
pub fn install_docker(log: Log) -> Result<()> {
    bail!("not implemented")
}

/// Turn on unattended *security* updates. `reboot_at` is `Some("04:00")` when
/// the operator opted in to automatic reboots, `None` to never reboot.
pub fn enable_auto_updates(reboot_at: Option<&str>, log: Log) -> Result<()> {
    bail!("not implemented")
}

/// Run a program as root (directly when already root, else through sudo),
/// optionally feeding `stdin`. Arguments are passed as-is, never via a shell.
/// Fails with the command's stderr tail on a non-zero exit.
pub fn run_privileged(program: &str, args: &[&str], stdin: Option<&[u8]>, log: Log) -> Result<()> {
    bail!("not implemented")
}
