//! Interactive management TUI for webhookr.
//!
//! One home screen: projects on the left, the selected one's details on the
//! right, and single keys that act on it. Everything else (the action list,
//! confirmations, credentials) opens on top of that, or replaces it while it
//! needs the whole terminal (the project form, server settings, a log).
//!
//! It reads and writes the shared [`config`] file directly, so changes made
//! here are picked up by the daemon on the next webhook.
//!
//! This file holds the state and the key handling; [`render`] draws it. The
//! setup wizard ([`crate::setup::tui`]) shares the text input and widgets.

mod domains;
pub(crate) mod render;

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::widgets::ListState;
use ratatui::Terminal;

use crate::config::{self, AppConfig, ProjectConfig, PRESETS};
use crate::state::{self, RunRecord};
use crate::util;

/// Everything the home screen can do: `(key, name, description)`. The key
/// works directly on the home screen, and Enter opens this list.
///
/// The first [`PROJECT_ACTIONS`] act on the selected project.
const ACTIONS: [(char, &str, &str); 13] = [
    ('u', "Pull & deploy", "Pull the branch, then run the deploy"),
    ('r', "Redeploy", "Run the deploy again without pulling"),
    ('l', "View log", "Output of the latest run, live while it runs"),
    ('s', "Webhook & secret", "Payload URL and secret; rotate the secret"),
    ('b', "Roll back", "Replay the latest successful run"),
    ('e', "Edit project", "Source, deployment and trigger settings"),
    ('d', "Remove project", "Delete the webhook route"),
    ('a', "Add project", "Register a checkout and deploy command"),
    ('t', "Domains", "Subdomain routes, tunnel and registry status"),
    ('w', "Server settings", "Web UI, ports and public domain"),
    ('c', "Clear cache", "Free disk space: Docker cache, old run logs"),
    ('v', "Update webhookr", "Install the published build if it is newer"),
    ('q', "Quit", "Leave webhookr; the daemon keeps running"),
];
const PROJECT_ACTIONS: usize = 7;

/// Runs kept per project for the history strip.
const HISTORY_RUNS: usize = 24;

/// Loop turns between looking for config changes made elsewhere: about a second.
const CONFIG_REFRESH_TICKS: usize = 8;

/// How much of a run's log to load: enough to scroll back through a build,
/// without re-reading megabytes on every tick while one is running.
const LOG_TAIL_BYTES: u64 = 512 * 1024;

/// Launch the interactive management TUI (blocks until the user quits).
pub fn run() -> Result<()> {
    let mut stdout = io::stdout();
    enable_raw_mode()?;
    // Restore the terminal no matter how we exit (normal, error, or panic).
    let _guard = Cleanup;
    execute!(stdout, EnterAlternateScreen)?;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    run_loop(&mut terminal)
}

/// RAII guard that restores the terminal on drop, so a clean exit is guaranteed
/// even when the loop bails out early with an error.
struct Cleanup;

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
    }
}

fn run_loop(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
    let config = config::load_config()?;
    let mut app = App::new(config);

    loop {
        app.tick();

        terminal.draw(|f| app.render(f))?;

        if event::poll(Duration::from_millis(120))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    // Ctrl-C always quits, as a friendly escape hatch.
                    if key.modifiers.contains(KeyModifiers::CONTROL) {
                        if key.code == KeyCode::Char('c') {
                            break;
                        }
                        // Any other Ctrl chord is not the bare letter: Ctrl-U
                        // must not be read as "pull & deploy".
                        continue;
                    }
                    if app.on_key(key.code)? {
                        break;
                    }
                }
            }
        }
    }

    Ok(())
}

// ----- screens -----------------------------------------------------------

/// Which screen is currently shown.
#[allow(clippy::large_enum_variant)]
enum Screen {
    Home,
    /// The action list, over the home screen.
    Actions { selected: usize },
    /// A question about one project, over the home screen.
    Confirm { ask: Ask, index: usize },
    ConfirmClearCache { all_images: bool },
    Key { index: usize },
    Wizard(Wizard),
    ServerSettings(ServerSettings),
    Log(LogView),
    Working(Task),
    /// Subdomain routes, tunnel and registry.
    Domains(domains::Domains),
}

/// What a [`Screen::Confirm`] is asking about.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Ask {
    Deploy,
    Redeploy,
    Rollback,
    Remove,
    RotateSecret,
}

impl Ask {
    /// Deploys take Enter as a yes. Anything that destroys something wants a
    /// deliberate `y`.
    fn accepts(self, key: KeyCode) -> bool {
        match key {
            KeyCode::Char('y') | KeyCode::Char('Y') => true,
            KeyCode::Enter => matches!(self, Ask::Deploy | Ask::Redeploy),
            _ => false,
        }
    }
}

/// A child `webhookr` process whose output is shown once it finishes.
struct Task {
    label: &'static str,
    output: Receiver<String>,
}

/// A scrollable log.
struct LogView {
    title: String,
    text: String,
    source: LogSource,
    /// First visible row, in rows as wrapped for the current width.
    scroll: usize,
    /// Stay on the newest line as output arrives.
    follow: bool,
    /// Furthest `scroll` can go and rows per page, as last drawn.
    max_scroll: usize,
    page: usize,
}

enum LogSource {
    /// Finished output; nothing left to read.
    Fixed,
    /// A run still in progress, re-read every tick.
    Live { project_id: String, run_id: String },
    /// A deploy was just launched and its run has not been recorded yet.
    Starting(Launch),
}

struct Launch {
    project_id: String,
    /// The project's newest run before the launch, to tell the new one apart.
    previous: Option<String>,
    child: Child,
    /// The child's stderr, for when it refuses to start a run at all.
    errors: fs::File,
}

impl LogView {
    fn new(title: String, text: String, source: LogSource) -> Self {
        Self {
            title,
            text,
            source,
            scroll: 0,
            follow: false,
            max_scroll: 0,
            page: 1,
        }
    }

    fn scroll_to(&mut self, row: usize) {
        self.scroll = row.min(self.max_scroll);
        // Reaching the end resumes following; moving off it stops.
        self.follow = self.scroll == self.max_scroll;
    }
}

// ----- wizard ------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Name,
    Path,
    Repository,
    Branch,
    WorkDir,
    Preset,
    Deploy,
    Profiles,
    Verify,
    Triggers,
    Confirm,
}

#[derive(Clone, Copy, PartialEq)]
enum BrowserTarget {
    Path,
    WorkDir,
}

/// The rows of the review step: one per [`step_group`], then Save.
const REVIEW_SAVE: usize = 8;

/// Which review row a step belongs to. Preset, compose file and profiles are
/// one decision (how to deploy), so they share a row.
fn step_group(step: Step) -> usize {
    match step {
        Step::Name => 0,
        Step::Path => 1,
        Step::Repository => 2,
        Step::Branch => 3,
        Step::WorkDir => 4,
        Step::Preset | Step::Deploy | Step::Profiles => 5,
        Step::Verify => 6,
        Step::Triggers => 7,
        Step::Confirm => REVIEW_SAVE,
    }
}

/// The step that starts editing a review row.
fn group_step(group: usize) -> Step {
    [
        Step::Name,
        Step::Path,
        Step::Repository,
        Step::Branch,
        Step::WorkDir,
        Step::Preset,
        Step::Verify,
        Step::Triggers,
    ][group]
}

/// Add/edit flow. Adding walks through every step and ends on the review;
/// editing starts on the review, where any row can be opened on its own.
///
/// The `id` is never edited by hand: it is derived
/// from the name on add, and immutable on edit.
struct Wizard {
    editing: Option<usize>,
    /// The project as it was when editing began, to tell what was changed.
    original: Option<ProjectConfig>,
    step: Step,
    /// Highlighted row of the review step.
    review: usize,
    /// A single row was opened from the review: leaving it returns there.
    from_review: bool,
    name: Input,
    path: Input,
    repository: Input,
    repo_autodetected: bool,
    branch: Input,
    working_dir: Input,
    command: Input,
    preset: usize,
    compose_file: Input,
    compose_profiles: Input,
    verify: usize, // 0 = github, 1 = token
    trigger_push: bool,
    trigger_merge: bool,
    /// PR source branches whose merges may trigger a deploy, comma-separated.
    merge_sources: Input,
    /// Whether the Triggers step's merge-sources field owns the keys (Tab).
    merge_edit: bool,
    browser: Option<DirBrowser>,
    browser_target: BrowserTarget,
    error: Option<String>,
    secret: String,
}

impl Wizard {
    fn new_add() -> Self {
        Self {
            editing: None,
            original: None,
            step: Step::Name,
            review: REVIEW_SAVE,
            from_review: false,
            name: Input::new(""),
            path: Input::new(""),
            repository: Input::new(""),
            repo_autodetected: false,
            branch: Input::new("main"),
            working_dir: Input::new(""),
            command: Input::new(""),
            preset: 0,
            compose_file: Input::new("compose.yaml"),
            compose_profiles: Input::new(""),
            verify: 0,
            trigger_push: false,
            trigger_merge: false,
            merge_sources: Input::new(""),
            merge_edit: false,
            browser: None,
            browser_target: BrowserTarget::Path,
            error: None,
            secret: util::generate_secret(),
        }
    }

    fn new_edit(p: &ProjectConfig, index: usize) -> Self {
        Self {
            editing: Some(index),
            original: Some(p.clone()),
            step: Step::Confirm,
            review: 0,
            from_review: false,
            name: Input::new(&p.name),
            path: Input::new(&p.path),
            repository: Input::new(&p.repository),
            repo_autodetected: false,
            branch: Input::new(&p.branch),
            working_dir: Input::new(&p.working_dir),
            command: Input::new(&p.command),
            preset: preset_index(&p.deploy_preset),
            compose_file: Input::new(&p.compose_file),
            compose_profiles: Input::new(&p.compose_profiles.join(",")),
            verify: if p.verify_mode == "token" { 1 } else { 0 },
            trigger_push: p.trigger_events.iter().any(|e| e == "push"),
            trigger_merge: p.trigger_events.iter().any(|e| e == "merge"),
            merge_sources: Input::new(&p.merge_sources.join(",")),
            merge_edit: false,
            browser: None,
            browser_target: BrowserTarget::Path,
            error: None,
            secret: p.secret.clone(),
        }
    }

    /// `project` with the form's fields filled in; everything the form does
    /// not show (tokens, database, extra branches, ...) stays as it was.
    fn apply_to(&self, mut project: ProjectConfig) -> ProjectConfig {
        let text = |input: &Input| input.value().trim().to_string();
        project.name = text(&self.name);
        project.path = text(&self.path);
        project.repository = text(&self.repository);
        project.branch = text(&self.branch);
        project.working_dir = text(&self.working_dir);
        project.deploy_preset = PRESETS[self.preset].0.to_string();
        project.command = text(&self.command);
        project.compose_file = text(&self.compose_file);
        project.compose_profiles = parse_profiles(self.compose_profiles.value());
        project.verify_mode = ["github", "token"][self.verify].to_string();
        project.trigger_events = [(self.trigger_push, "push"), (self.trigger_merge, "merge")]
            .into_iter()
            .filter(|(on, _)| *on)
            .map(|(_, event)| event.to_string())
            .collect();
        project.merge_sources = parse_profiles(self.merge_sources.value());
        project
    }

    /// Return to the review once the row opened from it is done, however it
    /// was left (`from` is the row the key arrived on).
    fn settle(&mut self, from: usize) {
        if self.from_review && step_group(self.step) != from {
            self.from_review = false;
            self.browser = None;
            self.step = Step::Confirm;
        }
    }
}

/// Network and domain settings screen: web UI toggle, web UI port/addr,
/// webhook listen port/addr, and public domain.
struct ServerSettings {
    focused: usize, // 0..=4
    web_enabled: bool,
    web_addr: Input,
    listen_addr: Input,
    domain: Input,
    /// Whether the web UI asks for a password.
    web_password: bool,
    error: Option<String>,
}

impl ServerSettings {
    fn new(config: &AppConfig, focused: usize) -> Self {
        Self {
            focused: focused.min(4),
            web_enabled: config.web.enabled,
            web_addr: Input::new(&config.web.listen_addr),
            listen_addr: Input::new(&config.listen_addr),
            domain: Input::new(config.domain.as_deref().unwrap_or("")),
            web_password: !config.web.password_hash.is_empty(),
            error: None,
        }
    }
}

// ----- text input --------------------------------------------------------

pub(crate) struct Input {
    buf: String,
    cursor: usize,
}

impl Input {
    pub(crate) fn new(s: &str) -> Self {
        Self {
            buf: s.to_string(),
            cursor: s.chars().count(),
        }
    }

    pub(crate) fn value(&self) -> &str {
        &self.buf
    }

    /// The same field with its text hidden, for drawing a secret.
    pub(crate) fn masked(&self) -> Self {
        Self {
            buf: "•".repeat(self.buf.chars().count()),
            cursor: self.cursor,
        }
    }

    fn insert(&mut self, c: char) {
        let at = self.cursor;
        let mut out = String::with_capacity(self.buf.len() + c.len_utf8());
        let mut done = false;
        for (i, ch) in self.buf.chars().enumerate() {
            if i == at {
                out.push(c);
                done = true;
            }
            out.push(ch);
        }
        if !done {
            out.push(c);
        }
        self.buf = out;
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let at = self.cursor - 1;
        let mut out = String::new();
        for (i, ch) in self.buf.chars().enumerate() {
            if i != at {
                out.push(ch);
            }
        }
        self.buf = out;
        self.cursor -= 1;
    }

    fn delete(&mut self) {
        let at = self.cursor;
        if at >= self.buf.chars().count() {
            return;
        }
        let mut out = String::new();
        for (i, ch) in self.buf.chars().enumerate() {
            if i != at {
                out.push(ch);
            }
        }
        self.buf = out;
    }

    fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn right(&mut self) {
        let n = self.buf.chars().count();
        if self.cursor < n {
            self.cursor += 1;
        }
    }

    fn home(&mut self) {
        self.cursor = 0;
    }

    fn end(&mut self) {
        self.cursor = self.buf.chars().count();
    }
}

// ----- directory browser -------------------------------------------------

enum DirEntry {
    /// "use this folder" — confirm the current directory.
    Current,
    /// ".." — go up one level.
    Up,
    /// A subdirectory to descend into.
    Dir(PathBuf),
}

enum EnterResult {
    Stay,
    Choose,
}

struct DirBrowser {
    cwd: PathBuf,
    entries: Vec<DirEntry>,
    selected: usize,
    error: Option<String>,
}

impl DirBrowser {
    fn new(start: &str) -> Self {
        let cwd = if start.is_empty() {
            home_or_root()
        } else {
            let p = PathBuf::from(start);
            if p.is_dir() {
                p
            } else {
                home_or_root()
            }
        };
        let mut b = Self {
            cwd,
            entries: Vec::new(),
            selected: 0,
            error: None,
        };
        b.refresh();
        b
    }

    fn refresh(&mut self) {
        self.entries.clear();
        self.entries.push(DirEntry::Current);
        if self.cwd.parent().is_some() {
            self.entries.push(DirEntry::Up);
        }
        let mut dirs: Vec<PathBuf> = match fs::read_dir(&self.cwd) {
            Ok(rd) => rd
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect(),
            Err(e) => {
                self.error = Some(format!("cannot read {}: {e}", self.cwd.display()));
                self.selected = 0;
                return;
            }
        };
        dirs.sort_by_key(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default()
        });
        for d in dirs {
            self.entries.push(DirEntry::Dir(d));
        }
        self.error = None;
        let first_dir = self
            .entries
            .iter()
            .position(|e| matches!(e, DirEntry::Dir(_)))
            .unwrap_or(0);
        self.selected = first_dir;
    }

    fn up(&mut self) {
        if let Some(parent) = self.cwd.parent() {
            let parent = parent.to_path_buf();
            if parent != self.cwd {
                self.cwd = parent;
                self.refresh();
            }
        }
    }

    fn jump(&mut self, p: PathBuf) {
        if p.is_dir() {
            self.cwd = p;
            self.refresh();
        }
    }

    fn move_sel(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let n = self.entries.len() as isize;
        self.selected = ((self.selected as isize + delta).rem_euclid(n)) as usize;
    }

    fn enter(&mut self) -> EnterResult {
        match self.entries.get(self.selected) {
            Some(DirEntry::Current) => EnterResult::Choose,
            Some(DirEntry::Up) => {
                self.up();
                EnterResult::Stay
            }
            Some(DirEntry::Dir(d)) => {
                self.cwd = d.clone();
                self.refresh();
                EnterResult::Stay
            }
            None => EnterResult::Stay,
        }
    }
}

fn home_or_root() -> PathBuf {
    dirs::home_dir()
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"))
}

// ----- app ---------------------------------------------------------------

struct App {
    config: AppConfig,
    screen: Screen,
    list_state: ListState,
    last_msg: Option<String>,
    /// Recent runs per project id, newest first.
    runs: HashMap<String, Vec<RunRecord>>,
    /// Counts loop iterations, for the running indicator.
    ticks: usize,
}

impl App {
    fn new(config: AppConfig) -> Self {
        let mut app = Self {
            config,
            screen: Screen::Home,
            list_state: ListState::default(),
            last_msg: None,
            runs: HashMap::new(),
            ticks: 0,
        };
        if !app.config.projects.is_empty() {
            app.list_state.select(Some(0));
        }
        app.refresh_runs();
        app
    }

    /// One turn of the loop: pick up whatever changed outside the TUI.
    fn tick(&mut self) {
        self.ticks = self.ticks.wrapping_add(1);
        self.refresh_runs();
        // Only where nothing holds a project index or a half-made edit.
        if matches!(self.screen, Screen::Home | Screen::Domains(_))
            && self.ticks.is_multiple_of(CONFIG_REFRESH_TICKS)
        {
            self.reload_config();
        }
        match std::mem::replace(&mut self.screen, Screen::Home) {
            Screen::Working(task) => {
                self.screen = match task.output.try_recv() {
                    Ok(text) => {
                        Screen::Log(LogView::new(task.label.to_string(), text, LogSource::Fixed))
                    }
                    Err(TryRecvError::Empty) => Screen::Working(task),
                    Err(TryRecvError::Disconnected) => {
                        self.last_msg = Some(format!("{} stopped unexpectedly", task.label));
                        Screen::Home
                    }
                };
            }
            Screen::Log(mut view) => {
                self.refresh_log(&mut view);
                self.screen = Screen::Log(view);
            }
            Screen::Domains(mut domains) => {
                if domains.tick() {
                    self.reload_config();
                }
                self.screen = Screen::Domains(domains);
            }
            other => self.screen = other,
        }
    }

    /// Take over what the daemon, the CLI or the web UI wrote since, keeping
    /// the same project selected.
    fn reload_config(&mut self) {
        // A file that does not parse right now is being edited by hand; the
        // last good copy stays on screen.
        let Ok(config) = config::load_config() else {
            return;
        };
        let selected = self
            .selected_index()
            .map(|index| self.config.projects[index].id.clone());
        self.config = config;
        let index = selected
            .and_then(|id| self.project_index(&id))
            .or(self.selected_index());
        self.list_state.select(index);
    }

    fn project_index(&self, id: &str) -> Option<usize> {
        self.config.projects.iter().position(|p| p.id == id)
    }

    /// Reload run history, grouped per project.
    fn refresh_runs(&mut self) {
        let mut runs: HashMap<String, Vec<RunRecord>> = HashMap::new();
        for run in state::load_runs() {
            let recent = runs.entry(run.project_id.clone()).or_default();
            if recent.len() < HISTORY_RUNS {
                recent.push(run);
            }
        }
        self.runs = runs;
    }

    fn latest(&self, project_id: &str) -> Option<&RunRecord> {
        self.runs.get(project_id)?.first()
    }

    fn selected_index(&self) -> Option<usize> {
        let last = self.config.projects.len().checked_sub(1)?;
        Some(self.list_state.selected().unwrap_or(0).min(last))
    }

    /// Move the selection by `delta`, wrapping around.
    fn move_selection(&mut self, delta: isize) {
        let Some(current) = self.selected_index() else {
            return;
        };
        let count = self.config.projects.len() as isize;
        let next = (current as isize + delta).rem_euclid(count);
        self.list_state.select(Some(next as usize));
    }

    // ----- key dispatch -------------------------------------------------

    /// Returns `Ok(true)` when the app should quit.
    ///
    /// The screen is swapped out for `Home` while its handler runs, so a
    /// handler puts back whatever should stay open.
    fn on_key(&mut self, key: KeyCode) -> Result<bool> {
        match std::mem::replace(&mut self.screen, Screen::Home) {
            Screen::Home => return Ok(self.handle_home(key)),
            Screen::Actions { selected } => return Ok(self.handle_actions(key, selected)),
            Screen::Confirm { ask, index } => self.handle_confirm(key, ask, index)?,
            Screen::ConfirmClearCache { all_images } => {
                self.handle_confirm_clear_cache(key, all_images)
            }
            Screen::Key { index } => self.handle_key(key, index),
            Screen::Wizard(w) => self.handle_wizard(key, w)?,
            Screen::ServerSettings(s) => self.handle_server_settings(key, s)?,
            Screen::Log(view) => self.handle_log(key, view),
            // Nothing to press while the child process works; Ctrl-C still quits.
            Screen::Working(task) => self.screen = Screen::Working(task),
            Screen::Domains(domains) => self.handle_domains(key, domains),
        }
        Ok(false)
    }

    fn handle_home(&mut self, key: KeyCode) -> bool {
        // A message answers the previous key; the next one clears it.
        self.last_msg = None;
        match key {
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Enter | KeyCode::Char('?') => {
                // With no project to act on, start on "Add project".
                let selected = match self.selected_index() {
                    Some(_) => 0,
                    None => PROJECT_ACTIONS,
                };
                self.screen = Screen::Actions { selected };
            }
            KeyCode::Char('g') => {
                self.screen = Screen::ServerSettings(ServerSettings::new(&self.config, 3));
            }
            KeyCode::Char(c) => return self.act(c),
            _ => {}
        }
        false
    }

    fn handle_actions(&mut self, key: KeyCode, selected: usize) -> bool {
        let count = ACTIONS.len();
        match key {
            KeyCode::Esc => {}
            KeyCode::Char('j') | KeyCode::Down => {
                self.screen = Screen::Actions {
                    selected: (selected + 1) % count,
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.screen = Screen::Actions {
                    selected: (selected + count - 1) % count,
                }
            }
            KeyCode::Enter => return self.act(ACTIONS[selected].0),
            KeyCode::Char(c) if ACTIONS.iter().any(|(k, _, _)| *k == c) => return self.act(c),
            _ => self.screen = Screen::Actions { selected },
        }
        false
    }

    /// Run the action bound to `key`; see [`ACTIONS`]. Returns true to quit.
    fn act(&mut self, key: char) -> bool {
        match key {
            'q' => return true,
            'a' => self.screen = Screen::Wizard(Wizard::new_add()),
            't' => self.screen = Screen::Domains(domains::Domains::new()),
            'w' => self.screen = Screen::ServerSettings(ServerSettings::new(&self.config, 0)),
            'c' => self.screen = Screen::ConfirmClearCache { all_images: false },
            'v' => self.start_task("Update webhookr", &["update"]),
            _ => {
                if !ACTIONS[..PROJECT_ACTIONS].iter().any(|(k, _, _)| *k == key) {
                    return false;
                }
                let Some(index) = self.selected_index() else {
                    self.last_msg = Some("No projects yet. Press a to add one.".to_string());
                    return false;
                };
                self.act_on_project(key, index);
            }
        }
        false
    }

    fn act_on_project(&mut self, key: char, index: usize) {
        let confirm = |ask| Screen::Confirm { ask, index };
        match key {
            'u' => self.screen = confirm(Ask::Deploy),
            'r' => self.screen = confirm(Ask::Redeploy),
            'd' => self.screen = confirm(Ask::Remove),
            'b' if self.rollback_target(index).is_some() => self.screen = confirm(Ask::Rollback),
            'b' => {
                self.last_msg =
                    Some("Can only roll back when the latest run succeeded".to_string());
            }
            'l' => self.open_log(index),
            's' => self.screen = Screen::Key { index },
            'e' => {
                let wizard = Wizard::new_edit(&self.config.projects[index], index);
                self.screen = Screen::Wizard(wizard);
            }
            _ => {}
        }
    }

    // ----- child processes ------------------------------------------------

    /// Run a `webhookr` subcommand and show its output when it finishes.
    ///
    /// Shells out rather than calling the code here: this loop is synchronous
    /// and running on an async runtime's thread, so the async work belongs in
    /// a child process. A thread waits for it so the screen keeps drawing.
    fn start_task(&mut self, label: &'static str, args: &[&str]) {
        let Ok(exe) = std::env::current_exe() else {
            self.last_msg = Some("Could not locate the webhookr binary".to_string());
            return;
        };
        let mut command = Command::new(exe);
        command.args(args).stdin(Stdio::null());
        let (tx, output) = mpsc::channel();
        std::thread::spawn(move || {
            let text = match command.output() {
                Ok(output) => {
                    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                    text.push_str(&String::from_utf8_lossy(&output.stderr));
                    if text.trim().is_empty() {
                        text = "Finished without any output.".to_string();
                    }
                    text
                }
                Err(error) => format!("could not run webhookr: {error}"),
            };
            // The receiver is gone only if the TUI is quitting.
            let _ = tx.send(util::strip_ansi(&text));
        });
        self.screen = Screen::Working(Task { label, output });
    }

    /// Start a run of a project in a child process and open its log.
    fn launch(&mut self, index: usize, args: &[&str]) {
        let project = &self.config.projects[index];
        let project_id = project.id.clone();
        let launched = std::env::current_exe().and_then(|exe| {
            let errors = scratch_file()?;
            // Output goes to a file, never a pipe: the deploy must survive the
            // TUI quitting, and writing to a closed pipe would kill it.
            let mut command = Command::new(exe);
            command
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(errors.try_clone()?);
            // For the same reason it gets its own session: closing the
            // terminal hangs up everything still attached to it.
            // Safety: setsid is async-signal-safe and touches no memory.
            unsafe {
                command.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            Ok((command.spawn()?, errors))
        });
        match launched {
            Ok((child, errors)) => {
                let launch = Launch {
                    previous: self.latest(&project_id).map(|run| run.id.clone()),
                    project_id,
                    child,
                    errors,
                };
                let mut view = LogView::new(
                    project.name.clone(),
                    String::new(),
                    LogSource::Starting(launch),
                );
                view.follow = true;
                self.screen = Screen::Log(view);
            }
            Err(error) => self.last_msg = Some(format!("Could not start webhookr: {error}")),
        }
    }

    // ----- confirmations --------------------------------------------------

    /// The run a rollback of this project would replay: its newest, and only
    /// when that succeeded and recorded a commit.
    fn rollback_target(&self, index: usize) -> Option<&RunRecord> {
        self.latest(&self.config.projects[index].id)
            .filter(|run| run.status == "success" && run.commit.is_some())
    }

    fn handle_confirm(&mut self, key: KeyCode, ask: Ask, index: usize) -> Result<()> {
        if ask.accepts(key) {
            return self.confirmed(ask, index);
        }
        match key {
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') | KeyCode::Esc => {
                if ask == Ask::RotateSecret {
                    self.screen = Screen::Key { index };
                }
            }
            _ => self.screen = Screen::Confirm { ask, index },
        }
        Ok(())
    }

    fn confirmed(&mut self, ask: Ask, index: usize) -> Result<()> {
        let id = self.config.projects[index].id.clone();
        match ask {
            Ask::Deploy => self.launch(index, &["run", "--id", &id]),
            Ask::Redeploy => self.launch(index, &["run", "--no-pull", "--id", &id]),
            Ask::Rollback => {
                let Some(run_id) = self.rollback_target(index).map(|run| run.id.clone()) else {
                    self.last_msg = Some("The latest run changed; nothing rolled back".to_string());
                    return Ok(());
                };
                // The database decision rides along as a flag because the
                // child's stdin is null and an interactive restore prompt
                // could never be answered. A dump the restore cannot find
                // then fails the rollback run itself.
                let db_flag = if self.config.projects[index].database.backups {
                    "--yes"
                } else {
                    "--no-db"
                };
                self.launch(index, &["rollback", &id, "--to", &run_id, db_flag]);
            }
            Ask::Remove => {
                let removed = config::update_config(|config| {
                    config.remove(&id);
                    Ok(())
                });
                self.reload_config();
                if let Err(error) = removed {
                    self.last_msg = Some(format!("Could not remove {id}: {error:#}"));
                    return Ok(());
                }
                // The stored deploy secrets go with the project; the config is
                // already saved, so a failed cleanup is reported, not fatal.
                let cleanup = crate::secrets::update(|store| {
                    store.remove_project(&id);
                    Ok(())
                });
                self.last_msg = Some(match cleanup {
                    Ok(()) => format!("Removed {id}"),
                    Err(error) => {
                        format!("Removed {id}, but not its stored secrets: {error:#}")
                    }
                });
            }
            Ask::RotateSecret => {
                let rotated = config::update_config(|config| {
                    let project = config.get_mut(&id).context("it was removed meanwhile")?;
                    project.secret = util::generate_secret();
                    Ok(())
                });
                self.reload_config();
                match (rotated, self.project_index(&id)) {
                    (Ok(()), Some(index)) => self.screen = Screen::Key { index },
                    (Err(error), _) => {
                        self.last_msg = Some(format!("Could not rotate the secret: {error:#}"));
                    }
                    (Ok(()), None) => {}
                }
            }
        }
        Ok(())
    }

    fn handle_confirm_clear_cache(&mut self, key: KeyCode, all_images: bool) {
        let mut args = vec!["clear-cache"];
        if all_images {
            args.push("--all");
        }
        match key {
            KeyCode::Char('a') | KeyCode::Char('A') | KeyCode::Char(' ') => {
                self.screen = Screen::ConfirmClearCache {
                    all_images: !all_images,
                };
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                args.push("--dry-run");
                self.start_task("Clear cache (dry run)", &args);
            }
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                self.start_task("Clear cache", &args);
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {}
            _ => self.screen = Screen::ConfirmClearCache { all_images },
        }
    }

    fn handle_key(&mut self, key: KeyCode, index: usize) {
        match key {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {}
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.screen = Screen::Confirm {
                    ask: Ask::RotateSecret,
                    index,
                };
            }
            _ => self.screen = Screen::Key { index },
        }
    }

    // ----- log ------------------------------------------------------------

    fn open_log(&mut self, index: usize) {
        let project = &self.config.projects[index];
        let Some(run) = self.latest(&project.id) else {
            self.last_msg = Some(format!("{} has not run yet", project.name));
            return;
        };
        let source = if run.status == "running" {
            LogSource::Live {
                project_id: project.id.clone(),
                run_id: run.id.clone(),
            }
        } else {
            LogSource::Fixed
        };
        let mut view = LogView::new(project.name.clone(), read_log(&run.id), source);
        // Open at the end: that is where the result, or the error, is.
        view.follow = true;
        self.screen = Screen::Log(view);
    }

    /// Bring a log view up to date with the run it is showing.
    fn refresh_log(&self, view: &mut LogView) {
        let next = match &mut view.source {
            LogSource::Fixed => return,
            LogSource::Live { project_id, run_id } => {
                view.text = read_log(run_id);
                let running = self
                    .runs
                    .get(project_id.as_str())
                    .and_then(|runs| runs.iter().find(|run| run.id == *run_id))
                    .is_some_and(|run| run.status == "running");
                if running {
                    return;
                }
                LogSource::Fixed
            }
            LogSource::Starting(launch) => {
                let started = self
                    .latest(&launch.project_id)
                    .filter(|run| Some(&run.id) != launch.previous.as_ref());
                if let Some(run) = started {
                    view.text = read_log(&run.id);
                    LogSource::Live {
                        project_id: launch.project_id.clone(),
                        run_id: run.id.clone(),
                    }
                } else if matches!(launch.child.try_wait(), Ok(None)) {
                    return;
                } else {
                    // Gone without recording a run: it refused to start (one
                    // already in progress, a missing checkout), and why is on
                    // its stderr.
                    let mut reason = String::new();
                    let _ = launch.errors.seek(SeekFrom::Start(0));
                    let _ = launch.errors.read_to_string(&mut reason);
                    view.text = format!("The run did not start.\n\n{}", util::strip_ansi(&reason));
                    LogSource::Fixed
                }
            }
        };
        view.source = next;
    }

    fn handle_log(&mut self, key: KeyCode, mut view: LogView) {
        match key {
            KeyCode::Char('q') | KeyCode::Esc => return,
            KeyCode::Char('j') | KeyCode::Down => view.scroll_to(view.scroll + 1),
            KeyCode::Char('k') | KeyCode::Up => view.scroll_to(view.scroll.saturating_sub(1)),
            KeyCode::PageDown | KeyCode::Char(' ') => view.scroll_to(view.scroll + view.page),
            KeyCode::PageUp => view.scroll_to(view.scroll.saturating_sub(view.page)),
            KeyCode::Home | KeyCode::Char('g') => view.scroll_to(0),
            KeyCode::End | KeyCode::Char('G') => view.scroll_to(usize::MAX),
            _ => {}
        }
        self.screen = Screen::Log(view);
    }

    // ----- wizard handling ----------------------------------------------

    fn handle_wizard(&mut self, key: KeyCode, mut w: Wizard) -> Result<()> {
        let from = step_group(w.step);
        // A directory browser is open: it owns the keys.
        if w.browser.is_some() {
            match key {
                KeyCode::Esc => {
                    w.browser = None;
                    w.step = match w.browser_target {
                        BrowserTarget::Path => Step::Path,
                        BrowserTarget::WorkDir => Step::WorkDir,
                    };
                }
                KeyCode::Char('c') => match w.browser_target {
                    BrowserTarget::Path => self.finish_path(&mut w),
                    BrowserTarget::WorkDir => self.finish_workdir(&mut w),
                },
                KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace => {
                    w.browser.as_mut().unwrap().up();
                }
                KeyCode::Char('j') | KeyCode::Down => w.browser.as_mut().unwrap().move_sel(1),
                KeyCode::Char('k') | KeyCode::Up => w.browser.as_mut().unwrap().move_sel(-1),
                KeyCode::Char('/') => w.browser.as_mut().unwrap().jump(PathBuf::from("/")),
                KeyCode::Char('~') => {
                    if let Some(h) = dirs::home_dir() {
                        w.browser.as_mut().unwrap().jump(h);
                    }
                }
                KeyCode::Enter => {
                    if let EnterResult::Choose = w.browser.as_mut().unwrap().enter() {
                        match w.browser_target {
                            BrowserTarget::Path => self.finish_path(&mut w),
                            BrowserTarget::WorkDir => self.finish_workdir(&mut w),
                        }
                    }
                }
                _ => {}
            }
            w.settle(from);
            self.screen = Screen::Wizard(w);
            return Ok(());
        }

        match w.step {
            Step::Name => match key {
                KeyCode::Esc if w.from_review => w.step = Step::Confirm,
                KeyCode::Esc => return Ok(()),
                KeyCode::Enter => {
                    if w.name.value().trim().is_empty() {
                        w.error = Some("A name is required".to_string());
                    } else {
                        w.error = None;
                        w.step = Step::Path;
                    }
                }
                key => edit_input(key, &mut w.name),
            },
            Step::Path => match key {
                KeyCode::Esc => w.step = Step::Name,
                KeyCode::Enter => {
                    if w.path.value().trim().is_empty() {
                        w.error = Some("An absolute checkout path is required".to_string());
                    } else {
                        w.error = None;
                        apply_git_autodetect(&mut w);
                        w.step = Step::Repository;
                    }
                }
                KeyCode::Tab => self.open_browser(&mut w),
                key => edit_input(key, &mut w.path),
            },
            Step::Repository => match key {
                KeyCode::Esc => w.step = Step::Path,
                KeyCode::Enter => {
                    w.error = None;
                    w.step = Step::Branch;
                }
                key => {
                    if matches!(
                        key,
                        KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
                    ) {
                        w.repo_autodetected = false;
                    }
                    edit_input(key, &mut w.repository);
                }
            },
            Step::Branch => match key {
                KeyCode::Esc => w.step = Step::Repository,
                KeyCode::Enter => {
                    w.error = None;
                    w.step = Step::WorkDir;
                }
                key => edit_input(key, &mut w.branch),
            },
            Step::WorkDir => match key {
                KeyCode::Esc => w.step = Step::Branch,
                KeyCode::Enter => {
                    w.error = None;
                    w.step = Step::Preset;
                }
                KeyCode::Tab => self.open_workdir_browser(&mut w),
                key => edit_input(key, &mut w.working_dir),
            },
            Step::Preset => match key {
                KeyCode::Esc => w.step = Step::WorkDir,
                KeyCode::Char('j') | KeyCode::Down | KeyCode::Right => {
                    w.preset = (w.preset + 1) % PRESETS.len();
                }
                KeyCode::Char('k') | KeyCode::Up | KeyCode::Left => {
                    w.preset = (w.preset + PRESETS.len() - 1) % PRESETS.len();
                }
                KeyCode::Enter => {
                    w.error = None;
                    w.step = Step::Deploy;
                }
                _ => {}
            },
            Step::Deploy => {
                let input = if PRESETS[w.preset].0 == "custom" {
                    &mut w.command
                } else {
                    &mut w.compose_file
                };
                match key {
                    KeyCode::Esc => w.step = Step::Preset,
                    KeyCode::Enter => {
                        w.error = None;
                        w.step = if PRESETS[w.preset].0 == "custom" {
                            Step::Verify
                        } else {
                            Step::Profiles
                        };
                    }
                    key => edit_input(key, input),
                }
            }
            Step::Profiles => match key {
                KeyCode::Esc => w.step = Step::Deploy,
                KeyCode::Enter => {
                    w.error = None;
                    w.step = Step::Verify;
                }
                key => edit_input(key, &mut w.compose_profiles),
            },
            Step::Verify => match key {
                KeyCode::Esc => {
                    w.step = if PRESETS[w.preset].0 == "custom" {
                        Step::Deploy
                    } else {
                        Step::Profiles
                    }
                }
                KeyCode::Char('j')
                | KeyCode::Down
                | KeyCode::Right
                | KeyCode::Char('k')
                | KeyCode::Up
                | KeyCode::Left => {
                    w.verify = (w.verify + 1) % 2;
                }
                KeyCode::Enter => {
                    w.error = None;
                    w.step = Step::Triggers;
                }
                _ => {}
            },
            Step::Triggers => match key {
                KeyCode::Esc => w.step = Step::Verify,
                KeyCode::Tab => w.merge_edit = !w.merge_edit,
                // The number keys only toggle while the merge-sources field
                // is unfocused; editing, they are text.
                KeyCode::Char('1') if !w.merge_edit => w.trigger_push = !w.trigger_push,
                KeyCode::Char('2') if !w.merge_edit => w.trigger_merge = !w.trigger_merge,
                KeyCode::Enter => {
                    w.error = None;
                    w.merge_edit = false;
                    w.step = Step::Confirm;
                }
                key if w.merge_edit => edit_input(key, &mut w.merge_sources),
                _ => {}
            },
            Step::Confirm => match key {
                // Editing began here, so there is no previous step: leave
                // without saving.
                KeyCode::Esc if w.editing.is_some() => return Ok(()),
                KeyCode::Esc => w.step = Step::Triggers,
                KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => {
                    w.review = (w.review + 1) % (REVIEW_SAVE + 1);
                }
                KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => {
                    w.review = (w.review + REVIEW_SAVE) % (REVIEW_SAVE + 1);
                }
                KeyCode::Enter if w.review != REVIEW_SAVE => {
                    w.error = None;
                    w.from_review = true;
                    w.step = group_step(w.review);
                    self.screen = Screen::Wizard(w);
                    return Ok(());
                }
                KeyCode::Enter | KeyCode::Char('s') => {
                    match save_project(&w) {
                        Ok(id) => {
                            self.reload_config();
                            if w.original.is_some() {
                                self.last_msg = Some("Project saved".to_string());
                            } else if let Some(index) = self.project_index(&id) {
                                self.list_state.select(Some(index));
                                // The next step is pasting these into GitHub.
                                self.last_msg = Some("Project added".to_string());
                                self.screen = Screen::Key { index };
                            }
                        }
                        Err(e) => {
                            w.error = Some(format!("{e:#}"));
                            self.screen = Screen::Wizard(w);
                        }
                    }
                    return Ok(());
                }
                _ => {}
            },
        }
        w.settle(from);
        self.screen = Screen::Wizard(w);
        Ok(())
    }

    /// Open the directory browser for the `path` field and move to `Step::Path`.
    fn open_browser(&mut self, w: &mut Wizard) {
        let start = w.path.value().to_string();
        let mut b = DirBrowser::new(&start);
        if !start.trim().is_empty() {
            // Existing path: preselect "use this folder" so Enter keeps it.
            b.selected = 0;
        }
        w.browser_target = BrowserTarget::Path;
        w.browser = Some(b);
        w.step = Step::Path;
    }

    /// Open the directory browser for `working_dir`, starting inside `path`
    /// (or `path / working_dir` when set).
    fn open_workdir_browser(&mut self, w: &mut Wizard) {
        let project_root = w.path.value().trim();
        let wd = w.working_dir.value().trim();
        let candidate = if wd.is_empty() {
            PathBuf::from(project_root)
        } else if Path::new(wd).is_absolute() {
            PathBuf::from(wd)
        } else {
            PathBuf::from(project_root).join(wd)
        };
        let start = if candidate.is_dir() {
            candidate
        } else {
            PathBuf::from(project_root)
        };
        let mut b = DirBrowser::new(&start.to_string_lossy());
        if !wd.is_empty() && start.is_dir() {
            b.selected = 0;
        }
        w.browser_target = BrowserTarget::WorkDir;
        w.browser = Some(b);
        w.step = Step::WorkDir;
    }

    /// Accept the browser's current directory as the path and advance.
    fn finish_path(&mut self, w: &mut Wizard) {
        if let Some(b) = w.browser.take() {
            w.path = Input::new(&b.cwd.to_string_lossy());
        }
        apply_git_autodetect(w);
        w.error = None;
        w.step = Step::Repository;
    }

    /// Accept the browser's current directory as the working directory and advance.
    fn finish_workdir(&mut self, w: &mut Wizard) {
        if let Some(b) = w.browser.take() {
            let value = compute_workdir_value(w.path.value(), &b.cwd);
            w.working_dir = Input::new(&value);
        }
        w.error = None;
        w.step = Step::Preset;
    }

    fn handle_server_settings(&mut self, key: KeyCode, mut s: ServerSettings) -> Result<()> {
        match key {
            KeyCode::Esc => return Ok(()),
            KeyCode::Up | KeyCode::BackTab => {
                s.focused = (s.focused + 4) % 5;
            }
            KeyCode::Down | KeyCode::Tab => {
                s.focused = (s.focused + 1) % 5;
            }
            _ => match s.focused {
                0 if matches!(key, KeyCode::Char(' ') | KeyCode::Enter) => {
                    s.web_enabled = !s.web_enabled;
                    s.error = None;
                }
                1..=3 if key == KeyCode::Enter => {
                    s.focused += 1;
                }
                1 => {
                    s.error = None;
                    edit_input(key, &mut s.web_addr);
                }
                2 => {
                    s.error = None;
                    edit_input(key, &mut s.listen_addr);
                }
                3 => {
                    s.error = None;
                    edit_input(key, &mut s.domain);
                }
                4 if key == KeyCode::Enter => match self.save_server_settings(&s) {
                    Ok(msg) => {
                        self.last_msg = Some(msg);
                        return Ok(());
                    }
                    Err(err) => s.error = Some(format!("{err:#}")),
                },
                _ => {}
            },
        }
        self.screen = Screen::ServerSettings(s);
        Ok(())
    }

    fn save_server_settings(&mut self, s: &ServerSettings) -> Result<String> {
        let web_addr = config::parse_port_or_addr(s.web_addr.value(), &self.config.web.listen_addr)?;
        let listen_addr =
            config::parse_port_or_addr(s.listen_addr.value(), &self.config.listen_addr)?;
        let domain = config::validate_domain(s.domain.value())?;

        let mut next_web = self.config.web.clone();
        next_web.enabled = s.web_enabled;
        next_web.listen_addr = web_addr;
        next_web.validate(&listen_addr)?;

        let listener_changed = next_web.enabled != self.config.web.enabled
            || next_web.listen_addr != self.config.web.listen_addr
            || listen_addr != self.config.listen_addr;
        let domain_changed = domain != self.config.domain;

        // Only what was changed here: the file may hold newer values for the
        // rest, such as a domain the setup wizard just set.
        let before = &self.config;
        config::update_config(|config| {
            if next_web.enabled != before.web.enabled {
                config.web.enabled = next_web.enabled;
            }
            if next_web.listen_addr != before.web.listen_addr {
                config.web.listen_addr = next_web.listen_addr;
            }
            if listen_addr != before.listen_addr {
                config.listen_addr = listen_addr;
            }
            if domain_changed {
                config.domain = domain;
            }
            config.web.validate(&config.listen_addr)
        })?;
        self.reload_config();

        Ok(match (listener_changed, domain_changed) {
            (true, true) => {
                "settings saved — webhook URLs updated; restart daemon for listener changes to take effect"
                    .to_string()
            }
            (true, false) => {
                "settings saved — restart daemon for listener changes to take effect".to_string()
            }
            (false, true) => "settings saved — webhook URLs updated".to_string(),
            (false, false) => "settings saved".to_string(),
        })
    }
}

// ----- free helpers ------------------------------------------------------

/// Write the project form to the config file; returns the project's id.
///
/// Only the fields that were changed in the form are written, onto the project
/// as it is stored now: this screen's copy may be minutes old, and the web UI,
/// the CLI or the daemon may have changed the rest since.
fn save_project(w: &Wizard) -> Result<String> {
    let Some(before) = &w.original else {
        let project = w.apply_to(ProjectConfig::new(
            slugify(w.name.value()),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            w.secret.clone(),
            String::new(),
        ));
        project.validate()?;
        let id = project.id.clone();
        config::update_config(|config| {
            // Saving would replace the other project, secret and all.
            if config.get(&id).is_some() {
                bail!("A project with the id {id} already exists; pick another name");
            }
            config.upsert(project);
            Ok(())
        })?;
        return Ok(id);
    };

    let after = w.apply_to(before.clone());
    config::update_config(|config| {
        let project = config
            .get_mut(&before.id)
            .context("This project was removed meanwhile")?;
        macro_rules! take_changed {
            ($($field:ident),+) => {
                $(if after.$field != before.$field {
                    project.$field.clone_from(&after.$field);
                })+
            };
        }
        take_changed!(
            name,
            path,
            repository,
            branch,
            working_dir,
            deploy_preset,
            command,
            compose_file,
            compose_profiles,
            verify_mode,
            trigger_events,
            merge_sources
        );
        project.validate()
    })?;
    Ok(before.id.clone())
}

/// The part of a run's log the TUI shows.
fn read_log(run_id: &str) -> String {
    util::strip_ansi(&state::read_run_log_tail(run_id, LOG_TAIL_BYTES))
}

/// An open temporary file with no name on disk, so nothing is left behind.
fn scratch_file() -> io::Result<fs::File> {
    let path = std::env::temp_dir().join(format!("webhookr-{}.err", util::new_run_id()));
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    fs::remove_file(&path)?;
    Ok(file)
}

/// Convert a display name into a URL-friendly slug.
fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in input.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "project".to_string()
    } else {
        out
    }
}

/// Inspect `w.path` and pre-fill empty repository (and branch/compose file
/// when adding a new project) from the detected git folder.
fn apply_git_autodetect(w: &mut Wizard) {
    let path = w.path.value().trim();
    if path.is_empty() {
        return;
    }
    let detected = util::detect_git_folder(Path::new(path));
    if w.repository.value().trim().is_empty() {
        if let Some(repo) = detected.repository {
            w.repository = Input::new(&repo);
            w.repo_autodetected = true;
        }
    }
    if w.editing.is_none() {
        if let Some(branch) = detected.branch {
            w.branch = Input::new(&branch);
        }
        if let Some(file) = detected.compose_file {
            w.compose_file = Input::new(&file);
        }
    }
}

/// Compute the stored `working_dir` from a folder picked in `DirBrowser`.
///
/// Equal to `project_path` becomes `""`; a child of `project_path` becomes a
/// relative path (e.g. `apps/api`); anything outside stays absolute.
fn compute_workdir_value(project_path: &str, chosen: &Path) -> String {
    let base = Path::new(project_path.trim());
    if let Ok(rel) = chosen.strip_prefix(base) {
        if rel.as_os_str().is_empty() {
            return String::new();
        }
        return rel.to_string_lossy().into_owned();
    }
    if let (Ok(canon_base), Ok(canon_chosen)) = (fs::canonicalize(base), fs::canonicalize(chosen)) {
        if let Ok(rel) = canon_chosen.strip_prefix(&canon_base) {
            if rel.as_os_str().is_empty() {
                return String::new();
            }
            return rel.to_string_lossy().into_owned();
        }
    }
    chosen.to_string_lossy().into_owned()
}

pub(crate) fn edit_input(key: KeyCode, input: &mut Input) {
    match key {
        KeyCode::Char(c) => input.insert(c),
        KeyCode::Backspace => input.backspace(),
        KeyCode::Delete => input.delete(),
        KeyCode::Left => input.left(),
        KeyCode::Right => input.right(),
        KeyCode::Home => input.home(),
        KeyCode::End => input.end(),
        _ => {}
    }
}

fn parse_profiles(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|profile| !profile.is_empty())
        .map(str::to_string)
        .collect()
}

fn preset_index(value: &str) -> usize {
    PRESETS
        .iter()
        .position(|preset| preset.0 == value)
        .unwrap_or(3)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;
    use std::process::Command;

    use crossterm::event::KeyCode;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::{
        apply_git_autodetect, compute_workdir_value, App, Ask, Input, LogSource, LogView, Screen,
        ServerSettings, Step, Wizard, ACTIONS, REVIEW_SAVE,
    };
    use crate::state::RunRecord;
    use crate::config::{self, AppConfig, ProjectConfig};
    use crate::util;

    /// An app with one project, one successful run, and no files behind it.
    fn app_with_project() -> App {
        let mut project = ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/srv/site".into(),
            "main".into(),
            "./deploy.sh".into(),
            "test-secret".into(),
            "github".into(),
        );
        project.repository = "https://github.com/me/site.git".into();
        let mut app = App::new(AppConfig {
            projects: vec![project],
            ..Default::default()
        });
        app.runs.insert(
            "site".into(),
            vec![RunRecord {
                id: "run-1".into(),
                project_id: "site".into(),
                started_at: util::now_iso(),
                finished_at: None,
                status: "success".into(),
                duration_ms: 1200,
                message: "deployed".into(),
                commit: Some("abcdef0123456789".into()),
                author: None,
                triggered_by: None,
                telegram: None,
                rollback_to: None,
                branch: None,
            }],
        );
        app
    }

    /// The screen as text, one line per row.
    fn draw(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buffer = terminal.backend().buffer();
        buffer
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>() + "\n")
            .collect()
    }

    fn press(app: &mut App, keys: &[KeyCode]) {
        for key in keys {
            assert!(!app.on_key(*key).unwrap(), "{key:?} quit the app");
        }
    }

    #[test]
    fn action_keys_are_unique() {
        let keys: HashSet<char> = ACTIONS.iter().map(|(key, _, _)| *key).collect();
        assert_eq!(keys.len(), ACTIONS.len());
        // The action list navigates with j/k, so neither can be an action.
        assert!(!keys.contains(&'j') && !keys.contains(&'k'));
    }

    #[test]
    fn home_shows_the_selected_project_at_80_columns() {
        let mut app = app_with_project();
        let screen = draw(&mut app, 80, 24);
        for text in ["Site", "deployed", "/srv/site", "u deploy", "q quit"] {
            assert!(screen.contains(text), "missing {text:?}:\n{screen}");
        }
    }

    #[test]
    fn every_screen_draws_in_a_tiny_terminal() {
        let screens: [fn(&mut App); 9] = [
            |_| {},
            |app| app.screen = Screen::Actions { selected: 11 },
            |app| app.screen = Screen::Confirm { ask: Ask::Rollback, index: 0 },
            |app| app.screen = Screen::ConfirmClearCache { all_images: true },
            |app| app.screen = Screen::Key { index: 0 },
            |app| app.screen = Screen::Wizard(Wizard::new_add()),
            |app| app.screen = Screen::Wizard(Wizard::new_edit(&app.config.projects[0], 0)),
            |app| app.screen = Screen::ServerSettings(ServerSettings::new(&app.config, 1)),
            |app| {
                let text = "a line longer than the terminal is wide\n".repeat(50);
                app.screen = Screen::Log(LogView::new("Site".into(), text, LogSource::Fixed));
            },
        ];
        for (width, height) in [(1, 1), (12, 4), (40, 10), (80, 24), (200, 60)] {
            for open in screens {
                let mut app = app_with_project();
                open(&mut app);
                draw(&mut app, width, height);
            }
            draw(&mut App::new(AppConfig::default()), width, height);
        }
    }

    #[test]
    fn deploying_and_removing_ask_first() {
        let mut app = app_with_project();
        for (key, ask) in [
            ('u', Ask::Deploy),
            ('r', Ask::Redeploy),
            ('b', Ask::Rollback),
            ('d', Ask::Remove),
        ] {
            press(&mut app, &[KeyCode::Char(key)]);
            assert!(
                matches!(app.screen, Screen::Confirm { ask: got, index: 0 } if got == ask),
                "{key} should ask"
            );
            press(&mut app, &[KeyCode::Esc]);
            assert!(matches!(app.screen, Screen::Home));
        }
        // Enter is not enough to remove a project.
        press(&mut app, &[KeyCode::Char('d'), KeyCode::Enter]);
        assert!(matches!(app.screen, Screen::Confirm { .. }));
        assert_eq!(app.config.projects.len(), 1);
    }

    #[test]
    fn rollback_needs_a_successful_latest_run() {
        let mut app = app_with_project();
        app.runs.get_mut("site").unwrap()[0].status = "failed".into();
        press(&mut app, &[KeyCode::Char('b')]);
        assert!(matches!(app.screen, Screen::Home));
        assert!(app.last_msg.as_deref().unwrap().contains("roll back"));
    }

    #[test]
    fn project_keys_without_projects_explain_themselves() {
        let mut app = App::new(AppConfig::default());
        press(&mut app, &[KeyCode::Char('u')]);
        assert!(matches!(app.screen, Screen::Home));
        assert!(app.last_msg.as_deref().unwrap().contains("add one"));
        press(&mut app, &[KeyCode::Enter, KeyCode::Enter]);
        assert!(matches!(app.screen, Screen::Wizard(_)), "starts on Add project");
    }

    #[test]
    fn editing_opens_one_field_and_returns_to_the_review() {
        let mut app = app_with_project();
        let wizard = |app: &App| match &app.screen {
            Screen::Wizard(w) => (w.step == Step::Confirm, w.review, w.branch.value().to_string()),
            _ => panic!("the wizard closed"),
        };
        press(&mut app, &[KeyCode::Char('e')]);
        assert_eq!(wizard(&app), (true, 0, "main".into()));

        // Down to Branch, open it, type, and Enter comes straight back.
        press(&mut app, &[KeyCode::Down, KeyCode::Down, KeyCode::Down, KeyCode::Enter]);
        assert!(!wizard(&app).0);
        press(&mut app, &[KeyCode::Char('2'), KeyCode::Enter]);
        assert_eq!(wizard(&app), (true, 3, "main2".into()));

        // The deploy row spans several steps; Enter walks through all of them.
        press(&mut app, &[KeyCode::Down, KeyCode::Down, KeyCode::Enter, KeyCode::Enter]);
        assert!(!wizard(&app).0, "still on the command step");
        press(&mut app, &[KeyCode::Enter]);
        assert!(wizard(&app).0);

        // Esc from the name field also returns to the review, not home.
        for _ in 0..5 {
            press(&mut app, &[KeyCode::Up]);
        }
        press(&mut app, &[KeyCode::Enter, KeyCode::Esc]);
        assert_eq!(wizard(&app).1, 0);
        press(&mut app, &[KeyCode::Up]);
        assert_eq!(wizard(&app).1, REVIEW_SAVE);
        press(&mut app, &[KeyCode::Esc]);
        assert!(matches!(app.screen, Screen::Home));
        assert_eq!(app.config.projects[0].branch, "main", "Esc discards");
    }

    #[test]
    fn log_follows_until_scrolled_and_resumes_at_the_end() {
        let mut app = app_with_project();
        let mut view = LogView::new("Site".into(), "line\n".repeat(100), LogSource::Fixed);
        view.follow = true;
        app.screen = Screen::Log(view);
        let state = |app: &App| match &app.screen {
            Screen::Log(v) => (v.scroll, v.max_scroll, v.follow),
            _ => panic!("the log closed"),
        };
        draw(&mut app, 80, 24);
        let (scroll, max, follow) = state(&app);
        assert!(max > 0 && scroll == max && follow);
        press(&mut app, &[KeyCode::Up]);
        draw(&mut app, 80, 24);
        assert_eq!(state(&app), (max - 1, max, false));
        press(&mut app, &[KeyCode::End]);
        assert_eq!(state(&app), (max, max, true));
        press(&mut app, &[KeyCode::Char('g')]);
        assert_eq!(state(&app), (0, max, false));
    }

    #[test]
    fn compute_workdir_value_handles_root_child_and_outside_paths() {
        assert_eq!(compute_workdir_value("/srv/app", Path::new("/srv/app")), "");
        assert_eq!(compute_workdir_value("/srv/app/", Path::new("/srv/app")), "");
        assert_eq!(
            compute_workdir_value("/srv/app", Path::new("/srv/app/apps/api")),
            "apps/api"
        );
        assert_eq!(
            compute_workdir_value("/srv/app", Path::new("/opt/other")),
            "/opt/other"
        );
    }

    #[test]
    fn server_settings_validates_and_saves_ports_and_domain() {
        let _guard = util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("webhookr-tui-test-{}", util::new_run_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let prev = std::env::var_os("WEBHOOKR_CONFIG_DIR");
        // Safety: serialized under CONFIG_DIR_TEST_LOCK for the test binary.
        unsafe { std::env::set_var("WEBHOOKR_CONFIG_DIR", &dir) };

        let mut app = App::new(AppConfig::default());

        // Port collision must fail and leave config untouched.
        let mut collision = ServerSettings::new(&app.config, 1);
        collision.web_addr = Input::new("9000");
        let err = app.save_server_settings(&collision).unwrap_err();
        assert!(format!("{err:#}").contains("collides"));
        assert!(!app.config.web.enabled);

        // Invalid domain must fail and leave config untouched.
        let mut bad_domain = ServerSettings::new(&app.config, 3);
        bad_domain.domain = Input::new("https://hooks.example.com/extra");
        assert!(app.save_server_settings(&bad_domain).is_err());
        assert!(app.config.domain.is_none());

        // Valid edits: bare web port, host:port webhook addr, web enabled, domain normalized.
        let mut valid = ServerSettings::new(&app.config, 0);
        valid.web_enabled = true;
        valid.web_addr = Input::new("9005");
        valid.listen_addr = Input::new("0.0.0.0:9100");
        valid.domain = Input::new("https://Hooks.Example.Com/");
        let msg = app.save_server_settings(&valid).unwrap();
        assert!(msg.contains("restart daemon for listener changes to take effect"));
        assert!(msg.contains("webhook URLs updated"));

        assert!(app.config.web.enabled);
        assert_eq!(app.config.web.listen_addr, "127.0.0.1:9005");
        assert_eq!(app.config.listen_addr, "0.0.0.0:9100");
        assert_eq!(app.config.domain.as_deref(), Some("hooks.example.com"));

        let reloaded = config::load_config().unwrap();
        assert_eq!(reloaded.web.listen_addr, "127.0.0.1:9005");
        assert_eq!(reloaded.listen_addr, "0.0.0.0:9100");
        assert_eq!(reloaded.domain.as_deref(), Some("hooks.example.com"));

        // Clearing domain reports URL update without listener restart note.
        let mut clear_domain = ServerSettings::new(&app.config, 3);
        clear_domain.domain = Input::new("");
        let msg = app.save_server_settings(&clear_domain).unwrap();
        assert!(msg.contains("webhook URLs updated"));
        assert!(!msg.contains("restart daemon"));
        assert!(app.config.domain.is_none());

        match prev {
            Some(v) => unsafe { std::env::set_var("WEBHOOKR_CONFIG_DIR", v) },
            None => unsafe { std::env::remove_var("WEBHOOKR_CONFIG_DIR") },
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_git_autodetect_prefills_new_wizard_and_respects_existing_values() {
        let root = std::env::temp_dir().join(format!("webhookr-tui-git-{}", util::new_run_id()));
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-b", "trunk"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://ghp_secret@github.com/me/site.git",
        ]);
        std::fs::write(root.join("compose.yml"), "services: {}\n").unwrap();

        let mut w = Wizard::new_add();
        w.path = Input::new(&root.to_string_lossy());
        apply_git_autodetect(&mut w);
        assert_eq!(w.repository.value(), "https://github.com/me/site.git");
        assert!(w.repo_autodetected);
        assert_eq!(w.branch.value(), "trunk");
        assert_eq!(w.compose_file.value(), "compose.yml");

        // When repository is already set, autodetect keeps it and does not mark autodetected.
        let mut w2 = Wizard::new_add();
        w2.path = Input::new(&root.to_string_lossy());
        w2.repository = Input::new("git@github.com:me/custom.git");
        apply_git_autodetect(&mut w2);
        assert_eq!(w2.repository.value(), "git@github.com:me/custom.git");
        assert!(!w2.repo_autodetected);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clear_cache_confirm_screen_toggles_all_images_and_cancels() {
        let mut app = App::new(AppConfig::default());
        assert!(!app.on_key(KeyCode::Char('c')).unwrap());
        assert!(matches!(
            app.screen,
            Screen::ConfirmClearCache { all_images: false }
        ));

        assert!(!app.on_key(KeyCode::Char('a')).unwrap());
        assert!(matches!(
            app.screen,
            Screen::ConfirmClearCache { all_images: true }
        ));

        assert!(!app.on_key(KeyCode::Char(' ')).unwrap());
        assert!(matches!(
            app.screen,
            Screen::ConfirmClearCache { all_images: false }
        ));

        assert!(!app.on_key(KeyCode::Esc).unwrap());
        assert!(matches!(app.screen, Screen::Home));
    }
}
