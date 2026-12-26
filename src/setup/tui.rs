//! Terminal wizard for `webhookr init`.
//!
//! A few pages of questions, a review, then the run itself. Nothing is changed
//! before the review is accepted. Anything that can take time (checking a
//! token, running the plan) happens on its own thread and reports back over a
//! channel, so the screen always draws and answers keys.

use std::collections::VecDeque;
use std::io::{self, Stdout};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::cursor::Show;
use crossterm::event::{self, Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use super::{
    check_hostname, check_password, check_time, AdminPlan, CloudflarePlan, Event, Outcome, Plan,
    StepId, MIN_PASSWORD_CHARS, WEB_PORT,
};
use crate::cloudflare::{self, Zone};
use crate::config::{self, AppConfig};
use crate::host::HostInfo;
use crate::registry::InstallOptions;
use crate::tui::render::{
    accent, bold, clip, dim, field, input_spans, key_hints, pane, popup, render_choices,
    render_error, screen_rows, wrap_rows, ACCENT, BAD, GOOD, RUNNING, SPINNER,
};
use crate::tui::{edit_input, Input};
use crate::{util, vault};

/// Where Cloudflare API tokens are created.
const TOKEN_URL: &str = "https://dash.cloudflare.com/profile/api-tokens";
/// What the token must be allowed to do, as the dashboard words it.
const TOKEN_PERMISSIONS: [&str; 3] = [
    "Account > Cloudflare Tunnel > Edit",
    "Zone > DNS > Edit",
    "Zone > Zone > Read",
];

/// Progress lines kept for display.
const LOG_LINES: usize = 1000;

pub enum Start {
    /// Ask whether to go on in the browser (on this port) or here.
    Chooser {
        port: u16,
    },
    Questions,
}

/// How the wizard ended.
pub enum Exit {
    /// The operator prefers browser setup.
    Browser,
    /// What would have run.
    DryRun(Plan),
    Finished(Outcome),
    /// Left while the plan was still running.
    Interrupted,
    Cancelled,
}

/// Run the wizard. Blocks until it ends; call it off the async runtime.
pub fn run(host: HostInfo, start: Start, dry_run: bool) -> Result<Exit> {
    let mut wizard = Wizard::new(
        host,
        config::load_config()?,
        start,
        dry_run,
        Backend::real(),
    );
    wizard.saved = saved_connection(&wizard.config);

    let _screen = Screen::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    event_loop(&mut terminal, &mut wizard)
}

/// The connection an earlier run made, so running setup again does not ask for
/// a token that is already stored.
fn saved_connection(config: &AppConfig) -> Option<Connection> {
    let tunnel = config.cloudflare_tunnel.as_ref()?;
    let token = vault::get(vault::CLOUDFLARE_API_TOKEN).ok()??;
    Some(Connection {
        token,
        zone: Zone {
            id: tunnel.zone_id.clone(),
            name: tunnel.zone_name.clone(),
            account_id: tunnel.account_id.clone(),
        },
    })
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    wizard: &mut Wizard,
) -> Result<Exit> {
    loop {
        wizard.tick();
        terminal.draw(|f| wizard.render(f))?;
        if !event::poll(Duration::from_millis(120))? {
            continue;
        }
        // Take everything that is waiting before drawing again: a pasted token
        // arrives as one key event per character.
        loop {
            if let TermEvent::Key(key) = event::read()? {
                if let Some(exit) = wizard.on_key(key) {
                    return Ok(exit);
                }
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// The alternate screen, left again on drop and before a panic is reported.
struct Screen;

impl Screen {
    fn enter() -> Result<Self> {
        let ui = std::thread::current().id();
        let previous: PanicHook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // The setup thread turns its panics into a failed step. Printing
            // them here would only scramble a screen that is still in use.
            if std::thread::current().id() == ui {
                Self::leave();
                previous(info);
            }
        }));
        enable_raw_mode()?;
        let screen = Self;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(screen)
    }

    fn leave() {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        Self::leave();
        // Hooks cannot be changed while panicking.
        if !std::thread::panicking() {
            let _ = std::panic::take_hook();
        }
    }
}

// ----- state ----------------------------------------------------------------

/// The slow calls, replaceable in tests.
#[derive(Clone, Copy)]
struct Backend {
    verify: fn(&str) -> Result<Vec<Zone>>,
    execute: fn(Plan, &(dyn Fn(Event) + Send + Sync)) -> Outcome,
}

impl Backend {
    fn real() -> Self {
        Self {
            verify: cloudflare::verify_token,
            execute: super::execute,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Page {
    Chooser,
    System,
    Token,
    Zone,
    Hooks,
    Admin,
    Registry,
    Review,
    Running,
    Result,
}

/// The pages counted in "Step 2 of 6". Picking a zone is part of the token.
const COUNTED: [Page; 6] = [
    Page::System,
    Page::Token,
    Page::Hooks,
    Page::Admin,
    Page::Registry,
    Page::Review,
];

/// One answer on a page.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Item {
    Upgrade,
    Docker,
    AutoUpdates,
    Reboot,
    RebootAt,
    Token,
    Hooks,
    Password,
    Repeat,
    AdminHost,
    Registry,
    RegistryHost,
    RegistryPort,
    Email,
    DynamicDns,
}

#[derive(Clone)]
struct Connection {
    token: String,
    zone: Zone,
}

struct Wizard {
    host: HostInfo,
    config: AppConfig,
    backend: Backend,
    dry_run: bool,
    web_port: u16,
    /// Where Esc on the first page of questions goes.
    has_chooser: bool,

    page: Page,
    /// Highlighted row: a field, a choice, or a zone.
    focus: usize,
    error: Option<String>,
    ticks: usize,

    upgrade: bool,
    docker: bool,
    auto_updates: bool,
    reboot: bool,
    reboot_at: Input,

    token: Input,
    /// Token being checked; its result arrives here.
    checking: Option<Receiver<Result<Vec<Zone>>>>,
    /// Zones of the last token that checked out, and that token.
    zones: Vec<Zone>,
    checked: String,
    saved: Option<Connection>,
    connection: Option<Connection>,

    hooks: Input,
    password: Input,
    repeat: Input,
    admin_host: Input,
    registry: bool,
    registry_host: Input,
    registry_port: Input,
    email: Input,
    dynamic_dns: bool,

    run: Option<Run>,
    /// Asking whether to leave although something would be lost.
    leaving: bool,
    /// First visible row of the notes on the result page.
    scroll: usize,
    max_scroll: usize,
}

/// A plan being carried out, or its result.
struct Run {
    events: Receiver<Event>,
    steps: Vec<(StepId, State)>,
    log: VecDeque<String>,
    step_started: Instant,
    outcome: Option<Outcome>,
}

#[derive(Debug, Clone, PartialEq)]
enum State {
    Waiting,
    Running,
    Done,
    Failed(String),
}

impl Wizard {
    fn new(
        host: HostInfo,
        config: AppConfig,
        start: Start,
        dry_run: bool,
        backend: Backend,
    ) -> Self {
        let (page, has_chooser, web_port) = match start {
            Start::Chooser { port } => (Page::Chooser, true, port),
            Start::Questions => (Page::System, false, WEB_PORT),
        };
        let docker_ready = host.docker.is_some() && host.compose;
        Self {
            page,
            has_chooser,
            web_port,
            dry_run,
            backend,
            focus: 0,
            error: None,
            ticks: 0,
            upgrade: host.supported,
            docker: host.supported && !docker_ready,
            auto_updates: host.supported && !host.auto_updates,
            reboot: false,
            reboot_at: Input::new("04:00"),
            token: Input::new(""),
            checking: None,
            zones: Vec::new(),
            checked: String::new(),
            saved: None,
            connection: None,
            hooks: Input::new(""),
            password: Input::new(""),
            repeat: Input::new(""),
            admin_host: Input::new(config.web.hostname.as_deref().unwrap_or("")),
            registry: false,
            registry_host: Input::new(""),
            registry_port: Input::new("5443"),
            email: Input::new(""),
            dynamic_dns: true,
            run: None,
            leaving: false,
            scroll: 0,
            max_scroll: 0,
            host,
            config,
        }
    }

    /// The questions on the current page, in order.
    fn items(&self) -> Vec<Item> {
        match self.page {
            Page::System if self.host.supported => {
                let mut items = vec![Item::Upgrade];
                if self.host.docker.is_none() || !self.host.compose {
                    items.push(Item::Docker);
                }
                items.push(Item::AutoUpdates);
                if self.auto_updates {
                    items.push(Item::Reboot);
                    if self.reboot {
                        items.push(Item::RebootAt);
                    }
                }
                items
            }
            Page::Token => vec![Item::Token],
            Page::Hooks => vec![Item::Hooks],
            Page::Admin => {
                let mut items = vec![Item::Password, Item::Repeat];
                if self.connection.is_some() {
                    items.push(Item::AdminHost);
                }
                items
            }
            Page::Registry => {
                let mut items = vec![Item::Registry];
                if self.registry {
                    items.extend([
                        Item::RegistryHost,
                        Item::RegistryPort,
                        Item::Email,
                        Item::DynamicDns,
                    ]);
                }
                items
            }
            _ => Vec::new(),
        }
    }

    fn toggle(&mut self, item: Item) -> Option<&mut bool> {
        Some(match item {
            Item::Upgrade => &mut self.upgrade,
            Item::Docker => &mut self.docker,
            Item::AutoUpdates => &mut self.auto_updates,
            Item::Reboot => &mut self.reboot,
            Item::Registry => &mut self.registry,
            Item::DynamicDns => &mut self.dynamic_dns,
            _ => return None,
        })
    }

    fn input(&mut self, item: Item) -> Option<&mut Input> {
        Some(match item {
            Item::RebootAt => &mut self.reboot_at,
            Item::Token => &mut self.token,
            Item::Hooks => &mut self.hooks,
            Item::Password => &mut self.password,
            Item::Repeat => &mut self.repeat,
            Item::AdminHost => &mut self.admin_host,
            Item::RegistryHost => &mut self.registry_host,
            Item::RegistryPort => &mut self.registry_port,
            Item::Email => &mut self.email,
            _ => return None,
        })
    }

    fn go(&mut self, page: Page) {
        self.page = page;
        self.focus = 0;
        self.error = None;
    }

    fn fail(&mut self, item: Item, error: impl std::fmt::Display) {
        if let Some(row) = self.items().iter().position(|i| *i == item) {
            self.focus = row;
        }
        self.error = Some(error.to_string());
    }

    // ----- background work ------------------------------------------------

    fn tick(&mut self) {
        self.ticks = self.ticks.wrapping_add(1);
        if let Some(checking) = &self.checking {
            match checking.try_recv() {
                Ok(result) => {
                    self.checking = None;
                    self.token_checked(result);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.checking = None;
                    self.error = Some("The token could not be checked. Try again.".to_string());
                }
            }
        }
        let Some(run) = &mut self.run else {
            return;
        };
        run.receive();
        if run.outcome.is_some() && self.page == Page::Running {
            // The question was about interrupting a run that is now over.
            self.leaving = false;
            self.scroll = 0;
            self.go(Page::Result);
        }
    }

    fn check_token(&mut self, token: String) {
        let verify = self.backend.verify;
        let (tx, rx) = mpsc::channel();
        self.checked.clone_from(&token);
        self.checking = Some(rx);
        self.error = None;
        std::thread::spawn(move || {
            // The receiver is gone if the operator went back meanwhile.
            let _ = tx.send(verify(&token));
        });
    }

    fn token_checked(&mut self, result: Result<Vec<Zone>>) {
        match result {
            Ok(zones) if zones.is_empty() => {
                self.checked.clear();
                self.error = Some(
                    "The token works, but it cannot see any active domain. Check its zone resources."
                        .to_string(),
                );
            }
            Ok(zones) => {
                self.zones = zones;
                self.choose_zone_or_ask();
            }
            Err(error) => {
                self.checked.clear();
                self.error = Some(format!("{error:#}"));
            }
        }
    }

    fn choose_zone_or_ask(&mut self) {
        if self.zones.len() == 1 {
            self.use_zone(0);
            return;
        }
        let current = self.connection.as_ref().or(self.saved.as_ref());
        let row = current
            .and_then(|c| self.zones.iter().position(|z| z.id == c.zone.id))
            .unwrap_or(0);
        self.go(Page::Zone);
        self.focus = row;
    }

    fn use_zone(&mut self, index: usize) {
        let connection = Connection {
            token: self.checked.clone(),
            zone: self.zones[index].clone(),
        };
        self.connect_to(connection);
    }

    /// Settle on a zone and suggest addresses in it, leaving alone whatever
    /// already fits.
    fn connect_to(&mut self, connection: Connection) {
        let zone = connection.zone.name.clone();
        let fits = |input: &Input| check_hostname(input.value().trim(), &zone).is_ok();
        if !fits(&self.hooks) {
            let stored = self.config.domain.clone().unwrap_or_default();
            self.hooks = Input::new(&stored);
            if !fits(&self.hooks) {
                self.hooks = Input::new(&format!("hooks.{zone}"));
            }
        }
        if !fits(&self.admin_host) {
            self.admin_host = Input::new("");
        }
        if !fits(&self.registry_host) {
            let stored = self.config.registry.clone();
            if let Some(stored) = stored {
                self.registry_host = Input::new(&stored.hostname);
                self.registry_port = Input::new(&stored.port.to_string());
                self.email = Input::new(&stored.acme_email);
                self.dynamic_dns = stored.dynamic_dns;
            }
            if !fits(&self.registry_host) {
                self.registry_host = Input::new(&format!("registry.{zone}"));
            }
        }
        self.connection = Some(connection);
        self.go(Page::Hooks);
    }

    fn start(&mut self) {
        let plan = self.plan();
        let execute = self.backend.execute;
        let steps = plan.steps();
        let (tx, events) = mpsc::channel();
        std::thread::spawn(move || {
            execute(plan, &|event| {
                let _ = tx.send(event);
            })
        });
        self.run = Some(Run {
            events,
            steps: steps.into_iter().map(|s| (s, State::Waiting)).collect(),
            log: VecDeque::new(),
            step_started: Instant::now(),
            outcome: None,
        });
        self.go(Page::Running);
    }

    /// The answers so far, as the engine wants them.
    fn plan(&self) -> Plan {
        let zone = self.connection.as_ref().map(|c| c.zone.name.as_str());
        let hostname = |input: &Input| zone.and_then(|zone| full_hostname(input.value(), zone));
        Plan {
            upgrade_os: self.upgrade,
            auto_updates: self.auto_updates,
            reboot_at: (self.auto_updates && self.reboot)
                .then(|| self.reboot_at.value().trim().to_string()),
            install_docker: self.docker,
            cloudflare: self.connection.as_ref().map(|connection| CloudflarePlan {
                token: connection.token.clone(),
                zone: connection.zone.clone(),
                hooks_hostname: hostname(&self.hooks),
            }),
            registry: (self.registry && zone.is_some()).then(|| InstallOptions {
                hostname: hostname(&self.registry_host).unwrap_or_default(),
                port: self.registry_port.value().trim().parse().unwrap_or(0),
                acme_email: self.email.value().trim().to_string(),
                dynamic_dns: self.dynamic_dns,
            }),
            admin: (!self.password.value().is_empty()).then(|| AdminPlan {
                password: self.password.value().to_string(),
                hostname: hostname(&self.admin_host),
            }),
        }
    }

    // ----- keys -----------------------------------------------------------

    /// Handle a key; `Some` ends the wizard.
    fn on_key(&mut self, key: KeyEvent) -> Option<Exit> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            // Raw mode delivers Ctrl-C as a key. Other chords are not letters.
            return match key.code {
                KeyCode::Char('c') => self.leave(),
                _ => None,
            };
        }
        let key = key.code;
        if self.leaving {
            match key {
                KeyCode::Char('y') | KeyCode::Char('Y') => return Some(self.exit()),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => self.leaving = false,
                _ => {}
            }
            return None;
        }
        if self.checking.is_some() {
            if key == KeyCode::Esc {
                self.checking = None;
                self.checked.clear();
            }
            return None;
        }
        match self.page {
            Page::Chooser => self.on_chooser(key),
            Page::Zone => {
                self.on_zone(key);
                None
            }
            Page::Review => self.on_review(key),
            Page::Running => match key {
                KeyCode::Char('q') | KeyCode::Esc => self.leave(),
                _ => None,
            },
            Page::Result => self.on_result(key),
            _ => self.on_form(key),
        }
    }

    /// Leave now, or ask first when that would lose something.
    fn leave(&mut self) -> Option<Exit> {
        if self.page == Page::Running || self.unsaved_credentials() {
            self.leaving = true;
            return None;
        }
        Some(self.exit())
    }

    fn unsaved_credentials(&self) -> bool {
        let outcome = self.run.as_ref().and_then(|run| run.outcome.as_ref());
        self.page == Page::Result && outcome.is_some_and(|o| o.registry_credentials.is_some())
    }

    fn exit(&mut self) -> Exit {
        match self.run.take() {
            None => Exit::Cancelled,
            Some(run) => run.outcome.map_or(Exit::Interrupted, Exit::Finished),
        }
    }

    fn on_chooser(&mut self, key: KeyCode) -> Option<Exit> {
        match key {
            KeyCode::Char('j')
            | KeyCode::Down
            | KeyCode::Tab
            | KeyCode::Char('k')
            | KeyCode::Up
            | KeyCode::BackTab => self.focus = 1 - self.focus.min(1),
            KeyCode::Char('b') => return Some(Exit::Browser),
            KeyCode::Char('t') => self.go(Page::System),
            KeyCode::Enter if self.focus == 0 => return Some(Exit::Browser),
            KeyCode::Enter => self.go(Page::System),
            KeyCode::Esc | KeyCode::Char('q') => return self.leave(),
            _ => {}
        }
        None
    }

    fn on_zone(&mut self, key: KeyCode) {
        let count = self.zones.len().max(1);
        match key {
            KeyCode::Char('j') | KeyCode::Down => self.focus = (self.focus + 1) % count,
            KeyCode::Char('k') | KeyCode::Up => self.focus = (self.focus + count - 1) % count,
            KeyCode::Enter => self.use_zone(self.focus),
            KeyCode::Esc => self.go(Page::Token),
            _ => {}
        }
    }

    fn on_form(&mut self, key: KeyCode) -> Option<Exit> {
        let items = self.items();
        let count = items.len().max(1);
        let item = items.get(self.focus).copied();
        match key {
            KeyCode::Esc => return self.back(),
            KeyCode::Tab | KeyCode::Down => self.focus = (self.focus + 1) % count,
            KeyCode::BackTab | KeyCode::Up => self.focus = (self.focus + count - 1) % count,
            KeyCode::Enter => {
                // Enter walks through text fields and leaves from anything
                // else, so accepting a page never takes more than one key per
                // thing typed. A blank password skips the whole page.
                let typed = item.is_some_and(|item| {
                    self.input(item)
                        .is_some_and(|input| item != Item::Password || !input.value().is_empty())
                });
                if typed && self.focus + 1 < count {
                    self.focus += 1;
                } else {
                    self.submit();
                }
            }
            key => {
                let item = item?;
                if let Some(on) = self.toggle(item) {
                    if key == KeyCode::Char(' ') {
                        *on = !*on;
                        self.error = None;
                    }
                } else if let Some(input) = self.input(item) {
                    edit_input(key, input);
                    self.error = None;
                }
            }
        }
        None
    }

    fn back(&mut self) -> Option<Exit> {
        let previous = match self.page {
            Page::System if self.has_chooser => Page::Chooser,
            Page::System => return self.leave(),
            Page::Hooks if self.zones.len() > 1 => {
                self.choose_zone_or_ask();
                return None;
            }
            Page::Hooks => Page::Token,
            Page::Admin if self.connection.is_some() => Page::Hooks,
            Page::Admin => Page::Token,
            Page::Registry => Page::Admin,
            Page::Review if self.connection.is_some() => Page::Registry,
            Page::Review => Page::Admin,
            _ => Page::System,
        };
        self.go(previous);
        None
    }

    /// Check the page's answers and move on.
    fn submit(&mut self) {
        self.error = None;
        match self.page {
            Page::System => {
                if self.auto_updates && self.reboot {
                    if let Err(error) = check_time(self.reboot_at.value().trim()) {
                        return self.fail(Item::RebootAt, error);
                    }
                }
                self.go(Page::Token);
            }
            Page::Token => {
                let token = self.token.value().trim().to_string();
                if token.is_empty() {
                    match self.saved.clone() {
                        Some(saved) => {
                            self.zones.clear();
                            self.connect_to(saved);
                        }
                        None => {
                            self.connection = None;
                            self.go(Page::Admin);
                        }
                    }
                } else if self.host.docker.is_none() && !self.docker {
                    self.error = Some(
                        "The tunnel runs in Docker. Go back and tick Install Docker, or leave this blank."
                            .to_string(),
                    );
                } else if token == self.checked {
                    self.choose_zone_or_ask();
                } else {
                    self.check_token(token);
                }
            }
            Page::Hooks => {
                if let Err(error) = self.settle_hostname(Item::Hooks) {
                    return self.fail(Item::Hooks, error);
                }
                self.go(Page::Admin);
            }
            Page::Admin => {
                if self.password.value().is_empty() {
                    if !self.repeat.value().is_empty() {
                        return self.fail(Item::Password, "Type the password in both fields");
                    }
                    let stored = self.config.web.hostname.as_deref().unwrap_or("");
                    let typed = self.admin_host.value().trim();
                    if self.connection.is_some() && !typed.is_empty() && typed != stored {
                        return self.fail(Item::Password, "An admin address needs a password");
                    }
                } else {
                    if let Err(error) = check_password(self.password.value()) {
                        return self.fail(Item::Password, sentence(&error.to_string()));
                    }
                    if self.password.value() != self.repeat.value() {
                        return self.fail(Item::Repeat, "The two passwords are not the same");
                    }
                    if self.connection.is_some() {
                        if let Err(error) = self.settle_hostname(Item::AdminHost) {
                            return self.fail(Item::AdminHost, error);
                        }
                    }
                }
                self.go(if self.connection.is_some() {
                    Page::Registry
                } else {
                    Page::Review
                });
            }
            Page::Registry => {
                if self.registry {
                    if self.registry_host.value().trim().is_empty() {
                        return self.fail(Item::RegistryHost, "The registry needs an address");
                    }
                    if let Err(error) = self.settle_hostname(Item::RegistryHost) {
                        return self.fail(Item::RegistryHost, error);
                    }
                    let port = self.registry_port.value().trim().parse().unwrap_or(0);
                    if let Err(error) = super::check_registry_port(port, &self.config) {
                        return self.fail(Item::RegistryPort, sentence(&error.to_string()));
                    }
                    if let Err(error) = super::check_email(self.email.value().trim()) {
                        return self.fail(Item::Email, error);
                    }
                }
                self.go(Page::Review);
            }
            _ => {}
        }
    }

    /// Complete a hostname typed as just its first part, and check it. Blank
    /// is fine: it means "none".
    fn settle_hostname(&mut self, item: Item) -> Result<()> {
        let Some(zone) = self.connection.as_ref().map(|c| c.zone.name.clone()) else {
            return Ok(());
        };
        if let Some(input) = self.input(item) {
            let hostname = full_hostname(input.value(), &zone).unwrap_or_default();
            *input = Input::new(&hostname);
            if !hostname.is_empty() {
                check_hostname(&hostname, &zone)?;
            }
        }
        Ok(())
    }

    fn on_review(&mut self, key: KeyCode) -> Option<Exit> {
        match key {
            KeyCode::Esc => return self.back(),
            KeyCode::Enter => {
                let plan = self.plan();
                if plan.steps().is_empty() {
                    self.error = Some("Everything was skipped, so there is nothing to do.".into());
                } else if let Err(error) = plan.check(&self.host, &self.config) {
                    self.error = Some(sentence(&format!("{error:#}")));
                } else if self.dry_run {
                    return Some(Exit::DryRun(plan));
                } else {
                    self.start();
                }
            }
            KeyCode::Char('q') => return self.leave(),
            _ => {}
        }
        None
    }

    fn on_result(&mut self, key: KeyCode) -> Option<Exit> {
        let ok = self
            .run
            .as_ref()
            .and_then(|run| run.outcome.as_ref())
            .is_some_and(|outcome| outcome.ok);
        match key {
            KeyCode::Char('j') | KeyCode::Down => {
                self.scroll = (self.scroll + 1).min(self.max_scroll);
            }
            KeyCode::Char('k') | KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            // The password is shown only here: it takes a deliberate key.
            KeyCode::Char('y') if self.unsaved_credentials() => return Some(self.exit()),
            _ if self.unsaved_credentials() => {}
            KeyCode::Char('r') if !ok => self.start(),
            KeyCode::Char('e') if !ok => {
                self.run = None;
                // Finished steps may have changed what the plan is checked
                // against.
                if let Ok(config) = config::load_config() {
                    self.config = config;
                }
                self.go(Page::Review);
            }
            KeyCode::Enter if ok => return Some(self.exit()),
            KeyCode::Char('q') | KeyCode::Esc => return Some(self.exit()),
            _ => {}
        }
        None
    }

    // ----- drawing --------------------------------------------------------

    fn render(&mut self, f: &mut Frame) {
        let [header, body, message, hints] = screen_rows(f, 2);
        let mut title = vec![Span::styled("Set up this server", bold())];
        let step = match self.page {
            Page::Zone => Page::Token,
            page => page,
        };
        if let Some(i) = COUNTED.iter().position(|page| *page == step) {
            title.push(Span::styled(
                format!("  Step {} of {}", i + 1, COUNTED.len()),
                dim(),
            ));
        }
        if self.dry_run {
            title.push(Span::styled("  Dry run: nothing will be changed", dim()));
        }
        f.render_widget(Paragraph::new(Line::from(title)), header);

        match self.page {
            Page::Chooser => self.render_chooser(f, body),
            Page::Zone => self.render_zones(f, body),
            Page::Review => self.render_review(f, body),
            Page::Running => self.render_running(f, body),
            Page::Result => self.render_result(f, body),
            _ => self.render_form(f, body),
        }

        if self.checking.is_some() {
            let text = format!("{} Checking the token", self.spinner());
            f.render_widget(Paragraph::new(Line::styled(text, accent())), message);
        } else if let Some(error) = &self.error {
            render_error(f, body, message, error);
        }
        f.render_widget(Paragraph::new(self.hints()), hints);

        if self.leaving {
            let (title, text) = if self.page == Page::Running {
                (
                    "Setup is still running",
                    "Leaving now stops it halfway and can leave packages half installed. Leave anyway?",
                )
            } else {
                (
                    "Have you saved the registry password?",
                    "It is not shown again. Leave anyway?",
                )
            };
            popup(
                f,
                title,
                60,
                vec![Line::raw(text)],
                &[("y", "leave"), ("esc", "stay")],
            );
        }
    }

    fn spinner(&self) -> &'static str {
        SPINNER[self.ticks % SPINNER.len()]
    }

    fn hints(&self) -> Line<'static> {
        if self.checking.is_some() {
            return key_hints(&[("esc", "cancel")]);
        }
        let hints: &[(&str, &str)] = match self.page {
            Page::Chooser => &[("j/k", "choose"), ("enter", "continue"), ("q", "quit")],
            Page::Zone => &[("j/k", "choose"), ("enter", "continue"), ("esc", "back")],
            Page::Review if self.dry_run => &[("enter", "print the plan"), ("esc", "back")],
            Page::Review => &[("enter", "start"), ("esc", "back"), ("ctrl-c", "quit")],
            Page::Running => &[("q", "quit")],
            Page::Result if self.unsaved_credentials() => {
                &[("y", "I saved the password, finish"), ("j/k", "scroll")]
            }
            Page::Result if self.failure().is_some() => &[
                ("r", "try again"),
                ("e", "change answers"),
                ("j/k", "scroll"),
                ("q", "quit"),
            ],
            Page::Result => &[("enter", "finish"), ("j/k", "scroll")],
            _ => {
                let items = self.items();
                let on_toggle = items.get(self.focus).is_some_and(|item| is_toggle(*item));
                let mut hints = Vec::new();
                if items.len() > 1 {
                    hints.push(("tab", "move"));
                }
                if on_toggle {
                    hints.push(("space", "toggle"));
                }
                let back = if self.page == Page::System && !self.has_chooser {
                    "quit"
                } else {
                    "back"
                };
                hints.extend([("enter", "continue"), ("esc", back)]);
                return key_hints(&hints);
            }
        };
        key_hints(hints)
    }

    fn render_chooser(&self, f: &mut Frame, area: Rect) {
        let browser = format!(
            "Recommended. A page on 127.0.0.1:{}, opened through an SSH tunnel.",
            self.web_port
        );
        let options = [
            ("Browser", browser.as_str()),
            ("Terminal", "Answer the same questions here."),
        ];
        render_choices(
            f,
            area,
            "Where do you want to set it up?",
            &options,
            self.focus,
        );
    }

    fn render_zones(&self, f: &mut Frame, area: Rect) {
        let items: Vec<ListItem> = self
            .zones
            .iter()
            .map(|zone| ListItem::new(zone.name.clone()))
            .collect();
        let list = List::new(items)
            .block(pane("Which domain should this server use?").border_style(focused()))
            .highlight_style(bold())
            .highlight_symbol(Span::styled("▌ ", accent()));
        let mut state = ListState::default().with_selected(Some(self.focus));
        f.render_stateful_widget(list, area, &mut state);
    }

    /// Title and explanation of the current page of questions.
    fn intro(&self) -> (&'static str, Vec<Line<'static>>) {
        let text = |lines: &[&str]| -> Vec<Line<'static>> {
            lines.iter().map(|l| Line::raw(l.to_string())).collect()
        };
        match self.page {
            Page::System => {
                let mut lines = Vec::new();
                if !self.host.os.is_empty() {
                    lines.push(field("System", &self.host.os));
                }
                if let Some(version) = &self.host.docker {
                    let text = if self.host.compose {
                        format!("{version}, already installed and kept as it is")
                    } else {
                        format!("{version}, without Compose")
                    };
                    lines.push(field("Docker", &text));
                }
                if !self.host.supported {
                    lines.push(Line::raw(""));
                    lines.push(Line::raw(
                        "Updates and Docker can only be managed on Debian and Ubuntu, so they are skipped here. The other parts can still be set up.",
                    ));
                }
                ("Updates and Docker", lines)
            }
            Page::Token => {
                let mut lines = text(&[
                    "A Cloudflare Tunnel gives this server public addresses without opening ports. You need a domain on Cloudflare and an API token with:",
                    "",
                ]);
                lines.extend(
                    TOKEN_PERMISSIONS
                        .iter()
                        .map(|p| Line::styled(format!("  {p}"), bold())),
                );
                lines.push(Line::raw(""));
                lines.push(Line::raw(format!("Create one at {TOKEN_URL}")));
                lines.push(Line::raw(match &self.saved {
                    Some(saved) => format!(
                        "Connected to {}. Leave this blank to keep that connection.",
                        saved.zone.name
                    ),
                    None => "Leave this blank to skip Cloudflare.".to_string(),
                }));
                ("Cloudflare", lines)
            }
            Page::Hooks => (
                "Webhook address",
                text(&[
                    "The public address GitHub sends webhooks to.",
                    "Leave this blank to skip it.",
                ]),
            ),
            Page::Admin => {
                let mut lines = text(&[
                    "The admin UI manages projects from a browser. Anyone who can log in can run commands on this server, so pick a strong password.",
                ]);
                lines.push(Line::raw(if self.config.web.password_hash.is_empty() {
                    "Leave the password blank to skip the admin UI."
                } else {
                    "A password is already set. Leave this blank to keep it."
                }));
                ("Admin UI", lines)
            }
            Page::Registry => {
                let mut lines = text(&[
                    "A private Docker image registry. CI pushes images to it, and a push can deploy a project.",
                ]);
                if let Some(registry) = &self.config.registry {
                    lines.push(Line::raw(format!(
                        "Already installed at {}. Installing again creates a new CI password.",
                        registry.address()
                    )));
                }
                ("Image registry", lines)
            }
            _ => ("", Vec::new()),
        }
    }

    fn render_form(&mut self, f: &mut Frame, area: Rect) {
        let (title, mut lines) = self.intro();
        let block = pane(title).border_style(focused());
        let width = (block.inner(area).width as usize).saturating_sub(24);
        for (row, item) in self.items().into_iter().enumerate() {
            let has_focus = row == self.focus;
            let (label, note) = self.wording(item);
            if row == 0 && !lines.is_empty() {
                lines.push(Line::raw(""));
            }
            let (mark, style) = if has_focus {
                (Span::styled("▌ ", accent()), bold())
            } else {
                (Span::raw("  "), Style::new())
            };
            if let Some(on) = self.toggle(item).map(|on| *on) {
                let tick = if on { "[x]" } else { "[ ]" };
                lines.push(Line::from(vec![
                    mark,
                    Span::styled(format!("{tick} {label}"), style),
                ]));
                if !note.is_empty() {
                    lines.push(Line::styled(format!("      {note}"), dim()));
                }
                continue;
            }
            let secret = matches!(item, Item::Token | Item::Password | Item::Repeat);
            let Some(input) = self.input(item) else {
                continue;
            };
            let masked;
            let shown: &Input = if secret {
                masked = input.masked();
                &masked
            } else {
                input
            };
            let mut spans = vec![mark, Span::styled(format!("{label:<20}"), style)];
            if has_focus {
                spans.extend(input_spans(shown, width));
            } else {
                spans.push(Span::raw(clip(shown.value(), width)));
            }
            lines.push(Line::from(spans));
            if !note.is_empty() {
                lines.push(Line::styled(format!("{:22}{note}", ""), dim()));
            }
        }
        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(block),
            area,
        );
    }

    /// Label and note of one question.
    fn wording(&self, item: Item) -> (&'static str, String) {
        let zone = self.connection.as_ref().map_or("", |c| &c.zone.name);
        let (label, note): (&str, String) = match item {
            Item::Upgrade => (
                "Install all system updates now",
                "Can take several minutes on a new server.".into(),
            ),
            Item::Docker => (
                "Install Docker",
                "Runs your apps, the tunnel and the registry.".into(),
            ),
            Item::AutoUpdates => (
                "Install security updates automatically",
                if self.host.auto_updates {
                    "Already on. Tick to set it up again.".into()
                } else {
                    String::new()
                },
            ),
            Item::Reboot => (
                "Restart the server by itself when an update needs it",
                String::new(),
            ),
            Item::RebootAt => ("Restart time", "24-hour server time, such as 04:00".into()),
            Item::Token => ("API token", String::new()),
            Item::Hooks => ("Address", format!("Such as hooks.{zone}, or just hooks")),
            Item::Password => (
                "Password",
                format!("At least {MIN_PASSWORD_CHARS} characters"),
            ),
            Item::Repeat => ("Password again", String::new()),
            Item::AdminHost => (
                "Public address",
                "Optional, such as admin. Blank: this server only".into(),
            ),
            Item::Registry => ("Install a registry", String::new()),
            Item::RegistryHost => ("Address", format!("Such as registry.{zone}")),
            Item::RegistryPort => (
                "Port",
                "Open it in your server provider's firewall too".into(),
            ),
            Item::Email => (
                "Email",
                "Optional, for certificate notices from Let's Encrypt".into(),
            ),
            Item::DynamicDns => (
                "Follow this server's IP address (dynamic DNS)",
                "Updates the DNS record when the address changes.".into(),
            ),
        };
        (label, note)
    }

    fn render_review(&self, f: &mut Frame, area: Rect) {
        let plan = self.plan();
        let mut lines = Vec::new();
        for (step, detail) in plan.describe() {
            lines.push(Line::styled(step.label(), bold()));
            lines.push(Line::styled(format!("  {detail}"), dim()));
        }
        if lines.is_empty() {
            lines.push(Line::raw("Everything was skipped."));
        } else if !self.dry_run {
            lines.push(Line::raw(""));
            lines.push(Line::raw("Press Enter to start."));
        }
        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(pane("This is what will happen").border_style(focused())),
            area,
        );
    }

    fn render_running(&self, f: &mut Frame, area: Rect) {
        let Some(run) = &self.run else {
            return;
        };
        let rows = run.steps.len() as u16 + 2;
        let [steps, log] =
            Layout::vertical([Constraint::Length(rows), Constraint::Fill(1)]).areas(area);
        let all_done = run.steps.iter().all(|(_, state)| *state == State::Done);
        let title = if all_done {
            format!("{} Finishing up", self.spinner())
        } else {
            "Setting up".to_string()
        };
        f.render_widget(
            Paragraph::new(self.step_lines(run)).block(pane(&title).border_style(focused())),
            steps,
        );
        render_log(f, log, &run.log);
    }

    fn step_lines(&self, run: &Run) -> Vec<Line<'static>> {
        run.steps
            .iter()
            .map(|(step, state)| {
                let label = step.label();
                match state {
                    State::Waiting => Line::styled(format!("○ {label}"), dim()),
                    State::Running => Line::from(vec![
                        Span::styled(format!("{} ", self.spinner()), Style::new().fg(RUNNING)),
                        Span::styled(label, bold()),
                        Span::styled(format!("  {}", elapsed(run.step_started)), dim()),
                    ]),
                    State::Done => Line::from(vec![
                        Span::styled("● ", Style::new().fg(GOOD)),
                        Span::raw(label),
                    ]),
                    State::Failed(_) => Line::from(vec![
                        Span::styled("✕ ", Style::new().fg(BAD)),
                        Span::styled(label, bold()),
                    ]),
                }
            })
            .collect()
    }

    fn failure(&self) -> Option<(StepId, String)> {
        let run = self.run.as_ref()?;
        if run.outcome.as_ref()?.ok {
            return None;
        }
        let failed = run.steps.iter().find_map(|(step, state)| match state {
            State::Failed(error) => Some((*step, error.clone())),
            _ => None,
        });
        // Refused before any step ran; the outcome's notes say why.
        failed.or_else(|| run.steps.first().map(|(step, _)| (*step, String::new())))
    }

    fn render_result(&mut self, f: &mut Frame, area: Rect) {
        let failure = self.failure();
        let Some(run) = &self.run else {
            return;
        };
        let Some(outcome) = &run.outcome else {
            return;
        };

        let mut top = Vec::new();
        if let Some(credentials) = &outcome.registry_credentials {
            let address = self.plan().registry.map_or(String::new(), |registry| {
                format!("{}:{}", registry.hostname, registry.port)
            });
            top.extend([
                field("Registry", &address),
                field("Username", &credentials.username),
                field("Password", &credentials.password),
                Line::styled(
                    "Save this password now. It is not stored and not shown again.",
                    bold(),
                ),
            ]);
        }
        let top_height = if top.is_empty() {
            0
        } else {
            top.len() as u16 + 2
        };
        // A failure keeps the end of the log in view: that is where the
        // details are.
        let log_height = if failure.is_some() && !run.log.is_empty() {
            area.height / 3
        } else {
            0
        };
        let [top_area, notes_area, log_area] = Layout::vertical([
            Constraint::Length(top_height),
            Constraint::Fill(1),
            Constraint::Length(log_height),
        ])
        .areas(area);
        if top_height > 0 {
            f.render_widget(
                Paragraph::new(top)
                    .block(pane("Registry login for CI").border_style(Style::new().fg(GOOD))),
                top_area,
            );
        }
        if log_height > 0 {
            render_log(f, log_area, &run.log);
        }

        let mut text = String::new();
        let title = match &failure {
            Some((step, error)) => {
                if !error.is_empty() {
                    text.push_str(&format!("{}: {error}\n\n", step.label()));
                }
                "Setup did not finish"
            }
            None => "This server is set up",
        };
        if failure.is_none() && !outcome.notes.is_empty() {
            text.push_str("Still to do or good to know:\n\n");
        }
        text.push_str(&outcome.notes.join("\n\n"));
        if failure.is_none() {
            text.push_str("\n\nThese notes are printed again when you finish.\n");
        }

        let color = if failure.is_some() { BAD } else { GOOD };
        let block = pane(title).border_style(Style::new().fg(color));
        let inner = block.inner(notes_area);
        let rows = wrap_words(&text, inner.width as usize);
        self.max_scroll = rows.len().saturating_sub(inner.height as usize);
        self.scroll = self.scroll.min(self.max_scroll);
        let block = if self.max_scroll > self.scroll {
            block.title_bottom(Line::styled(" more below ", dim()).right_aligned())
        } else {
            block
        };
        let visible: Vec<Line> = rows
            .into_iter()
            .skip(self.scroll)
            .take(inner.height as usize)
            .map(Line::raw)
            .collect();
        f.render_widget(Paragraph::new(visible).block(block), notes_area);
    }
}

impl Run {
    /// Take in whatever the setup thread has reported.
    fn receive(&mut self) {
        loop {
            let event = match self.events.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    if self.outcome.is_none() {
                        self.outcome = Some(Outcome {
                            notes: vec!["Setup stopped unexpectedly. Run it again.".to_string()],
                            ..Outcome::default()
                        });
                    }
                    return;
                }
            };
            match event {
                Event::Started(step) => {
                    self.step_started = Instant::now();
                    self.set(step, State::Running);
                    self.push(&format!("== {}", step.label()));
                }
                Event::Log(_, text) => self.push(&text),
                Event::Finished(step) => self.set(step, State::Done),
                Event::Failed(step, error) => self.set(step, State::Failed(error)),
                Event::Done(outcome) => self.outcome = Some(outcome),
            }
        }
    }

    fn set(&mut self, step: StepId, state: State) {
        if let Some(entry) = self.steps.iter_mut().find(|(s, _)| *s == step) {
            entry.1 = state;
        }
    }

    fn push(&mut self, text: &str) {
        for line in util::strip_ansi(text).lines() {
            // A tab moves the terminal's cursor behind ratatui's back.
            self.log.push_back(line.replace('\t', "    "));
        }
        while self.log.len() > LOG_LINES {
            self.log.pop_front();
        }
    }
}

// ----- helpers --------------------------------------------------------------

fn focused() -> Style {
    Style::new().fg(ACCENT)
}

fn is_toggle(item: Item) -> bool {
    matches!(
        item,
        Item::Upgrade
            | Item::Docker
            | Item::AutoUpdates
            | Item::Reboot
            | Item::Registry
            | Item::DynamicDns
    )
}

/// `app` and `app.example.com` both mean the latter. Blank: `None`.
pub(crate) fn full_hostname(typed: &str, zone: &str) -> Option<String> {
    let typed = typed.trim().trim_end_matches('.').to_ascii_lowercase();
    if typed.is_empty() {
        None
    } else if typed.contains('.') {
        Some(typed)
    } else {
        Some(format!("{typed}.{zone}"))
    }
}

/// Errors are written to follow a prefix; on their own they start a sentence.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn elapsed(since: Instant) -> String {
    let seconds = since.elapsed().as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    }
}

/// The newest lines that fit.
fn render_log(f: &mut Frame, area: Rect, log: &VecDeque<String>) {
    let block = pane("Output");
    let inner = block.inner(area);
    let height = inner.height as usize;
    let mut rows: Vec<&str> = Vec::new();
    for line in log.iter().skip(log.len().saturating_sub(height)) {
        rows.extend(wrap_rows(line, inner.width as usize));
    }
    let lines: Vec<Line> = rows
        .iter()
        .skip(rows.len().saturating_sub(height))
        .map(|row| Line::styled(*row, dim()))
        .collect();
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// Wrap at spaces, breaking only words that are longer than a row.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut row = String::new();
        for word in line.split(' ') {
            let room = row.chars().count() + 1 + word.chars().count() <= width;
            if row.is_empty() {
                row = word.to_string();
            } else if room {
                row.push(' ');
                row.push_str(word);
            } else {
                rows.push(std::mem::replace(&mut row, word.to_string()));
            }
            while let Some((cut, _)) = row.char_indices().nth(width) {
                let tail = row.split_off(cut);
                rows.push(std::mem::replace(&mut row, tail));
            }
        }
        rows.push(row);
    }
    rows
}

#[cfg(test)]
#[path = "tui_tests.rs"]
mod tests;
