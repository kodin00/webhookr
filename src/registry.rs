//! Self-hosted Zot image registry: install, TLS, accounts, deploy-on-push.
#![allow(dead_code, unused_variables)] // interface stub; owner removes this

use anyhow::{bail, Result};
use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode},
};
use clap::Subcommand;

#[derive(Debug, Clone, PartialEq)]
pub struct InstallOptions {
    /// e.g. `registry.example.com`; must be inside the connected zone.
    pub hostname: String,
    pub port: u16,
    /// ACME contact address. Empty: none.
    pub acme_email: String,
    /// Keep the DNS record on the current public IP.
    pub dynamic_dns: bool,
}

/// Shown once, right after install or rotation; only a hash is kept.
#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub installed: bool,
    pub running: bool,
    /// `host:port`, as used in image names.
    pub address: Option<String>,
    /// RFC 3339 expiry of the served certificate.
    pub cert_expires: Option<String>,
    pub last_error: Option<String>,
}

/// Install or reconfigure the registry; returns the CI push credentials.
/// Requires [`crate::cloudflare::connect`] first. Safe to re-run.
pub fn install(options: &InstallOptions, log: crate::host::Log) -> Result<Credentials> {
    bail!("not implemented")
}

/// Replace the CI password.
pub fn rotate_ci_password() -> Result<Credentials> {
    bail!("not implemented")
}

/// Stop the registry and remove its record. Images are kept unless `purge`.
pub fn uninstall(purge: bool, log: crate::host::Log) -> Result<()> {
    bail!("not implemented")
}

/// Whether the registry port answers from the public internet. `Ok(false)`
/// suggests a provider firewall or CGNAT.
pub fn reachable_from_outside() -> Result<bool> {
    bail!("not implemented")
}

pub fn status() -> Status {
    Status::default()
}

/// Daemon loop: certificate renewal.
pub async fn background() {
    std::future::pending::<()>().await
}

/// `POST /registry/events`: a push event from Zot. Deploys every project whose
/// `image_triggers` match.
pub async fn events(headers: HeaderMap, body: Bytes) -> StatusCode {
    StatusCode::NOT_FOUND
}

#[derive(Subcommand)]
pub enum RegistryAction {
    /// Show registry state
    Status,
}

pub async fn cli(action: RegistryAction) -> Result<()> {
    bail!("not implemented")
}
