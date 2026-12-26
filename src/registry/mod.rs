//! Self-hosted Zot image registry: install, TLS, accounts, deploy-on-push.
//!
//! * [`install`] puts Zot in a container on its own TLS port and keeps it
//!   working (renewal, drift, removal).
//! * [`zot`] renders Zot's configuration and accounts.
//! * [`acme`] gets the certificate with lego over DNS-01 and reads its expiry.
//! * [`events`] turns Zot's push events into deploys.
//! * [`hosts`] keeps one marked line in `/etc/hosts`.
//!
//! The registry is not behind the Cloudflare proxy, which caps uploads at
//! 100 MB: its DNS record points straight at this server.

mod acme;
mod docker;
mod events;
mod hosts;
mod install;
#[cfg(test)]
mod live;
mod zot;

pub use events::events;

use crate::config::{self, RegistryConfig};
use crate::host::Log;
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use install::{Installer, Renewal};
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

/// Port the setup wizards suggest.
pub const DEFAULT_PORT: u16 = 5443;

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

/// What a connection attempt from this server says about the outside.
#[derive(Debug, Clone, PartialEq)]
pub enum Reachability {
    /// Answered on the public address, through whatever is in front of us.
    Open(String),
    /// Did not answer on the public address.
    Closed(String),
    /// This server cannot tell; the text says how to check from elsewhere.
    Unknown(String),
}

impl Reachability {
    /// One or two sentences: what was seen, and what it does not prove.
    pub fn detail(&self) -> &str {
        match self {
            Self::Open(text) | Self::Closed(text) | Self::Unknown(text) => text,
        }
    }
}

/// Install or reconfigure the registry; returns the CI push credentials.
/// Requires [`crate::cloudflare::connect`] first. Safe to re-run; every run
/// issues a new CI password, since only a hash of the old one exists.
pub fn install(options: &InstallOptions, log: Log) -> Result<Credentials> {
    install_with(options, false, log)
}

/// [`install`], where `force_dns` takes over an existing DNS record that
/// webhookr did not create.
pub fn install_with(options: &InstallOptions, force_dns: bool, log: Log) -> Result<Credentials> {
    Installer::production().install(options, force_dns, log)
}

/// Replace the CI password.
pub fn rotate_ci_password() -> Result<Credentials> {
    Installer::production().rotate()
}

/// Stop the registry and remove its record. Images are kept unless `purge`.
pub fn uninstall(purge: bool, log: Log) -> Result<()> {
    Installer::production().uninstall(purge, log)
}

/// Whether the registry port answers from the public internet. `Ok(false)`
/// suggests a provider firewall or CGNAT. `Err` when this server cannot tell,
/// with a sentence on how to check; see [`reachability`].
pub fn reachable_from_outside() -> Result<bool> {
    match reachability()? {
        Reachability::Open(_) => Ok(true),
        Reachability::Closed(_) => Ok(false),
        Reachability::Unknown(detail) => bail!("{detail}"),
    }
}

/// Try the registry on this server's public address. No third party is asked,
/// so the answer is only as good as the path from here; the detail says how
/// good that is.
pub fn reachability() -> Result<Reachability> {
    Installer::production().reachability()
}

/// Local checks only: nothing here goes to the network or asks for a password.
pub fn status() -> Status {
    Installer::production().status()
}

/// How often the daemon looks at the registry. Each look is one local
/// `docker inspect`; certificates are on their own, slower schedule.
const CHECK_EVERY: Duration = Duration::from_secs(300);
/// lego decides from the certificate's lifetime (and the CA's renewal hints)
/// whether it is due, so asking daily is enough, whatever that lifetime is.
const RENEW_EVERY: Duration = Duration::from_secs(24 * 3600);
const RETRY_FIRST: Duration = Duration::from_secs(3600);

/// Wait before the next renewal attempt after `failures` in a row. Slow from
/// the start: failed validations count against the CA's hourly limit.
fn renew_delay(failures: u32) -> Duration {
    match failures {
        0 => RENEW_EVERY,
        n => (RETRY_FIRST * 2u32.pow((n - 1).min(5))).min(RENEW_EVERY),
    }
}

/// Daemon loop: certificate renewal, and keeping the container in line with
/// the configuration (webhook port, Zot version).
pub async fn background() {
    // Spread out so a fleet restarted together does not hit the CA together.
    let jitter = uuid::Uuid::new_v4().as_u128() % 120;
    let mut wait = Duration::from_secs(30 + jitter as u64);
    let mut next_renewal = Instant::now();
    let mut failures = 0;
    let mut reported: Option<String> = None;
    loop {
        tokio::time::sleep(wait).await;
        wait = CHECK_EVERY;
        let due = Instant::now() >= next_renewal;
        // A panic in there arrives as a JoinError, not as the end of the loop.
        let round = tokio::task::spawn_blocking(move || Installer::production().maintain(due))
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("registry check stopped: {e}")));
        let (renewal, problem) = match round {
            Ok(round) => (round.renewal, round.problem),
            // Failed before it got to the certificate, e.g. without Docker.
            Err(error) => (Renewal::NotTried, Some(format!("{error:#}"))),
        };
        match renewal {
            Renewal::NotTried => {}
            Renewal::Done => {
                failures = 0;
                next_renewal = Instant::now() + renew_delay(0);
            }
            Renewal::Failed => {
                failures += 1;
                next_renewal = Instant::now() + renew_delay(failures);
            }
        }
        if problem != reported {
            match &problem {
                Some(text) => eprintln!("webhookr: registry: {text}"),
                None => eprintln!("webhookr: registry: working again"),
            }
            reported = problem;
        }
    }
}

/// Bring what a person typed to the stored form: without `https://` and
/// without the registry's own address, which people copy from image names.
pub fn normalize_trigger(raw: &str, registry: Option<&RegistryConfig>) -> Result<String> {
    let mut text = raw.trim();
    text = text.strip_prefix("https://").unwrap_or(text);
    if let Some(registry) = registry {
        text = text
            .strip_prefix(&format!("{}/", registry.address()))
            .unwrap_or(text);
    }
    config::parse_image_trigger(text)?;
    Ok(text.to_string())
}

#[derive(Subcommand)]
pub enum RegistryAction {
    /// Install the registry, or change its address
    Install {
        /// Public name, inside the connected Cloudflare zone
        #[arg(long)]
        hostname: String,
        /// Public TLS port
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// Contact address for the Let's Encrypt account
        #[arg(long, default_value = "", hide_default_value = true)]
        email: String,
        /// This server has a fixed address: do not follow IP changes
        #[arg(long)]
        static_ip: bool,
        /// Take over an existing DNS record for this name
        #[arg(long)]
        force: bool,
    },
    /// Show registry state
    Status {
        /// Also try the public address
        #[arg(long)]
        check: bool,
    },
    /// Replace the CI password
    Rotate,
    /// Remove the registry; images are kept unless --purge
    Uninstall {
        /// Delete all stored images too
        #[arg(long)]
        purge: bool,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Choose which pushed images deploy a project
    Trigger {
        #[command(subcommand)]
        action: TriggerAction,
    },
}

#[derive(Subcommand)]
pub enum TriggerAction {
    /// List triggers, for all projects or one
    List {
        /// Project id
        #[arg(long)]
        id: Option<String>,
    },
    /// Deploy a project when an image is pushed
    Add {
        /// Project id
        #[arg(long)]
        id: String,
        /// `team/app` for any tag, `team/app:main` for one tag
        image: String,
    },
    /// Stop deploying a project for an image
    Remove {
        /// Project id
        #[arg(long)]
        id: String,
        /// The trigger as shown by `trigger list`
        image: String,
    },
}

/// Run blocking registry work off the async runtime; reqwest's blocking client
/// panics on it.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("the registry task stopped unexpectedly")?
}

fn print_line(line: &str) {
    println!("  {line}");
}

pub async fn cli(action: RegistryAction) -> Result<()> {
    match action {
        RegistryAction::Install {
            hostname,
            port,
            email,
            static_ip,
            force,
        } => {
            let options = InstallOptions {
                hostname,
                port,
                acme_email: email,
                dynamic_dns: !static_ip,
            };
            let credentials = blocking(move || install_with(&options, force, &print_line)).await?;
            let address = config::load_config()?
                .registry
                .map(|r| r.address())
                .unwrap_or_default();
            println!("registry ready: {address}");
            print_credentials(&credentials);
            println!("try it: docker login {address} -u {}", credentials.username);
            if let Ok(reach) = blocking(reachability).await {
                println!("{}", reach.detail());
            }
            Ok(())
        }
        RegistryAction::Status { check } => cli_status(check).await,
        RegistryAction::Rotate => {
            let credentials = blocking(rotate_ci_password).await?;
            println!("CI password replaced; the old one no longer works");
            print_credentials(&credentials);
            Ok(())
        }
        RegistryAction::Uninstall { purge, yes } => {
            if !yes && !confirm_uninstall(purge)? {
                println!("nothing changed");
                return Ok(());
            }
            blocking(move || uninstall(purge, &print_line)).await?;
            println!("registry removed");
            Ok(())
        }
        RegistryAction::Trigger { action } => cli_trigger(action),
    }
}

fn print_credentials(credentials: &Credentials) {
    println!("username: {}", credentials.username);
    println!("password: {}", credentials.password);
    println!("Save the password now; it is not shown again.");
}

fn confirm_uninstall(purge: bool) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("add --yes to remove the registry without a prompt");
    }
    print!(
        "Remove the registry{}? [y/N]: ",
        if purge {
            " and DELETE all stored images"
        } else {
            " (images are kept)"
        }
    );
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

async fn cli_status(check: bool) -> Result<()> {
    let state = blocking(|| Ok(status())).await?;
    if !state.installed {
        println!("registry: not installed (webhookr registry install --hostname <name>)");
        return Ok(());
    }
    println!(
        "registry:    {}",
        if state.running { "running" } else { "stopped" }
    );
    println!("address:     {}", state.address.as_deref().unwrap_or("-"));
    println!(
        "certificate: expires {}",
        state.cert_expires.as_deref().unwrap_or("unknown")
    );
    if let Some(error) = &state.last_error {
        println!("last error:  {error}");
    }
    if check {
        println!("outside:     {}", blocking(reachability).await?.detail());
    }
    Ok(())
}

fn cli_trigger(action: TriggerAction) -> Result<()> {
    match action {
        TriggerAction::List { id } => {
            let cfg = config::load_config()?;
            if let Some(id) = &id {
                cfg.get(id)
                    .with_context(|| format!("unknown project: {id}"))?;
            }
            let rows: Vec<(&str, &str)> = cfg
                .projects
                .iter()
                .filter(|p| id.as_ref().is_none_or(|id| *id == p.id))
                .flat_map(|p| p.image_triggers.iter().map(|t| (p.id.as_str(), t.as_str())))
                .collect();
            if rows.is_empty() {
                println!("no image triggers");
                return Ok(());
            }
            println!("{:<20} IMAGE", "PROJECT");
            for (project, image) in rows {
                println!("{project:<20} {image}");
            }
            Ok(())
        }
        TriggerAction::Add { id, image } => {
            let (trigger, preset, installed) = config::update_config(|cfg| {
                let trigger = normalize_trigger(&image, cfg.registry.as_ref())?;
                let installed = cfg.registry.is_some();
                let project = cfg
                    .get_mut(&id)
                    .with_context(|| format!("unknown project: {id}"))?;
                if !project.image_triggers.contains(&trigger) {
                    project.image_triggers.push(trigger.clone());
                }
                Ok((trigger, project.deploy_preset.clone(), installed))
            })?;
            println!("pushing {trigger} now deploys {id}");
            if preset == "compose_build" {
                println!(
                    "note: {id} builds its images here, so a push rebuilds instead of using \
                     the pushed image; choose the Compose pull preset to run what was pushed"
                );
            }
            if !installed {
                println!("note: the registry is not installed yet (webhookr registry install)");
            }
            Ok(())
        }
        TriggerAction::Remove { id, image } => {
            let trigger = config::update_config(|cfg| {
                // A stored value always matches as it stands, even one this
                // version would no longer accept.
                let trigger = normalize_trigger(&image, cfg.registry.as_ref())
                    .unwrap_or_else(|_| image.trim().to_string());
                let project = cfg
                    .get_mut(&id)
                    .with_context(|| format!("unknown project: {id}"))?;
                let before = project.image_triggers.len();
                project.image_triggers.retain(|t| *t != trigger);
                if project.image_triggers.len() == before {
                    bail!("{id} has no trigger {trigger}");
                }
                Ok(trigger)
            })?;
            println!("pushing {trigger} no longer deploys {id}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triggers_are_stored_without_the_registry_address() {
        let registry = RegistryConfig {
            hostname: "registry.example.com".into(),
            port: 5443,
            ..Default::default()
        };
        for raw in [
            "team/app:main",
            " registry.example.com:5443/team/app:main ",
            "https://registry.example.com:5443/team/app:main",
        ] {
            assert_eq!(
                normalize_trigger(raw, Some(&registry)).unwrap(),
                "team/app:main"
            );
        }
        assert!(normalize_trigger("other.example.com:5443/team/app", Some(&registry)).is_err());
    }

    #[test]
    fn renewal_backs_off_and_never_waits_longer_than_a_day() {
        assert_eq!(renew_delay(0), RENEW_EVERY);
        assert_eq!(renew_delay(1), RETRY_FIRST);
        assert_eq!(renew_delay(2), RETRY_FIRST * 2);
        assert_eq!(renew_delay(100), RENEW_EVERY);
    }
}
