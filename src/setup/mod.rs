//! First-run server setup: one [`Plan`], run by one engine, filled in by either
//! the terminal wizard ([`tui`]) or the browser wizard ([`crate::web::setup`]).

mod engine;
pub mod tui;

use std::io::{self, IsTerminal};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use crate::cloudflare::Zone;
use crate::config::{self, AppConfig};
use crate::host::{self, HostInfo};
use crate::registry::{Credentials, InstallOptions};
use anyhow::{bail, Context, Result};

/// Default port of the browser wizard. Always bound to loopback.
pub const WEB_PORT: u16 = 29992;

/// Shortest admin password accepted: the admin UI can run commands here.
pub const MIN_PASSWORD_CHARS: usize = 12;
/// bcrypt ignores everything past this, so a longer password would be weaker
/// than it looks.
pub const MAX_PASSWORD_BYTES: usize = 72;

/// Everything the operator chose. Deliberately not `Debug`/`Serialize`: it
/// carries the Cloudflare token and the admin password.
#[derive(Clone, Default)]
pub struct Plan {
    pub upgrade_os: bool,
    pub auto_updates: bool,
    /// `HH:MM`, or `None` to never reboot automatically.
    pub reboot_at: Option<String>,
    pub install_docker: bool,
    pub cloudflare: Option<CloudflarePlan>,
    pub registry: Option<InstallOptions>,
    pub admin: Option<AdminPlan>,
}

#[derive(Clone)]
pub struct CloudflarePlan {
    pub token: String,
    pub zone: Zone,
    /// Public hostname for webhooks, routed to the webhook listener.
    pub hooks_hostname: Option<String>,
}

/// Turn on the browser admin UI, optionally on a tunnel hostname.
#[derive(Clone)]
pub struct AdminPlan {
    pub password: String,
    pub hostname: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepId {
    UpgradeOs,
    Docker,
    AutoUpdates,
    Cloudflare,
    HooksRoute,
    Admin,
    Registry,
}

impl StepId {
    pub fn label(self) -> &'static str {
        match self {
            Self::UpgradeOs => "Update the operating system",
            Self::Docker => "Install Docker",
            Self::AutoUpdates => "Turn on automatic security updates",
            Self::Cloudflare => "Connect the Cloudflare Tunnel",
            Self::HooksRoute => "Publish the webhook address",
            Self::Admin => "Turn on the admin UI",
            Self::Registry => "Install the image registry",
        }
    }
}

#[derive(Clone)]
pub enum Event {
    Started(StepId),
    // The terminal shows one shared log and ignores the step.
    #[allow(dead_code)]
    Log(StepId, String),
    Finished(StepId),
    Failed(StepId, String),
    /// The run is over. Steps after a failure are not attempted.
    Done(Outcome),
}

#[derive(Clone, Default)]
pub struct Outcome {
    pub ok: bool,
    /// Shown once.
    pub registry_credentials: Option<Credentials>,
    /// Things the operator still has to do, one sentence each.
    pub notes: Vec<String>,
}

impl Plan {
    /// Check the whole plan before anything runs. Looks at this machine and
    /// its config, so call it off the async runtime.
    pub fn validate(&self) -> Result<()> {
        self.check(&host::inspect(), &config::load_config()?)
    }

    fn check(&self, host: &HostInfo, config: &AppConfig) -> Result<()> {
        let plan = self.normalized();
        if (plan.upgrade_os || plan.install_docker || plan.auto_updates) && !host.supported {
            bail!("updates and Docker can only be managed on Debian and Ubuntu");
        }
        if let (true, Some(time)) = (plan.auto_updates, &plan.reboot_at) {
            check_time(time)?;
        }

        let docker = plan.install_docker || host.docker.is_some();
        // The tunnel connector is a container too.
        if plan.cloudflare.is_some() && !docker {
            bail!("the Cloudflare Tunnel needs Docker; install Docker as well");
        }
        let zone = match (&plan.cloudflare, &config.cloudflare_tunnel) {
            (Some(cloudflare), _) => {
                if cloudflare.token.is_empty() {
                    bail!("enter a Cloudflare API token");
                }
                Some(cloudflare.zone.name.to_ascii_lowercase())
            }
            // Connected by an earlier run.
            (None, Some(tunnel)) => Some(tunnel.zone_name.to_ascii_lowercase()),
            (None, None) => None,
        };

        let mut taken: Vec<(&str, &str)> = Vec::new();
        let claim = |what: &'static str, hostname: &str| -> Result<()> {
            let Some(zone) = &zone else {
                bail!("{what} needs a Cloudflare connection");
            };
            check_hostname(hostname, zone).with_context(|| what.to_string())
        };
        if let Some(hostname) = plan.hooks_hostname() {
            claim("the webhook address", hostname)?;
            taken.push(("the webhook address", hostname));
        }
        if let Some(admin) = &plan.admin {
            check_password(&admin.password)?;
            if let Some(hostname) = &admin.hostname {
                claim("the admin address", hostname)?;
                taken.push(("the admin address", hostname));
            }
        }
        if let Some(registry) = &plan.registry {
            claim("the registry", &registry.hostname)?;
            taken.push(("the registry", &registry.hostname));
            if !docker {
                bail!("the registry needs Docker; install Docker as well");
            }
            check_registry_port(registry.port, config)?;
            check_email(&registry.acme_email)?;
        }
        for (i, (what, hostname)) in taken.iter().enumerate() {
            if let Some((other, _)) = taken[..i].iter().find(|(_, h)| h == hostname) {
                bail!("{other} and {what} cannot both use {hostname}");
            }
            check_not_routed(what, hostname, config)?;
        }
        Ok(())
    }

    /// The steps this plan will run, in order.
    pub fn steps(&self) -> Vec<StepId> {
        let hooks = self.normalized().hooks_hostname().is_some();
        [
            (self.upgrade_os, StepId::UpgradeOs),
            (self.install_docker, StepId::Docker),
            (self.auto_updates, StepId::AutoUpdates),
            (self.cloudflare.is_some(), StepId::Cloudflare),
            (hooks, StepId::HooksRoute),
            (self.admin.is_some(), StepId::Admin),
            (self.registry.is_some(), StepId::Registry),
        ]
        .into_iter()
        .filter_map(|(wanted, step)| wanted.then_some(step))
        .collect()
    }

    /// What each step will do, for a review screen or a dry run. No secrets.
    pub fn describe(&self) -> Vec<(StepId, String)> {
        let plan = self.normalized();
        let text = |step| match step {
            StepId::UpgradeOs => "install all pending updates".to_string(),
            StepId::Docker => "Docker Engine and Compose, started at boot".to_string(),
            StepId::AutoUpdates => match &plan.reboot_at {
                Some(time) => format!("security updates only, restarting at {time} when needed"),
                None => "security updates only, never restarting by itself".to_string(),
            },
            StepId::Cloudflare => plan
                .cloudflare
                .as_ref()
                .map_or(String::new(), |c| format!("for {}", c.zone.name)),
            StepId::HooksRoute => format!("https://{}", plan.hooks_hostname().unwrap_or_default()),
            StepId::Admin => match plan.admin.as_ref().and_then(|a| a.hostname.as_ref()) {
                Some(hostname) => format!("https://{hostname}, with a password"),
                None => "on this server only, with a password".to_string(),
            },
            StepId::Registry => plan.registry.as_ref().map_or(String::new(), |r| {
                let dns = if r.dynamic_dns { ", dynamic DNS" } else { "" };
                format!("{}:{}{dns}", r.hostname, r.port)
            }),
        };
        plan.steps()
            .into_iter()
            .map(|step| (step, text(step)))
            .collect()
    }

    fn hooks_hostname(&self) -> Option<&str> {
        self.cloudflare.as_ref()?.hooks_hostname.as_deref()
    }

    /// The same plan as it will be applied: hostnames lowercased, and blank
    /// optional values, which is how forms send "not set", dropped.
    fn normalized(&self) -> Self {
        let mut plan = self.clone();
        let optional = |value: &mut Option<String>| {
            *value = value
                .take()
                .map(|v| v.trim().to_ascii_lowercase())
                .filter(|v| !v.is_empty());
        };
        optional(&mut plan.reboot_at);
        if let Some(cloudflare) = &mut plan.cloudflare {
            optional(&mut cloudflare.hooks_hostname);
            cloudflare.token = cloudflare.token.trim().to_string();
        }
        if let Some(admin) = &mut plan.admin {
            optional(&mut admin.hostname);
        }
        if let Some(registry) = &mut plan.registry {
            registry.hostname = registry.hostname.trim().to_ascii_lowercase();
            registry.acme_email = registry.acme_email.trim().to_string();
        }
        plan
    }
}

// ----- checks on single answers, shared with the wizards --------------------

/// `hostname` is a valid name in `zone`, or the zone itself.
pub fn check_hostname(hostname: &str, zone: &str) -> Result<()> {
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if hostname.len() > 253 || !hostname.contains('.') || !hostname.split('.').all(label_ok) {
        bail!("{hostname:?} is not a valid hostname, such as app.{zone}");
    }
    if hostname != zone && !hostname.ends_with(&format!(".{zone}")) {
        bail!("{hostname} is not in {zone}");
    }
    Ok(())
}

pub fn check_password(password: &str) -> Result<()> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        bail!("the admin password needs at least {MIN_PASSWORD_CHARS} characters");
    }
    if password.len() > MAX_PASSWORD_BYTES {
        bail!("the admin password can be at most {MAX_PASSWORD_BYTES} bytes");
    }
    Ok(())
}

/// 24-hour `HH:MM`.
pub fn check_time(time: &str) -> Result<()> {
    let valid = time.len() == 5
        && time.split_once(':').is_some_and(|(hours, minutes)| {
            let below = |text: &str, limit: u8| {
                text.len() == 2
                    && text.bytes().all(|b| b.is_ascii_digit())
                    && text.parse::<u8>().is_ok_and(|n| n < limit)
            };
            below(hours, 24) && below(minutes, 60)
        });
    if !valid {
        bail!("{time:?} is not a time such as 04:00");
    }
    Ok(())
}

fn check_registry_port(port: u16, config: &AppConfig) -> Result<()> {
    match port {
        0 => bail!("enter a registry port, such as 5443"),
        80 | 443 => bail!("port {port} is kept free for your own projects; pick another"),
        WEB_PORT => bail!("port {port} is used by browser setup; pick another"),
        _ => {}
    }
    for (what, address) in [
        ("webhook listener", &config.listen_addr),
        ("admin UI", &config.web.listen_addr),
    ] {
        if config::listen_port(address) == port {
            bail!("port {port} is already used by the {what}; pick another");
        }
    }
    Ok(())
}

fn check_email(email: &str) -> Result<()> {
    let valid = email.is_empty()
        || email.split_once('@').is_some_and(|(user, domain)| {
            !user.is_empty()
                && domain.contains('.')
                && !email.chars().any(|c| c.is_whitespace() || c.is_control())
        });
    if !valid {
        bail!("{email:?} is not an email address");
    }
    Ok(())
}

/// Adding a route replaces one with the same hostname, so a hostname that
/// already serves an app has to be refused here or setup would take it over.
fn check_not_routed(what: &str, hostname: &str, config: &AppConfig) -> Result<()> {
    let own = |stored: &Option<String>| {
        stored
            .as_deref()
            .is_some_and(|stored| stored.eq_ignore_ascii_case(hostname))
    };
    let routes = config.cloudflare_tunnel.iter().flat_map(|t| &t.routes);
    for route in routes {
        // Running setup again keeps the addresses it set the first time.
        if route.hostname.eq_ignore_ascii_case(hostname)
            && !(what == "the webhook address" && own(&config.domain))
            && !(what == "the admin address" && own(&config.web.hostname))
        {
            bail!(
                "{hostname} already serves {}; pick another name for {what}",
                route.service
            );
        }
    }
    Ok(())
}

/// Run a plan, reporting each event. Blocking; safe to re-run after a failure.
pub fn execute(plan: Plan, emit: &(dyn Fn(Event) + Send + Sync)) -> Outcome {
    engine::run(&engine::System, plan, emit)
}

#[derive(clap::Args)]
pub struct InitArgs {
    /// Set up in the browser instead of asking first
    #[arg(long, conflicts_with = "tui")]
    pub web: bool,
    /// Set up in the terminal instead of asking first
    #[arg(long)]
    pub tui: bool,
    /// Loopback port for browser setup
    #[arg(long, default_value_t = WEB_PORT)]
    pub port: u16,
    /// Show what would be done without changing anything
    #[arg(long)]
    pub dry_run: bool,
}

/// `webhookr init`.
pub async fn cli(args: InitArgs) -> Result<()> {
    let terminal = io::stdin().is_terminal() && io::stdout().is_terminal();
    if !args.web && !terminal {
        bail!(
            "setup asks questions, so it needs a terminal. Log in with SSH and run \
             `webhookr init`, or start browser setup with `webhookr init --web`"
        );
    }
    let dry_run = args.dry_run;

    println!("Checking this server...");
    let (host, _sudo) = tokio::task::spawn_blocking(move || {
        // Asked for now, in the plain terminal: once a wizard is up there is
        // nowhere for sudo to ask.
        let sudo = if dry_run { None } else { elevate()? };
        anyhow::Ok((host::inspect(), sudo))
    })
    .await??;
    if !host.supported {
        let os = if host.os.is_empty() {
            "this system"
        } else {
            &host.os
        };
        if host.docker.is_none() {
            bail!(
                "setup can only install updates and Docker on Debian and Ubuntu, not on {os}. \
                 Install Docker yourself, then run `webhookr init` again to connect Cloudflare \
                 and set up the admin UI and registry"
            );
        }
        println!(
            "Updates and Docker can only be managed on Debian and Ubuntu, not on {os}. \
             Cloudflare, the admin UI and the registry can still be set up."
        );
    }

    if !args.web {
        let start = if args.tui {
            tui::Start::Questions
        } else {
            tui::Start::Chooser { port: args.port }
        };
        let exit = tokio::task::spawn_blocking(move || tui::run(host, start, dry_run)).await??;
        match exit {
            tui::Exit::Browser => {}
            tui::Exit::DryRun(plan) => {
                println!("Dry run: nothing was changed. Setup would:");
                for (step, detail) in plan.describe() {
                    println!("  {}: {detail}", step.label());
                }
                return Ok(());
            }
            tui::Exit::Finished(outcome) => {
                for note in &outcome.notes {
                    println!("- {note}");
                }
                if !outcome.ok {
                    bail!("setup did not finish; run `webhookr init` to continue");
                }
                println!("Setup is done. Run `webhookr` to add a project.");
                return Ok(());
            }
            tui::Exit::Interrupted => {
                bail!("setup was interrupted; run `webhookr init` to continue")
            }
            tui::Exit::Cancelled => {
                println!("Nothing was changed. Run `webhookr init` to set up this server.");
                return Ok(());
            }
        }
    }
    crate::web::setup::serve(args.port, dry_run).await
}

/// Keeps the sudo authentication fresh until dropped: a long upgrade outlives
/// sudo's timeout, and a prompt in the middle of it would hang unseen.
struct SudoSession {
    _stop: mpsc::Sender<()>,
}

/// Make sure privileged commands will work without asking again.
fn elevate() -> Result<Option<SudoSession>> {
    // Safety: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return Ok(None);
    }
    // `true` rather than `sudo -v`, which can ask for a password even where
    // the sudoers entry says none is needed.
    let quiet = || {
        Command::new("sudo")
            .args(["-n", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    if !quiet() {
        println!("Setup installs packages and restarts services, so it needs sudo.");
        let status = Command::new("sudo")
            .arg("true")
            .status()
            .context("sudo is not installed; run `webhookr init` as root")?;
        if !status.success() {
            bail!("setup needs administrator rights; run it as root or as a user with sudo");
        }
        if !quiet() {
            bail!("sudo asks for a password every time here; run `webhookr init` as root");
        }
    }
    let (stop, stopped) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        while stopped.recv_timeout(Duration::from_secs(60)) == Err(RecvTimeoutError::Timeout) {
            quiet();
        }
    });
    Ok(Some(SudoSession { _stop: stop }))
}

#[cfg(test)]
mod tests;
