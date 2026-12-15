//! Interactive management TUI for webhookr.
//!
//! A menu-driven terminal UI for browsing, adding, editing, deleting,
//! triggering, and inspecting the logs of webhook projects. It reads and
//! writes the shared [`config`] file directly, so changes made here are picked
//! up by the daemon on the next webhook.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use crate::config::{self, webhook_url, AppConfig, ProjectConfig, PRESETS};
use crate::disk;
use crate::state;
use crate::update;
use crate::util;

// ----- palette -----------------------------------------------------------

const ACCENT: Color = Color::LightCyan;
const MUTED: Color = Color::DarkGray;
const GOOD: Color = Color::Green;
const WARN: Color = Color::Yellow;
const BAD: Color = Color::LightRed;
const TEXT: Color = Color::Gray;

// ----- menu --------------------------------------------------------------

const MENU: [(&str, &str, &str); 12] = [
    ("+", "Add project", "Register a checkout and deploy command"),
    ("U", "Update app", "Clone or pull source, then deploy"),
    (">", "Run deployment", "Deploy again without pulling source"),
    ("=", "List projects", "Inspect configured webhook routes"),
    ("~", "Edit project", "Change source or deployment settings"),
    ("@", "Show secret", "Reveal or rotate webhook credentials"),
    ("G", "Public domain", "Set domain used in webhook URLs"),
    ("-", "Remove project", "Delete a configured route"),
    ("#", "View run log", "Read output from the latest run"),
    (
        "W",
        "Web UI & ports",
        "Toggle web UI, change web UI or webhook port",
    ),
    (
        "^",
        "Update webhookr",
        "Check for a newer build and install it",
    ),
    (
        "C",
        "Clear cache",
        "Free VPS disk space (Docker build cache, unused resources, logs)",
    ),
];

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
        // Refresh last-run status so the list stays current.
        app.refresh_runs();

        terminal.draw(|f| app.render(f))?;

        if event::poll(Duration::from_millis(120))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    // Ctrl-C always quits, as a friendly escape hatch.
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        break;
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
    Menu,
    List { mode: ListMode },
    Wizard(Wizard),
    ServerSettings(ServerSettings),
    ConfirmDelete { index: usize },
    ConfirmClearCache { all_images: bool },
    Key { index: usize },
    Log { text: String, scroll: u16 },
}

/// What the project-list screen does when a project is selected.
#[derive(Clone, Copy)]
enum ListMode {
    Browse,
    Edit,
    Run,
    Update,
    Remove,
    Key,
    Log,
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

/// Step-by-step add/edit flow. The `id` is never edited by hand: it is derived
/// from the name on add, and immutable on edit.
struct Wizard {
    editing: Option<usize>,
    step: Step,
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
            step: Step::Name,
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
            step: Step::Name,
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
}

/// Network and domain settings screen: web UI toggle, web UI port/addr,
/// webhook listen port/addr, and public domain.
struct ServerSettings {
    focused: usize, // 0..=4
    web_enabled: bool,
    web_addr: Input,
    listen_addr: Input,
    domain: Input,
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
            error: None,
        }
    }
}

// ----- text input --------------------------------------------------------

struct Input {
    buf: String,
    cursor: usize,
}

impl Input {
    fn new(s: &str) -> Self {
        Self {
            buf: s.to_string(),
            cursor: s.chars().count(),
        }
    }

    fn value(&self) -> &str {
        &self.buf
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
    menu_selected: usize,
    list_state: ListState,
    last_msg: Option<String>,
    last_runs: HashMap<String, state::RunRecord>,
}

impl App {
    fn new(config: AppConfig) -> Self {
        let mut app = Self {
            config,
            screen: Screen::Menu,
            menu_selected: 0,
            list_state: ListState::default(),
            last_msg: None,
            last_runs: HashMap::new(),
        };
        if !app.config.projects.is_empty() {
            app.list_state.select(Some(0));
        }
        app.refresh_runs();
        app
    }

    /// Reload run history and index the newest run per project.
    fn refresh_runs(&mut self) {
        let mut map = HashMap::new();
        // `load_runs` is sorted newest-first, so the first entry per project wins.
        for run in state::load_runs() {
            map.entry(run.project_id.clone()).or_insert(run);
        }
        self.last_runs = map;
    }

    fn status_for(&self, id: &str) -> &'static str {
        match self.last_runs.get(id).map(|r| r.status.as_str()) {
            Some("success") => "[ok] success",
            Some("failed") => "[!!] failed",
            Some("running") => "[>>] running",
            Some(_) => "[??] unknown",
            None => "[--] never",
        }
    }

    fn selected_index(&self) -> Option<usize> {
        if self.config.projects.is_empty() {
            None
        } else {
            Some(self.list_state.selected().unwrap_or(0))
        }
    }

    fn select_next(&mut self) {
        if self.config.projects.is_empty() {
            return;
        }
        let i = match self.list_state.selected() {
            Some(s) => (s + 1) % self.config.projects.len(),
            None => 0,
        };
        self.list_state.select(Some(i));
    }

    fn select_prev(&mut self) {
        if self.config.projects.is_empty() {
            return;
        }
        let len = self.config.projects.len();
        let i = match self.list_state.selected() {
            Some(0) | None => len - 1,
            Some(s) => s - 1,
        };
        self.list_state.select(Some(i));
    }

    // ----- key dispatch -------------------------------------------------

    /// Returns `Ok(true)` when the app should quit.
    fn on_key(&mut self, key: KeyCode) -> Result<bool> {
        match std::mem::replace(&mut self.screen, Screen::Menu) {
            Screen::Menu => Ok(self.handle_menu(key)),
            Screen::List { mode } => {
                self.handle_list(key, mode)?;
                Ok(false)
            }
            Screen::Wizard(w) => {
                self.handle_wizard(key, w)?;
                Ok(false)
            }
            Screen::ServerSettings(s) => {
                self.handle_server_settings(key, s)?;
                Ok(false)
            }
            Screen::ConfirmDelete { index } => {
                self.handle_confirm(key, index)?;
                Ok(false)
            }
            Screen::ConfirmClearCache { all_images } => {
                self.handle_confirm_clear_cache(key, all_images);
                Ok(false)
            }
            Screen::Key { index } => {
                self.handle_key(key, index)?;
                Ok(false)
            }
            Screen::Log { text, scroll } => {
                self.handle_log(key, text, scroll);
                Ok(false)
            }
        }
    }

    fn handle_menu(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Char('q') => return true,
            KeyCode::Char('a') => self.activate_menu(0),
            KeyCode::Char('u') => self.activate_menu(1),
            KeyCode::Char('r') => self.activate_menu(2),
            KeyCode::Char('p') => self.activate_menu(3),
            KeyCode::Char('e') => self.activate_menu(4),
            KeyCode::Char('s') => self.activate_menu(5),
            KeyCode::Char('g') => self.activate_menu(6),
            KeyCode::Char('d') => self.activate_menu(7),
            KeyCode::Char('l') => self.activate_menu(8),
            KeyCode::Char('w') => self.activate_menu(9),
            // Past index 9 the digit shortcut cannot reach it: a single
            // keypress only ever spells 1-9.
            KeyCode::Char('v') => self.activate_menu(10),
            KeyCode::Char('c') => self.activate_menu(11),
            KeyCode::Char('j') | KeyCode::Down => {
                self.menu_selected = (self.menu_selected + 1) % MENU.len();
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.menu_selected = (self.menu_selected + MENU.len() - 1) % MENU.len();
            }
            KeyCode::Char(c) if c.is_ascii_digit() => {
                if let Some(n) = c.to_digit(10) {
                    let n = n as usize;
                    if (1..=MENU.len()).contains(&n) {
                        self.menu_selected = n - 1;
                        self.activate_menu(n - 1);
                    }
                }
            }
            KeyCode::Enter => self.activate_menu(self.menu_selected),
            _ => {}
        }
        false
    }

    fn activate_menu(&mut self, i: usize) {
        match i {
            0 => self.screen = Screen::Wizard(Wizard::new_add()),
            1 => self.open_list(ListMode::Update),
            2 => self.open_list(ListMode::Run),
            3 => self.open_list(ListMode::Browse),
            4 => self.open_list(ListMode::Edit),
            5 => self.open_list(ListMode::Key),
            6 => self.screen = Screen::ServerSettings(ServerSettings::new(&self.config, 3)),
            7 => self.open_list(ListMode::Remove),
            8 => self.open_list(ListMode::Log),
            9 => self.screen = Screen::ServerSettings(ServerSettings::new(&self.config, 0)),
            10 => self.self_update(),
            11 => self.screen = Screen::ConfirmClearCache { all_images: false },
            _ => {}
        }
    }

    /// Check for a newer published build and install it.
    ///
    /// Shells out to `webhookr update` rather than calling the updater
    /// here, for the same reason [`Self::trigger_project`] does: this loop is
    /// synchronous and running on an async runtime's thread, so the async work
    /// belongs in a child process. Blocking for the download is acceptable —
    /// the TUI blocks on key events anyway, and there is nothing to draw
    /// meanwhile.
    fn self_update(&mut self) {
        let Ok(exe) = std::env::current_exe() else {
            self.last_msg = Some("could not locate the webhookr binary".to_string());
            return;
        };
        let output = std::process::Command::new(exe)
            .arg("update")
            .stdin(std::process::Stdio::null())
            .output();

        let text = match output {
            Ok(output) => {
                let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                let errors = String::from_utf8_lossy(&output.stderr);
                if !errors.trim().is_empty() {
                    text.push_str(&errors);
                }
                if text.trim().is_empty() {
                    text = "self-update produced no output".to_string();
                }
                text
            }
            Err(error) => format!("could not run self-update: {error}"),
        };
        self.screen = Screen::Log {
            text: util::strip_ansi(&text),
            scroll: 0,
        };
    }

    fn run_clear_cache(&mut self, all_images: bool, dry_run: bool) {
        let Ok(exe) = std::env::current_exe() else {
            self.last_msg = Some("could not locate the webhookr binary".to_string());
            return;
        };
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("clear-cache").stdin(std::process::Stdio::null());
        if all_images {
            cmd.arg("--all");
        }
        if dry_run {
            cmd.arg("--dry-run");
        }

        let text = match cmd.output() {
            Ok(output) => {
                let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                let errors = String::from_utf8_lossy(&output.stderr);
                if !errors.trim().is_empty() {
                    text.push_str(&errors);
                }
                if text.trim().is_empty() {
                    text = "clear-cache produced no output".to_string();
                }
                text
            }
            Err(error) => format!("could not run clear-cache: {error}"),
        };
        self.screen = Screen::Log {
            text: util::strip_ansi(&text),
            scroll: 0,
        };
    }

    fn handle_confirm_clear_cache(&mut self, key: KeyCode, all_images: bool) {
        match key {
            KeyCode::Char('a') | KeyCode::Char('A') | KeyCode::Char(' ') => {
                self.screen = Screen::ConfirmClearCache {
                    all_images: !all_images,
                };
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                self.run_clear_cache(all_images, true);
            }
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                self.run_clear_cache(all_images, false);
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.screen = Screen::Menu;
            }
            _ => {
                self.screen = Screen::ConfirmClearCache { all_images };
            }
        }
    }

    fn open_list(&mut self, mode: ListMode) {
        if !self.config.projects.is_empty() && self.list_state.selected().is_none() {
            self.list_state.select(Some(0));
        }
        self.screen = Screen::List { mode };
    }

    fn handle_list(&mut self, key: KeyCode, mode: ListMode) -> Result<()> {
        match key {
            KeyCode::Esc | KeyCode::Char('q') => self.screen = Screen::Menu,
            // `on_key` swaps the screen out for `Menu` before dispatching, so
            // every arm that is not an explicit exit must put the list back —
            // navigation included, or one j/k press would kick the operator
            // out of the screen they are navigating.
            KeyCode::Char('j') | KeyCode::Down => {
                self.select_next();
                self.screen = Screen::List { mode };
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.select_prev();
                self.screen = Screen::List { mode };
            }
            // Rollback targets the run the list is showing for the
            // highlighted route, so it lives on the inspect screen; the
            // one-shot action modes each exist to do a single thing on
            // Enter. Back to the menu afterwards, because `last_msg` — the
            // "started" / "can only roll back to a successful run" feedback —
            // is drawn there.
            KeyCode::Char('s') if matches!(mode, ListMode::Browse) => {
                if let Some(index) = self.selected_index() {
                    self.screen = Screen::Key { index };
                } else {
                    self.screen = Screen::List { mode };
                }
            }
            KeyCode::Char('r') if matches!(mode, ListMode::Browse) => {
                self.rollback_selected();
                self.screen = Screen::Menu;
            }
            KeyCode::Enter => self.activate_project(mode),
            _ => self.screen = Screen::List { mode },
        }
        Ok(())
    }

    fn activate_project(&mut self, mode: ListMode) {
        let Some(i) = self.selected_index() else {
            return;
        };
        match mode {
            ListMode::Browse => {}
            ListMode::Edit => {
                let w = Wizard::new_edit(&self.config.projects[i], i);
                self.screen = Screen::Wizard(w);
            }
            ListMode::Run => {
                self.trigger_project(i, &["run", "--no-pull"]);
                self.screen = Screen::Menu;
            }
            ListMode::Update => {
                self.trigger_project(i, &["run"]);
                self.screen = Screen::Menu;
            }
            ListMode::Remove => self.screen = Screen::ConfirmDelete { index: i },
            ListMode::Key => self.screen = Screen::Key { index: i },
            ListMode::Log => self.open_log(i),
        }
    }

    fn trigger_project(&mut self, i: usize, args: &[&str]) {
        let p = &self.config.projects[i];
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe)
                .args(args.iter().copied().chain(["--id", p.id.as_str()]))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        self.last_msg = Some(format!(
            "{} started for {} — check the run log",
            args[0], p.id
        ));
    }

    /// Roll the highlighted route back to its newest run.
    ///
    /// The list shows exactly one run per route — the newest — so that run is
    /// the rollback target: `r` redeploys the commit it recorded, through a
    /// `webhookr rollback` child process for the same reason
    /// [`Self::trigger_project`] shells out (this loop is synchronous on an
    /// async runtime thread, so the awaits belong in the child). The database
    /// decision rides along as a flag rather than being pre-flighted here:
    /// `--yes` because the child's stdin is null and an interactive restore
    /// prompt could never be answered, `--no-db` when the project has backups
    /// off. A dump the restore cannot find then fails the rollback run
    /// itself, which the next refresh surfaces in the list.
    fn rollback_selected(&mut self) {
        let Some(i) = self.selected_index() else {
            return;
        };
        let p = &self.config.projects[i];
        // Refreshed on every loop tick, so this is the very run whose status
        // is drawn beside the route. Only a successful run with a recorded
        // commit can be replayed; anything else gets the message instead of a
        // child process doomed to refuse.
        let rollbackable = self
            .last_runs
            .get(&p.id)
            .filter(|run| run.status == "success" && run.commit.is_some());
        let Some(run) = rollbackable else {
            self.last_msg = Some("can only roll back to a successful run".to_string());
            return;
        };
        let run_id = run.id.clone();
        let db_flag = if p.database.backups {
            "--yes"
        } else {
            "--no-db"
        };
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe)
                .arg("rollback")
                .arg(&p.id)
                .arg("--to")
                .arg(&run_id)
                .arg(db_flag)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        self.last_msg = Some(format!("rollback started for {} — check the run log", p.id));
    }

    fn open_log(&mut self, i: usize) {
        let p = &self.config.projects[i];
        let text = match state::latest_run(&p.id) {
            Some(run) => state::read_run_log(&run.id),
            None => String::new(),
        };
        let text = if text.trim().is_empty() {
            format!("No runs for {} yet.", p.id)
        } else {
            text
        };
        self.screen = Screen::Log { text, scroll: 0 };
    }

    // ----- wizard handling ----------------------------------------------

    fn handle_wizard(&mut self, key: KeyCode, mut w: Wizard) -> Result<()> {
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
            self.screen = Screen::Wizard(w);
            return Ok(());
        }

        match w.step {
            Step::Name => match key {
                KeyCode::Esc => {
                    self.screen = Screen::Menu;
                    return Ok(());
                }
                KeyCode::Enter => {
                    if w.name.value().trim().is_empty() {
                        w.error = Some("name is required".to_string());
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
                        w.error = Some("absolute checkout path is required".to_string());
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
                KeyCode::Esc => w.step = Step::Triggers,
                KeyCode::Enter => {
                    let name = w.name.value().trim().to_string();
                    let id = match w.editing {
                        Some(i) => self.config.projects[i].id.clone(),
                        None => slugify(&name),
                    };
                    let verify_mode = if w.verify == 0 {
                        "github".to_string()
                    } else {
                        "token".to_string()
                    };
                    // The TUI wizard has no token field, and no commit-status
                    // fields; carry forward whatever is already stored so
                    // editing here never wipes what was set in the web UI.
                    let stored = self.config.get(&id).cloned();
                    let git_token = stored
                        .as_ref()
                        .map(|existing| existing.git_token.clone())
                        .unwrap_or_default();
                    let github_key_id = stored
                        .as_ref()
                        .map(|existing| existing.github_key_id.clone())
                        .unwrap_or_default();
                    let (status_reports, status_token, status_context) = stored
                        .as_ref()
                        .map(|existing| {
                            (
                                existing.status_reports,
                                existing.status_token.clone(),
                                existing.status_context.clone(),
                            )
                        })
                        .unwrap_or_default();
                    // The wizard has no database fields; carry forward the
                    // stored block so editing here never silently turns
                    // backups off.
                    let database = stored
                        .as_ref()
                        .map(|existing| existing.database.clone())
                        .unwrap_or_default();
                    let (env_file, compose_project, branches) = stored
                        .as_ref()
                        .map(|existing| {
                            (
                                existing.env_file.clone(),
                                existing.compose_project.clone(),
                                existing.branches.clone(),
                            )
                        })
                        .unwrap_or_default();
                    // The Infisical source is managed through `webhookr
                    // secrets source` and the web UI, not the wizard: carry
                    // the stored one forward like the other non-wizard fields.
                    let infisical = stored
                        .as_ref()
                        .map(|existing| existing.infisical.clone())
                        .unwrap_or_default();
                    let working_dir = w.working_dir.value().trim().to_string();
                    let project_id = id.clone();
                    let project = ProjectConfig {
                        id,
                        working_dir,
                        name,
                        git_token,
                        github_key_id,
                        status_reports,
                        status_token,
                        status_context,
                        trigger_events: {
                            let mut events = Vec::new();
                            if w.trigger_push {
                                events.push("push".to_string());
                            }
                            if w.trigger_merge {
                                events.push("merge".to_string());
                            }
                            events
                        },
                        merge_sources: parse_profiles(w.merge_sources.value()),
                        path: w.path.value().trim().to_string(),
                        branch: w.branch.value().trim().to_string(),
                        command: w.command.value().trim().to_string(),
                        secret: w.secret.clone(),
                        verify_mode,
                        repository: w.repository.value().trim().to_string(),
                        deploy_preset: PRESETS[w.preset].0.to_string(),
                        compose_file: w.compose_file.value().trim().to_string(),
                        compose_profiles: parse_profiles(w.compose_profiles.value()),
                        database,
                        // Not wizard fields: carry the stored values forward so
                        // editing here never drops them (manage with `webhookr
                        // edit` / `webhookr branch`, or the web UI).
                        env_file,
                        compose_project,
                        branches,
                        infisical,
                    };
                    match project.validate() {
                        Ok(()) => {
                            self.config.upsert(project);
                            config::save_config(&self.config)?;
                            if w.editing.is_some() {
                                self.last_msg = Some("project saved".to_string());
                                self.screen = Screen::Menu;
                            } else if let Some(index) = self
                                .config
                                .projects
                                .iter()
                                .position(|p| p.id == project_id)
                            {
                                self.list_state.select(Some(index));
                                self.last_msg = Some(
                                    "project added — webhook URL & deploy key ready".to_string(),
                                );
                                self.screen = Screen::Key { index };
                            } else {
                                self.last_msg = Some("project added".to_string());
                                self.screen = Screen::Menu;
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
            KeyCode::Esc => {
                self.screen = Screen::Menu;
                return Ok(());
            }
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
                        self.screen = Screen::Menu;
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

        let mut next_config = self.config.clone();
        next_config.web = next_web;
        next_config.listen_addr = listen_addr;
        next_config.domain = domain;
        config::save_config(&next_config)?;
        self.config = next_config;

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

    // ----- confirm-delete handling --------------------------------------

    fn handle_confirm(&mut self, key: KeyCode, index: usize) -> Result<()> {
        match key {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                let id = self.config.projects[index].id.clone();
                self.config.remove(&id);
                config::save_config(&self.config)?;
                // The stored deploy secrets go with the project; the config is
                // already saved, so a failed cleanup is logged, not fatal.
                if let Err(error) = crate::secrets::update(|store| {
                    store.remove_project(&id);
                    Ok(())
                }) {
                    eprintln!("webhookr: could not remove stored secrets for {id}: {error:#}");
                }
                self.last_msg = Some(format!("deleted {id}"));
                self.list_state.select(if self.config.projects.is_empty() {
                    None
                } else {
                    Some(index.min(self.config.projects.len() - 1))
                });
                self.screen = Screen::Menu;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.screen = Screen::Menu;
            }
            _ => self.screen = Screen::ConfirmDelete { index },
        }
        Ok(())
    }

    // ----- key (secret) handling ----------------------------------------

    fn handle_key(&mut self, key: KeyCode, index: usize) -> Result<()> {
        match key {
            KeyCode::Esc | KeyCode::Char('q') => self.screen = Screen::Menu,
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.config.projects[index].secret = util::generate_secret();
                config::save_config(&self.config)?;
                self.last_msg = Some("secret rotated".to_string());
                self.screen = Screen::Key { index };
            }
            _ => self.screen = Screen::Key { index },
        }
        Ok(())
    }

    // ----- log handling --------------------------------------------------

    fn handle_log(&mut self, key: KeyCode, text: String, scroll: u16) {
        match key {
            KeyCode::Char('q') | KeyCode::Esc => self.screen = Screen::Menu,
            KeyCode::Char('j') | KeyCode::Down => {
                let max = (text.lines().count() as u16).saturating_sub(1);
                self.screen = Screen::Log {
                    text,
                    scroll: (scroll + 1).min(max),
                };
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.screen = Screen::Log {
                    text,
                    scroll: scroll.saturating_sub(1),
                };
            }
            _ => self.screen = Screen::Log { text, scroll },
        }
    }

    // ----- rendering -----------------------------------------------------

    fn render(&mut self, f: &mut Frame) {
        match std::mem::replace(&mut self.screen, Screen::Menu) {
            Screen::Menu => {
                self.render_menu(f);
                self.screen = Screen::Menu;
            }
            Screen::List { mode } => {
                self.render_list(f, mode);
                self.screen = Screen::List { mode };
            }
            Screen::Wizard(w) => {
                self.render_wizard(f, &w);
                self.screen = Screen::Wizard(w);
            }
            Screen::ServerSettings(s) => {
                self.render_server_settings(f, &s);
                self.screen = Screen::ServerSettings(s);
            }
            Screen::ConfirmDelete { index } => {
                self.render_confirm(f, index);
                self.screen = Screen::ConfirmDelete { index };
            }
            Screen::ConfirmClearCache { all_images } => {
                self.render_confirm_clear_cache(f, all_images);
                self.screen = Screen::ConfirmClearCache { all_images };
            }
            Screen::Key { index } => {
                self.render_key(f, index);
                self.screen = Screen::Key { index };
            }
            Screen::Log { text, scroll } => {
                self.render_log(f, &text, scroll);
                self.screen = Screen::Log { text, scroll };
            }
        }
    }

    fn render_menu(&self, f: &mut Frame) {
        let area = f.area().inner(Margin {
            horizontal: 1,
            vertical: 1,
        });
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(6),
                Constraint::Min(7),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(area);

        let domain_url = self
            .config
            .domain
            .as_deref()
            .and_then(config::domain_base_url);
        let banner = Paragraph::new(vec![
            Line::from(vec![
                Span::styled(
                    "WEBHOOKR",
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" // CONTROL PLANE", Style::default().fg(TEXT)),
                Span::styled(
                    format!("    v{}", update::Build::current().label()),
                    Style::default().fg(MUTED),
                ),
            ]),
            Line::from(vec![
                Span::styled("listen  ", Style::default().fg(MUTED)),
                Span::styled(self.config.listen_addr.clone(), Style::default().fg(WARN)),
                Span::styled("    web ui  ", Style::default().fg(MUTED)),
                Span::styled(
                    self.config.web.listen_addr.clone(),
                    Style::default().fg(ACCENT),
                ),
                Span::raw(" "),
                if self.config.web.enabled {
                    Span::styled("[on]", Style::default().fg(GOOD))
                } else {
                    Span::styled("[off]", Style::default().fg(MUTED))
                },
                Span::styled("    routes  ", Style::default().fg(MUTED)),
                Span::styled(
                    format!("{:02}", self.config.projects.len()),
                    Style::default().fg(GOOD).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled("domain  ", Style::default().fg(MUTED)),
                match domain_url {
                    Some(url) => Span::styled(url, Style::default().fg(GOOD)),
                    None => Span::styled(
                        "not set — press [g] or [w] to configure",
                        Style::default().fg(MUTED),
                    ),
                },
            ]),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(
                    " webhook routing console ",
                    Style::default().fg(ACCENT),
                ))
                .border_style(Style::default().fg(MUTED)),
        );
        f.render_widget(banner, chunks[0]);

        let items: Vec<ListItem> = MENU
            .iter()
            .enumerate()
            .map(|(i, (mark, label, description))| {
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{:>2}  ", i + 1), Style::default().fg(MUTED)),
                    Span::styled(
                        format!("[{mark}]"),
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("  {label:<18}"), Style::default().fg(TEXT)),
                    Span::styled(*description, Style::default().fg(MUTED)),
                ]))
            })
            .collect();
        let list = List::new(items)
            .block(
                Block::default()
                    .borders(Borders::LEFT | Borders::RIGHT)
                    .title(Span::styled(" actions ", Style::default().fg(MUTED)))
                    .border_style(Style::default().fg(MUTED)),
            )
            .highlight_style(
                Style::default()
                    .fg(Color::White)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");
        let mut state = ListState::default();
        state.select(Some(self.menu_selected));
        f.render_stateful_widget(list, chunks[1], &mut state);

        if let Some(m) = &self.last_msg {
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("* ", Style::default().fg(GOOD).add_modifier(Modifier::BOLD)),
                    Span::styled(m.as_str(), Style::default().fg(GOOD)),
                ])),
                chunks[2],
            );
        }
        f.render_widget(
            Paragraph::new(key_hints(&[
                ("j/k", "move"),
                ("enter", "select"),
                ("1-9/g/w/v/c", "jump"),
                ("q", "quit"),
            ])),
            chunks[3],
        );
    }

    fn render_list(&mut self, f: &mut Frame, mode: ListMode) {
        let title = match mode {
            ListMode::Browse => " routes // inspect ",
            ListMode::Edit => " routes // select to edit ",
            ListMode::Run => " routes // select to run ",
            ListMode::Update => " routes // select to update ",
            ListMode::Remove => " routes // select to remove ",
            ListMode::Key => " routes // select for secret ",
            ListMode::Log => " routes // select for log ",
        };

        let area = f.area().inner(Margin {
            horizontal: 1,
            vertical: 1,
        });
        let v = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(1)])
            .split(area);
        let h = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(v[0]);

        let items: Vec<ListItem> = if self.config.projects.is_empty() {
            vec![ListItem::new(Line::from(vec![
                Span::styled("[--] ", Style::default().fg(MUTED)),
                Span::styled("No routes configured", Style::default().fg(TEXT)),
            ]))]
        } else {
            self.config
                .projects
                .iter()
                .map(|p| {
                    let status = self.status_for(&p.id);
                    ListItem::new(Line::from(vec![
                        Span::styled("/", Style::default().fg(MUTED)),
                        Span::styled(
                            p.id.as_str(),
                            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled("  ", Style::default()),
                        Span::styled(p.name.as_str(), Style::default().fg(TEXT)),
                        Span::styled("  ", Style::default()),
                        Span::styled(status, Style::default().fg(status_color(status))),
                    ]))
                })
                .collect()
        };
        let list = List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(title)
                    .border_style(Style::default().fg(MUTED)),
            )
            .highlight_style(
                Style::default()
                    .fg(Color::White)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("> ");
        f.render_stateful_widget(list, h[0], &mut self.list_state);

        let detail = Paragraph::new(self.detail_text())
            .style(Style::default().fg(TEXT))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Span::styled(" route detail ", Style::default().fg(ACCENT)))
                    .border_style(Style::default().fg(MUTED)),
            )
            .wrap(Wrap { trim: true });
        f.render_widget(detail, h[1]);

        let hint = match mode {
            ListMode::Browse => vec![
                ("j/k", "move"),
                ("s", "deploy key"),
                ("r", "rollback"),
                ("esc", "back"),
            ],
            ListMode::Edit => vec![("enter", "edit"), ("esc", "back")],
            ListMode::Run => vec![("enter", "run"), ("esc", "back")],
            ListMode::Update => vec![("enter", "update"), ("esc", "back")],
            ListMode::Remove => vec![("enter", "remove"), ("esc", "back")],
            ListMode::Key => vec![("enter", "show secret"), ("esc", "back")],
            ListMode::Log => vec![("enter", "view log"), ("esc", "back")],
        };
        f.render_widget(Paragraph::new(key_hints(&hint)), v[1]);
    }

    fn detail_text(&self) -> Vec<Line<'static>> {
        let Some(i) = self.selected_index() else {
            return vec![Line::from(Span::styled(
                "Select a route to inspect its configuration.",
                Style::default().fg(MUTED),
            ))];
        };
        let p = &self.config.projects[i];
        let mut lines = vec![
            field_line("id", &p.id),
            field_line("name", &p.name),
            field_line("path", &p.path),
            field_line("source", display_or_dash(&p.repository)),
            field_line("branch", &p.branch),
        ];
        if !p.working_dir.trim().is_empty() {
            lines.push(field_line("workdir", &p.working_dir));
        }
        lines.extend([
            field_line("deploy", p.preset_label()),
            if p.uses_compose() {
                field_line("compose", &p.compose_file)
            } else {
                field_line("command", &p.command)
            },
            field_line("verify", &p.verify_mode),
            field_line("webhook", &webhook_url(&self.config, &p.id)),
        ]);
        if !p.env_file.trim().is_empty() {
            lines.push(field_line("env file", &p.env_file));
        }
        if !p.compose_project.trim().is_empty() {
            lines.push(field_line("compose -p", &p.compose_project));
        }
        for t in p.targets().iter().skip(1) {
            let mut s = t.preset_label().to_string();
            if t.uses_compose() {
                s.push_str(&format!(" · {}", t.compose_file));
            }
            if !t.env_file.trim().is_empty() {
                s.push_str(&format!(" · env {}", t.env_file));
            }
            if !t.compose_project.trim().is_empty() {
                s.push_str(&format!(" · -p {}", t.compose_project));
            }
            lines.push(field_line(&format!("+ {}", t.branch), &s));
        }
        if !p.branches.is_empty() {
            lines.push(field_line(
                "branches",
                "manage with `webhookr branch ...` or the web UI",
            ));
        }
        let last_line = match self.last_runs.get(&p.id) {
            Some(r) => {
                let mut s = format!("{} ({}ms) {}", r.status, r.duration_ms, r.message);
                if let Some(branch) = r.branch.as_deref().filter(|b| !b.trim().is_empty()) {
                    s.push_str(&format!(" · {branch}"));
                }
                if let Some(trigger) = r.triggered_by.as_deref() {
                    s.push_str(&format!(" · {trigger}"));
                }
                field_line("last run", &s)
            }
            None => field_line("last run", "never"),
        };
        lines.push(last_line);
        lines
    }

    fn render_wizard(&self, f: &mut Frame, w: &Wizard) {
        let area = f.area().inner(Margin {
            horizontal: 1,
            vertical: 1,
        });
        let v = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Min(3),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(area);

        let title = if w.editing.is_some() {
            "EDIT ROUTE"
        } else {
            "ADD ROUTE"
        };
        let header = Paragraph::new(vec![
            Line::from(Span::styled(
                title,
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            step_progress(w),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(
                    " setup // guided ",
                    Style::default().fg(MUTED),
                ))
                .border_style(Style::default().fg(MUTED)),
        );
        f.render_widget(header, v[0]);

        if let Some(b) = &w.browser {
            self.render_browser(f, v[1], b);
        } else {
            match w.step {
                Step::Name => {
                    let id = slugify(w.name.value());
                    self.render_text_body(
                        f,
                        v[1],
                        "Name",
                        w.name.value(),
                        w.name.cursor,
                        Some(format!("id: {id}")),
                    );
                }
                Step::Path => self.render_text_body(
                    f,
                    v[1],
                    "Checkout path",
                    w.path.value(),
                    w.path.cursor,
                    Some(
                        "absolute destination path; press Tab to browse existing folders"
                            .to_string(),
                    ),
                ),
                Step::Repository => {
                    let note = if w.repo_autodetected {
                        "auto-detected from git origin (press enter to keep, or edit)"
                    } else {
                        "optional Git URL; used to clone when the checkout path is absent"
                    };
                    self.render_text_body(
                        f,
                        v[1],
                        "Repository",
                        w.repository.value(),
                        w.repository.cursor,
                        Some(note.to_string()),
                    );
                }
                Step::Branch => self.render_text_body(
                    f,
                    v[1],
                    "Branch",
                    w.branch.value(),
                    w.branch.cursor,
                    Some("git branch to pull before running the command".to_string()),
                ),
                Step::WorkDir => self.render_text_body(
                    f,
                    v[1],
                    "Working directory",
                    w.working_dir.value(),
                    w.working_dir.cursor,
                    Some(
                        "optional subdir (e.g. apps/api) or absolute path where deploy runs; blank = project root (Tab to browse)"
                            .to_string(),
                    ),
                ),
                Step::Preset => self.render_presets(f, v[1], w),
                Step::Deploy => {
                    if PRESETS[w.preset].0 == "custom" {
                        self.render_text_body(
                            f,
                            v[1],
                            "Command",
                            w.command.value(),
                            w.command.cursor,
                            Some("shell command to run from the working directory".to_string()),
                        );
                    } else {
                        self.render_text_body(
                            f,
                            v[1],
                            "Compose file",
                            w.compose_file.value(),
                            w.compose_file.cursor,
                            Some(
                                "relative path, e.g. compose.yaml or deploy/production.yml"
                                    .to_string(),
                            ),
                        );
                    }
                }
                Step::Profiles => self.render_text_body(
                    f,
                    v[1],
                    "Compose profiles",
                    w.compose_profiles.value(),
                    w.compose_profiles.cursor,
                    Some("optional comma-separated profiles, e.g. web,worker".to_string()),
                ),
                Step::Verify => self.render_verify(f, v[1], w),
                Step::Triggers => self.render_triggers(f, v[1], w),
                Step::Confirm => self.render_confirm_wizard(f, v[1], w),
            }
        }

        if let Some(e) = &w.error {
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("! ", Style::default().fg(BAD).add_modifier(Modifier::BOLD)),
                    Span::styled(e.as_str(), Style::default().fg(BAD)),
                ])),
                v[2],
            );
        }
        f.render_widget(Paragraph::new(wizard_hints(w)), v[3]);
    }

    fn render_text_body(
        &self,
        f: &mut Frame,
        area: Rect,
        label: &str,
        value: &str,
        cursor: usize,
        sub: Option<String>,
    ) {
        let mut lines: Vec<Line<'static>> = vec![
            Line::from(Span::styled(
                label.to_string(),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            Line::raw(""),
            input_line(value, cursor),
        ];
        if let Some(s) = sub {
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(s, Style::default().fg(MUTED))));
        }
        let para = Paragraph::new(lines)
            .style(Style::default().fg(TEXT))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" input // {} ", label.to_ascii_lowercase()))
                    .border_style(Style::default().fg(MUTED)),
            )
            .wrap(Wrap { trim: true });
        f.render_widget(para, area);
    }

    fn render_verify(&self, f: &mut Frame, area: Rect, w: &Wizard) {
        let options = [
            ("github", "verify X-Hub-Signature-256 (GitHub webhooks)"),
            ("token", "verify X-Webhookr-Key header (any sender)"),
        ];
        let items: Vec<ListItem> = options
            .iter()
            .enumerate()
            .map(|(i, (name, desc))| {
                let mark = if i == w.verify { "[x] " } else { "[ ] " };
                let style = if i == w.verify {
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(MUTED)
                };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{mark}{name}"), style),
                    Span::raw("   "),
                    Span::styled(*desc, Style::default().fg(MUTED)),
                ]))
            })
            .collect();
        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(" verification ", Style::default().fg(ACCENT)))
                .border_style(Style::default().fg(MUTED)),
        );
        f.render_widget(list, area);
    }

    fn render_triggers(&self, f: &mut Frame, area: Rect, w: &Wizard) {
        let opts = [
            (
                '1',
                &w.trigger_push,
                "push",
                "a push to the configured branch",
            ),
            (
                '2',
                &w.trigger_merge,
                "merge",
                "a pull request closed and merged",
            ),
        ];
        let mut items: Vec<ListItem> = opts
            .iter()
            .map(|(key, on, name, desc)| {
                let mark = if **on { "[x] " } else { "[ ] " };
                let style = if **on {
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(MUTED)
                };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("({key}) {mark}{name}"), style),
                    Span::raw("   "),
                    Span::styled(*desc, Style::default().fg(MUTED)),
                ]))
            })
            .collect();
        // The merge-sources field shares this step: Tab moves the keys between
        // the toggles and the text input, whose cursor shows while editing.
        let label = if w.merge_edit {
            "merge from branches (editing)"
        } else {
            "merge from branches"
        };
        let value = w.merge_sources.value();
        let mut merge_line = vec![
            Span::styled("(tab) ", Style::default().fg(MUTED)),
            Span::styled(
                label.to_string(),
                if w.merge_edit {
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(MUTED)
                },
            ),
            Span::raw("   "),
        ];
        merge_line.extend(if value.trim().is_empty() {
            vec![Span::styled(
                "any (the default)".to_string(),
                Style::default().fg(MUTED),
            )]
        } else if w.merge_edit {
            input_line(value, w.merge_sources.cursor).spans
        } else {
            vec![Span::raw(value.to_string())]
        });
        items.push(ListItem::new(Line::from(merge_line)));
        let note = if w.trigger_push || w.trigger_merge {
            "selected events only deploy; everything else is ignored"
        } else {
            "none selected = deploy on every delivery (the default)"
        };
        let list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(
                    " deployment triggers ",
                    Style::default().fg(ACCENT),
                ))
                .border_style(Style::default().fg(MUTED)),
        );
        f.render_widget(list, area);
        f.render_widget(
            Paragraph::new(Span::styled(note, Style::default().fg(MUTED)))
                .block(Block::default().borders(Borders::BOTTOM)),
            area,
        );
    }

    fn render_presets(&self, f: &mut Frame, area: Rect, w: &Wizard) {
        let items = PRESETS
            .iter()
            .enumerate()
            .map(|(i, (_, name, description))| {
                let selected = i == w.preset;
                ListItem::new(Line::from(vec![
                    Span::styled(
                        if selected { "[x] " } else { "[ ] " },
                        Style::default().fg(if selected { ACCENT } else { MUTED }),
                    ),
                    Span::styled(
                        format!("{name:<18}"),
                        Style::default()
                            .fg(if selected { ACCENT } else { TEXT })
                            .add_modifier(if selected {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                    Span::styled(*description, Style::default().fg(MUTED)),
                ]))
            })
            .collect::<Vec<_>>();
        f.render_widget(
            List::new(items).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Span::styled(
                        " deployment // preset ",
                        Style::default().fg(ACCENT),
                    ))
                    .border_style(Style::default().fg(MUTED)),
            ),
            area,
        );
    }

    fn render_confirm_wizard(&self, f: &mut Frame, area: Rect, w: &Wizard) {
        let id = match w.editing {
            Some(i) => self.config.projects[i].id.clone(),
            None => slugify(w.name.value()),
        };
        let verify = if w.verify == 0 { "github" } else { "token" };
        let workdir_display = if w.working_dir.value().trim().is_empty() {
            "(project root)"
        } else {
            w.working_dir.value().trim()
        };
        let lines = vec![
            Line::from(Span::styled(
                "Review and save",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            Line::raw(""),
            field_line("id", &id),
            field_line("name", w.name.value().trim()),
            field_line("path", w.path.value().trim()),
            field_line("source", display_or_dash(w.repository.value().trim())),
            field_line("branch", w.branch.value().trim()),
            field_line("workdir", workdir_display),
            field_line("deploy", PRESETS[w.preset].1),
            if PRESETS[w.preset].0 == "custom" {
                field_line("command", w.command.value().trim())
            } else {
                field_line("compose", w.compose_file.value().trim())
            },
            field_line("verify", verify),
        ];
        let para = Paragraph::new(lines)
            .style(Style::default().fg(TEXT))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Span::styled(
                        " confirm // route ",
                        Style::default().fg(ACCENT),
                    ))
                    .border_style(Style::default().fg(MUTED)),
            )
            .wrap(Wrap { trim: true });
        f.render_widget(para, area);
    }

    fn render_browser(&self, f: &mut Frame, area: Rect, b: &DirBrowser) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(4), Constraint::Min(3)])
            .split(area);

        let guidance = match &b.error {
            Some(error) => Line::from(vec![
                Span::styled("! ", Style::default().fg(BAD).add_modifier(Modifier::BOLD)),
                Span::styled(error.clone(), Style::default().fg(BAD)),
            ]),
            None => Line::from(Span::styled(
                "Open a folder with enter, or choose this path with c.",
                Style::default().fg(MUTED),
            )),
        };
        let header = Paragraph::new(vec![
            Line::from(vec![
                Span::styled("Path: ", Style::default().fg(MUTED)),
                Span::styled(
                    b.cwd.display().to_string(),
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
            ]),
            guidance,
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(
                    " path // browse ",
                    Style::default().fg(ACCENT),
                ))
                .border_style(Style::default().fg(MUTED)),
        );
        f.render_widget(header, chunks[0]);

        let items: Vec<ListItem> = b
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let (icon, name) = match e {
                    DirEntry::Current => ("[.]", "use this folder".to_string()),
                    DirEntry::Up => ("[..]", "parent directory".to_string()),
                    DirEntry::Dir(d) => (
                        "[/]",
                        d.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| d.display().to_string()),
                    ),
                };
                let style = if i == b.selected {
                    Style::default()
                        .fg(Color::White)
                        .bg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(TEXT)
                };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{icon} "), style),
                    Span::styled(name, style),
                ]))
            })
            .collect();
        let list = List::new(items).highlight_symbol("> ");
        let mut state = ListState::default();
        state.select(Some(b.selected));
        f.render_stateful_widget(list, chunks[1], &mut state);
    }

    fn render_server_settings(&self, f: &mut Frame, s: &ServerSettings) {
        let area = f.area().inner(Margin {
            horizontal: 1,
            vertical: 1,
        });
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Min(10),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(area);

        let header = Paragraph::new(vec![
            Line::from(Span::styled(
                "SERVER SETTINGS",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Configure web dashboard, listener ports, and public webhook domain",
                Style::default().fg(MUTED),
            )),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(
                    " network // ports & domain ",
                    Style::default().fg(MUTED),
                ))
                .border_style(Style::default().fg(MUTED)),
        );
        f.render_widget(header, chunks[0]);

        let marker = |idx: usize| -> Span<'static> {
            if s.focused == idx {
                Span::styled("> ", Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))
            } else {
                Span::raw("  ")
            }
        };
        let label_style = |idx: usize| -> Style {
            if s.focused == idx {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(WARN)
            }
        };

        let mut lines: Vec<Line<'static>> = Vec::new();

        // Field 0: Web UI enabled
        lines.push(Line::from(vec![
            marker(0),
            Span::styled(format!("{:<20}", "Web UI enabled"), label_style(0)),
            if s.web_enabled {
                Span::styled(
                    "[x] enabled",
                    Style::default().fg(GOOD).add_modifier(Modifier::BOLD),
                )
            } else {
                Span::styled("[ ] disabled", Style::default().fg(MUTED))
            },
        ]));
        lines.push(Line::from(Span::styled(
            "  press Space or Enter to toggle browser dashboard",
            Style::default().fg(MUTED),
        )));
        lines.push(Line::raw(""));

        // Field 1: Web UI port / addr
        let mut f1 = vec![
            marker(1),
            Span::styled(format!("{:<20}", "Web UI port / addr"), label_style(1)),
        ];
        if s.focused == 1 {
            f1.extend(input_line(s.web_addr.value(), s.web_addr.cursor).spans);
        } else {
            f1.push(Span::styled(
                s.web_addr.value().to_string(),
                Style::default().fg(TEXT),
            ));
        }
        lines.push(Line::from(f1));
        lines.push(Line::from(Span::styled(
            "  enter port (e.g. 9001) or host:port (e.g. 127.0.0.1:9001)",
            Style::default().fg(MUTED),
        )));
        lines.push(Line::raw(""));

        // Field 2: Webhook listen port / addr
        let mut f2 = vec![
            marker(2),
            Span::styled(format!("{:<20}", "Webhook port / addr"), label_style(2)),
        ];
        if s.focused == 2 {
            f2.extend(input_line(s.listen_addr.value(), s.listen_addr.cursor).spans);
        } else {
            f2.push(Span::styled(
                s.listen_addr.value().to_string(),
                Style::default().fg(TEXT),
            ));
        }
        lines.push(Line::from(f2));
        lines.push(Line::from(Span::styled(
            "  enter port (e.g. 9000) or host:port (e.g. 0.0.0.0:9000)",
            Style::default().fg(MUTED),
        )));
        lines.push(Line::raw(""));

        // Field 3: Public domain
        let mut f3 = vec![
            marker(3),
            Span::styled(format!("{:<20}", "Public domain"), label_style(3)),
        ];
        if s.focused == 3 {
            f3.extend(input_line(s.domain.value(), s.domain.cursor).spans);
        } else if s.domain.value().trim().is_empty() {
            f3.push(Span::styled("(not set)", Style::default().fg(MUTED)));
        } else {
            f3.push(Span::styled(
                s.domain.value().to_string(),
                Style::default().fg(TEXT),
            ));
        }
        lines.push(Line::from(f3));
        lines.push(match config::validate_domain(s.domain.value()) {
            Ok(Some(d)) => {
                let base = config::domain_base_url(&d).unwrap_or_else(|| format!("https://{d}"));
                Line::from(vec![
                    Span::styled("  example URL: ", Style::default().fg(MUTED)),
                    Span::styled(format!("{base}/hooks/<id>"), Style::default().fg(GOOD)),
                ])
            }
            Ok(None) => Line::from(Span::styled(
                "  blank clears domain; e.g. hooks.example.com -> https://hooks.example.com/hooks/<id>",
                Style::default().fg(MUTED),
            )),
            Err(err) => Line::from(vec![
                Span::styled("  ! ", Style::default().fg(BAD).add_modifier(Modifier::BOLD)),
                Span::styled(format!("{err:#}"), Style::default().fg(BAD)),
            ]),
        });
        lines.push(Line::raw(""));

        // Field 4: Save changes button
        lines.push(Line::from(vec![
            marker(4),
            Span::styled(
                "[ Save changes ]",
                if s.focused == 4 {
                    Style::default()
                        .fg(Color::White)
                        .bg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(GOOD).add_modifier(Modifier::BOLD)
                },
            ),
        ]));

        let body = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Span::styled(" settings ", Style::default().fg(ACCENT)))
                    .border_style(Style::default().fg(MUTED)),
            )
            .wrap(Wrap { trim: false });
        f.render_widget(body, chunks[1]);

        if let Some(error) = &s.error {
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("! ", Style::default().fg(BAD).add_modifier(Modifier::BOLD)),
                    Span::styled(error.as_str(), Style::default().fg(BAD)),
                ])),
                chunks[2],
            );
        }

        let hints = match s.focused {
            0 => key_hints(&[
                ("up/down/tab", "move"),
                ("space/enter", "toggle"),
                ("esc", "cancel"),
            ]),
            4 => key_hints(&[
                ("up/down/tab", "move"),
                ("enter", "save"),
                ("esc", "cancel"),
            ]),
            _ => key_hints(&[
                ("up/down/tab", "move"),
                ("enter", "next"),
                ("esc", "cancel"),
            ]),
        };
        f.render_widget(Paragraph::new(hints), chunks[3]);
    }

    fn render_confirm(&self, f: &mut Frame, index: usize) {
        let area = centered_rect(60, 25, f.area());
        f.render_widget(Clear, area);
        let name = self
            .config
            .projects
            .get(index)
            .map(|p| p.name.as_str())
            .unwrap_or("");
        let para = Paragraph::new(vec![
            Line::from(vec![
                Span::styled("! ", Style::default().fg(BAD).add_modifier(Modifier::BOLD)),
                Span::styled("Remove route ", Style::default().fg(TEXT)),
                Span::styled(
                    name.to_string(),
                    Style::default().fg(BAD).add_modifier(Modifier::BOLD),
                ),
                Span::styled("?", Style::default().fg(TEXT)),
            ]),
            Line::raw(""),
            Line::from(vec![
                Span::styled("[y]", Style::default().fg(BAD).add_modifier(Modifier::BOLD)),
                Span::styled(" remove    ", Style::default().fg(MUTED)),
                Span::styled(
                    "[n]",
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" keep", Style::default().fg(MUTED)),
            ]),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(
                    " destructive action ",
                    Style::default().fg(BAD),
                ))
                .border_style(Style::default().fg(BAD)),
        );
        f.render_widget(para, area);
    }

    fn render_confirm_clear_cache(&self, f: &mut Frame, all_images: bool) {
        let area = centered_rect(76, 48, f.area());
        f.render_widget(Clear, area);
        let mut lines = vec![
            Line::from(Span::styled(
                "Prune Docker build cache, stopped containers, unused images/networks, and old run logs.",
                Style::default().fg(TEXT),
            )),
            Line::from(Span::styled(
                "Running containers and Docker volumes are never touched.",
                Style::default().fg(MUTED),
            )),
            Line::raw(""),
        ];
        for fs_space in disk::monitored_filesystems() {
            lines.push(field_line(
                "free space",
                &format!(
                    "{} free of {} ({})",
                    disk::human_bytes(fs_space.available_bytes),
                    disk::human_bytes(fs_space.total_bytes),
                    fs_space.path.display()
                ),
            ));
        }
        lines.push(Line::raw(""));
        let check = if all_images { "[x]" } else { "[ ]" };
        lines.push(Line::from(vec![
            Span::styled(
                format!("{check} "),
                Style::default()
                    .fg(if all_images { WARN } else { MUTED })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "Also remove all unused tagged Docker images (--all)",
                Style::default().fg(TEXT),
            ),
        ]));
        lines.push(Line::raw(""));
        lines.push(key_hints(&[
            ("enter/y", "clear now"),
            ("d", "dry run"),
            ("a/space", "toggle --all"),
            ("esc/n", "cancel"),
        ]));

        let para = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Span::styled(
                        " disk & cache cleanup ",
                        Style::default().fg(ACCENT),
                    ))
                    .border_style(Style::default().fg(ACCENT)),
            )
            .wrap(Wrap { trim: true });
        f.render_widget(para, area);
    }

    fn render_key(&self, f: &mut Frame, index: usize) {
        let p = &self.config.projects[index];
        let webhook = webhook_url(&self.config, &p.id);
        let mut lines = vec![
            Line::from(vec![
                Span::styled("Project ", Style::default().fg(MUTED)),
                Span::styled(
                    p.name.clone(),
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::raw(""),
            field_line("webhook", &webhook),
            field_line_hl("deploy key", &p.secret),
            field_line("verify", &p.verify_mode),
            Line::raw(""),
            Line::from(Span::styled(
                "GitHub: Settings / Webhooks / Add webhook",
                Style::default().fg(MUTED),
            )),
            Line::from(Span::styled(
                "  Payload URL = webhook above | Secret = deploy key above (application/json)",
                Style::default().fg(MUTED),
            )),
        ];
        if self.config.domain.is_none() {
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "tip: configure a public domain from the main menu to use HTTPS URLs",
                Style::default().fg(MUTED),
            )));
        }
        let area = centered_rect(82, 58, f.area());
        f.render_widget(Clear, area);
        let para = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Span::styled(
                        " credential // webhook & deploy key ",
                        Style::default().fg(WARN),
                    ))
                    .border_style(Style::default().fg(MUTED)),
            )
            .wrap(Wrap { trim: true });
        f.render_widget(para, area);

        let footer = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(f.area());
        f.render_widget(
            Paragraph::new(key_hints(&[("r", "rotate secret"), ("esc", "back")])),
            footer[1],
        );
    }

    fn render_log(&self, f: &mut Frame, text: &str, scroll: u16) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(1)])
            .split(f.area());

        let para = Paragraph::new(text)
            .style(Style::default().fg(TEXT))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Span::styled(
                        " output // latest run ",
                        Style::default().fg(ACCENT),
                    ))
                    .border_style(Style::default().fg(MUTED)),
            )
            .scroll((scroll, 0));
        f.render_widget(para, chunks[0]);

        f.render_widget(
            Paragraph::new(key_hints(&[("j/k", "scroll"), ("q/esc", "back")])),
            chunks[1],
        );
    }
}

// ----- free helpers ------------------------------------------------------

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

/// A `label:  value` line with a dim label (aligned to a fixed width).
fn field_line(label: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<10}"), Style::default().fg(WARN)),
        Span::styled("  ", Style::default()),
        Span::styled(value.to_string(), Style::default().fg(TEXT)),
    ])
}

/// Like [`field_line`] but with the value highlighted in the accent color.
fn field_line_hl(label: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<10}"), Style::default().fg(WARN)),
        Span::raw("  "),
        Span::styled(
            value.to_string(),
            Style::default().fg(WARN).add_modifier(Modifier::BOLD),
        ),
    ])
}

fn status_color(s: &str) -> Color {
    if s.starts_with("[ok]") {
        GOOD
    } else if s.starts_with("[!!]") {
        BAD
    } else if s.starts_with("[>>]") {
        WARN
    } else {
        MUTED
    }
}

/// Render a value with an ASCII cursor marker at char index `cursor`.
fn input_line(value: &str, cursor: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut i = 0;
    for ch in value.chars() {
        if i == cursor {
            spans.push(Span::styled(
                "|",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ));
        }
        spans.push(Span::raw(ch.to_string()));
        i += 1;
    }
    if i == cursor || spans.is_empty() {
        spans.push(Span::styled(
            "|",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    }
    Line::from(spans)
}

/// Progress breadcrumb across the top of the wizard.
fn step_progress(w: &Wizard) -> Line<'static> {
    let steps = [
        "Name", "Path", "Source", "Branch", "Workdir", "Deploy", "Verify", "Triggers", "Confirm",
    ];
    let cur = match w.step {
        Step::Name => 0,
        Step::Path => 1,
        Step::Repository => 2,
        Step::Branch => 3,
        Step::WorkDir => 4,
        Step::Preset | Step::Deploy | Step::Profiles => 5,
        Step::Verify => 6,
        Step::Triggers => 7,
        Step::Confirm => 8,
    };
    progress_line(&steps, cur)
}

fn wizard_hints(w: &Wizard) -> Line<'static> {
    if w.browser.is_some() {
        key_hints(&[
            ("j/k", "move"),
            ("enter", "open"),
            ("c", "choose"),
            ("h", "up"),
            ("/", "root"),
            ("~", "home"),
            ("esc", "back"),
        ])
    } else {
        match w.step {
            Step::Name => key_hints(&[("enter", "next"), ("esc", "cancel")]),
            Step::Path | Step::WorkDir => {
                key_hints(&[("tab", "browse"), ("enter", "next"), ("esc", "back")])
            }
            Step::Repository | Step::Branch | Step::Deploy | Step::Profiles => {
                key_hints(&[("enter", "next"), ("esc", "back")])
            }
            Step::Preset => key_hints(&[("j/k", "choose"), ("enter", "next"), ("esc", "back")]),
            Step::Verify => key_hints(&[("j/k", "toggle"), ("enter", "next"), ("esc", "back")]),
            Step::Triggers => key_hints(&[
                ("1/2", "toggle"),
                ("tab", "edit branches"),
                ("enter", "next"),
                ("esc", "back"),
            ]),
            Step::Confirm => key_hints(&[("enter", "save"), ("esc", "back")]),
        }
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

fn progress_line(names: &[&str], active: usize) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, name) in names.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" > ", Style::default().fg(MUTED)));
        }
        let (mark, color) = if index < active {
            ("x", GOOD)
        } else if index == active {
            (">", ACCENT)
        } else {
            (" ", MUTED)
        };
        spans.push(Span::styled(
            format!("[{mark}] {name}"),
            Style::default().fg(color).add_modifier(if index == active {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
        ));
    }
    Line::from(spans)
}

fn edit_input(key: KeyCode, input: &mut Input) {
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

fn display_or_dash(value: &str) -> &str {
    if value.trim().is_empty() {
        "-"
    } else {
        value
    }
}

/// Consistent footer hints with colored key names and quiet descriptions.
fn key_hints(hints: &[(&str, &str)]) -> Line<'static> {
    let mut spans = Vec::new();
    for (i, (key, action)) in hints.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("   ", Style::default()));
        }
        spans.push(Span::styled(
            format!("[{key}]"),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {action}"),
            Style::default().fg(MUTED),
        ));
    }
    Line::from(spans)
}

/// A popup rectangle centered within `r`, sized by percentages of `r`.
fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;
    use std::process::Command;

    use super::{
        apply_git_autodetect, compute_workdir_value, App, Input, ServerSettings, Wizard, MENU,
    };
    use crate::config::{self, AppConfig};
    use crate::util;

    #[test]
    fn menu_marks_are_unique_ascii() {
        let mut marks = HashSet::new();
        for (mark, _, _) in MENU {
            assert!(mark.is_ascii(), "menu mark must be ASCII: {mark}");
            assert!(marks.insert(mark), "duplicate menu mark: {mark}");
        }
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
        use crossterm::event::KeyCode;

        let mut app = App::new(AppConfig::default());
        assert!(!app.on_key(KeyCode::Char('c')).unwrap());
        assert!(matches!(
            app.screen,
            super::Screen::ConfirmClearCache { all_images: false }
        ));

        assert!(!app.on_key(KeyCode::Char('a')).unwrap());
        assert!(matches!(
            app.screen,
            super::Screen::ConfirmClearCache { all_images: true }
        ));

        assert!(!app.on_key(KeyCode::Char(' ')).unwrap());
        assert!(matches!(
            app.screen,
            super::Screen::ConfirmClearCache { all_images: false }
        ));

        assert!(!app.on_key(KeyCode::Esc).unwrap());
        assert!(matches!(app.screen, super::Screen::Menu));
    }
}
