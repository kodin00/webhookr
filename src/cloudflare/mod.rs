//! Cloudflare: token, managed tunnel, subdomain routes, and dynamic DNS.
//!
//! Blocking, like the rest of the outbound API code; async callers wrap these
//! in `spawn_blocking`.
//!
//! A route is three things that have to agree: a rule in the tunnel, a proxied
//! CNAME, and an entry in `config.json`. Changes are planned before anything is
//! written, applied in an order that never points a name at nothing, and undone
//! when a later part fails. Rules and records webhookr did not create are left
//! alone unless the caller passes `force`.

mod api;
mod cli;
mod connector;
mod ddns;
mod ingress;
mod service;
#[cfg(test)]
mod tests;

pub use cli::{cli, route_cli, CloudflareAction, RouteAction};
pub use ddns::background;
#[allow(unused_imports)] // for the setup wizards and the web UI
pub use service::{
    certificate_warning, exposed_admin_routes, in_zone, is_admin_service, is_published,
    normalize_hostname, open_admin_ui, parse_service, reaches_port,
};

use crate::config::{self, AppConfig, DirectRecord, Route, TunnelConfig};
use crate::host::Log;
use crate::vault;
use anyhow::{bail, Context, Result};
use api::{Api, DnsChange, Record, MANAGED};
use connector::{Connector, DockerConnector};
use serde_json::json;
use std::fs::File;
use std::net::Ipv4Addr;

const TUNNEL_PERMISSION: &str = "Account > Cloudflare Tunnel: Edit";
const DNS_PERMISSION: &str = "Zone > DNS: Edit";
const ZONE_PERMISSION: &str = "Zone > Zone: Read";

/// What the API token has to be allowed to do, as the Cloudflare dashboard
/// words it.
pub const TOKEN_PERMISSIONS: [&str; 3] = [TUNNEL_PERMISSION, DNS_PERMISSION, ZONE_PERMISSION];

/// Where to create one.
pub const TOKEN_URL: &str = "https://dash.cloudflare.com/profile/api-tokens";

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
    /// The connector is up *and* connected to Cloudflare.
    pub connector_running: bool,
    pub ddns_ip: Option<String>,
    pub last_error: Option<String>,
}

/// Check a token and list the zones it can manage. Stores nothing.
pub fn verify_token(token: &str) -> Result<Vec<Zone>> {
    Env::production().verify_token(token)
}

/// Save the token (vault) and zone, create or reuse this server's tunnel, and
/// start its connector. Safe to re-run: existing routes are repaired, and a
/// connector that is already right keeps running.
pub fn connect(token: &str, zone: &Zone, log: Log) -> Result<()> {
    Env::production().connect(token, zone, log)
}

/// Undo [`connect`]: remove the records webhookr created, the connector, the
/// tunnel, and the stored tokens. With `force`, carry on when Cloudflare
/// refuses (a revoked token, say) and forget everything locally.
pub fn disconnect(force: bool, log: Log) -> Result<()> {
    Env::production().disconnect(force, log)
}

/// Pull the current cloudflared and restart the connector if it changed.
pub fn update_connector(log: Log) -> Result<()> {
    Env::production().update_connector(log)
}

/// Add or replace a route: tunnel ingress + proxied CNAME, then config.
/// `force` allows taking over a DNS record webhookr did not create.
pub fn add_route(route: Route, force: bool) -> Result<()> {
    Env::production().add_route(route, force)
}

/// Remove a route and the DNS record webhookr created for it.
pub fn remove_route(hostname: &str) -> Result<()> {
    Env::production().remove_route(hostname)
}

/// Point a DNS-only (unproxied) A record at this server and register it for
/// dynamic updates when `dynamic`.
pub fn set_direct_record(hostname: &str, dynamic: bool, force: bool) -> Result<()> {
    Env::production().set_direct_record(hostname, dynamic, force)
}

/// Remove a direct record webhookr created.
pub fn remove_direct_record(hostname: &str) -> Result<()> {
    Env::production().remove_direct_record(hostname)
}

/// This server's public IPv4 address as seen from outside.
pub fn public_ip() -> Result<Ipv4Addr> {
    Env::production().public_ip()
}

/// Quick and local: reads files and asks the connector on loopback.
pub fn status() -> Status {
    Env::production().status()
}

/// The hostname is already in use by something webhookr did not set up. The one
/// failure of [`add_route`] and [`set_direct_record`] that `force` gets past.
#[derive(Debug)]
pub struct Taken(pub(crate) String);

impl std::fmt::Display for Taken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Taken {}

/// Everything outside this process, so tests can stand in for it.
struct Env {
    api_base: String,
    ip_sources: [String; 2],
    connector: Box<dyn Connector>,
}

/// Held while Cloudflare and `config.json` are changed together. A file lock,
/// because the CLI, the TUI and the daemon are separate processes. Never take
/// it twice on one thread.
fn lock() -> Result<File> {
    let dir = config::state_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    let path = dir.join("cloudflare.lock");
    let file = config::open_lock(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    file.lock()
        .with_context(|| format!("failed to lock {}", path.display()))?;
    Ok(file)
}

fn connected(cfg: &AppConfig) -> Result<&TunnelConfig> {
    cfg.cloudflare_tunnel
        .as_ref()
        .filter(|t| !t.tunnel_id.is_empty())
        .context("this server is not connected to Cloudflare; run `webhookr cloudflare connect`")
}

fn tunnel_mut(cfg: &mut AppConfig) -> Result<&mut TunnelConfig> {
    cfg.cloudflare_tunnel
        .as_mut()
        .context("the Cloudflare connection was removed while this was running")
}

fn hostname_in(tunnel: &TunnelConfig, hostname: &str) -> Result<String> {
    let hostname = normalize_hostname(hostname)?;
    if !service::in_zone(&hostname, &tunnel.zone_name) {
        bail!(
            "{hostname} is not part of {}, the domain this server is connected to",
            tunnel.zone_name
        );
    }
    Ok(hostname)
}

/// Stop advertising addresses that no longer lead here: the webhook URLs shown
/// to the operator and the links in notifications are built from them.
fn forget_addresses(cfg: &mut AppConfig, gone: &[String]) {
    for address in [&mut cfg.domain, &mut cfg.web.hostname] {
        let base = address.as_deref().and_then(config::domain_base_url);
        if base.is_some_and(|base| gone.iter().any(|h| base == format!("https://{h}"))) {
            *address = None;
        }
    }
}

fn target_of(tunnel_id: &str) -> String {
    format!("{tunnel_id}.cfargotunnel.com")
}

/// What a hostname should resolve to.
struct Want<'a> {
    kind: &'static str,
    content: &'a str,
    proxied: bool,
}

impl Want<'_> {
    fn body(&self, hostname: &str) -> serde_json::Value {
        json!({
            "type": self.kind,
            "name": hostname,
            "content": self.content,
            "proxied": self.proxied,
            // 1 is "automatic", the only choice for proxied records. 60 is the
            // shortest a normal plan allows.
            "ttl": if self.proxied { 1 } else { 60 },
            "comment": MANAGED,
        })
    }

    fn met_by(&self, record: &Record) -> bool {
        record.kind == self.kind
            && record.content.eq_ignore_ascii_case(self.content)
            && record.proxied == self.proxied
    }
}

/// Work out the smallest change that makes `hostname` resolve to `want`.
/// `ours` marks records webhookr may change; the rest need `force`.
fn plan_dns(
    hostname: &str,
    existing: Vec<Record>,
    want: &Want,
    ours: &[bool],
    force: bool,
) -> Result<DnsChange> {
    let foreign: Vec<&Record> = existing
        .iter()
        .zip(ours)
        .filter(|(_, ours)| !**ours)
        .map(|(r, _)| r)
        .collect();
    if !foreign.is_empty() && !force {
        let records = foreign
            .iter()
            .map(|r| r.describe())
            .collect::<Vec<_>>()
            .join(", ");
        let origin = if foreign.iter().any(|r| r.managed) {
            "that belongs to another webhookr server or an earlier install"
        } else {
            "that webhookr did not create"
        };
        return Err(Taken(format!(
            "{hostname} already has a DNS record {origin} ({records}). Use another hostname, or delete that record in the Cloudflare dashboard first"
        ))
        .into());
    }
    let mut change = DnsChange::default();
    let mut rest = existing;
    // Reuse a record of the right type; the others would conflict with it.
    match rest.iter().position(|r| r.kind == want.kind) {
        Some(at) => {
            let record = rest.remove(at);
            if !(want.met_by(&record) && record.managed) {
                change.patch = Some((record, want.body(hostname)));
            }
        }
        None => change.post.push(want.body(hostname)),
    }
    change.delete = rest;
    Ok(change)
}

/// Add what a failed clean-up left behind to the error that caused it.
fn with_undo(error: anyhow::Error, undone: Result<()>) -> anyhow::Error {
    match undone {
        Ok(()) => error,
        Err(undo) => error.context(format!(
            "undoing the change also failed ({undo:#}); run the same command again to repair it"
        )),
    }
}

/// The API client bound to the connected account, zone, and tunnel.
struct Session {
    api: Api,
    account: String,
    zone: String,
    tunnel: String,
}

impl Session {
    fn ingress(&self) -> Result<serde_json::Value> {
        self.api.tunnel_config(&self.account, &self.tunnel)
    }

    fn put_ingress(&self, config: &serde_json::Value) -> Result<()> {
        self.api
            .put_tunnel_config(&self.account, &self.tunnel, config)
    }

    /// Plan the CNAME for a route. A webhookr record that points at another
    /// tunnel is only up for grabs once that tunnel is gone; until then it is
    /// another server's.
    fn plan_route(&self, hostname: &str, force: bool) -> Result<DnsChange> {
        let target = target_of(&self.tunnel);
        let want = Want {
            kind: "CNAME",
            content: &target,
            proxied: true,
        };
        let existing = self.api.address_records(&self.zone, hostname)?;
        // Already routed here by hand: nothing to change, and not ours to mark.
        if matches!(existing.as_slice(), [only] if want.met_by(only)) {
            return Ok(DnsChange::default());
        }
        let mut ours = Vec::with_capacity(existing.len());
        for record in &existing {
            ours.push(match record.content.strip_suffix(".cfargotunnel.com") {
                _ if !record.managed || record.kind != "CNAME" => false,
                Some(id) if id == self.tunnel => true,
                Some(id) => !self.api.tunnel_exists(&self.account, id)?,
                None => false,
            });
        }
        plan_dns(hostname, existing, &want, &ours, force)
    }

    /// Plan the A record for a direct hostname. `registered` means it is in our
    /// config, so a managed A record is ours whatever address it has.
    fn plan_direct(
        &self,
        hostname: &str,
        ip: Ipv4Addr,
        registered: bool,
        force: bool,
    ) -> Result<DnsChange> {
        let ip = ip.to_string();
        let want = Want {
            kind: "A",
            content: &ip,
            proxied: false,
        };
        let existing = self.api.address_records(&self.zone, hostname)?;
        let ours: Vec<bool> = existing
            .iter()
            .map(|r| r.managed && r.kind == "A" && (registered || r.content == ip))
            .collect();
        plan_dns(hostname, existing, &want, &ours, force)
    }

    fn change_dns(&self, change: DnsChange) -> Result<DnsChange> {
        self.api.change_dns(&self.zone, change)
    }

    /// Delete the managed records at `hostname` that `matches`; return the undo.
    fn delete_records(
        &self,
        hostname: &str,
        matches: impl Fn(&Record) -> bool,
    ) -> Result<DnsChange> {
        let delete = self
            .api
            .address_records(&self.zone, hostname)?
            .into_iter()
            .filter(|r| r.managed && matches(r))
            .collect();
        self.change_dns(DnsChange {
            delete,
            ..Default::default()
        })
    }
}

impl Env {
    fn production() -> Self {
        Self {
            api_base: api::API_BASE.into(),
            ip_sources: ddns::IP_SOURCES.map(Into::into),
            connector: Box::new(DockerConnector::default()),
        }
    }

    fn session(&self, tunnel: &TunnelConfig) -> Result<Session> {
        let token = vault::get(vault::CLOUDFLARE_API_TOKEN)?
            .context("no Cloudflare API token is stored; run `webhookr cloudflare connect`")?;
        Ok(Session {
            api: Api::new(&self.api_base, &token)?,
            account: tunnel.account_id.clone(),
            zone: tunnel.zone_id.clone(),
            tunnel: tunnel.tunnel_id.clone(),
        })
    }

    fn verify_token(&self, token: &str) -> Result<Vec<Zone>> {
        let api = Api::new(&self.api_base, token)?;
        let zones = api.zones().map_err(|e| match api::status_of(&e) {
            // Cloudflare answers a malformed token with 400.
            Some(400 | 401 | 403) => e.context(
                "Cloudflare did not accept this token. Check that all of it was copied and that it has not expired",
            ),
            _ => e,
        })?;
        if zones.is_empty() {
            bail!(
                "the token works but shows no active domain. Give it \"{ZONE_PERMISSION}\" for your domain, and check that the domain is active in Cloudflare"
            );
        }
        // Read access is all that can be checked without changing anything; a
        // token with only Read is caught at the first write.
        let mut accounts: Vec<(&str, Option<anyhow::Error>)> = Vec::new();
        for zone in &zones {
            if !accounts.iter().any(|(id, _)| *id == zone.account_id) {
                accounts.push((&zone.account_id, api.probe_tunnels(&zone.account_id).err()));
            }
        }
        if accounts.iter().all(|(_, error)| error.is_some()) {
            if let Some(error) = accounts.into_iter().find_map(|(_, e)| e) {
                return Err(error);
            }
            unreachable!("zones is not empty, so neither is accounts");
        }
        let usable: Vec<Zone> = zones
            .iter()
            .filter(|z| {
                accounts
                    .iter()
                    .any(|(id, e)| *id == z.account_id && e.is_none())
            })
            .cloned()
            .collect();
        api.probe_dns(&usable[0].id)?;
        Ok(usable)
    }

    fn connect(&self, token: &str, zone: &Zone, log: Log) -> Result<()> {
        let _lock = lock()?;
        let api = Api::new(&self.api_base, token)?;
        log("Checking the Cloudflare token");
        // Before anything is stored, so a bad token cannot replace a good one.
        api.probe_dns(&zone.id)?;
        api.probe_tunnels(&zone.account_id)?;

        // The name is random and saved before the tunnel exists, so a run that
        // dies in between finds its tunnel again instead of making another.
        // The machine's hostname alone would be shared by cloned servers, and
        // two servers on one tunnel would each get half the traffic.
        let tunnel = config::update_config(|cfg| {
            let old = cfg.cloudflare_tunnel.take().unwrap_or_default();
            let in_use = !old.routes.is_empty() || !old.direct_records.is_empty();
            let same_account = old.account_id.is_empty() || old.account_id == zone.account_id;
            if (in_use && old.zone_id != zone.id) || !same_account {
                bail!(
                    "this server is already connected to {}. Disconnect it first (`webhookr cloudflare disconnect`)",
                    old.zone_name
                );
            }
            let tunnel = TunnelConfig {
                account_id: zone.account_id.clone(),
                zone_id: zone.id.clone(),
                zone_name: zone.name.to_ascii_lowercase(),
                tunnel_name: if old.tunnel_name.is_empty() {
                    new_tunnel_name()
                } else {
                    old.tunnel_name.clone()
                },
                ..old
            };
            cfg.cloudflare_tunnel = Some(tunnel.clone());
            Ok(tunnel)
        })?;
        vault::set(vault::CLOUDFLARE_API_TOKEN, token.trim())?;

        let account = &zone.account_id;
        let id = if !tunnel.tunnel_id.is_empty() && api.tunnel_exists(account, &tunnel.tunnel_id)? {
            log("Using this server's existing tunnel");
            tunnel.tunnel_id.clone()
        } else if let Some(id) = api.find_tunnel(account, &tunnel.tunnel_name)? {
            log("Using this server's existing tunnel");
            id
        } else {
            log("Creating the tunnel");
            api.create_tunnel(account, &tunnel.tunnel_name)?
        };
        let cfg = config::update_config(|cfg| {
            tunnel_mut(cfg)?.tunnel_id = id.clone();
            Ok(cfg.clone())
        })?;
        let tunnel_token = api.tunnel_token(account, &id)?;
        vault::set(vault::TUNNEL_TOKEN, &tunnel_token)?;

        let session = Session {
            api,
            account: account.clone(),
            zone: zone.id.clone(),
            tunnel: id,
        };
        self.repair_routes(&session, &cfg, log)?;
        self.connector.start(&tunnel_token, log)
    }

    /// Put every configured route back in the tunnel and DNS: the tunnel may be
    /// new, or someone may have changed things in the dashboard. A route that
    /// cannot be restored is reported and skipped.
    fn repair_routes(&self, session: &Session, cfg: &AppConfig, log: Log) -> Result<()> {
        let routes = &connected(cfg)?.routes;
        if routes.is_empty() {
            return Ok(());
        }
        let before = session.ingress()?;
        let mut after = before.clone();
        let mut restored = Vec::new();
        for route in routes {
            let set = service::check_exposure(cfg, &route.service).and_then(|()| {
                ingress::set(&mut after, &route.hostname, &route.service, true, false)
            });
            match set {
                Ok(()) => restored.push(&route.hostname),
                Err(e) => log(&format!("Skipped {}: {e:#}", route.hostname)),
            }
        }
        if after != before {
            session.put_ingress(&after)?;
        }
        for hostname in restored {
            let change = session.plan_route(hostname, false);
            if let Err(e) = change.and_then(|c| session.change_dns(c)) {
                log(&format!("Skipped DNS for {hostname}: {e:#}"));
            }
        }
        Ok(())
    }

    fn update_connector(&self, log: Log) -> Result<()> {
        let _lock = lock()?;
        connected(&config::load_config()?)?;
        let token = vault::get(vault::TUNNEL_TOKEN)?
            .context("no tunnel token is stored; run `webhookr cloudflare connect`")?;
        self.connector.start(&token, log)
    }

    fn disconnect(&self, force: bool, log: Log) -> Result<()> {
        let _lock = lock()?;
        let cfg = config::load_config()?;
        let Some(tunnel) = &cfg.cloudflare_tunnel else {
            bail!("this server is not connected to Cloudflare");
        };
        if cfg.registry.is_some() && !force {
            bail!(
                "the image registry uses this connection; uninstall it first (`webhookr registry`)"
            );
        }
        let attempt = |what: &str, result: Result<()>| match result {
            Err(e) if force => {
                log(&format!("{what} failed, continuing: {e:#}"));
                Ok(())
            }
            other => other,
        };

        let session = match self.session(tunnel) {
            Err(e) if !force => return Err(e),
            other => other,
        };
        let mut shared = false;
        if let Ok(session) = &session {
            log("Removing DNS records");
            let target = target_of(&tunnel.tunnel_id);
            for route in &tunnel.routes {
                let done = session.delete_records(&route.hostname, |r| r.content == target);
                attempt("Removing a DNS record", done.map(drop))?;
            }
            for record in &tunnel.direct_records {
                let done = session.delete_records(&record.hostname, |r| r.kind == "A");
                attempt("Removing a DNS record", done.map(drop))?;
            }
            // Hostnames the user added to this tunnel in the dashboard would
            // go down for good with it.
            if !tunnel.tunnel_id.is_empty() {
                shared = match session.ingress() {
                    Ok(config) => ingress::hostnames(&config)
                        .iter()
                        .any(|h| !tunnel.routes.iter().any(|r| r.hostname == *h)),
                    Err(e) if api::status_of(&e) == Some(404) => false,
                    Err(e) => attempt("Reading the tunnel", Err(e)).map(|()| true)?,
                };
            }
        }
        attempt("Stopping the connector", self.connector.remove(log))?;
        // Still serving: forgetting its routes now would hide what is public.
        if self.connector.connected() {
            bail!("the tunnel connector is still running; stop the webhookr-cloudflared container, then try again");
        }
        match &session {
            Ok(_) if tunnel.tunnel_id.is_empty() => {}
            Ok(_) if shared => log(&format!(
                "Kept the tunnel {} in Cloudflare: it has routes webhookr did not create",
                tunnel.tunnel_name
            )),
            Ok(session) => {
                log("Deleting the tunnel");
                let deleted = session.api.delete_tunnel(&session.account, &session.tunnel);
                let deleted = match deleted {
                    Err(e) if api::status_of(&e) == Some(404) => Ok(()),
                    other => other,
                };
                attempt("Deleting the tunnel", deleted)?;
            }
            Err(e) => log(&format!("Left everything in Cloudflare as it is: {e:#}")),
        }

        attempt(
            "Forgetting the token",
            vault::remove(vault::TUNNEL_TOKEN)
                .and_then(|_| vault::remove(vault::CLOUDFLARE_API_TOKEN))
                .map(drop),
        )?;
        ddns::forget();
        config::update_config(|cfg| {
            let routes = cfg.cloudflare_tunnel.take().unwrap_or_default().routes;
            let gone: Vec<String> = routes.into_iter().map(|r| r.hostname).collect();
            forget_addresses(cfg, &gone);
            Ok(())
        })
    }

    fn add_route(&self, route: Route, force: bool) -> Result<()> {
        let _lock = lock()?;
        let cfg = config::load_config()?;
        let tunnel = connected(&cfg)?;
        let route = Route {
            hostname: hostname_in(tunnel, &route.hostname)?,
            service: service::normalize_service(&route.service)?,
            project_id: route.project_id.trim().to_string(),
        };
        let hostname = &route.hostname;
        service::check_exposure(&cfg, &route.service)?;
        if tunnel
            .direct_records
            .iter()
            .any(|r| r.hostname == *hostname)
        {
            bail!("{hostname} already points straight at this server; remove that record first");
        }
        let known = tunnel.routes.iter().any(|r| r.hostname == *hostname);

        // Plan both halves before writing either.
        let session = self.session(tunnel)?;
        let before = session.ingress()?;
        let mut after = before.clone();
        ingress::set(&mut after, hostname, &route.service, known, force)?;
        let dns = session.plan_route(hostname, force)?;

        // The rule goes first: a name must not resolve to a tunnel that does
        // not know it yet.
        let undo_ingress = || {
            if after != before {
                session.put_ingress(&before)
            } else {
                Ok(())
            }
        };
        if after != before {
            session.put_ingress(&after)?;
        }
        let undo_dns = match session.change_dns(dns) {
            Ok(undo) => undo,
            Err(e) => return Err(with_undo(e, undo_ingress())),
        };
        let saved = config::update_config(|cfg| {
            // The password may have been removed since the check above.
            service::check_exposure(cfg, &route.service)?;
            let routes = &mut tunnel_mut(cfg)?.routes;
            match routes.iter_mut().find(|r| r.hostname == route.hostname) {
                Some(existing) => *existing = route.clone(),
                None => routes.push(route.clone()),
            }
            Ok(())
        });
        saved.map_err(|e| {
            let undone = session.change_dns(undo_dns).map(drop).and(undo_ingress());
            with_undo(e, undone)
        })
    }

    fn remove_route(&self, hostname: &str) -> Result<()> {
        let _lock = lock()?;
        let cfg = config::load_config()?;
        let tunnel = connected(&cfg)?;
        let hostname = normalize_hostname(hostname)?;
        if !tunnel.routes.iter().any(|r| r.hostname == hostname) {
            bail!("no route for {hostname}");
        }
        let session = self.session(tunnel)?;
        let before = match session.ingress() {
            Ok(config) => Some(config),
            // The tunnel was deleted in the dashboard; so were its rules.
            Err(e) if api::status_of(&e) == Some(404) => None,
            Err(e) => return Err(e),
        };

        // Reverse of adding: stop visitors first, then drop the rule.
        let target = target_of(&session.tunnel);
        let undo_dns = session.delete_records(&hostname, |r| r.content == target)?;
        let mut undo_ingress = None;
        if let Some(before) = before {
            let mut after = before.clone();
            ingress::remove(&mut after, &hostname);
            if after != before {
                if let Err(e) = session.put_ingress(&after) {
                    return Err(with_undo(e, session.change_dns(undo_dns).map(drop)));
                }
                undo_ingress = Some(before);
            }
        }
        let saved = config::update_config(|cfg| {
            tunnel_mut(cfg)?.routes.retain(|r| r.hostname != hostname);
            forget_addresses(cfg, std::slice::from_ref(&hostname));
            Ok(())
        });
        saved.map_err(|e| {
            let undone = undo_ingress
                .map_or(Ok(()), |config| session.put_ingress(&config))
                .and(session.change_dns(undo_dns).map(drop));
            with_undo(e, undone)
        })
    }

    fn set_direct_record(&self, hostname: &str, dynamic: bool, force: bool) -> Result<()> {
        let ip = self.public_ip()?;
        let _lock = lock()?;
        let cfg = config::load_config()?;
        let tunnel = connected(&cfg)?;
        let hostname = hostname_in(tunnel, hostname)?;
        if tunnel.routes.iter().any(|r| r.hostname == hostname) {
            bail!("{hostname} is already a tunnel route; remove the route first");
        }
        let registered = tunnel.direct_records.iter().any(|r| r.hostname == hostname);
        let session = self.session(tunnel)?;
        let change = session.plan_direct(&hostname, ip, registered, force)?;
        let undo = session.change_dns(change)?;
        let saved = config::update_config(|cfg| {
            let records = &mut tunnel_mut(cfg)?.direct_records;
            records.retain(|r| r.hostname != hostname);
            records.push(DirectRecord {
                hostname: hostname.clone(),
                dynamic,
            });
            Ok(())
        });
        saved.map_err(|e| with_undo(e, session.change_dns(undo).map(drop)))
    }

    fn remove_direct_record(&self, hostname: &str) -> Result<()> {
        let _lock = lock()?;
        let cfg = config::load_config()?;
        let tunnel = connected(&cfg)?;
        let hostname = normalize_hostname(hostname)?;
        if !tunnel.direct_records.iter().any(|r| r.hostname == hostname) {
            bail!("no direct record for {hostname}");
        }
        let session = self.session(tunnel)?;
        let undo = session.delete_records(&hostname, |r| r.kind == "A")?;
        let saved = config::update_config(|cfg| {
            tunnel_mut(cfg)?
                .direct_records
                .retain(|r| r.hostname != hostname);
            Ok(())
        });
        saved.map_err(|e| with_undo(e, session.change_dns(undo).map(drop)))
    }

    fn status(&self) -> Status {
        let mut status = Status::default();
        match vault::get(vault::CLOUDFLARE_API_TOKEN) {
            Ok(token) => status.token_stored = token.is_some(),
            Err(e) => status.last_error = Some(format!("{e:#}")),
        }
        let cfg = match config::load_config() {
            Ok(cfg) => cfg,
            Err(e) => {
                status.last_error = Some(format!("{e:#}"));
                return status;
            }
        };
        let Some(tunnel) = &cfg.cloudflare_tunnel else {
            return status;
        };
        status.zone = Some(tunnel.zone_name.clone());
        if !tunnel.tunnel_id.is_empty() {
            status.tunnel_id = Some(tunnel.tunnel_id.clone());
            status.connector_running = self.connector.connected();
        }
        if tunnel.direct_records.iter().any(|r| r.dynamic) {
            let last = ddns::load();
            status.ddns_ip = last.ip;
            status.last_error = status.last_error.or(last.error);
        }
        // Worth more attention than anything above.
        if let Some(hostname) = exposed_admin_routes(&cfg).first() {
            status.last_error = Some(format!(
                "{hostname} leads to the admin UI, which has no password. Set one or remove the route"
            ));
        }
        status
    }
}

fn new_tunnel_name() -> String {
    let random = uuid::Uuid::new_v4().simple().to_string();
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let host: String = host
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(40)
        .collect();
    let host = if host.is_empty() { "server" } else { &host };
    format!("webhookr-{host}-{}", &random[..8])
}
