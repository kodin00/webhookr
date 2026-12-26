//! The Domains screen: which subdomain reaches which app through the
//! Cloudflare Tunnel, and whether the tunnel and the registry are healthy.
//!
//! Every call into [`cloudflare`] and [`registry`] runs on its own thread:
//! changes talk to Cloudflare's API, and even the status asks Docker.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use super::render::{
    accent, bold, clip, dim, error_line, field, input_spans, key_hints, pane, popup, render_error,
    screen_rows, BAD, GOOD,
};
use super::{edit_input, App, Input, Screen};
use crate::config::{AppConfig, Route};
use crate::setup::check_hostname;
use crate::setup::tui::full_hostname;
use crate::{cloudflare, registry};

/// How often the shown status is refreshed.
const STATUS_EVERY: Duration = Duration::from_secs(5);

type Health = (cloudflare::Status, registry::Status);

/// The slow calls, replaceable in tests.
#[derive(Clone, Copy)]
pub(super) struct Calls {
    pub status: fn() -> Health,
    pub add: fn(Route, bool) -> Result<()>,
    pub remove: fn(&str) -> Result<()>,
}

pub(super) struct Domains {
    calls: Calls,
    health: Option<Health>,
    asking: Option<Receiver<Health>>,
    asked_at: Instant,
    selected: usize,
    mode: Mode,
    message: Option<Result<String, String>>,
}

enum Mode {
    List,
    Add(AddForm),
    /// Confirm removing this hostname.
    Remove(String),
    Working(Change),
}

/// A route being added or removed.
struct Change {
    label: String,
    done: String,
    result: Receiver<Result<()>>,
    /// The form it came from, to return to when it fails.
    form: Option<AddForm>,
}

struct AddForm {
    /// Row with the keyboard: see `ROW_*`.
    row: usize,
    name: Input,
    /// Index into the projects, plus one; 0 is none.
    project: usize,
    target: Input,
    replace: bool,
    error: Option<String>,
}

const ROW_NAME: usize = 0;
const ROW_PROJECT: usize = 1;
const ROW_TARGET: usize = 2;
const ROW_REPLACE: usize = 3;
const ROW_ADD: usize = 4;
const ROWS: usize = 5;

impl Domains {
    pub(super) fn new() -> Self {
        Self::with(Calls {
            status: || (cloudflare::status(), registry::status()),
            add: cloudflare::add_route,
            remove: cloudflare::remove_route,
        })
    }

    pub(super) fn with(calls: Calls) -> Self {
        let mut domains = Self {
            calls,
            health: None,
            asking: None,
            asked_at: Instant::now(),
            selected: 0,
            mode: Mode::List,
            message: None,
        };
        domains.ask();
        domains
    }

    fn ask(&mut self) {
        let status = self.calls.status;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            // The receiver is gone once the screen is closed.
            let _ = tx.send(status());
        });
        self.asking = Some(rx);
        self.asked_at = Instant::now();
    }

    /// Pick up finished work. Returns true when the config has changed.
    pub(super) fn tick(&mut self) -> bool {
        match self.asking.as_ref().map(Receiver::try_recv) {
            Some(Ok(health)) => {
                self.health = Some(health);
                self.asking = None;
            }
            Some(Err(TryRecvError::Disconnected)) => self.asking = None,
            Some(Err(TryRecvError::Empty)) => {}
            None if self.asked_at.elapsed() >= STATUS_EVERY => self.ask(),
            None => {}
        }

        let Mode::Working(change) = &mut self.mode else {
            return false;
        };
        let result = match change.result.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("it stopped unexpectedly".to_string()),
            Ok(result) => result.map_err(|error| format!("{error:#}")),
        };
        let form = change.form.take();
        let done = std::mem::take(&mut change.done);
        self.mode = Mode::List;
        match (result, form) {
            (Ok(()), _) => self.message = Some(Ok(done)),
            (Err(error), Some(mut form)) => {
                form.error = Some(error);
                self.mode = Mode::Add(form);
            }
            (Err(error), None) => self.message = Some(Err(error)),
        }
        self.ask();
        // Also after an error: part of the change may have been saved.
        true
    }

    fn change(
        &mut self,
        label: String,
        done: String,
        form: Option<AddForm>,
        work: impl FnOnce() -> Result<()> + Send + 'static,
    ) {
        let (tx, result) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
        self.message = None;
        self.mode = Mode::Working(Change {
            label,
            done,
            result,
            form,
        });
    }
}

impl AddForm {
    fn new() -> Self {
        Self {
            row: ROW_NAME,
            name: Input::new(""),
            project: 0,
            target: Input::new(""),
            replace: false,
            error: None,
        }
    }

    fn route(&self, config: &AppConfig, zone: &str) -> Result<Route> {
        let Some(hostname) = full_hostname(self.name.value(), zone) else {
            bail!("Enter a subdomain, such as app");
        };
        check_hostname(&hostname, zone)?;
        if let Some(route) = routes(config).iter().find(|r| r.hostname == hostname) {
            bail!(
                "{hostname} already goes to {}. Remove it first.",
                route.service
            );
        }
        Ok(Route {
            hostname,
            service: service(self.target.value())?,
            project_id: self
                .project
                .checked_sub(1)
                .and_then(|i| config.projects.get(i))
                .map(|p| p.id.clone())
                .unwrap_or_default(),
        })
    }
}

/// A port, `host:port` or URL as the address cloudflared should use.
fn service(typed: &str) -> Result<String> {
    let typed = typed.trim().trim_end_matches('/');
    if typed.is_empty() {
        bail!("Enter the port the app listens on, such as 3000");
    }
    if typed.bytes().all(|b| b.is_ascii_digit()) {
        return match typed.parse::<u16>() {
            Ok(port) if port > 0 => Ok(format!("http://localhost:{port}")),
            _ => bail!("{typed} is not a port (1-65535)"),
        };
    }
    if typed.starts_with("http://") || typed.starts_with("https://") {
        return Ok(typed.to_string());
    }
    match typed.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty()
                && !host.contains('/')
                && port.parse::<u16>().is_ok_and(|p| p > 0) =>
        {
            Ok(format!("http://{typed}"))
        }
        _ => bail!("Enter a port such as 3000, or a URL such as http://localhost:3000"),
    }
}

fn routes(config: &AppConfig) -> &[Route] {
    config
        .cloudflare_tunnel
        .as_ref()
        .map_or(&[], |tunnel| &tunnel.routes)
}

/// What a route is for, when webhookr itself depends on it.
fn purpose(config: &AppConfig, hostname: &str) -> Option<&'static str> {
    if config.domain.as_deref() == Some(hostname) {
        Some("webhooks")
    } else if config.web.hostname.as_deref() == Some(hostname) {
        Some("admin UI")
    } else {
        None
    }
}

impl App {
    pub(super) fn handle_domains(&mut self, key: KeyCode, mut domains: Domains) {
        let zone = self
            .config
            .cloudflare_tunnel
            .as_ref()
            .map(|tunnel| tunnel.zone_name.clone());
        match std::mem::replace(&mut domains.mode, Mode::List) {
            Mode::List => {
                domains.message = None;
                let routes = routes(&self.config);
                let count = routes.len();
                let selected = domains.selected.min(count.saturating_sub(1));
                match key {
                    KeyCode::Esc | KeyCode::Char('q') => return,
                    KeyCode::Char('j') | KeyCode::Down if count > 0 => {
                        domains.selected = (selected + 1) % count;
                    }
                    KeyCode::Char('k') | KeyCode::Up if count > 0 => {
                        domains.selected = (selected + count - 1) % count;
                    }
                    KeyCode::Char('a') if zone.is_some() => {
                        domains.mode = Mode::Add(AddForm::new());
                    }
                    KeyCode::Char('d') => {
                        if let Some(route) = routes.get(selected) {
                            domains.mode = Mode::Remove(route.hostname.clone());
                        }
                    }
                    _ => {}
                }
            }
            Mode::Remove(hostname) => match key {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let remove = domains.calls.remove;
                    domains.change(
                        format!("Removing {hostname}"),
                        format!("Removed {hostname}"),
                        None,
                        move || remove(&hostname),
                    );
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') | KeyCode::Esc => {}
                _ => domains.mode = Mode::Remove(hostname),
            },
            Mode::Add(form) => {
                self.handle_add_route(key, &mut domains, form, zone.as_deref().unwrap_or(""));
            }
            working => domains.mode = working,
        }
        self.screen = Screen::Domains(domains);
    }

    fn handle_add_route(
        &mut self,
        key: KeyCode,
        domains: &mut Domains,
        mut form: AddForm,
        zone: &str,
    ) {
        let choices = self.config.projects.len() + 1;
        match key {
            KeyCode::Esc => return,
            KeyCode::Tab | KeyCode::Down => form.row = (form.row + 1) % ROWS,
            KeyCode::BackTab | KeyCode::Up => form.row = (form.row + ROWS - 1) % ROWS,
            KeyCode::Enter if form.row != ROW_ADD => form.row += 1,
            KeyCode::Enter => match form.route(&self.config, zone) {
                Ok(route) => {
                    let add = domains.calls.add;
                    let force = form.replace;
                    form.error = None;
                    let hostname = route.hostname.clone();
                    domains.change(
                        format!("Adding {hostname}"),
                        format!("https://{hostname} now goes to {}", route.service),
                        Some(form),
                        move || add(route, force),
                    );
                    return;
                }
                Err(error) => form.error = Some(format!("{error:#}")),
            },
            key => {
                form.error = None;
                match (form.row, key) {
                    (ROW_NAME, key) => edit_input(key, &mut form.name),
                    (ROW_TARGET, key) => edit_input(key, &mut form.target),
                    (ROW_PROJECT, KeyCode::Right | KeyCode::Char(' ' | 'l')) => {
                        form.project = (form.project + 1) % choices;
                    }
                    (ROW_PROJECT, KeyCode::Left | KeyCode::Char('h')) => {
                        form.project = (form.project + choices - 1) % choices;
                    }
                    (ROW_REPLACE, KeyCode::Char(' ')) => form.replace = !form.replace,
                    _ => {}
                }
            }
        }
        domains.mode = Mode::Add(form);
    }

    // ----- drawing --------------------------------------------------------

    pub(super) fn render_domains(&self, f: &mut Frame, domains: &mut Domains) {
        let [header, body, message, hints] = screen_rows(f, 2);
        f.render_widget(Paragraph::new(Line::styled("Domains", bold())), header);

        let Some(tunnel) = &self.config.cloudflare_tunnel else {
            let lines = vec![
                Line::styled("Not connected to Cloudflare", bold()),
                Line::raw(""),
                Line::raw(
                    "A Cloudflare Tunnel serves each app on its own subdomain, without opening ports on this server.",
                ),
                Line::raw(""),
                Line::raw("Quit and run `webhookr init` to connect."),
            ];
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: true })
                    .block(pane("Subdomains")),
                body,
            );
            f.render_widget(Paragraph::new(key_hints(&[("esc", "back")])), hints);
            return;
        };

        let status = self.health_lines(domains);
        let [status_area, main] = Layout::vertical([
            Constraint::Length(status.len() as u16 + 2),
            Constraint::Fill(1),
        ])
        .areas(body);
        f.render_widget(Paragraph::new(status).block(pane("Status")), status_area);

        match &domains.mode {
            Mode::Add(form) => self.render_add_route(f, main, form, &tunnel.zone_name),
            Mode::Working(Change {
                form: Some(form), ..
            }) => self.render_add_route(f, main, form, &tunnel.zone_name),
            _ => self.render_routes(f, main, domains.selected),
        }

        let working = match &domains.mode {
            Mode::Working(change) => Some(format!("{} {}", self.spinner(), change.label)),
            _ => None,
        };
        let error = match (&domains.mode, &domains.message) {
            (Mode::Add(form), _) => form.error.as_deref(),
            (_, Some(Err(error))) => Some(error.as_str()),
            _ => None,
        };
        if let Some(text) = working {
            f.render_widget(Paragraph::new(Line::styled(text, accent())), message);
        } else if let Some(error) = error {
            render_error(f, body, message, error);
        } else if let Some(Ok(text)) = &domains.message {
            f.render_widget(
                Paragraph::new(Line::styled(text.as_str(), accent())),
                message,
            );
        }

        let keys: &[(&str, &str)] = match &domains.mode {
            Mode::Working(_) => &[("ctrl-c", "quit")],
            Mode::Add(form) => match form.row {
                ROW_PROJECT => &[("←/→", "choose"), ("tab", "move"), ("esc", "cancel")],
                ROW_REPLACE => &[("space", "toggle"), ("tab", "move"), ("esc", "cancel")],
                ROW_ADD => &[("enter", "add"), ("tab", "move"), ("esc", "cancel")],
                _ => &[("tab", "move"), ("enter", "next"), ("esc", "cancel")],
            },
            _ if routes(&self.config).is_empty() => &[("a", "add a subdomain"), ("esc", "back")],
            _ => &[
                ("j/k", "move"),
                ("a", "add"),
                ("d", "remove"),
                ("esc", "back"),
            ],
        };
        f.render_widget(Paragraph::new(key_hints(keys)), hints);

        if let Mode::Remove(hostname) = &domains.mode {
            let text = match purpose(&self.config, hostname) {
                Some("webhooks") => format!(
                    "GitHub sends webhooks to {hostname}. Without it, pushes no longer deploy."
                ),
                Some(_) => format!("The admin UI will no longer open at {hostname}."),
                None => format!("{hostname} stops working. The app itself keeps running."),
            };
            popup(
                f,
                &format!("Remove {hostname}?"),
                64,
                vec![Line::raw(text)],
                &[("y", "remove"), ("esc", "cancel")],
            );
        }
    }

    fn health_lines(&self, domains: &Domains) -> Vec<Line<'static>> {
        let Some((tunnel, registry)) = &domains.health else {
            return vec![Line::styled(format!("{} Checking", self.spinner()), dim())];
        };
        let state = |ok: bool, good: &str, bad: &str| {
            if ok {
                Span::styled(format!("● {good}"), Style::new().fg(GOOD))
            } else {
                Span::styled(format!("✕ {bad}"), bold().fg(BAD))
            }
        };
        let label = |text: &str| Span::styled(format!("{text:<11}"), dim());
        let zone = self
            .config
            .cloudflare_tunnel
            .as_ref()
            .map_or(String::new(), |t| t.zone_name.clone());
        let mut lines = vec![Line::from(vec![
            label("Tunnel"),
            state(tunnel.connector_running, "running", "not running"),
            Span::styled(format!("  {zone}"), dim()),
        ])];
        if !tunnel.token_stored {
            lines.push(error_line(
                "The Cloudflare token is missing. Run `webhookr init` to enter it again.",
            ));
        }
        if let Some(error) = &tunnel.last_error {
            lines.push(field("", error));
        }
        if let Some(ip) = &tunnel.ddns_ip {
            lines.push(field("Dynamic IP", ip));
        }
        if registry.installed {
            lines.push(Line::from(vec![
                label("Registry"),
                state(registry.running, "running", "not running"),
                Span::styled(
                    format!("  {}", registry.address.as_deref().unwrap_or_default()),
                    dim(),
                ),
            ]));
            if let Some(expires) = &registry.cert_expires {
                let day = expires.split('T').next().unwrap_or(expires);
                lines.push(field("Cert until", day));
            }
            if let Some(error) = &registry.last_error {
                lines.push(field("", error));
            }
        } else {
            lines.push(field("Registry", "not installed"));
        }
        lines
    }

    fn render_routes(&self, f: &mut Frame, area: Rect, selected: usize) {
        let routes = routes(&self.config);
        if routes.is_empty() {
            f.render_widget(
                Paragraph::new("No subdomains yet. Press a to send one to an app.")
                    .wrap(Wrap { trim: true })
                    .block(pane("Subdomains")),
                area,
            );
            return;
        }
        // Borders, padding and the selection bar take six columns.
        let width = area.width.saturating_sub(6) as usize;
        let names = routes
            .iter()
            .map(|route| route.hostname.chars().count())
            .max()
            .unwrap_or(0)
            .min(width / 2);
        let items: Vec<ListItem> = routes
            .iter()
            .map(|route| {
                let owner = match purpose(&self.config, &route.hostname) {
                    Some(purpose) => purpose.to_string(),
                    // A route can outlive its project; show the id then.
                    None => self
                        .config
                        .get(&route.project_id)
                        .map_or(route.project_id.clone(), |p| p.name.clone()),
                };
                ListItem::new(Line::from(vec![
                    Span::raw(format!("{:<names$}", clip(&route.hostname, names))),
                    Span::styled(format!("  {}", route.service), dim()),
                    Span::raw(format!("  {owner}")),
                ]))
            })
            .collect();
        let list = List::new(items)
            .block(pane("Subdomains"))
            .highlight_style(bold())
            .highlight_symbol(Span::styled("▌ ", accent()));
        let selected = selected.min(routes.len() - 1);
        let mut state = ListState::default().with_selected(Some(selected));
        f.render_stateful_widget(list, area, &mut state);
    }

    fn render_add_route(&self, f: &mut Frame, area: Rect, form: &AddForm, zone: &str) {
        let block = pane("Add a subdomain").border_style(accent());
        let width = (block.inner(area).width as usize).saturating_sub(16);
        let label = |row: usize, text: &str| {
            if form.row == row {
                [
                    Span::styled("▌ ", accent()),
                    Span::styled(format!("{text:<13}"), bold()),
                ]
            } else {
                [Span::raw("  "), Span::raw(format!("{text:<13}"))]
            }
        };
        let input = |row: usize, text: &str, input: &Input| {
            let mut spans = label(row, text).to_vec();
            if form.row == row {
                spans.extend(input_spans(input, width));
            } else {
                spans.push(Span::raw(clip(input.value(), width)));
            }
            Line::from(spans)
        };
        let note = |text: String| Line::styled(format!("{:15}{text}", ""), dim());

        let project = form
            .project
            .checked_sub(1)
            .and_then(|i| self.config.projects.get(i))
            .map_or("none", |p| p.name.as_str());
        let mut project_line = label(ROW_PROJECT, "Project").to_vec();
        project_line.push(Span::raw(format!("‹ {project} ›")));
        let tick = if form.replace { "[x]" } else { "[ ]" };
        let mut replace = label(ROW_REPLACE, "").to_vec();
        replace.push(Span::raw(format!("{tick} Replace an existing DNS record")));

        let name_note = match full_hostname(form.name.value(), zone) {
            Some(hostname) => format!("https://{hostname}"),
            None => format!("Such as app, for app.{zone}"),
        };
        let lines = vec![
            input(ROW_NAME, "Subdomain", &form.name),
            note(name_note),
            Line::from(project_line),
            input(ROW_TARGET, "App", &form.target),
            note("The port it listens on here, such as 3000, or a URL".into()),
            Line::from(replace),
            Line::from(vec![
                Span::styled(if form.row == ROW_ADD { "▌ " } else { "  " }, accent()),
                Span::styled("Add subdomain", accent()),
            ]),
        ];
        f.render_widget(Paragraph::new(lines).block(block), area);
    }
}

#[cfg(test)]
#[path = "domains_tests.rs"]
mod tests;
