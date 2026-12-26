//! Keeping DNS-only records on this server's public address.
//!
//! The address is looked up every minute, but Cloudflare is only contacted
//! when it changed, when the list of records changed, or once an hour to
//! repair edits made elsewhere.

use super::service::is_public_v4;
use super::{lock, Env};
use crate::config;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Two operators, so that a wrong answer from one is noticed. When only one
/// answers it is believed: an address that is out of date is the likelier harm.
pub const IP_SOURCES: [&str; 2] = ["https://checkip.amazonaws.com", "https://api.ipify.org"];

const CHECK_EVERY: Duration = Duration::from_secs(60);
const RECONCILE_EVERY: Duration = Duration::from_secs(60 * 60);
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);

/// Last outcome, on disk so the CLI and the UIs can show what the daemon did.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct LastRun {
    pub ip: Option<String>,
    pub error: Option<String>,
}

fn path() -> PathBuf {
    config::state_dir().join("ddns.json")
}

pub fn load() -> LastRun {
    std::fs::read_to_string(path())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save(run: &LastRun) -> Result<()> {
    config::write_atomic(&path(), &serde_json::to_string(run)?, true)
}

pub fn forget() {
    let _ = std::fs::remove_file(path());
}

/// Ask one provider. IPv4 only, and past any proxy: the point is the address
/// this server itself is seen from.
fn ask(url: &str) -> Result<Ipv4Addr> {
    let client = reqwest::blocking::Client::builder()
        .user_agent(concat!("webhookr/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("failed to create an HTTP client")?;
    let response = client
        .get(url)
        .send()
        .map_err(|e| anyhow::anyhow!("{url} did not answer: {}", super::api::root_cause(&e)))?;
    if !response.status().is_success() {
        bail!("{url} answered HTTP {}", response.status().as_u16());
    }
    let mut body = String::new();
    response
        .take(64)
        .read_to_string(&mut body)
        .with_context(|| format!("{url} sent an unreadable answer"))?;
    let ip: Ipv4Addr = body
        .trim()
        .parse()
        .ok()
        .with_context(|| format!("{url} did not answer with an IPv4 address"))?;
    if !is_public_v4(ip) {
        bail!("{url} answered with {ip}, which is not a public address");
    }
    Ok(ip)
}

impl Env {
    /// Both providers have to agree; one is enough when the other is down.
    pub(super) fn public_ip(&self) -> Result<Ipv4Addr> {
        let [first, second] = &self.ip_sources;
        match (ask(first), ask(second)) {
            (Ok(a), Ok(b)) if a == b => Ok(a),
            (Ok(a), Ok(b)) => bail!(
                "could not settle on this server's public address: one service says {a}, another {b}"
            ),
            (Ok(ip), Err(_)) | (Err(_), Ok(ip)) => Ok(ip),
            (Err(a), Err(b)) => {
                bail!("could not find this server's public IPv4 address: {a:#}; {b:#}")
            }
        }
    }
}

/// What the loop remembers between checks.
#[derive(Default)]
pub struct Memory {
    synced: Option<(Ipv4Addr, Instant)>,
    /// The zone and records last seen in the config.
    watched: String,
    failures: u32,
    retry_at: Option<Instant>,
    last: Option<LastRun>,
}

/// One check. `now` is a parameter so tests can move time.
pub(super) fn tick(env: &Env, memory: &mut Memory, now: Instant) {
    let watched = match watched() {
        Ok(watched) => watched,
        Err(e) => return report(memory, Err(e)),
    };
    let Some(watched) = watched else {
        *memory = Memory::default();
        return;
    };
    if watched != memory.watched {
        // Someone just changed something; do not make them wait out a backoff.
        memory.watched = watched;
        memory.synced = None;
        memory.failures = 0;
        memory.retry_at = None;
    }
    if memory.retry_at.is_some_and(|at| now < at) {
        return;
    }
    let outcome = check(env, memory, now);
    report(memory, outcome);
}

/// Identifies what the config currently asks for; `None` when that is nothing.
fn watched() -> Result<Option<String>> {
    let cfg = config::load_config()?;
    let Some(tunnel) = cfg.cloudflare_tunnel else {
        return Ok(None);
    };
    let names: Vec<_> = tunnel
        .direct_records
        .into_iter()
        .filter(|r| r.dynamic)
        .map(|r| r.hostname)
        .collect();
    Ok((!names.is_empty()).then(|| format!("{} {}", tunnel.zone_id, names.join(" "))))
}

/// A failed address lookup is simply tried again next minute: a new address
/// tends to follow an outage, and must not wait for one to be forgotten. Only
/// Cloudflare refusing is backed off from.
fn check(env: &Env, memory: &mut Memory, now: Instant) -> Result<Ipv4Addr> {
    if let Some((ip, at)) = memory.synced {
        let fresh = now.duration_since(at) < RECONCILE_EVERY;
        // One provider still giving the known address is enough to do nothing.
        if fresh && ask(&env.ip_sources[0]).is_ok_and(|seen| seen == ip) {
            return Ok(ip);
        }
        if fresh && env.public_ip()? == ip {
            return Ok(ip);
        }
    }
    let ip = env.public_ip()?;
    memory.synced = None;
    match env.update_dynamic(ip) {
        Ok(()) => {
            memory.failures = 0;
            memory.retry_at = None;
            memory.synced = Some((ip, now));
            Ok(ip)
        }
        Err(e) => {
            memory.failures = memory.failures.saturating_add(1);
            // The first retry is simply the next check.
            let wait = CHECK_EVERY * 2u32.pow((memory.failures - 1).min(4));
            memory.retry_at = Some(now + wait.min(MAX_BACKOFF));
            Err(e)
        }
    }
}

impl Env {
    /// Point every dynamic record at `ip`. One that fails does not hold up the
    /// others.
    fn update_dynamic(&self, ip: Ipv4Addr) -> Result<()> {
        let _lock = lock()?;
        // Read again under the lock: a record removed a moment ago must not be
        // brought back.
        let cfg = config::load_config()?;
        let Some(tunnel) = &cfg.cloudflare_tunnel else {
            return Ok(());
        };
        let session = self.session(tunnel)?;
        let mut problems = Vec::new();
        for record in tunnel.direct_records.iter().filter(|r| r.dynamic) {
            let updated = session
                .plan_direct(&record.hostname, ip, true, false)
                .and_then(|change| session.change_dns(change));
            if let Err(e) = updated {
                problems.push(format!("{e:#}"));
            }
        }
        if !problems.is_empty() {
            bail!("{}", problems.join("; "));
        }
        Ok(())
    }
}

/// Record the outcome, and log it only when it differs from the previous one.
fn report(memory: &mut Memory, outcome: Result<Ipv4Addr>) {
    let previous = memory.last.clone().unwrap_or_else(load);
    let run = match outcome {
        Ok(ip) => LastRun {
            ip: Some(ip.to_string()),
            error: None,
        },
        Err(e) => LastRun {
            ip: previous.ip.clone(),
            error: Some(format!("dynamic DNS: {e:#}")),
        },
    };
    if run != previous {
        match (&run.error, &run.ip) {
            (Some(error), _) => eprintln!("webhookr: {error}"),
            (None, Some(ip)) => eprintln!("webhookr: dynamic DNS records point at {ip}"),
            (None, None) => {}
        }
        if let Err(e) = save(&run) {
            eprintln!("webhookr: could not record the dynamic DNS state: {e:#}");
        }
    }
    memory.last = Some(run);
}

/// Daemon loop: keep direct records on the current public IP.
pub async fn background() {
    let memory = Arc::new(Mutex::new(Memory::default()));
    let mut interval = tokio::time::interval(CHECK_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let memory = memory.clone();
        let check = tokio::task::spawn_blocking(move || {
            let mut memory = memory.lock().unwrap_or_else(|e| e.into_inner());
            tick(&Env::production(), &mut memory, Instant::now());
        });
        // A panic in one check must not end the loop.
        if let Err(e) = check.await {
            eprintln!("webhookr: a dynamic DNS check crashed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real providers, which need no credentials.
    #[test]
    #[ignore = "needs network access"]
    fn both_providers_answer_with_an_address() {
        for url in IP_SOURCES {
            assert!(is_public_v4(ask(url).unwrap()), "{url}");
        }
    }
}
