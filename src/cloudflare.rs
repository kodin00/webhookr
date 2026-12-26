//! Cloudflare: token, managed tunnel, subdomain routes, and dynamic DNS.
//!
//! Blocking, like the rest of the outbound API code; async callers wrap these
//! in `spawn_blocking`.
#![allow(dead_code, unused_variables)] // interface stub; owner removes this

use crate::config::Route;
use anyhow::{bail, Result};
use clap::Subcommand;

/// An active zone the token can see.
#[derive(Debug, Clone, PartialEq)]
pub struct Zone {
    pub id: String,
    pub name: String,
    pub account_id: String,
}

/// Health of the pieces, for the TUI / web UI. Never contains a token.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub token_stored: bool,
    pub zone: Option<String>,
    pub tunnel_id: Option<String>,
    pub connector_running: bool,
    pub ddns_ip: Option<String>,
    pub last_error: Option<String>,
}

/// Check a token and list the zones it can manage. Stores nothing.
pub fn verify_token(token: &str) -> Result<Vec<Zone>> {
    bail!("not implemented")
}

/// Save the token (vault) and zone, create or reuse this server's tunnel, and
/// start its connector. Safe to re-run.
pub fn connect(token: &str, zone: &Zone, log: crate::host::Log) -> Result<()> {
    bail!("not implemented")
}

/// Add or replace a route: tunnel ingress + proxied CNAME, then config.
/// `force` allows taking over a DNS record webhookr did not create.
pub fn add_route(route: Route, force: bool) -> Result<()> {
    bail!("not implemented")
}

/// Remove a route and the DNS record webhookr created for it.
pub fn remove_route(hostname: &str) -> Result<()> {
    bail!("not implemented")
}

/// Point a DNS-only (unproxied) A record at this server and register it for
/// dynamic updates when `dynamic`.
pub fn set_direct_record(hostname: &str, dynamic: bool, force: bool) -> Result<()> {
    bail!("not implemented")
}

/// Remove a direct record webhookr created.
pub fn remove_direct_record(hostname: &str) -> Result<()> {
    bail!("not implemented")
}

/// This server's public IPv4 address as seen from outside.
pub fn public_ip() -> Result<std::net::Ipv4Addr> {
    bail!("not implemented")
}

pub fn status() -> Status {
    Status::default()
}

/// Daemon loop: keep direct records on the current public IP.
pub async fn background() {
    std::future::pending::<()>().await
}

#[derive(Subcommand)]
pub enum CloudflareAction {
    /// Show the tunnel, routes, and dynamic DNS state
    Status,
}

#[derive(Subcommand)]
pub enum RouteAction {
    /// List subdomain routes
    List,
}

pub async fn cli(action: CloudflareAction) -> Result<()> {
    bail!("not implemented")
}

pub async fn route_cli(action: RouteAction) -> Result<()> {
    bail!("not implemented")
}
