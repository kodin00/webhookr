//! First-run server setup: one [`Plan`], run by one engine, filled in by either
//! the terminal wizard ([`tui`]) or the browser wizard ([`crate::web::setup`]).
#![allow(dead_code, unused_variables)] // interface stub; owner removes this

pub mod tui;

use crate::cloudflare::Zone;
use crate::registry::{Credentials, InstallOptions};
use anyhow::{bail, Result};

/// Default port of the browser wizard. Always bound to loopback.
pub const WEB_PORT: u16 = 29992;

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
    /// Check the whole plan before anything runs.
    pub fn validate(&self) -> Result<()> {
        bail!("not implemented")
    }

    /// The steps this plan will run, in order.
    pub fn steps(&self) -> Vec<StepId> {
        Vec::new()
    }
}

/// Run a plan, reporting each event. Blocking; safe to re-run after a failure.
pub fn execute(plan: Plan, emit: &(dyn Fn(Event) + Send + Sync)) -> Outcome {
    Outcome::default()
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
    bail!("not implemented")
}
