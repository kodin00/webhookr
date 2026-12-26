//! Browser wizard for `webhookr init`, on loopback behind a one-time code.
//!
//! It fills in the same [`Plan`] as the terminal wizard and hands it to the
//! same engine. What is particular to it is who can reach it: loopback is open
//! to every user on this machine and, through DNS rebinding, to any web page
//! the operator has open while their SSH tunnel is up. It takes a Cloudflare
//! token and ends in root commands, so:
//!
//! * nothing is served before the code printed in the terminal is entered, and
//!   the code works once;
//! * a request must be addressed to a loopback name ([`local_host_only`]);
//! * a change must come from this site's own pages ([`super::same_origin_only`]).
//!
//! Everything typed stays in this process. The Cloudflare token and the admin
//! password are never sent back to the browser, not even masked.

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Form, Router,
};
use maud::{html, Markup};
use serde::Deserialize;
use tokio::sync::Notify;

use super::auth::{digest, random_token};
use super::routes::domains::hostname_in_zone;
use super::routes::registry::credentials_card;
use super::{assets, views, WebError};
use crate::cloudflare::{self, Zone};
use crate::config::{self, AppConfig};
use crate::host::{self, HostInfo};
use crate::registry::InstallOptions;
use crate::setup::{self, AdminPlan, CloudflarePlan, Event, Outcome, Plan, StepId};
use crate::{util, vault};

const COOKIE: &str = "webhookr_setup";
const DEFAULT_REGISTRY_PORT: u16 = 5443;

/// Hash an admin password for [`crate::config::WebConfig::password_hash`].
pub fn hash_password(password: &str) -> Result<String> {
    super::auth::hash_password(password)
}

// ----- state -------------------------------------------------------------

/// What the wizard calls out to. Swapped for fakes in tests, so none of them
/// can touch this machine or Cloudflare.
#[derive(Clone, Copy)]
struct Engine {
    inspect: fn() -> HostInfo,
    verify: fn(&str) -> Result<Vec<Zone>>,
    validate: fn(&Plan) -> Result<()>,
    steps: fn(&Plan) -> Vec<StepId>,
    execute: fn(Plan, &(dyn Fn(Event) + Send + Sync)) -> Outcome,
}

const ENGINE: Engine = Engine {
    inspect: host::inspect,
    verify: cloudflare::verify_token,
    validate: Plan::validate,
    steps: Plan::steps,
    execute: setup::execute,
};

struct Wizard {
    dry_run: bool,
    engine: Engine,
    gate: Mutex<Gate>,
    inner: Mutex<Inner>,
    /// Tells [`serve`] to stop.
    closed: Notify,
}

type Shared = State<Arc<Wizard>>;

struct Inner {
    draft: Draft,
    host: Option<HostInfo>,
    phase: Phase,
}

enum Phase {
    Editing,
    Running(Progress),
    /// Over, successfully or not. A failed run can be edited and tried again.
    Finished(Progress, Outcome),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepState {
    Waiting,
    Running,
    Done,
    Failed,
}

/// How a run is going. Lives here rather than in the browser, so a reload or a
/// dropped tunnel loses nothing.
#[derive(Clone)]
struct Progress {
    steps: Vec<(StepId, StepState)>,
    log: VecDeque<String>,
    error: Option<String>,
}

const LOG_LINES: usize = 1000;

impl Progress {
    fn new(steps: Vec<StepId>) -> Self {
        Self {
            steps: steps.into_iter().map(|s| (s, StepState::Waiting)).collect(),
            log: VecDeque::new(),
            error: None,
        }
    }

    fn set(&mut self, id: StepId, state: StepState) {
        match self.steps.iter_mut().find(|(step, _)| *step == id) {
            Some(step) => step.1 = state,
            None => self.steps.push((id, state)),
        }
    }

    fn push(&mut self, line: &str) {
        let clean = util::strip_ansi(line);
        for line in clean.lines() {
            if self.log.len() >= LOG_LINES {
                self.log.pop_front();
            }
            self.log.push_back(line.to_string());
        }
    }

    fn record(&mut self, event: Event, secrets: &[String]) {
        match event {
            Event::Started(id) => {
                self.set(id, StepState::Running);
                self.push(&format!("== {}", id.label()));
            }
            Event::Log(_, line) => self.push(&scrub(&line, secrets)),
            Event::Finished(id) => self.set(id, StepState::Done),
            Event::Failed(id, error) => {
                self.set(id, StepState::Failed);
                let error = scrub(&error, secrets);
                self.push(&error);
                self.error = Some(error);
            }
            // The return value of `execute` says the same.
            Event::Done(_) => {}
        }
    }
}

/// Blank out secrets in text on its way to the page. The engine is not
/// supposed to log any; this is for the day a tool's error quotes its input.
fn scrub(text: &str, secrets: &[String]) -> String {
    secrets
        .iter()
        .filter(|secret| !secret.is_empty())
        .fold(text.to_string(), |text, secret| {
            text.replace(secret.as_str(), "[hidden]")
        })
}

/// The answers so far. Subdomains are kept as typed and joined to the zone
/// when the plan is built, so going back to pick another zone still works.
///
/// Deliberately not `Debug`: it holds the token and the password.
#[derive(Default)]
struct Draft {
    /// Furthest page reached; pages up to it can be revisited.
    reached: usize,
    upgrade_os: bool,
    install_docker: bool,
    auto_updates: bool,
    reboot: bool,
    reboot_at: String,
    token: Option<String>,
    zones: Vec<Zone>,
    zone: Option<Zone>,
    hooks: bool,
    hooks_name: String,
    admin: bool,
    admin_password: Option<String>,
    admin_public: bool,
    admin_name: String,
    registry: bool,
    registry_name: String,
    registry_port: String,
    registry_email: String,
    registry_dynamic: bool,
}

impl Draft {
    /// Defaults for this machine: whatever it is missing.
    fn for_host(host: &HostInfo, cfg: &AppConfig) -> Self {
        let zone = cfg.cloudflare_tunnel.as_ref().map(|t| t.zone_name.as_str());
        // What an earlier run chose, as it is typed: without the zone.
        let stored = |hostname: Option<&str>, default: &str| {
            hostname
                .zip(zone)
                .and_then(|(host, zone)| host.strip_suffix(zone)?.strip_suffix('.'))
                .unwrap_or(default)
                .to_string()
        };
        let registry = cfg.registry.as_ref();
        Self {
            upgrade_os: host.supported,
            install_docker: host.supported && !(host.docker.is_some() && host.compose),
            auto_updates: host.supported && !host.auto_updates,
            reboot_at: "04:00".into(),
            hooks: true,
            hooks_name: stored(cfg.domain.as_deref(), "hooks"),
            // Setting it up again would replace the password.
            admin: cfg.web.password_hash.is_empty(),
            admin_name: stored(cfg.web.hostname.as_deref(), "webhookr"),
            registry_name: stored(registry.map(|r| r.hostname.as_str()), "registry"),
            registry_port: registry
                .map_or(DEFAULT_REGISTRY_PORT, |r| r.port)
                .to_string(),
            registry_email: registry.map(|r| r.acme_email.clone()).unwrap_or_default(),
            registry_dynamic: registry.is_none_or(|r| r.dynamic_dns),
            ..Self::default()
        }
    }

    /// The zone names go in: the one being connected, or the one already is.
    fn zone_name<'a>(&'a self, cfg: &'a AppConfig) -> Option<&'a str> {
        self.zone
            .as_ref()
            .map(|zone| zone.name.as_str())
            .or(cfg.cloudflare_tunnel.as_ref().map(|t| t.zone_name.as_str()))
    }

    fn check_system(&self) -> Result<()> {
        if self.auto_updates && self.reboot && setup::check_time(&self.reboot_at).is_err() {
            bail!("enter the reboot time as HH:MM, for example 04:00");
        }
        Ok(())
    }

    fn hooks_hostname(&self) -> Result<Option<String>> {
        match &self.zone {
            Some(zone) if self.hooks => Ok(Some(hostname_in_zone(&self.hooks_name, &zone.name)?)),
            _ => Ok(None),
        }
    }

    fn admin_plan(&self) -> Result<Option<AdminPlan>> {
        if !self.admin {
            return Ok(None);
        }
        let hostname = match &self.zone {
            Some(zone) if self.admin_public => {
                Some(hostname_in_zone(&self.admin_name, &zone.name)?)
            }
            _ => None,
        };
        if hostname.is_some() && hostname == self.hooks_hostname()? {
            bail!("the admin UI and webhooks need different subdomains");
        }
        let password = self.admin_password.clone();
        Ok(Some(AdminPlan {
            password: password.context("choose an admin password")?,
            hostname,
        }))
    }

    fn registry_plan(&self, cfg: &AppConfig) -> Result<Option<InstallOptions>> {
        if !self.registry {
            return Ok(None);
        }
        let zone = self
            .zone_name(cfg)
            .context("the registry needs a domain on Cloudflare; go back and connect one")?;
        let hostname = hostname_in_zone(&self.registry_name, zone)?;
        let admin = self.admin_plan()?.and_then(|admin| admin.hostname);
        if [self.hooks_hostname()?, admin].contains(&Some(hostname.clone())) {
            bail!("the registry needs a subdomain of its own");
        }
        let port = match self.registry_port.trim().parse::<u16>() {
            Ok(port) => port,
            Err(_) => bail!("the registry port must be a number such as 5443"),
        };
        crate::registry::check_port(port, cfg)?;
        let acme_email = self.registry_email.trim().to_string();
        config::validate_acme_email(&acme_email)?;
        Ok(Some(InstallOptions {
            hostname,
            port,
            acme_email,
            dynamic_dns: self.registry_dynamic,
        }))
    }

    fn plan(&self, cfg: &AppConfig) -> Result<Plan> {
        self.check_system()?;
        let cloudflare = match (&self.token, &self.zone) {
            (Some(token), Some(zone)) => Some(CloudflarePlan {
                token: token.clone(),
                zone: zone.clone(),
                hooks_hostname: self.hooks_hostname()?,
            }),
            // Going on without it would quietly leave Cloudflare out.
            (Some(_), None) => bail!("pick a domain in the Cloudflare step, or skip it"),
            (None, _) => None,
        };
        Ok(Plan {
            upgrade_os: self.upgrade_os,
            auto_updates: self.auto_updates,
            reboot_at: (self.auto_updates && self.reboot).then(|| self.reboot_at.clone()),
            install_docker: self.install_docker,
            cloudflare,
            registry: self.registry_plan(cfg)?,
            admin: self.admin_plan()?,
        })
    }

    fn secrets(&self) -> Vec<String> {
        [&self.token, &self.admin_password]
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    }
}

impl Wizard {
    fn new(dry_run: bool, engine: Engine) -> Self {
        Self {
            dry_run,
            engine,
            gate: Mutex::new(Gate::new(Instant::now())),
            inner: Mutex::new(Inner {
                draft: Draft::default(),
                host: None,
                phase: Phase::Editing,
            }),
            closed: Notify::new(),
        }
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn gate(&self) -> MutexGuard<'_, Gate> {
        self.gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_running(&self) -> bool {
        matches!(self.inner().phase, Phase::Running(_))
    }
}

// ----- the code ----------------------------------------------------------

/// Admission: one code, exchanged once for one session.
struct Gate {
    code: Option<String>,
    session: Option<[u8; 32]>,
    /// Guesses left before the next one has to wait. Shared by everyone, as
    /// all callers look alike on loopback.
    guesses: u32,
    refilled: Instant,
}

const GUESSES: u32 = 10;
const GUESS_REFILL: Duration = Duration::from_secs(2);

/// Without the letters and digits that are mistaken for one another.
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 8;

fn new_code() -> String {
    let mut code = String::with_capacity(CODE_LEN);
    while code.len() < CODE_LEN {
        for byte in digest(&random_token()) {
            // 248 is the largest multiple of 31 in a byte: values past it
            // would make some characters likelier than others.
            if byte < 248 && code.len() < CODE_LEN {
                code.push(CODE_ALPHABET[usize::from(byte) % CODE_ALPHABET.len()] as char);
            }
        }
    }
    code
}

/// `ABCDEFGH` as `ABCD-EFGH`.
fn display_code(code: &str) -> String {
    let (a, b) = code.split_at(CODE_LEN / 2);
    format!("{a}-{b}")
}

enum Entry {
    Accepted(String),
    Wrong,
    Wait,
}

impl Gate {
    fn new(now: Instant) -> Self {
        Self {
            code: Some(new_code()),
            session: None,
            guesses: GUESSES,
            refilled: now,
        }
    }

    fn enter(&mut self, typed: &str, now: Instant) -> Entry {
        let earned = now.duration_since(self.refilled).as_secs() / GUESS_REFILL.as_secs();
        if earned > 0 {
            self.guesses = (u64::from(self.guesses) + earned).min(u64::from(GUESSES)) as u32;
            self.refilled = now;
        }
        if self.guesses == 0 {
            return Entry::Wait;
        }
        self.guesses -= 1;
        let typed: String = typed
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let right = self
            .code
            .as_ref()
            .is_some_and(|code| util::constant_time_eq(code.as_bytes(), typed.as_bytes()));
        if !right {
            return Entry::Wrong;
        }
        self.code = None;
        let token = random_token();
        self.session = Some(digest(&token));
        Entry::Accepted(token)
    }

    fn admits(&self, headers: &HeaderMap) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .any(|(name, value)| name == COOKIE && digest(value) == *session)
    }
}

// ----- server ------------------------------------------------------------

/// Serve the wizard on `127.0.0.1:port` until setup finishes or the operator
/// quits. Prints the one-time code and an `ssh -L` hint. With `dry_run`, the
/// plan is shown but never executed.
pub async fn serve(port: u16, dry_run: bool) -> Result<()> {
    // Bound first: a printed code for a port that is taken helps nobody.
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| {
            format!("could not open port {port} for browser setup; pick another with --port")
        })?;
    let port = listener.local_addr()?.port();
    let wizard = Arc::new(Wizard::new(dry_run, ENGINE));
    let ssh = tunnel_command(port).await;
    print_welcome(&wizard, port, &ssh);
    offer_new_codes(wizard.clone());
    run(listener, wizard).await
}

async fn run(listener: tokio::net::TcpListener, wizard: Arc<Wizard>) -> Result<()> {
    let stop = Arc::new(Notify::new());
    let server = tokio::spawn({
        let stop = stop.clone();
        let app = router(wizard.clone());
        async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop.notified().await })
                .await
        }
    });
    let mut warned = false;
    loop {
        tokio::select! {
            () = wizard.closed.notified() => break,
            signal = tokio::signal::ctrl_c() => {
                signal.context("could not listen for Ctrl-C")?;
                // Stopping halfway through apt or a certificate order leaves a
                // mess, so once is not enough while something is running.
                if warned || !wizard.is_running() {
                    println!();
                    bail!("setup was stopped");
                }
                warned = true;
                eprintln!("\nSetup is still running. Press Ctrl-C again to stop it anyway.");
            }
        }
    }
    stop.notify_one();
    // Graceful, so the goodbye page gets out; bounded, because a browser may
    // hold a spare connection open for as long as it likes.
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    println!("Browser setup closed.");
    Ok(())
}

fn print_welcome(wizard: &Wizard, port: u16, ssh: &str) {
    let code = wizard.gate().code.clone().unwrap_or_default();
    println!("Browser setup is ready. It can only be reached from this server itself, so:");
    println!();
    println!("  1. On your own computer, open a terminal and run");
    println!("       {ssh}");
    println!("  2. Keep it open and go to");
    println!("       http://localhost:{port}");
    println!("  3. Enter this code");
    println!("       {}", display_code(&code));
    println!();
    if std::io::stdin().is_terminal() {
        println!("Press Enter for a new code, Ctrl-C to stop.");
    }
    if wizard.dry_run {
        println!("Dry run: nothing on this server will be changed.");
    }
}

/// A code works once, so losing the browser that used it needs a way back in.
/// The terminal is the one place only the operator can reach.
fn offer_new_codes(wizard: Arc<Wizard>) {
    if !std::io::stdin().is_terminal() {
        return;
    }
    // A plain thread: it sits in a blocking read that never has to end, which
    // on the runtime would keep the process from exiting.
    std::thread::spawn(move || {
        let mut line = String::new();
        while std::io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
            line.clear();
            let code = new_code();
            wizard.gate().code = Some(code.clone());
            println!("New code: {}", display_code(&code));
        }
    });
}

/// The `ssh` command that brings the wizard to the operator's computer.
async fn tunnel_command(port: u16) -> String {
    let connection = std::env::var("SSH_CONNECTION").unwrap_or_default();
    // Under sudo this is who logged in, which is who can log in again.
    let user = std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_default();
    let mut target = ssh_target(&connection);
    if target.is_none() {
        let lookup = tokio::task::spawn_blocking(cloudflare::public_ip);
        if let Ok(Ok(Ok(ip))) = tokio::time::timeout(Duration::from_secs(5), lookup).await {
            target = Some((IpAddr::V4(ip), 22));
        }
    }
    ssh_command(port, &user, target)
}

/// Where the current SSH session is connected to, from `SSH_CONNECTION`
/// (`client-ip client-port server-ip server-port`), when the operator's own
/// computer could use that address again.
fn ssh_target(connection: &str) -> Option<(IpAddr, u16)> {
    let parts: Vec<&str> = connection.split_whitespace().collect();
    let [client, _, server, port] = parts[..] else {
        return None;
    };
    let is_private = |ip: IpAddr| match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback() || ip.is_unicast_link_local(),
    };
    let client: IpAddr = client.parse().ok()?;
    let server: IpAddr = server.parse().ok()?;
    // Cloud servers often see themselves under a private address that means
    // nothing to somebody coming in from outside.
    if is_private(server) && !is_private(client) {
        return None;
    }
    Some((server.to_canonical(), port.parse().ok()?))
}

fn ssh_command(port: u16, user: &str, target: Option<(IpAddr, u16)>) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let user = if !user.is_empty() && !user.starts_with('-') && user.chars().all(plain) {
        format!("{user}@")
    } else {
        String::new()
    };
    let (host, ssh_port) = match target {
        Some((ip, 22)) => (ip.to_string(), String::new()),
        Some((ip, ssh_port)) => (ip.to_string(), format!("-p {ssh_port} ")),
        None => ("YOUR-SERVER".to_string(), String::new()),
    };
    format!("ssh {ssh_port}-L {port}:127.0.0.1:{port} {user}{host}")
}

fn router(wizard: Arc<Wizard>) -> Router {
    Router::new()
        .route("/system", get(system_page).post(system_save))
        .route("/cloudflare", get(cloudflare_page))
        .route("/cloudflare/token", post(cloudflare_token))
        .route("/cloudflare/saved", post(cloudflare_saved))
        .route("/cloudflare/zone", post(cloudflare_zone))
        .route("/cloudflare/forget", post(cloudflare_forget))
        .route("/cloudflare/skip", post(cloudflare_skip))
        .route("/webhooks", get(webhooks_page).post(webhooks_save))
        .route("/admin", get(admin_page).post(admin_save))
        .route("/registry", get(registry_page).post(registry_save))
        .route("/review", get(review_page))
        .route("/run", get(run_page).post(run_start))
        .route("/run/edit", post(run_edit))
        .route("/f/progress", get(progress_fragment))
        .route("/result", get(result_page))
        .route("/finish", post(finish))
        .fallback(|| async { Redirect::to("/") })
        .layer(middleware::from_fn_with_state(wizard.clone(), session_only))
        .route("/", get(front))
        .route("/code", post(enter_code))
        .route("/static/{file}", get(assets::asset))
        .layer(middleware::from_fn(super::same_origin_only))
        .layer(middleware::from_fn(local_host_only))
        .layer(middleware::from_fn(super::security_headers))
        .with_state(wizard)
}

/// Refuse requests addressed to anything but this machine's loopback names.
///
/// A page on some other domain can point its own name at 127.0.0.1 and then
/// counts as same-origin; its requests still carry that name. Any port is
/// fine, as the operator picks the local end of the tunnel.
async fn local_host_only(req: Request, next: Next) -> Response {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let allowed = match (hosts.next().map(|h| h.to_str()), hosts.next()) {
        (Some(Ok(host)), None) => {
            let name = match host.rsplit_once(':') {
                Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
                _ => host,
            };
            name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "[::1]"
        }
        _ => false,
    };
    if !allowed {
        return (
            StatusCode::MISDIRECTED_REQUEST,
            "open this at http://localhost",
        )
            .into_response();
    }
    next.run(req).await
}

async fn session_only(State(wizard): Shared, req: Request, next: Next) -> Response {
    if wizard.gate().admits(req.headers()) {
        return next.run(req).await;
    }
    if req.headers().contains_key("hx-request") {
        return (StatusCode::UNAUTHORIZED, [("hx-redirect", "/")]).into_response();
    }
    Redirect::to("/").into_response()
}

// ----- entering ----------------------------------------------------------

async fn front(State(wizard): Shared, headers: HeaderMap) -> Response {
    if wizard.gate().admits(&headers) {
        return Redirect::to(current_page(&wizard.inner())).into_response();
    }
    code_page(None).into_response()
}

/// Where the operator left off.
fn current_page(inner: &Inner) -> &'static str {
    match &inner.phase {
        Phase::Editing => PAGES[inner.draft.reached.min(PAGES.len() - 1)].path,
        Phase::Running(_) => "/run",
        Phase::Finished(_, outcome) if outcome.ok => "/result",
        Phase::Finished(..) => "/run",
    }
}

fn code_page(error: Option<&str>) -> Markup {
    views::bare(
        "Server setup",
        html! {
            section class="card" {
                h1 { "Server setup" }
                @if let Some(error) = error { (views::alert("error", error)) }
                form method="post" action="/code" class="form" {
                    label {
                        span { "Code from the terminal" }
                        input type="text" name="code" class="mono code-input" required autofocus
                              placeholder="XXXX-XXXX" maxlength="12" autocomplete="off"
                              autocapitalize="characters" spellcheck="false";
                        span class="hint" {
                            "It is printed where you started setup, and works once. Press Enter \
                             there for a new one."
                        }
                    }
                    div class="form-actions" {
                        button type="submit" class="button primary" { "Continue" }
                    }
                }
            }
        },
    )
}

#[derive(Deserialize)]
struct CodeForm {
    code: String,
}

async fn enter_code(
    State(wizard): Shared,
    Form(form): Form<CodeForm>,
) -> Result<Response, WebError> {
    // Decided before awaiting: the guard may not be held across one.
    let entry = wizard.gate().enter(&form.code, Instant::now());
    let token = match entry {
        Entry::Accepted(token) => token,
        Entry::Wrong => {
            let page = code_page(Some("That code is not right, or it was used already."));
            return Ok((StatusCode::UNAUTHORIZED, page).into_response());
        }
        Entry::Wait => {
            eprintln!("Someone is trying many setup codes; refusing more for now.");
            let page = code_page(Some(
                "Too many wrong codes. Wait a few seconds and try again.",
            ));
            return Ok((StatusCode::TOO_MANY_REQUESTS, page).into_response());
        }
    };
    println!("Browser connected.");
    let inspect = wizard.engine.inspect;
    let host = tokio::task::spawn_blocking(inspect).await?;
    let cfg = config::load_config()?;
    let page = {
        let mut inner = wizard.inner();
        // A second code gets a new browser into the same setup, so what was
        // entered, or is running, stays.
        if inner.host.is_none() {
            inner.draft = Draft::for_host(&host, &cfg);
            inner.host = Some(host);
        }
        current_page(&inner)
    };
    // No `Secure`: this is plain HTTP on localhost, inside the SSH tunnel.
    let cookie = format!("{COOKIE}={token}; Path=/; Max-Age=86400; HttpOnly; SameSite=Strict");
    Ok((
        [(
            header::SET_COOKIE,
            HeaderValue::from_str(&cookie).expect("the token is hex"),
        )],
        Redirect::to(page),
    )
        .into_response())
}

// ----- page frame --------------------------------------------------------

struct Page {
    path: &'static str,
    label: &'static str,
}

const SYSTEM: usize = 0;
const CLOUDFLARE: usize = 1;
const WEBHOOKS: usize = 2;
const ADMIN: usize = 3;
const REGISTRY: usize = 4;
const REVIEW: usize = 5;

const PAGES: [Page; 6] = [
    Page {
        path: "/system",
        label: "Server",
    },
    Page {
        path: "/cloudflare",
        label: "Cloudflare",
    },
    Page {
        path: "/webhooks",
        label: "Webhooks",
    },
    Page {
        path: "/admin",
        label: "Admin UI",
    },
    Page {
        path: "/registry",
        label: "Registry",
    },
    Page {
        path: "/review",
        label: "Review",
    },
];

fn frame(
    wizard: &Wizard,
    inner: &Inner,
    current: usize,
    error: Option<&str>,
    body: Markup,
) -> Markup {
    views::bare(
        PAGES[current].label,
        html! {
            @if wizard.dry_run {
                p class="alert alert-warn" { "Dry run: nothing on this server will be changed." }
            }
            nav class="steps" aria-label="Setup steps" {
                ol {
                    @for (index, page) in PAGES.iter().enumerate() {
                        li {
                            @if index == current {
                                a href=(page.path) aria-current="step" { (page.label) }
                            } @else if index <= inner.draft.reached {
                                a href=(page.path) { (page.label) }
                            } @else {
                                span { (page.label) }
                            }
                        }
                    }
                }
            }
            @if let Some(error) = error { (views::alert("error", error)) }
            (body)
            form method="post" action="/finish" class="quit"
                 data-confirm="Close setup without doing anything? What you entered here is forgotten." {
                button type="submit" class="button small ghost" { "Quit setup" }
            }
        },
    )
}

/// `Continue`, and the way back.
fn form_actions(current: usize) -> Markup {
    html! {
        div class="form-actions" {
            button type="submit" class="button primary" { "Continue" }
            @if current > 0 {
                a class="button" href=(PAGES[current - 1].path) { "Back" }
            }
        }
    }
}

/// A subdomain field with the zone after it.
fn subdomain(name: &str, label: &str, value: &str, zone: &str) -> Markup {
    html! {
        label {
            span { (label) }
            span class="input-row" {
                input type="text" name=(name) value=(value) class="mono" autocapitalize="none"
                      autocomplete="off" spellcheck="false";
                span class="suffix mono" { "." (zone) }
            }
        }
    }
}

/// Fields that only matter while the checkbox above them is ticked; the
/// stylesheet hides them otherwise, so this needs no script.
fn reveal(checkbox: Markup, fields: Markup) -> Markup {
    html! {
        div class="reveal" {
            (checkbox)
            div class="reveal-body" { (fields) }
        }
    }
}

/// Render a page of the form, or send the browser to where setup is once it
/// has gone past them.
fn show(
    wizard: &Wizard,
    page: usize,
    error: Option<&str>,
    body: impl FnOnce(&Inner, &AppConfig) -> Markup,
) -> Result<Response, WebError> {
    let cfg = config::load_config()?;
    let inner = wizard.inner();
    if !matches!(inner.phase, Phase::Editing) || page > inner.draft.reached {
        return Ok(Redirect::to(current_page(&inner)).into_response());
    }
    let markup = frame(wizard, &inner, page, error, body(&inner, &cfg));
    let status = match error {
        Some(_) => StatusCode::UNPROCESSABLE_ENTITY,
        None => StatusCode::OK,
    };
    Ok((status, markup).into_response())
}

/// Apply a submitted page. `apply` stores what was typed even when it then
/// objects, so the page comes back filled in; `None` means it was accepted.
fn submit(
    wizard: &Wizard,
    page: usize,
    apply: impl FnOnce(&mut Draft, &AppConfig) -> Result<()>,
) -> Result<Option<String>, WebError> {
    let cfg = config::load_config()?;
    let mut inner = wizard.inner();
    // A stale tab must not change the answers under a run.
    if !matches!(inner.phase, Phase::Editing) || page > inner.draft.reached {
        return Ok(None);
    }
    match apply(&mut inner.draft, &cfg) {
        Ok(()) => {
            inner.draft.reached = inner.draft.reached.max(page + 1);
            Ok(None)
        }
        Err(error) => Ok(Some(sentence(&error))),
    }
}

/// An error as it reads on a page of its own: capitalised, with a full stop.
fn sentence(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    let mut chars = text.chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    let end = if text.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    format!("{}{}{end}", first.unwrap_or_default(), chars.as_str())
}

fn next_after(page: usize) -> Response {
    Redirect::to(PAGES[page + 1].path).into_response()
}

// ----- 1. server ---------------------------------------------------------

async fn system_page(State(wizard): Shared) -> Result<Response, WebError> {
    render_system(&wizard, None)
}

fn render_system(wizard: &Wizard, error: Option<&str>) -> Result<Response, WebError> {
    show(wizard, SYSTEM, error, |inner, _| {
        let host = inner.host.clone().unwrap_or_default();
        let draft = &inner.draft;
        html! {
            section class="card" {
                h1 { "Server" }
                @if !host.os.is_empty() {
                    (views::field("System", &format!("{} ({})", host.os, host.arch)))
                }
                (views::field("Docker", &match (&host.docker, host.compose) {
                    (Some(version), true) => format!("{version}, with Compose"),
                    (Some(version), false) => format!("{version}, without Compose"),
                    (None, _) => "not installed".to_string(),
                }))
                @if host.reboot_required {
                    p class="hint warn" { "An earlier update is waiting for a reboot." }
                }
                @if !host.supported {
                    p class="alert alert-warn" {
                        "Updates and Docker can only be managed on Debian and Ubuntu. The other \
                         steps work if Docker is already installed."
                    }
                } @else if !host.can_elevate {
                    p class="alert alert-warn" {
                        "This user cannot use sudo, so these will fail. Run setup as root, or \
                         untick them."
                    }
                }
                form method="post" action="/system" class="form" {
                    @if host.supported {
                        (views::checkbox("upgrade_os", draft.upgrade_os, "Install updates now",
                            Some("Upgrades every installed package. This can take a few minutes.")))
                        (views::checkbox("install_docker", draft.install_docker, "Install Docker",
                            Some(if host.docker.is_some() && host.compose {
                                "Already installed; a working install is left alone."
                            } else {
                                "Docker Engine and Compose, from Docker's own packages. The Cloudflare \
                                 Tunnel and the registry run in it."
                            })))
                        (reveal(
                            views::checkbox("auto_updates", draft.auto_updates,
                                "Install security updates automatically",
                                Some(if host.auto_updates {
                                    "Already on. Ticking this replaces its settings: security updates only, and the reboot choice below."
                                } else {
                                    "Every day from now on. Only security fixes, no other upgrades."
                                })),
                            reveal(
                                views::checkbox("reboot", draft.reboot, "Reboot when an update needs it",
                                    Some("Your apps are down for a minute or two when it happens. \
                                          Without this, such updates wait until you reboot.")),
                                html! {
                                    label {
                                        span { "At" }
                                        input type="time" name="reboot_at" value=(draft.reboot_at);
                                        span class="hint" { "Server time." }
                                    }
                                },
                            ),
                        ))
                    }
                    (form_actions(SYSTEM))
                }
            }
        }
    })
}

#[derive(Deserialize)]
struct SystemForm {
    upgrade_os: Option<String>,
    install_docker: Option<String>,
    auto_updates: Option<String>,
    reboot: Option<String>,
    #[serde(default)]
    reboot_at: String,
}

async fn system_save(
    State(wizard): Shared,
    Form(form): Form<SystemForm>,
) -> Result<Response, WebError> {
    let supported = wizard.inner().host.as_ref().is_some_and(|h| h.supported);
    let refused = submit(&wizard, SYSTEM, |draft, _| {
        draft.upgrade_os = supported && form.upgrade_os.is_some();
        draft.install_docker = supported && form.install_docker.is_some();
        draft.auto_updates = supported && form.auto_updates.is_some();
        draft.reboot = form.reboot.is_some();
        draft.reboot_at = form.reboot_at.trim().to_string();
        draft.check_system()
    })?;
    match refused {
        Some(error) => render_system(&wizard, Some(&error)),
        None => Ok(next_after(SYSTEM)),
    }
}

// ----- 2. Cloudflare -----------------------------------------------------

async fn cloudflare_page(State(wizard): Shared) -> Result<Response, WebError> {
    render_cloudflare(&wizard, None)
}

fn saved_token() -> Option<String> {
    vault::get(vault::CLOUDFLARE_API_TOKEN).ok().flatten()
}

fn render_cloudflare(wizard: &Wizard, error: Option<&str>) -> Result<Response, WebError> {
    let has_saved = saved_token().is_some();
    show(wizard, CLOUDFLARE, error, |inner, cfg| {
        let draft = &inner.draft;
        html! {
            section class="card" {
                h1 { "Cloudflare" }
                @if draft.token.is_some() {
                    (zone_form(draft))
                } @else {
                    p {
                        "A Cloudflare Tunnel gives this server public addresses without opening \
                         any ports. You need a domain on Cloudflare."
                    }
                    @if let Some(tunnel) = &cfg.cloudflare_tunnel {
                        p class="alert alert-ok" {
                            "Already connected to " (tunnel.zone_name) ". Skip this step to leave it as it is."
                        }
                    }
                    (token_form())
                    div class="actions" {
                        @if has_saved {
                            form method="post" action="/cloudflare/saved" {
                                button type="submit" class="button" { "Use the saved token" }
                            }
                        }
                        form method="post" action="/cloudflare/skip" {
                            button type="submit" class="button" { "Skip Cloudflare" }
                        }
                        a class="button" href=(PAGES[SYSTEM].path) { "Back" }
                    }
                }
            }
        }
    })
}

fn token_form() -> Markup {
    html! {
        ol class="howto" {
            li {
                "Open "
                a href=(cloudflare::TOKEN_URL) target="_blank" rel="noreferrer" {
                    "API Tokens in the Cloudflare dashboard"
                }
                " and create a custom token."
            }
            li {
                "Give it these permissions:"
                ul {
                    @for permission in cloudflare::TOKEN_PERMISSIONS {
                        li { (permission) }
                    }
                }
            }
            li { "Under Zone Resources, include only the domain you want to use." }
        }
        form method="post" action="/cloudflare/token" class="form" {
            label {
                span { "API token" }
                input type="password" name="token" required autocomplete="off";
                span class="hint" { "Stored encrypted on this server once setup runs." }
            }
            div class="form-actions" {
                button type="submit" class="button primary" { "Check token" }
            }
        }
    }
}

fn zone_form(draft: &Draft) -> Markup {
    let only = draft.zones.len() == 1;
    html! {
        p class="alert alert-ok" { "The token works." }
        form method="post" action="/cloudflare/zone" class="form" {
            fieldset {
                legend { "Domain to use" }
                div class="radio-group" {
                    @for zone in &draft.zones {
                        label class="radio" {
                            input type="radio" name="zone" value=(zone.id) required
                                  checked[only || draft.zone.as_ref() == Some(zone)];
                            span class="radio-text" { (zone.name) }
                        }
                    }
                }
            }
            (form_actions(CLOUDFLARE))
        }
        form method="post" action="/cloudflare/forget" {
            button type="submit" class="button small ghost" { "Use a different token, or skip" }
        }
    }
}

#[derive(Deserialize)]
struct TokenForm {
    token: String,
}

async fn cloudflare_token(
    State(wizard): Shared,
    Form(form): Form<TokenForm>,
) -> Result<Response, WebError> {
    check_token(&wizard, form.token.trim().to_string()).await
}

/// Continue with the token an earlier run stored, without typing it again.
async fn cloudflare_saved(State(wizard): Shared) -> Result<Response, WebError> {
    match saved_token() {
        Some(token) => check_token(&wizard, token).await,
        None => render_cloudflare(
            &wizard,
            Some("The saved token cannot be read; enter it again."),
        ),
    }
}

async fn check_token(wizard: &Wizard, token: String) -> Result<Response, WebError> {
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return render_cloudflare(wizard, Some("Paste the whole token, without spaces."));
    }
    let verify = wizard.engine.verify;
    let zones = {
        let token = token.clone();
        tokio::task::spawn_blocking(move || verify(&token)).await?
    };
    let zones = match zones {
        Ok(zones) if zones.is_empty() => {
            let message =
                "The token works, but it cannot see any active domain. Check its Zone Resources.";
            return render_cloudflare(wizard, Some(message));
        }
        Ok(zones) => zones,
        Err(error) => {
            let message = scrub(&sentence(&error), &[token]);
            return render_cloudflare(wizard, Some(&message));
        }
    };
    {
        // The check took a while: setup may have moved on in another tab.
        let mut inner = wizard.inner();
        if matches!(inner.phase, Phase::Editing) {
            // Names are kept per zone id, so one that is gone is unset.
            let keep = inner.draft.zone.take().filter(|zone| zones.contains(zone));
            inner.draft.zone = keep;
            inner.draft.zones = zones;
            inner.draft.token = Some(token);
        }
    }
    Ok(Redirect::to(PAGES[CLOUDFLARE].path).into_response())
}

#[derive(Deserialize)]
struct ZoneForm {
    #[serde(default)]
    zone: String,
}

async fn cloudflare_zone(
    State(wizard): Shared,
    Form(form): Form<ZoneForm>,
) -> Result<Response, WebError> {
    let refused = submit(&wizard, CLOUDFLARE, |draft, _| {
        let zone = draft.zones.iter().find(|zone| zone.id == form.zone);
        draft.zone = Some(zone.context("pick a domain")?.clone());
        Ok(())
    })?;
    match refused {
        Some(error) => render_cloudflare(&wizard, Some(&error)),
        None => Ok(next_after(CLOUDFLARE)),
    }
}

fn drop_token(draft: &mut Draft) {
    draft.token = None;
    draft.zones.clear();
    draft.zone = None;
}

async fn cloudflare_forget(State(wizard): Shared) -> Result<Response, WebError> {
    {
        let mut inner = wizard.inner();
        if matches!(inner.phase, Phase::Editing) {
            drop_token(&mut inner.draft);
        }
    }
    Ok(Redirect::to(PAGES[CLOUDFLARE].path).into_response())
}

async fn cloudflare_skip(State(wizard): Shared) -> Result<Response, WebError> {
    submit(&wizard, CLOUDFLARE, |draft, _| {
        drop_token(draft);
        // Webhooks have nothing to ask without a domain.
        draft.reached = draft.reached.max(ADMIN);
        Ok(())
    })?;
    Ok(Redirect::to(PAGES[ADMIN].path).into_response())
}

// ----- 3. webhooks -------------------------------------------------------

async fn webhooks_page(State(wizard): Shared) -> Result<Response, WebError> {
    render_webhooks(&wizard, None)
}

fn render_webhooks(wizard: &Wizard, error: Option<&str>) -> Result<Response, WebError> {
    show(wizard, WEBHOOKS, error, |inner, cfg| {
        let draft = &inner.draft;
        html! {
            section class="card" {
                h1 { "Webhooks" }
                p { "GitHub and your CI call this address to start a deploy." }
                form method="post" action="/webhooks" class="form" {
                    @if let Some(zone) = &draft.zone {
                        @if let Some(domain) = &cfg.domain {
                            p class="hint" { "Webhooks currently use " (domain) "." }
                        }
                        (reveal(
                            views::checkbox("hooks", draft.hooks, "Give webhooks a public address", None),
                            subdomain("hooks_name", "Subdomain", &draft.hooks_name, &zone.name),
                        ))
                    } @else {
                        p class="hint" {
                            "This needs a new Cloudflare connection. "
                            a href=(PAGES[CLOUDFLARE].path) { "Go back to set one up" }
                            ", or continue without."
                        }
                    }
                    (form_actions(WEBHOOKS))
                }
            }
        }
    })
}

#[derive(Deserialize)]
struct WebhooksForm {
    hooks: Option<String>,
    hooks_name: Option<String>,
}

async fn webhooks_save(
    State(wizard): Shared,
    Form(form): Form<WebhooksForm>,
) -> Result<Response, WebError> {
    let refused = submit(&wizard, WEBHOOKS, |draft, _| {
        // Absent when the page had no zone to offer the field for.
        if let Some(name) = form.hooks_name {
            draft.hooks = form.hooks.is_some();
            draft.hooks_name = name.trim().to_string();
        }
        draft.hooks_hostname().map(drop)
    })?;
    match refused {
        Some(error) => render_webhooks(&wizard, Some(&error)),
        None => Ok(next_after(WEBHOOKS)),
    }
}

// ----- 4. admin UI -------------------------------------------------------

async fn admin_page(State(wizard): Shared) -> Result<Response, WebError> {
    render_admin(&wizard, None)
}

fn render_admin(wizard: &Wizard, error: Option<&str>) -> Result<Response, WebError> {
    show(wizard, ADMIN, error, |inner, cfg| {
        let draft = &inner.draft;
        let chosen = draft.admin_password.is_some();
        html! {
            section class="card" {
                h1 { "Admin UI" }
                p { "A website for your projects, deploys and logs. It can run commands on this server, so it asks for a password." }
                form method="post" action="/admin" class="form" {
                    (reveal(
                        views::checkbox("admin", draft.admin, "Turn on the admin UI",
                            (!cfg.web.password_hash.is_empty()).then_some(
                                "It already has a password. Tick this to set a new one.")),
                        html! {
                            label {
                                span { "Password" }
                                input type="password" name="password" autocomplete="new-password"
                                      placeholder=[chosen.then_some("chosen; leave blank to keep it")];
                                span class="hint" { "At least 12 characters." }
                            }
                            label {
                                span { "Repeat it" }
                                input type="password" name="repeat" autocomplete="new-password";
                            }
                            @if let Some(zone) = &draft.zone {
                                (reveal(
                                    views::checkbox("public", draft.admin_public, "Give it a public address",
                                        Some("Anyone can then open its sign-in page. Without this, you \
                                              reach it through an SSH tunnel.")),
                                    subdomain("admin_name", "Subdomain", &draft.admin_name, &zone.name),
                                ))
                            } @else {
                                p class="hint" { "Without a new Cloudflare connection you reach it through an SSH tunnel." }
                            }
                        },
                    ))
                    (form_actions(ADMIN))
                }
            }
        }
    })
}

#[derive(Deserialize)]
struct AdminForm {
    admin: Option<String>,
    #[serde(default)]
    password: String,
    #[serde(default)]
    repeat: String,
    public: Option<String>,
    admin_name: Option<String>,
}

async fn admin_save(
    State(wizard): Shared,
    Form(form): Form<AdminForm>,
) -> Result<Response, WebError> {
    // Checked by the real thing, off the runtime because bcrypt is slow. Only
    // whether it is acceptable matters here; the engine hashes it again.
    let acceptable = if form.admin.is_some() && !form.password.is_empty() {
        let password = form.password.clone();
        tokio::task::spawn_blocking(move || hash_password(&password))
            .await?
            .map(drop)
    } else {
        Ok(())
    };
    let refused = submit(&wizard, ADMIN, |draft, _| {
        draft.admin = form.admin.is_some();
        if let Some(name) = form.admin_name {
            draft.admin_public = form.public.is_some();
            draft.admin_name = name.trim().to_string();
        }
        if !draft.admin {
            draft.admin_password = None;
            return Ok(());
        }
        if form.password != form.repeat {
            bail!("the passwords do not match");
        }
        acceptable?;
        if !form.password.is_empty() {
            draft.admin_password = Some(form.password);
        }
        draft.admin_plan().map(drop)
    })?;
    match refused {
        Some(error) => render_admin(&wizard, Some(&error)),
        None => Ok(next_after(ADMIN)),
    }
}

// ----- 5. registry -------------------------------------------------------

async fn registry_page(State(wizard): Shared) -> Result<Response, WebError> {
    render_registry(&wizard, None)
}

fn render_registry(wizard: &Wizard, error: Option<&str>) -> Result<Response, WebError> {
    show(wizard, REGISTRY, error, |inner, cfg| {
        let draft = &inner.draft;
        html! {
            section class="card" {
                h1 { "Image registry" }
                p {
                    "Lets GitHub Actions build your images and push them here, so this server \
                     only has to run them."
                }
                @if let Some(registry) = &cfg.registry {
                    p class="alert alert-ok" {
                        "Already installed at " (registry.address()) ". Leave this off to keep it as it is."
                    }
                }
                form method="post" action="/registry" class="form" {
                    @if let Some(zone) = draft.zone_name(cfg) {
                        (reveal(
                            views::checkbox("registry", draft.registry, "Install the registry", None),
                            html! {
                                (subdomain("registry_name", "Subdomain", &draft.registry_name, zone))
                                label {
                                    span { "Port" }
                                    input type="text" inputmode="numeric" name="registry_port"
                                          class="port" value=(draft.registry_port);
                                    span class="hint" {
                                        "Cloudflare limits the size of uploads, so the registry does \
                                         not go through the tunnel. Open this port in your provider's firewall."
                                    }
                                }
                                label {
                                    span { "Email for certificate notices" span class="optional" { "optional" } }
                                    input type="email" name="registry_email" value=(draft.registry_email)
                                          autocomplete="email";
                                    span class="hint" { "Given to Let's Encrypt, which issues the certificate." }
                                }
                                (views::checkbox("registry_dynamic", draft.registry_dynamic,
                                    "This server's IP address can change",
                                    Some("Checks it every minute and updates the DNS record. You can \
                                          turn it off on a rented server with a fixed address.")))
                            },
                        ))
                    } @else {
                        p class="hint" {
                            "The registry needs a domain on Cloudflare. "
                            a href=(PAGES[CLOUDFLARE].path) { "Go back to connect one" }
                            ", or continue without."
                        }
                    }
                    (form_actions(REGISTRY))
                }
            }
        }
    })
}

#[derive(Deserialize)]
struct RegistryForm {
    registry: Option<String>,
    #[serde(default)]
    registry_name: String,
    #[serde(default)]
    registry_port: String,
    #[serde(default)]
    registry_email: String,
    registry_dynamic: Option<String>,
}

async fn registry_save(
    State(wizard): Shared,
    Form(form): Form<RegistryForm>,
) -> Result<Response, WebError> {
    let refused = submit(&wizard, REGISTRY, |draft, cfg| {
        draft.registry = form.registry.is_some();
        if draft.registry {
            draft.registry_name = form.registry_name.trim().to_string();
            draft.registry_port = form.registry_port.trim().to_string();
            draft.registry_email = form.registry_email.trim().to_string();
            draft.registry_dynamic = form.registry_dynamic.is_some();
        }
        draft.registry_plan(cfg).map(drop)
    })?;
    match refused {
        Some(error) => render_registry(&wizard, Some(&error)),
        None => Ok(next_after(REGISTRY)),
    }
}

// ----- 6. review ---------------------------------------------------------

async fn review_page(State(wizard): Shared) -> Result<Response, WebError> {
    render_review(&wizard, None)
}

fn render_review(wizard: &Wizard, error: Option<&str>) -> Result<Response, WebError> {
    let engine = wizard.engine;
    show(wizard, REVIEW, error, |inner, cfg| {
        // An earlier page can have been changed since this one was reached,
        // so the whole plan is checked again here.
        let plan = inner
            .draft
            .plan(cfg)
            .and_then(|plan| (engine.validate)(&plan).map(|()| plan));
        html! {
            section class="card" {
                h1 { "Review" }
                @match plan {
                    Err(problem) => {
                        (views::alert("error", &scrub(&sentence(&problem), &inner.draft.secrets())))
                        p { "Go back to the step it is about and change it." }
                    }
                    Ok(plan) => {
                        @let steps = (engine.steps)(&plan);
                        @if steps.is_empty() {
                            p { "Nothing is selected, so there is nothing to do." }
                        } @else {
                            p { "Setup will do this, in order:" }
                            ol class="plan" {
                                @for step in &steps {
                                    li {
                                        strong { (step.label()) }
                                        @if let Some(detail) = step_detail(*step, &plan) {
                                            span class="hint" { (detail) }
                                        }
                                    }
                                }
                            }
                            @if wizard.dry_run {
                                p class="hint" { "This is a dry run, so it stops here." }
                            } @else {
                                form method="post" action="/run" {
                                    div class="form-actions" {
                                        button type="submit" class="button primary" { "Start setup" }
                                        a class="button" href=(PAGES[REGISTRY].path) { "Back" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    })
}

/// The choices behind a step. Never the token or the password.
fn step_detail(step: StepId, plan: &Plan) -> Option<String> {
    let cloudflare = plan.cloudflare.as_ref();
    match step {
        StepId::UpgradeOs | StepId::Docker => None,
        StepId::AutoUpdates => Some(match &plan.reboot_at {
            Some(at) => format!("Reboots at {at} when an update needs it."),
            None => "Never reboots by itself.".to_string(),
        }),
        StepId::Cloudflare => cloudflare.map(|c| c.zone.name.clone()),
        StepId::HooksRoute => cloudflare.and_then(|c| c.hooks_hostname.clone()),
        StepId::Admin => plan.admin.as_ref().map(|admin| match &admin.hostname {
            Some(hostname) => format!("https://{hostname}, with the password you chose."),
            None => "Only on this server, with the password you chose.".to_string(),
        }),
        StepId::Registry => plan.registry.as_ref().map(|registry| {
            format!(
                "{}:{}{}",
                registry.hostname,
                registry.port,
                if registry.dynamic_dns {
                    ", following this server's IP address"
                } else {
                    ""
                }
            )
        }),
    }
}

// ----- running -----------------------------------------------------------

/// Start the plan, or try a failed one again. Whoever presses the button twice
/// ends up watching the one run.
async fn run_start(State(wizard): Shared) -> Result<Response, WebError> {
    let cfg = config::load_config()?;
    let (plan, secrets) = {
        let mut inner = wizard.inner();
        let may_start = match &inner.phase {
            Phase::Editing => inner.draft.reached >= REVIEW,
            Phase::Running(_) => false,
            Phase::Finished(_, outcome) => !outcome.ok,
        };
        if !may_start || wizard.dry_run {
            return Ok(Redirect::to(current_page(&inner)).into_response());
        }
        let plan = inner
            .draft
            .plan(&cfg)
            .and_then(|plan| (wizard.engine.validate)(&plan).map(|()| plan));
        let steps = plan
            .as_ref()
            .map(|plan| (wizard.engine.steps)(plan))
            .unwrap_or_default();
        match plan {
            Ok(plan) if !steps.is_empty() => {
                inner.phase = Phase::Running(Progress::new(steps));
                (plan, inner.draft.secrets())
            }
            // The review page explains what is wrong.
            _ => {
                inner.phase = Phase::Editing;
                return Ok(Redirect::to(PAGES[REVIEW].path).into_response());
            }
        }
    };

    // Detached from this request, so closing the tab does not stop it.
    let execute = wizard.engine.execute;
    let worker = tokio::task::spawn_blocking({
        let wizard = wizard.clone();
        move || {
            execute(plan, &|event| {
                if let Phase::Running(progress) = &mut wizard.inner().phase {
                    progress.record(event, &secrets);
                }
            })
        }
    });
    tokio::spawn(async move {
        let outcome = worker.await;
        let mut inner = wizard.inner();
        let phase = std::mem::replace(&mut inner.phase, Phase::Editing);
        let Phase::Running(mut progress) = phase else {
            inner.phase = phase;
            return;
        };
        let outcome = outcome.unwrap_or_else(|_| {
            progress.error = Some("Setup stopped unexpectedly. The terminal may say why.".into());
            Outcome::default()
        });
        if outcome.ok {
            // Nothing needs the token or the password any more.
            inner.draft = Draft::default();
        } else if progress.error.is_none() {
            progress.error = Some("Setup did not finish.".into());
        }
        println!(
            "{}",
            if outcome.ok {
                "Setup finished."
            } else {
                "Setup failed; the browser says why."
            }
        );
        inner.phase = Phase::Finished(progress, outcome);
    });
    Ok(Redirect::to("/run").into_response())
}

async fn run_page(State(wizard): Shared) -> Response {
    let inner = wizard.inner();
    let (progress, failed) = match &inner.phase {
        Phase::Running(progress) => (progress, false),
        Phase::Finished(progress, outcome) if !outcome.ok => (progress, true),
        _ => return Redirect::to(current_page(&inner)).into_response(),
    };
    let version = env!("CARGO_PKG_VERSION");
    views::bare(
        if failed { "Setup failed" } else { "Setting up" },
        html! {
            section class="card" {
                h1 { @if failed { "Setup stopped" } @else { "Setting up" } }
                @if failed {
                    (views::alert("error", progress.error.as_deref().unwrap_or("Setup did not finish.")))
                    p {
                        "Steps that are done stay done. Trying again goes through them from the \
                         top, which is safe."
                    }
                    div class="actions" {
                        form method="post" action="/run" {
                            button type="submit" class="button primary" { "Try again" }
                        }
                        form method="post" action="/run/edit" {
                            button type="submit" class="button" { "Change settings" }
                        }
                        form method="post" action="/finish"
                             data-confirm="Close setup? It is not finished; you can start it again with 'webhookr init'." {
                            button type="submit" class="button ghost" { "Quit setup" }
                        }
                    }
                } @else {
                    p { "You can close this page or lose the connection; setup carries on." }
                    // Shown by ui.js while the poll below cannot get through.
                    p class="alert alert-warn" role="status" data-offline hidden {
                        "The connection to the server is gone. Setup is still running there. \
                         Start the ssh command again and this page catches up."
                    }
                }
                label class="log-toggle" {
                    input type="checkbox" id="autoscroll" checked;
                    "Follow the log"
                }
                (progress_pane(progress, !failed))
            }
            script src={ "/static/log.js?v=" (version) } defer {}
        },
    )
    .into_response()
}

/// Steps and log. Named `log-pane` for log.js, which keeps the log scrolled to
/// the end across swaps.
fn progress_pane(progress: &Progress, live: bool) -> Markup {
    html! {
        div id="log-pane"
            hx-get=[live.then_some("/f/progress")]
            hx-trigger=[live.then_some("every 1s")]
            hx-swap=[live.then_some("outerHTML")] {
            ol class="progress" {
                @for (step, state) in &progress.steps {
                    @let (class, text) = match state {
                        StepState::Waiting => ("none", "waiting"),
                        StepState::Running => ("run", "running"),
                        StepState::Done => ("ok", "done"),
                        StepState::Failed => ("fail", "failed"),
                    };
                    li {
                        span class={ "badge badge-" (class) } { (text) }
                        span { (step.label()) }
                    }
                }
            }
            pre class="log" tabindex="0" aria-label="Log" {
                @for line in &progress.log { (line) "\n" }
            }
        }
    }
}

async fn progress_fragment(State(wizard): Shared) -> Response {
    let inner = wizard.inner();
    match &inner.phase {
        Phase::Running(progress) => progress_pane(progress, true).into_response(),
        _ => [("hx-redirect", current_page(&inner))].into_response(),
    }
}

/// Back to the form after a failure.
async fn run_edit(State(wizard): Shared) -> Result<Response, WebError> {
    let inspect = wizard.engine.inspect;
    // The failed run may well have installed Docker before it stopped.
    let host = tokio::task::spawn_blocking(inspect).await?;
    let mut inner = wizard.inner();
    if matches!(&inner.phase, Phase::Finished(_, outcome) if !outcome.ok) {
        inner.host = Some(host);
        inner.phase = Phase::Editing;
    }
    Ok(Redirect::to(current_page(&inner)).into_response())
}

// ----- result ------------------------------------------------------------

/// Stays available until setup is closed: the password on it exists nowhere
/// else, so a reload must not lose it.
async fn result_page(State(wizard): Shared) -> Result<Response, WebError> {
    let cfg = config::load_config()?;
    let inner = wizard.inner();
    let outcome = match &inner.phase {
        Phase::Finished(_, outcome) if outcome.ok => outcome,
        _ => return Ok(Redirect::to(current_page(&inner)).into_response()),
    };
    let link = |host: &str| config::domain_base_url(host);
    Ok(views::bare(
        "Setup finished",
        html! {
            section class="card" {
                h1 { "This server is ready" }
                @if let Some(url) = cfg.domain.as_deref().and_then(link) {
                    (views::code_field("Webhooks", &url))
                }
                @if cfg.web.enabled {
                    @if let Some(url) = cfg.web.hostname.as_deref().and_then(link) {
                        div class="field" {
                            span class="field-label" { "Admin UI" }
                            a class="field-value" href=(url) target="_blank" rel="noreferrer" { (url) }
                        }
                    } @else {
                        (views::code_field("Admin UI", &format!("http://{}", cfg.web.listen_addr)))
                    }
                }
            }
            @if let Some(credentials) = &outcome.registry_credentials {
                (credentials_card(credentials))
            }
            @if !outcome.notes.is_empty() {
                section class="card" {
                    h2 { "Still to do" }
                    ul { @for note in &outcome.notes { li { (note) } } }
                }
            }
            form method="post" action="/finish"
                 data-confirm=[outcome.registry_credentials.as_ref().map(|_|
                     "Did you save the registry password? It cannot be shown again.")] {
                button type="submit" class="button primary" { "Finish" }
            }
        },
    )
    .into_response())
}

/// Close the wizard, whatever it was doing except running.
async fn finish(State(wizard): Shared) -> Response {
    {
        let mut inner = wizard.inner();
        if matches!(inner.phase, Phase::Running(_)) {
            return Redirect::to("/run").into_response();
        }
        inner.draft = Draft::default();
        inner.phase = Phase::Editing;
    }
    wizard.gate().session = None;
    // `notify_one` keeps the permit, so the server stops after this response
    // even if it is not waiting at this very moment.
    wizard.closed.notify_one();
    views::bare(
        "Setup closed",
        html! {
            section class="card" {
                h1 { "Setup is closed" }
                p { "You can close this page and the ssh tunnel." }
                p class="hint" {
                    "To change something later, run "
                    code class="mono" { "webhookr init" }
                    " again."
                }
            }
        },
    )
    .into_response()
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::registry::Credentials;
    use crate::web::testing::{send, Env, Reply};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const TOKEN: &str = "cf-token-zqx";
    const PASSWORD: &str = "admin-password-zqx";

    static RUNS: AtomicUsize = AtomicUsize::new(0);
    static HOLD: AtomicBool = AtomicBool::new(false);
    static FAIL: AtomicBool = AtomicBool::new(false);

    /// An engine that does nothing to the machine. `HOLD` keeps a run going
    /// until it is cleared; `FAIL` makes the Docker step fail.
    const FAKE: Engine = Engine {
        inspect: || HostInfo {
            os: "Ubuntu 24.04 LTS".into(),
            arch: "x86_64".into(),
            supported: true,
            can_elevate: true,
            ..Default::default()
        },
        verify: |token| {
            if token != TOKEN {
                bail!("Cloudflare rejected the token {token}");
            }
            Ok(["example.com", "example.org"]
                .map(|name| Zone {
                    id: format!("id-{name}"),
                    name: name.into(),
                    account_id: "account".into(),
                })
                .to_vec())
        },
        validate: |_| Ok(()),
        steps: |plan| {
            let mut steps = Vec::new();
            if plan.upgrade_os {
                steps.push(StepId::UpgradeOs);
            }
            if plan.install_docker {
                steps.push(StepId::Docker);
            }
            if let Some(cloudflare) = &plan.cloudflare {
                steps.push(StepId::Cloudflare);
                if cloudflare.hooks_hostname.is_some() {
                    steps.push(StepId::HooksRoute);
                }
            }
            if plan.admin.is_some() {
                steps.push(StepId::Admin);
            }
            if plan.registry.is_some() {
                steps.push(StepId::Registry);
            }
            steps
        },
        execute: |plan, emit| {
            RUNS.fetch_add(1, Ordering::SeqCst);
            for step in (FAKE.steps)(&plan) {
                emit(Event::Started(step));
                // Careless on purpose, to prove the page scrubs it.
                emit(Event::Log(step, format!("using {TOKEN} and {PASSWORD}")));
                while HOLD.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                // The demo below runs slowly enough to watch.
                if std::env::var_os("WEBHOOKR_WIZARD_DEMO").is_some() {
                    for line in 1..=20 {
                        emit(Event::Log(step, format!("line {line} of {}", step.label())));
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                if step == StepId::Docker && FAIL.swap(false, Ordering::SeqCst) {
                    emit(Event::Failed(
                        step,
                        "the package mirror did not answer".into(),
                    ));
                    return Outcome::default();
                }
                emit(Event::Finished(step));
            }
            Outcome {
                ok: true,
                registry_credentials: plan.registry.map(|_| Credentials {
                    username: "ci".into(),
                    password: "one-time-password".into(),
                }),
                notes: vec!["Open port 5443 in your provider's firewall.".into()],
            }
        },
    };

    fn wizard(dry_run: bool) -> (Arc<Wizard>, Router) {
        let wizard = Arc::new(Wizard::new(dry_run, FAKE));
        (wizard.clone(), router(wizard))
    }

    async fn enter(wizard: &Wizard, app: &Router) -> String {
        let code = wizard.gate().code.clone().unwrap();
        // Typed the way it is printed, in the wrong case, still counts.
        let form = format!("code=+{}", display_code(&code).to_lowercase());
        let reply = send(app, "POST", "/code", &[], &form).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        assert_eq!(reply.location(), "/system");
        let cookie = reply.headers[header::SET_COOKIE].to_str().unwrap();
        assert!(
            cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"),
            "{cookie}"
        );
        reply.cookies()
    }

    async fn post(app: &Router, cookie: &str, path: &str, form: &str) -> Reply {
        send(app, "POST", path, &[("cookie", cookie)], form).await
    }

    async fn get(app: &Router, cookie: &str, path: &str) -> Reply {
        send(app, "GET", path, &[("cookie", cookie)], "").await
    }

    async fn fill_in(app: &Router, cookie: &str) {
        for (path, form, next) in [
            ("/system", "upgrade_os=1&install_docker=1", "/cloudflare"),
            ("/cloudflare/token", "token=cf-token-zqx", "/cloudflare"),
            ("/cloudflare/zone", "zone=id-example.com", "/webhooks"),
            ("/webhooks", "hooks=1&hooks_name=hooks", "/admin"),
            (
                "/admin",
                "admin=1&password=admin-password-zqx&repeat=admin-password-zqx&public=1&admin_name=deploy",
                "/registry",
            ),
            (
                "/registry",
                "registry=1&registry_name=registry&registry_port=5443&registry_email=",
                "/review",
            ),
        ] {
            let reply = post(app, cookie, path, form).await;
            assert_eq!(reply.location(), next, "{path}: {}", reply.body);
        }
    }

    async fn wait_until(app: &Router, cookie: &str, page: &str) {
        for _ in 0..500 {
            let reply = get(app, cookie, "/f/progress").await;
            if reply
                .headers
                .get("hx-redirect")
                .is_some_and(|to| to == page)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("setup never got to {page}");
    }

    #[tokio::test]
    async fn nothing_shows_before_the_code() {
        let _env = Env::new("gate");
        let (wizard, app) = wizard(false);
        let mut paths = vec![
            "/f/progress",
            "/result",
            "/run",
            "/finish",
            "/cloudflare/token",
            "/x",
        ];
        paths.extend(PAGES.iter().map(|page| page.path));
        for path in paths {
            for method in ["GET", "POST"] {
                let reply = send(&app, method, path, &[], "").await;
                assert_eq!(reply.location(), "/", "{method} {path}");
                assert!(reply.body.is_empty());
            }
        }
        let front = send(&app, "GET", "/", &[], "").await;
        assert!(front.body.contains("Code from the terminal"));
        assert!(
            !front.body.contains("Ubuntu"),
            "nor anything about the server"
        );

        let reply = post(&app, "", "/code", "code=WRONGONE").await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

        // Works once: the same code does not let a second browser in.
        let code = wizard.gate().code.clone().unwrap();
        let cookie = enter(&wizard, &app).await;
        assert_eq!(get(&app, &cookie, "/system").await.status, StatusCode::OK);
        let reply = post(&app, "", "/code", &format!("code={code}")).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

        // A new code moves the session, and the setup, to the new browser.
        wizard.gate().code = Some(new_code());
        let second = enter(&wizard, &app).await;
        assert_eq!(get(&app, &second, "/system").await.status, StatusCode::OK);
        assert_eq!(get(&app, &cookie, "/system").await.location(), "/");
    }

    #[test]
    fn guesses_run_out_and_come_back() {
        let start = Instant::now();
        let mut gate = Gate::new(start);
        for _ in 0..GUESSES {
            assert!(matches!(gate.enter("nope", start), Entry::Wrong));
        }
        let code = gate.code.clone().unwrap();
        assert!(
            matches!(gate.enter(&code, start), Entry::Wait),
            "not even checked"
        );
        let later = start + GUESS_REFILL;
        assert!(matches!(gate.enter(&code, later), Entry::Accepted(_)));
        assert!(
            matches!(gate.enter("", later + GUESS_REFILL), Entry::Wrong),
            "no code left"
        );
    }

    #[tokio::test]
    async fn only_local_names_and_own_pages_are_served() {
        let _env = Env::new("host");
        let (wizard, app) = wizard(false);
        let cookie = enter(&wizard, &app).await;
        for host in [
            "evil.example",
            "evil.example:29992",
            "localhost.evil.example",
            "127.0.0.1.evil",
            "10.0.0.1:29992",
            "user@localhost",
        ] {
            for path in ["/", "/system", "/static/app.css"] {
                let headers = [("host", host), ("cookie", cookie.as_str())];
                let reply = send(&app, "GET", path, &headers, "").await;
                assert_eq!(
                    reply.status,
                    StatusCode::MISDIRECTED_REQUEST,
                    "{host} {path}"
                );
            }
        }
        for host in [
            "localhost:29992",
            "LOCALHOST:8080",
            "127.0.0.1:29992",
            "[::1]:29992",
            "localhost",
        ] {
            let reply = send(&app, "GET", "/", &[("host", host)], "").await;
            assert_eq!(reply.status, StatusCode::OK, "{host}");
        }
        for site in ["cross-site", "same-site", ""] {
            let headers = [("sec-fetch-site", site), ("cookie", cookie.as_str())];
            for path in ["/code", "/system", "/run", "/finish"] {
                let reply = send(&app, "POST", path, &headers, "").await;
                assert_eq!(reply.status, StatusCode::FORBIDDEN, "{site:?} {path}");
            }
        }
    }

    /// One test, because the fake engine's switches are shared.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_whole_setup_with_a_failure_a_reload_and_a_double_click() {
        let _env = Env::new("whole");
        let (wizard, app) = wizard(false);
        let cookie = enter(&wizard, &app).await;

        // Pages ahead of the current one are not there yet.
        assert_eq!(get(&app, &cookie, "/review").await.location(), "/system");
        assert_eq!(post(&app, &cookie, "/run", "").await.location(), "/system");

        let reply = post(
            &app,
            &cookie,
            "/system",
            "auto_updates=1&reboot=1&reboot_at=25%3A00",
        )
        .await;
        assert!(reply.body.contains("HH:MM"), "{}", reply.body);
        post(&app, &cookie, "/system", "").await;
        let reply = post(&app, &cookie, "/cloudflare/token", "token=bad-token").await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            !reply.body.contains("bad-token"),
            "not even in an error: {}",
            reply.body
        );

        fill_in(&app, &cookie).await;
        for page in PAGES.iter().map(|page| page.path) {
            let body = get(&app, &cookie, page).await.body;
            assert!(
                !body.contains(TOKEN) && !body.contains(PASSWORD),
                "{page}: {body}"
            );
        }
        let review = get(&app, &cookie, "/review").await.body;
        for expected in [
            "example.com",
            "hooks.example.com",
            "deploy.example.com",
            "registry.example.com:5443",
        ] {
            assert!(review.contains(expected), "{expected}: {review}");
        }

        // Two clicks and an impatient reload: one run.
        FAIL.store(true, Ordering::SeqCst);
        HOLD.store(true, Ordering::SeqCst);
        for _ in 0..3 {
            assert_eq!(post(&app, &cookie, "/run", "").await.location(), "/run");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(RUNS.load(Ordering::SeqCst), 1);
        assert_eq!(
            get(&app, &cookie, "/").await.location(),
            "/run",
            "a reload finds it again"
        );
        let running = get(&app, &cookie, "/run").await.body;
        assert!(running.contains("[hidden]"), "{running}");
        assert!(!running.contains(TOKEN) && !running.contains(PASSWORD));
        // Nothing can change or end it from another tab.
        assert_eq!(
            post(&app, &cookie, "/system", "").await.location(),
            "/cloudflare"
        );
        assert_eq!(get(&app, &cookie, "/cloudflare").await.location(), "/run");
        assert_eq!(post(&app, &cookie, "/finish", "").await.location(), "/run");
        HOLD.store(false, Ordering::SeqCst);

        wait_until(&app, &cookie, "/run").await;
        let failed = get(&app, &cookie, "/run").await.body;
        assert!(
            failed.contains("package mirror") && failed.contains("Try again"),
            "{failed}"
        );

        // Back to change something: the answers are still there.
        assert_eq!(
            post(&app, &cookie, "/run/edit", "").await.location(),
            "/review"
        );
        assert_eq!(post(&app, &cookie, "/run", "").await.location(), "/run");
        wait_until(&app, &cookie, "/result").await;
        assert_eq!(RUNS.load(Ordering::SeqCst), 2);

        for _ in 0..2 {
            let result = get(&app, &cookie, "/result").await.body;
            assert!(
                result.contains("one-time-password"),
                "a reload keeps it: {result}"
            );
            assert!(result.contains("Open port 5443"));
        }
        assert_eq!(post(&app, &cookie, "/run", "").await.location(), "/result");
        assert_eq!(
            RUNS.load(Ordering::SeqCst),
            2,
            "never again after a success"
        );
        assert!(wizard.inner().draft.token.is_none(), "the token is dropped");

        let bye = post(&app, &cookie, "/finish", "").await;
        assert!(bye.body.contains("Setup is closed"));
        assert!(!bye.body.contains("one-time-password"));
        assert_eq!(
            get(&app, &cookie, "/result").await.location(),
            "/",
            "and it is over"
        );
        tokio::time::timeout(Duration::from_secs(1), wizard.closed.notified())
            .await
            .expect("the server is told to stop");

        // Same switches, so in the same test: a dry run never runs.
        let (wizard, app) = super::tests::wizard(true);
        let cookie = enter(&wizard, &app).await;
        fill_in(&app, &cookie).await;
        assert!(!get(&app, &cookie, "/review")
            .await
            .body
            .contains("Start setup"));
        assert_eq!(post(&app, &cookie, "/run", "").await.location(), "/review");
        assert_eq!(RUNS.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn optional_parts_can_be_skipped_and_mistakes_are_caught() {
        let _env = Env::new("skip");
        let (wizard, app) = wizard(false);
        let cookie = enter(&wizard, &app).await;
        post(&app, &cookie, "/system", "").await;
        assert_eq!(
            post(&app, &cookie, "/cloudflare/skip", "").await.location(),
            "/admin"
        );
        let reply = post(&app, &cookie, "/admin", "admin=1").await;
        assert!(
            reply.body.contains("Choose an admin password."),
            "{}",
            reply.body
        );
        let reply = post(
            &app,
            &cookie,
            "/admin",
            "admin=1&password=short&repeat=short",
        )
        .await;
        assert!(reply.body.contains("at least 12"), "{}", reply.body);
        assert_eq!(
            post(&app, &cookie, "/admin", "").await.location(),
            "/registry"
        );
        assert_eq!(
            post(&app, &cookie, "/registry", "").await.location(),
            "/review"
        );
        assert!(get(&app, &cookie, "/review")
            .await
            .body
            .contains("nothing to do"));

        // Connecting after all, then leaving before picking a domain, must not
        // quietly drop Cloudflare from the plan.
        post(&app, &cookie, "/cloudflare/token", "token=cf-token-zqx").await;
        assert!(get(&app, &cookie, "/review")
            .await
            .body
            .contains("Pick a domain"));
        post(&app, &cookie, "/cloudflare/zone", "zone=id-example.org").await;

        let form = "registry=1&registry_name=hooks&registry_port=5443";
        let reply = post(&app, &cookie, "/registry", form).await;
        assert!(
            reply.body.contains("subdomain of its own"),
            "{}",
            reply.body
        );
        let reply = post(
            &app,
            &cookie,
            "/registry",
            "registry=1&registry_name=r&registry_port=443",
        )
        .await;
        assert!(reply.body.contains("stay free"), "{}", reply.body);
        assert!(
            reply.body.contains(r#"value="443""#),
            "what was typed is kept"
        );
        assert!(reply.body.contains(".example.org"));
    }

    #[test]
    fn the_ssh_command_matches_how_the_operator_got_here() {
        let command = |connection| ssh_command(29992, "deploy", ssh_target(connection));
        assert_eq!(
            command("198.51.100.4 50000 203.0.113.7 22"),
            "ssh -L 29992:127.0.0.1:29992 deploy@203.0.113.7"
        );
        assert_eq!(
            command("198.51.100.4 50000 203.0.113.7 2222"),
            "ssh -p 2222 -L 29992:127.0.0.1:29992 deploy@203.0.113.7"
        );
        // Both ends on one private network: that address is the right one.
        assert!(command("192.168.1.5 50000 192.168.1.9 22").ends_with("deploy@192.168.1.9"));
        // From outside to a server that only knows its private address.
        assert!(ssh_target("198.51.100.4 50000 10.0.0.9 22").is_none());
        assert!(ssh_target("").is_none());
        assert_eq!(
            ssh_command(1, "x; rm -rf /", None),
            "ssh -L 1:127.0.0.1:1 YOUR-SERVER"
        );
    }

    #[test]
    fn codes_are_unambiguous_and_differ() {
        let (a, b) = (new_code(), new_code());
        assert_ne!(a, b);
        assert_eq!(a.len(), CODE_LEN);
        assert!(!a.contains(['0', 'O', '1', 'I', 'L']));
        assert_eq!(display_code("ABCDEFGH"), "ABCD-EFGH");
    }

    /// The wizard on a real port with the fake engine, to look at in a browser:
    /// `WEBHOOKR_WIZARD_DEMO=29992 cargo test wizard_demo -- --ignored --nocapture`.
    /// Its config lives in a temporary directory and goes away with it.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "serves until setup is finished"]
    async fn wizard_demo() {
        let _env = Env::new("demo");
        let port = std::env::var("WEBHOOKR_WIZARD_DEMO")
            .unwrap()
            .parse()
            .unwrap();
        FAIL.store(true, Ordering::SeqCst);
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let (wizard, _) = wizard(false);
        print_welcome(&wizard, port, &tunnel_command(port).await);
        run(listener, wizard).await.unwrap();
    }
}
