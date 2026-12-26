//! Browser wizard for `webhookr init`, on loopback behind a one-time code.
#![allow(dead_code, unused_variables)] // interface stub; owner removes this

use anyhow::{bail, Result};

/// Serve the wizard on `127.0.0.1:port` until setup finishes or the operator
/// quits. Prints the one-time code and an `ssh -L` hint. With `dry_run`, the
/// plan is shown but never executed.
pub async fn serve(port: u16, dry_run: bool) -> Result<()> {
    bail!("not implemented")
}

/// Hash an admin password for [`crate::config::WebConfig::password_hash`].
pub fn hash_password(password: &str) -> Result<String> {
    bail!("not implemented")
}
