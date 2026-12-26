//! Runs a [`Plan`]: one step at a time, stopping at the first failure.
//!
//! Everything that touches the machine or the network goes through [`Ops`], so
//! the ordering rules can be tested without a server to break. The config file
//! is the exception: it is written directly, because what is saved *when* is
//! part of what needs testing.

use std::net::SocketAddr;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use super::{AdminPlan, CloudflarePlan, Event, Outcome, Plan, StepId};
use crate::config::{self, Route};
use crate::host::{self, Log};
use crate::registry::{Credentials, InstallOptions, Reachability};
use crate::{cloudflare, registry, state, web};

const SERVICE: &str = "webhookr.service";

/// How long a fresh webhook address gets to start answering.
const PUBLIC_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Restart {
    Done,
    /// No systemd service here; the operator runs the daemon some other way.
    NoService,
    /// A deploy is running and a restart would kill it.
    Busy,
}

/// The side effects of a run.
pub(super) trait Ops: Sync {
    fn validate(&self, plan: &Plan) -> Result<()>;
    fn upgrade_os(&self, log: Log) -> Result<()>;
    fn install_docker(&self, log: Log) -> Result<()>;
    fn enable_auto_updates(&self, reboot_at: Option<&str>, log: Log) -> Result<()>;
    fn connect(&self, plan: &CloudflarePlan, log: Log) -> Result<()>;
    fn add_route(&self, route: Route) -> Result<()>;
    fn hash_password(&self, password: &str) -> Result<String>;
    fn install_registry(&self, options: &InstallOptions, log: Log) -> Result<Credentials>;
    fn restart_service(&self, log: Log) -> Result<Restart>;
    fn reboot_required(&self) -> bool;
    /// Whether the admin UI at `service` lets anyone in; `None` when nothing
    /// answers there.
    fn admin_open(&self, service: &str) -> Option<bool>;
    fn registry_reachability(&self) -> Result<Reachability>;
    /// Whether webhookr answers on this public hostname, waiting a little.
    fn answers(&self, hostname: &str) -> bool;
}

pub(super) fn run(ops: &dyn Ops, plan: Plan, emit: &(dyn Fn(Event) + Send + Sync)) -> Outcome {
    let plan = plan.normalized();
    let hide = |text: String| redact(text, &plan);
    let mut outcome = Outcome::default();

    if let Err(error) = guarded(|| ops.validate(&plan)) {
        outcome
            .notes
            .push(hide(format!("Nothing was changed: {error:#}")));
        emit(Event::Done(outcome.clone()));
        return outcome;
    }

    let mut finished = Vec::new();
    let mut failed = None;
    for step in plan.steps() {
        emit(Event::Started(step));
        let log = |line: &str| emit(Event::Log(step, hide(line.to_string())));
        match guarded(|| run_step(ops, &plan, step, &log, &mut outcome)) {
            Ok(()) => {
                finished.push(step);
                emit(Event::Finished(step));
            }
            Err(error) => {
                failed = Some(step);
                emit(Event::Failed(step, hide(format!("{error:#}"))));
                break;
            }
        }
    }

    outcome.ok = failed.is_none();
    if let Some(step) = failed {
        outcome.notes.push(format!(
            "Setup stopped at \"{}\". Fix the problem and run it again; finished steps are safe to repeat.",
            step.label()
        ));
    }
    // A bug in a closing check must not cost the operator the result, which
    // may hold credentials that are shown only once.
    let _ = guarded(|| {
        finish(ops, &plan, &finished, &mut outcome);
        Ok(())
    });
    outcome.notes = std::mem::take(&mut outcome.notes)
        .into_iter()
        .map(hide)
        .collect();
    emit(Event::Done(outcome.clone()));
    outcome
}

/// Turn a panic into an error, so a run always ends with its `Done`.
fn guarded<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|panic| {
        let reason = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("unknown reason");
        bail!("internal error: {reason}")
    })
}

/// Last line of defence: progress is shown on screen and in the browser, and a
/// tool's error text may quote what it was given.
fn redact(mut text: String, plan: &Plan) -> String {
    let token = plan.cloudflare.as_ref().map(|c| c.token.as_str());
    let password = plan.admin.as_ref().map(|a| a.password.as_str());
    for secret in token.into_iter().chain(password) {
        if !secret.is_empty() && text.contains(secret) {
            text = text.replace(secret, "[hidden]");
        }
    }
    text
}

fn run_step(
    ops: &dyn Ops,
    plan: &Plan,
    step: StepId,
    log: Log,
    outcome: &mut Outcome,
) -> Result<()> {
    match step {
        StepId::UpgradeOs => ops.upgrade_os(log),
        StepId::Docker => ops.install_docker(log),
        StepId::AutoUpdates => ops.enable_auto_updates(plan.reboot_at.as_deref(), log),
        StepId::Cloudflare => {
            let cloudflare = plan.cloudflare.as_ref().context("no Cloudflare plan")?;
            ops.connect(cloudflare, log)
        }
        StepId::HooksRoute => {
            let hostname = plan.hooks_hostname().context("no webhook hostname")?;
            publish_hooks(ops, hostname, log)
        }
        StepId::Admin => {
            let admin = plan.admin.as_ref().context("no admin plan")?;
            enable_admin(ops, admin, log)
        }
        StepId::Registry => {
            let options = plan.registry.as_ref().context("no registry plan")?;
            outcome.registry_credentials = Some(ops.install_registry(options, log)?);
            Ok(())
        }
    }
}

fn publish_hooks(ops: &dyn Ops, hostname: &str, log: Log) -> Result<()> {
    let listen_addr = config::load_config()?.listen_addr;
    ops.add_route(Route {
        hostname: hostname.to_string(),
        service: local_service(&listen_addr),
        project_id: String::new(),
    })?;
    config::update_config(|config| {
        config.domain = Some(hostname.to_string());
        // Webhooks now arrive through the tunnel, so the port need not face
        // the internet. Projects mean senders may already use it directly.
        if config.projects.is_empty() && listens_everywhere(&config.listen_addr) {
            config.listen_addr = loopback(&config.listen_addr);
            log("The webhook port now only accepts connections from this server");
        }
        Ok(())
    })
}

fn enable_admin(ops: &dyn Ops, admin: &AdminPlan, log: Log) -> Result<()> {
    let hash = ops.hash_password(&admin.password)?;
    let (address, was_open) = config::update_config(|config| {
        let was_open = config.web.enabled && config.web.password_hash.is_empty();
        if !config.web.enabled {
            config.web.listen_addr = loopback(&config.web.listen_addr);
            config.web.enabled = true;
        }
        config.web.password_hash = hash;
        config.web.validate(&config.listen_addr)?;
        Ok((config.web.listen_addr.clone(), was_open))
    })?;
    log("Password saved");

    let Some(hostname) = &admin.hostname else {
        return Ok(());
    };
    let service = local_service(&address);
    // A daemon started without a password, or before this version, goes on
    // serving without one until it restarts. It must not be reachable from the
    // internet meanwhile, so what counts is its answer, not the config.
    if was_open || ops.admin_open(&service) == Some(true) {
        match ops.restart_service(log)? {
            Restart::Busy => bail!("a deploy is running, so webhookr cannot restart to turn the password on; try again when it is done"),
            Restart::NoService if ops.admin_open(&service) == Some(true) => bail!("the admin UI is running without a login, so it was not published. Restart `webhookr serve`, then try again"),
            Restart::NoService => {}
            Restart::Done => {
                if ops.admin_open(&service) == Some(true) {
                    bail!("the admin UI still answers without a login after a restart, so it was not published. The service may read another account's settings");
                }
            }
        }
    }
    ops.add_route(Route {
        hostname: hostname.clone(),
        service,
        project_id: String::new(),
    })?;
    config::update_config(|config| {
        config.web.hostname = Some(hostname.clone());
        Ok(())
    })
}

/// Restart the daemon and collect what the operator still has to do.
fn finish(ops: &dyn Ops, plan: &Plan, finished: &[StepId], outcome: &mut Outcome) {
    let did = |step| finished.contains(&step);
    let config = config::load_config().unwrap_or_default();
    let notes = &mut outcome.notes;

    // Listeners and the docker group membership are both fixed at startup.
    let restart = [
        StepId::Docker,
        StepId::HooksRoute,
        StepId::Admin,
        StepId::Registry,
    ]
    .into_iter()
    .any(did);
    if restart {
        match ops.restart_service(&|_| {}) {
            Ok(Restart::Done) => {
                if let Some(hostname) = plan.hooks_hostname().filter(|_| did(StepId::HooksRoute)) {
                    if !ops.answers(hostname) {
                        notes.push(format!(
                            "https://{hostname} does not answer yet. New addresses can take a few minutes; then check https://{hostname}/healthz."
                        ));
                    }
                }
            }
            Ok(Restart::NoService) => notes.push(
                "No webhookr service was found. Restart `webhookr serve` yourself to apply the changes."
                    .to_string(),
            ),
            Ok(Restart::Busy) => notes.push(
                "A deploy is running, so webhookr was not restarted. Afterwards run: sudo systemctl restart webhookr"
                    .to_string(),
            ),
            Err(error) => notes.push(format!(
                "webhookr could not be restarted ({error:#}). Run: sudo systemctl restart webhookr"
            )),
        }
    }

    if did(StepId::Registry) {
        if let Some(options) = &plan.registry {
            let port = options.port;
            notes.push(match ops.registry_reachability() {
                Ok(seen) => format!(
                    "{} If pushes from CI time out, open TCP port {port} in your server provider's firewall.",
                    seen.detail()
                ),
                Err(error) => format!(
                    "Could not check the registry from outside ({error:#}). Make sure TCP port {port} is open in your server provider's firewall."
                ),
            });
        }
    }
    if did(StepId::Admin) && config.web.hostname.is_none() {
        let port = config::listen_port(&config.web.listen_addr);
        notes.push(format!(
            "To open the admin UI, run `ssh -L {port}:127.0.0.1:{port} <this server>` on your computer and visit http://127.0.0.1:{port}."
        ));
    }
    if let Some(cloudflare) = &plan.cloudflare {
        let hooks = plan.hooks_hostname().filter(|_| did(StepId::HooksRoute));
        let admin = plan
            .admin
            .as_ref()
            .and_then(|admin| admin.hostname.as_deref())
            .filter(|_| did(StepId::Admin));
        for hostname in hooks.into_iter().chain(admin) {
            if is_deep(hostname, &cloudflare.zone.name) {
                notes.push(format!(
                    "{hostname} is more than one level below {}, which Cloudflare's free certificate does not cover. Add an advanced certificate, or use a shorter name.",
                    cloudflare.zone.name
                ));
            }
        }
    }
    if did(StepId::HooksRoute) && listens_everywhere(&config.listen_addr) {
        let port = config::listen_port(&config.listen_addr);
        notes.push(format!(
            "Port {port} still accepts webhooks directly because this server already has projects. Once every sender uses the new address, set the webhook address to 127.0.0.1:{port}."
        ));
    }
    if ops.reboot_required() {
        notes.push("Restart the server to finish installing updates: sudo reboot".to_string());
    }
}

/// Universal SSL covers the zone and one level below it.
fn is_deep(hostname: &str, zone: &str) -> bool {
    hostname
        .strip_suffix(&format!(".{}", zone.to_ascii_lowercase()))
        .is_some_and(|name| name.contains('.'))
}

fn listens_everywhere(address: &str) -> bool {
    address
        .parse::<SocketAddr>()
        .is_ok_and(|address| address.ip().is_unspecified())
}

fn loopback(address: &str) -> String {
    config::replace_addr_port("127.0.0.1:0", config::listen_port(address))
}

/// How cloudflared, on the host network, reaches one of our listeners.
fn local_service(address: &str) -> String {
    let port = config::listen_port(address);
    match address.parse::<SocketAddr>() {
        Ok(a) if !a.ip().is_unspecified() && !a.ip().is_loopback() => format!("http://{a}"),
        _ => format!("http://localhost:{port}"),
    }
}

// ----- the real thing -------------------------------------------------------

pub(super) struct System;

impl Ops for System {
    fn validate(&self, plan: &Plan) -> Result<()> {
        plan.validate()
    }

    fn upgrade_os(&self, log: Log) -> Result<()> {
        host::upgrade_os(log)
    }

    fn install_docker(&self, log: Log) -> Result<()> {
        host::install_docker(log)
    }

    fn enable_auto_updates(&self, reboot_at: Option<&str>, log: Log) -> Result<()> {
        host::enable_auto_updates(reboot_at, log)
    }

    fn connect(&self, plan: &CloudflarePlan, log: Log) -> Result<()> {
        cloudflare::connect(&plan.token, &plan.zone, log)
    }

    fn add_route(&self, route: Route) -> Result<()> {
        cloudflare::add_route(route, false)
    }

    fn hash_password(&self, password: &str) -> Result<String> {
        web::setup::hash_password(password)
    }

    fn install_registry(&self, options: &InstallOptions, log: Log) -> Result<Credentials> {
        registry::install(options, log)
    }

    fn restart_service(&self, log: Log) -> Result<Restart> {
        let exists = Path::new("/run/systemd/system").exists()
            && Command::new("systemctl")
                .args(["cat", SERVICE])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
        if !exists {
            return Ok(Restart::NoService);
        }
        if state::load_runs().iter().any(|run| run.status == "running") {
            return Ok(Restart::Busy);
        }
        host::run_privileged("systemctl", &["restart", SERVICE], None, log)?;
        Ok(Restart::Done)
    }

    fn reboot_required(&self) -> bool {
        host::inspect().reboot_required
    }

    fn admin_open(&self, service: &str) -> Option<bool> {
        // Right after a restart it takes a moment to listen.
        for _ in 0..10 {
            if let Some(open) = cloudflare::open_admin_ui(service) {
                return Some(open);
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        None
    }

    fn registry_reachability(&self) -> Result<Reachability> {
        registry::reachability()
    }

    fn answers(&self, hostname: &str) -> bool {
        let Ok(client) = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
        else {
            return false;
        };
        let url = format!("https://{hostname}/healthz");
        let deadline = Instant::now() + PUBLIC_WAIT;
        loop {
            let ok = client
                .get(&url)
                .send()
                .is_ok_and(|response| response.status().is_success());
            if ok || Instant::now() >= deadline {
                return ok;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}
