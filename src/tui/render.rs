//! Drawing for the TUI: everything here reads [`App`] and paints it.
//!
//! Colour follows the web UI's rule: green, red, amber and blue mean a run
//! succeeded, failed, needs a look, or is running. Cyan marks what has the
//! keyboard. All other text uses the terminal's own foreground, dimmed rather
//! than grey, so it stays readable on light and dark themes alike.

use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Clear, List, ListItem, ListState, Padding, Paragraph, Widget, Wrap,
};
use ratatui::Frame;

use super::{
    slugify, step_group, App, Ask, DirBrowser, DirEntry, Input, LogSource, LogView, Screen,
    ServerSettings, Step, Wizard, ACTIONS, PROJECT_ACTIONS, REVIEW_SAVE,
};
use crate::config::{self, webhook_url, ProjectConfig, PRESETS};
use crate::disk;
use crate::executor::human_duration;
use crate::state::RunRecord;
use crate::update;
use crate::util;

pub(crate) const ACCENT: Color = Color::Cyan;
pub(crate) const GOOD: Color = Color::Green;
const WARN: Color = Color::Yellow;
pub(crate) const BAD: Color = Color::Red;
pub(crate) const RUNNING: Color = Color::Blue;

pub(crate) const SPINNER: [&str; 8] = ["⠋", "⠙", "⠸", "⠴", "⠦", "⠇", "⠏", "⠛"];
const BARS: [&str; 8] = ["▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];

/// Below this width the home screen drops the detail pane and the project
/// form drops its step list, rather than squeezing both halves unreadable.
const TWO_PANES: u16 = 72;

pub(crate) fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

pub(crate) fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

pub(crate) fn accent() -> Style {
    bold().fg(ACCENT)
}

impl App {
    pub(super) fn render(&mut self, f: &mut Frame) {
        // Taken out so a screen can be drawn while `self` is borrowed.
        let mut screen = std::mem::replace(&mut self.screen, Screen::Home);
        match &mut screen {
            Screen::Home => self.render_home(f),
            Screen::Actions { selected } => {
                self.render_home(f);
                self.render_actions(f, *selected);
            }
            Screen::Confirm { ask, index } => {
                self.render_home(f);
                self.render_confirm(f, *ask, *index);
            }
            Screen::ConfirmClearCache { all_images } => {
                self.render_home(f);
                render_clear_cache(f, *all_images);
            }
            Screen::Key { index } => {
                self.render_home(f);
                self.render_key(f, *index);
            }
            Screen::Working(task) => {
                self.render_home(f);
                let text = format!("{} Working. This can take a minute.", self.spinner());
                popup(
                    f,
                    task.label,
                    52,
                    vec![Line::raw(text)],
                    &[("ctrl-c", "quit")],
                );
            }
            Screen::Wizard(w) => self.render_wizard(f, w),
            Screen::ServerSettings(s) => render_server_settings(f, s),
            Screen::Log(view) => self.render_log(f, view),
            Screen::Domains(domains) => self.render_domains(f, domains),
        }
        self.screen = screen;
    }

    pub(super) fn spinner(&self) -> &'static str {
        SPINNER[self.ticks % SPINNER.len()]
    }

    /// Glyph, colour and word for a run's status. The glyphs differ in shape
    /// as well as colour, so the list reads without colour too.
    fn status(&self, run: Option<&RunRecord>) -> (&'static str, Color, String) {
        match run.map(|run| run.status.as_str()) {
            Some("success") => ("●", GOOD, "success".into()),
            Some("failed") => ("✕", BAD, "failed".into()),
            Some("running") => (self.spinner(), RUNNING, "running".into()),
            Some(other) => ("!", WARN, other.into()),
            None => ("○", Color::Reset, "never run".into()),
        }
    }

    // ----- home -----------------------------------------------------------

    fn render_home(&mut self, f: &mut Frame) {
        let [header, body, message, hints] = screen_rows(f, 3);
        f.render_widget(Paragraph::new(self.header_lines()), header);

        if self.config.projects.is_empty() {
            let lines = vec![
                Line::styled("No projects yet", bold()),
                Line::raw(""),
                Line::raw("A project is a checkout on this server, a deploy command, and the webhook URL that runs it."),
                Line::raw(""),
                key_hints(&[("a", "add your first project")]),
            ];
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: true })
                    .block(pane("Projects")),
                body,
            );
        } else if body.width < TWO_PANES {
            self.render_project_list(f, body);
        } else {
            let [list, detail] =
                Layout::horizontal([Constraint::Percentage(38), Constraint::Fill(1)])
                    .spacing(1)
                    .areas(body);
            self.render_project_list(f, list);
            if let Some(index) = self.selected_index() {
                let project = &self.config.projects[index];
                f.render_widget(
                    Paragraph::new(self.detail_lines(project))
                        .wrap(Wrap { trim: false })
                        .block(pane(&project.name)),
                    detail,
                );
            }
        }

        if let Some(text) = &self.last_msg {
            f.render_widget(
                Paragraph::new(Line::styled(text.as_str(), accent())),
                message,
            );
        }
        f.render_widget(
            Paragraph::new(key_hints(&[
                ("enter", "actions"),
                ("u", "deploy"),
                ("r", "redeploy"),
                ("l", "log"),
                ("a", "add"),
                ("w", "settings"),
                ("q", "quit"),
            ])),
            hints,
        );
    }

    fn header_lines(&self) -> Vec<Line<'static>> {
        let web = &self.config.web;
        let mut lines = vec![Line::from(vec![
            Span::styled("webhookr", bold()),
            Span::styled(format!("  {}", update::Build::current().label()), dim()),
        ])];
        lines.push(Line::from(vec![
            Span::styled("Webhooks ", dim()),
            Span::raw(self.config.listen_addr.clone()),
            Span::styled("   Web UI ", dim()),
            Span::raw(if web.enabled {
                web.listen_addr.clone()
            } else {
                "off".to_string()
            }),
            Span::styled("   Domain ", dim()),
            Span::raw(
                self.config
                    .domain
                    .clone()
                    .unwrap_or_else(|| "not set (g)".to_string()),
            ),
        ]));
        lines
    }

    fn render_project_list(&mut self, f: &mut Frame, area: Rect) {
        // Borders, padding and the selection bar take six columns.
        let width = area.width.saturating_sub(6) as usize;
        let items: Vec<ListItem> = self
            .config
            .projects
            .iter()
            .map(|project| {
                let run = self.latest(&project.id);
                let (glyph, color, _) = self.status(run);
                let when = run.map_or("never run".to_string(), |run| util::ago(&run.started_at));
                let room = width.saturating_sub(when.chars().count() + 3);
                let name = clip(&project.name, room);
                let gap = room.saturating_sub(name.chars().count()) + 1;
                ListItem::new(Line::from(vec![
                    Span::styled(glyph, Style::new().fg(color)),
                    Span::raw(format!(" {name}{:gap$}", "")),
                    Span::styled(when, dim()),
                ]))
            })
            .collect();
        let list = List::new(items)
            .block(pane("Projects"))
            .highlight_style(bold())
            .highlight_symbol(Span::styled("▌ ", accent()));
        f.render_stateful_widget(list, area, &mut self.list_state);
    }

    fn detail_lines(&self, p: &ProjectConfig) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        match self.latest(&p.id) {
            Some(run) => {
                let (glyph, color, word) = self.status(Some(run));
                let mut when = util::ago(&run.started_at);
                if run.status != "running" {
                    when.push_str(&format!(", took {}", human_duration(run.duration_ms)));
                }
                lines.push(Line::from(vec![
                    Span::styled(format!("{glyph} {word}"), bold().fg(color)),
                    Span::styled(format!("  {when}"), dim()),
                ]));
                if !run.message.is_empty() {
                    lines.push(Line::raw(run.message.clone()));
                }
                let mut facts = Vec::new();
                if let Some(branch) = run.branch.as_deref().filter(|b| !b.trim().is_empty()) {
                    facts.push(branch.to_string());
                }
                if let Some(sha) = run.commit.as_deref() {
                    facts.push(sha.chars().take(7).collect());
                }
                if let Some(trigger) = run.triggered_by.as_deref() {
                    facts.push(trigger.to_string());
                }
                if !facts.is_empty() {
                    lines.push(Line::styled(facts.join("  "), dim()));
                }
                lines.push(Line::raw(""));
                lines.push(self.history_line(&p.id));
            }
            None => lines.push(Line::styled("Not deployed yet. Press u to deploy.", dim())),
        }

        lines.push(Line::raw(""));
        lines.push(field("Webhook", &webhook_url(&self.config, &p.id)));
        lines.push(field("Verify", verify_label(&p.verify_mode)));
        lines.push(field("Triggers", &p.triggers_label()));
        lines.push(Line::raw(""));
        lines.push(field("Path", &p.path));
        if !p.repository.trim().is_empty() {
            lines.push(field("Source", &p.repository));
        }
        lines.push(field("Branch", &p.branch));
        if !p.working_dir.trim().is_empty() {
            lines.push(field("Workdir", &p.working_dir));
        }
        lines.push(field("Deploy", p.preset_label()));
        lines.push(if p.uses_compose() {
            field("Compose", &p.compose_file)
        } else {
            field("Command", &p.command)
        });
        if !p.env_file.trim().is_empty() {
            lines.push(field("Env file", &p.env_file));
        }
        if !p.compose_project.trim().is_empty() {
            lines.push(field("Compose -p", &p.compose_project));
        }

        for (i, t) in p.targets().iter().skip(1).enumerate() {
            if i == 0 {
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    "Extra branches (manage with `webhookr branch` or the web UI)",
                    dim(),
                ));
            }
            let mut parts = vec![t.preset_label().to_string()];
            if t.uses_compose() {
                parts.push(t.compose_file.clone());
            }
            if !t.env_file.trim().is_empty() {
                parts.push(format!("env {}", t.env_file));
            }
            if !t.compose_project.trim().is_empty() {
                parts.push(format!("-p {}", t.compose_project));
            }
            lines.push(field(&t.branch, &parts.join("  ")));
        }
        lines
    }

    /// Recent runs as bars, oldest first: colour is the outcome, height the
    /// duration relative to the slowest shown.
    fn history_line(&self, project_id: &str) -> Line<'static> {
        let runs = self.runs.get(project_id).map_or(&[][..], Vec::as_slice);
        let slowest = runs.iter().map(|r| r.duration_ms).max().unwrap_or(0).max(1);
        let top = BARS.len() as u64 - 1;
        Line::from(
            runs.iter()
                .rev()
                .map(|run| {
                    let (_, color, _) = self.status(Some(run));
                    let level = if run.status == "running" {
                        top
                    } else {
                        run.duration_ms * top / slowest
                    };
                    Span::styled(BARS[level as usize], Style::new().fg(color))
                })
                .collect::<Vec<_>>(),
        )
    }

    // ----- popups ---------------------------------------------------------

    fn render_actions(&self, f: &mut Frame, selected: usize) {
        let project = self.selected_index().map(|i| &self.config.projects[i]);
        // A blank row separates what acts on the project from the rest, so
        // rows past it sit one lower than their index.
        let mut items: Vec<ListItem> = Vec::new();
        for (i, (key, name, description)) in ACTIONS.iter().enumerate() {
            if i == PROJECT_ACTIONS {
                items.push(ListItem::new(""));
            }
            let usable = i >= PROJECT_ACTIONS || project.is_some();
            items.push(ListItem::new(Line::from(vec![
                Span::styled(format!("{key}  "), if usable { accent() } else { dim() }),
                Span::styled(
                    format!("{name:<18}"),
                    if usable { Style::new() } else { dim() },
                ),
                Span::styled(*description, dim()),
            ])));
        }
        let title = project.map_or("Actions".to_string(), |p| format!("Actions for {}", p.name));
        let area = popup_area(f, 74, items.len() as u16 + 4);
        f.render_widget(Clear, area);
        let block = popup_block(&title);
        let inner = block.inner(area);
        f.render_widget(block, area);
        let [list_area, _, hint_area] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        let list = List::new(items)
            .highlight_style(bold())
            .highlight_symbol(Span::styled("▌ ", accent()));
        let row = selected + usize::from(selected >= PROJECT_ACTIONS);
        let mut state = ListState::default().with_selected(Some(row));
        f.render_stateful_widget(list, list_area, &mut state);
        f.render_widget(
            Paragraph::new(key_hints(&[
                ("j/k", "move"),
                ("enter", "run"),
                ("esc", "close"),
            ])),
            hint_area,
        );
    }

    fn render_confirm(&self, f: &mut Frame, ask: Ask, index: usize) {
        let Some(p) = self.config.projects.get(index) else {
            return;
        };
        let (title, text, yes) = match ask {
            Ask::Deploy => (
                format!("Pull & deploy {}?", p.name),
                format!("Pulls {} and runs the deploy.", p.branch),
                "deploy",
            ),
            Ask::Redeploy => (
                format!("Redeploy {}?", p.name),
                format!("Runs the deploy for {} again without pulling.", p.branch),
                "redeploy",
            ),
            Ask::Rollback => {
                let run = self.rollback_target(index);
                let sha: String = run
                    .and_then(|run| run.commit.as_deref())
                    .unwrap_or("?")
                    .chars()
                    .take(7)
                    .collect();
                let when = run.map_or(String::new(), |run| util::ago(&run.started_at));
                let database = if p.database.backups {
                    " The database is restored from the backup taken before that run, if it has one."
                } else {
                    " The database is not touched."
                };
                (
                    format!("Roll back {}?", p.name),
                    format!("Replays the run from {when} at commit {sha}.{database}"),
                    "roll back",
                )
            }
            Ask::Remove => (
                format!("Remove {}?", p.name),
                format!(
                    "Deletes the webhook route, its settings and stored secrets. The checkout at {} stays.",
                    p.path
                ),
                "remove",
            ),
            Ask::RotateSecret => (
                format!("Rotate the secret of {}?", p.name),
                "The current secret stops working immediately, so deliveries fail until the sender has the new one.".to_string(),
                "rotate",
            ),
        };
        let yes_key = if matches!(ask, Ask::Deploy | Ask::Redeploy) {
            "enter"
        } else {
            "y"
        };
        popup(
            f,
            &title,
            64,
            vec![Line::raw(text)],
            &[(yes_key, yes), ("esc", "cancel")],
        );
    }

    fn render_key(&self, f: &mut Frame, index: usize) {
        let Some(p) = self.config.projects.get(index) else {
            return;
        };
        let mut lines = vec![
            field("URL", &webhook_url(&self.config, &p.id)),
            field("Secret", &p.secret),
            field("Verify", verify_label(&p.verify_mode)),
            Line::raw(""),
        ];
        if p.verify_mode == "token" {
            lines.push(Line::raw("Send the secret in an X-Webhookr-Key header."));
        } else {
            lines.push(Line::raw(
                "On GitHub: Settings, Webhooks, Add webhook. Paste the URL and secret, and choose application/json.",
            ));
        }
        if self.config.domain.is_none() {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                "No public domain is set, so this URL is the listen address. Press g on the home screen to set one.",
                dim(),
            ));
        }
        let title = format!("Webhook for {}", p.name);
        popup(
            f,
            &title,
            84,
            lines,
            &[("r", "rotate secret"), ("esc", "close")],
        );
    }

    // ----- project form ---------------------------------------------------

    fn render_wizard(&self, f: &mut Frame, w: &Wizard) {
        let [header, body, message, hints] = screen_rows(f, 2);
        let title = match w.editing.and_then(|i| self.config.projects.get(i)) {
            Some(project) => format!("Edit {}", project.name),
            None => "Add project".to_string(),
        };
        let group = step_group(w.step);
        let mut heading = vec![Span::styled(title, bold())];
        if w.step == Step::Confirm {
            heading.push(Span::styled("  Review", dim()));
        } else if !w.from_review {
            let step = format!("  Step {} of {}", group + 1, REVIEW_SAVE + 1);
            heading.push(Span::styled(step, dim()));
        }
        f.render_widget(Paragraph::new(Line::from(heading)), header);

        let summary = summary(w);
        if w.step == Step::Confirm {
            self.render_review(f, body, w, &summary);
        } else if body.width < TWO_PANES {
            render_step(f, body, w);
        } else {
            let [rail, step] = Layout::horizontal([Constraint::Length(30), Constraint::Fill(1)])
                .spacing(1)
                .areas(body);
            render_rail(f, rail, group, w, &summary);
            render_step(f, step, w);
        }

        if let Some(error) = &w.error {
            f.render_widget(Paragraph::new(error_line(error)), message);
        }
        f.render_widget(Paragraph::new(wizard_hints(w)), hints);
    }

    fn render_review(&self, f: &mut Frame, area: Rect, w: &Wizard, summary: &[(&str, String)]) {
        let id = match w.editing.and_then(|i| self.config.projects.get(i)) {
            Some(project) => project.id.clone(),
            None => slugify(w.name.value()),
        };
        let mut items: Vec<ListItem> = summary
            .iter()
            .enumerate()
            .map(|(i, (label, value))| {
                let mut spans = vec![
                    Span::styled(format!("{label:<12}"), dim()),
                    Span::raw(value.clone()),
                ];
                if i == 0 {
                    spans.push(Span::styled(format!("  id: {id}"), dim()));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        items.push(ListItem::new(""));
        items.push(ListItem::new(Span::styled("Save project", accent())));
        let row = w.review + usize::from(w.review == REVIEW_SAVE);
        let mut state = ListState::default().with_selected(Some(row));
        f.render_stateful_widget(
            List::new(items)
                .block(pane("Review and save"))
                .highlight_style(bold())
                .highlight_symbol(Span::styled("▌ ", accent())),
            area,
            &mut state,
        );
    }

    // ----- log ------------------------------------------------------------

    fn render_log(&self, f: &mut Frame, view: &mut LogView) {
        let [body, hints] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(f.area());
        let live = !matches!(view.source, LogSource::Fixed);
        let mut title = vec![Span::raw(format!(" {} ", view.title))];
        if live {
            let label = format!("{} running ", self.spinner());
            title.push(Span::styled(label, bold().fg(RUNNING)));
        }
        let block = pane("").title(Line::from(title));
        let inner = block.inner(body);
        f.render_widget(block, body);

        // Wrapped by hand, and only the visible rows handed over: ratatui's own
        // scroll offset is a u16, which a long build log overflows.
        let rows = wrap_rows(&view.text, inner.width as usize);
        view.page = (inner.height as usize).max(1);
        view.max_scroll = rows.len().saturating_sub(view.page);
        view.scroll = if view.follow {
            view.max_scroll
        } else {
            view.scroll.min(view.max_scroll)
        };
        if rows.is_empty() {
            let text = if live {
                "Waiting for output"
            } else {
                "No output"
            };
            f.render_widget(Paragraph::new(Line::styled(text, dim())), inner);
        } else {
            let visible: Vec<Line> = rows
                .iter()
                .skip(view.scroll)
                .take(view.page)
                .map(|row| Line::raw(*row))
                .collect();
            f.render_widget(Paragraph::new(visible), inner);
        }

        let [keys, position] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(18)]).areas(hints);
        f.render_widget(
            Paragraph::new(key_hints(&[
                ("j/k", "scroll"),
                ("space", "page"),
                ("g/G", "top/end"),
                ("esc", "back"),
            ])),
            keys,
        );
        let place = if live && view.follow {
            "following".to_string()
        } else {
            let last = (view.scroll + view.page).min(rows.len());
            format!("{last}/{}", rows.len())
        };
        f.render_widget(
            Paragraph::new(Line::styled(place, dim()).right_aligned()),
            position,
        );
    }
}

// ----- project form steps --------------------------------------------------

/// What each review row currently holds, in [`step_group`] order.
fn summary(w: &Wizard) -> [(&'static str, String); REVIEW_SAVE] {
    let or = |value: &str, blank: &str| {
        let value = value.trim();
        if value.is_empty() { blank } else { value }.to_string()
    };
    let (preset, preset_name, _) = PRESETS[w.preset];
    let deploy = if preset == "custom" {
        or(w.command.value(), "no command yet")
    } else {
        let mut text = format!("{preset_name}, {}", w.compose_file.value().trim());
        if !w.compose_profiles.value().trim().is_empty() {
            text.push_str(&format!(" ({})", w.compose_profiles.value().trim()));
        }
        text
    };
    let mut triggers = match (w.trigger_push, w.trigger_merge) {
        (true, true) => "push and merge",
        (true, false) => "push",
        (false, true) => "merge",
        (false, false) => "every delivery",
    }
    .to_string();
    if !w.merge_sources.value().trim().is_empty() {
        triggers.push_str(&format!(", merges from {}", w.merge_sources.value().trim()));
    }
    [
        ("Name", or(w.name.value(), "")),
        ("Path", or(w.path.value(), "")),
        ("Source", or(w.repository.value(), "existing checkout")),
        ("Branch", or(w.branch.value(), "")),
        ("Workdir", or(w.working_dir.value(), "project root")),
        ("Deploy", deploy),
        ("Verify", VERIFY[w.verify].0.to_string()),
        ("Triggers", triggers),
    ]
}

/// The steps down the side: done ones show what was chosen.
fn render_rail(f: &mut Frame, area: Rect, group: usize, w: &Wizard, summary: &[(&str, String)]) {
    let width = area.width.saturating_sub(15) as usize;
    let mut lines: Vec<Line> = summary
        .iter()
        .enumerate()
        .map(|(i, (label, value))| {
            if i == group {
                Line::from(vec![
                    Span::styled("▌ ", accent()),
                    Span::styled(*label, bold()),
                ])
            } else if i < group || w.from_review {
                Line::from(vec![
                    Span::raw(format!("  {label:<9}")),
                    Span::styled(clip(value, width), dim()),
                ])
            } else {
                Line::styled(format!("  {label}"), dim())
            }
        })
        .collect();
    lines.push(Line::styled("  Review", dim()));
    f.render_widget(Paragraph::new(lines).block(pane("Steps")), area);
}

fn render_step(f: &mut Frame, area: Rect, w: &Wizard) {
    if let Some(browser) = &w.browser {
        return render_browser(f, area, browser);
    }
    let custom = PRESETS[w.preset].0 == "custom";
    let id = format!("URL id: {}", slugify(w.name.value()));
    let (title, input, hint): (&str, &Input, &str) = match w.step {
        Step::Name if w.editing.is_some() => ("Name", &w.name, "The URL id does not change."),
        Step::Name => ("Name", &w.name, &id),
        Step::Path => (
            "Checkout path",
            &w.path,
            "Absolute path on this server. Press Tab to browse folders.",
        ),
        Step::Repository => (
            "Git repository",
            &w.repository,
            if w.repo_autodetected {
                "Found in the checkout's git origin. Enter keeps it."
            } else {
                "Optional. Cloned on the first run if the checkout path does not exist yet."
            },
        ),
        Step::Branch => ("Branch", &w.branch, "Pulled before every deploy."),
        Step::WorkDir => (
            "Working directory",
            &w.working_dir,
            "Optional folder the deploy runs in, such as apps/api. Blank is the project root. Press Tab to browse.",
        ),
        Step::Deploy if custom => (
            "Command",
            &w.command,
            "Shell command, run from the working directory.",
        ),
        Step::Deploy => (
            "Compose file",
            &w.compose_file,
            "Relative to the checkout, such as compose.yaml or deploy/production.yml.",
        ),
        Step::Profiles => (
            "Compose profiles",
            &w.compose_profiles,
            "Optional and comma-separated, such as web,worker.",
        ),
        Step::Preset => {
            let options = PRESETS.map(|(_, name, description)| (name, description));
            return render_choices(f, area, "How to deploy", &options, w.preset);
        }
        Step::Verify => return render_choices(f, area, "Verify deliveries", &VERIFY, w.verify),
        Step::Triggers => return render_triggers(f, area, w),
        // Drawn by `render_review` instead.
        Step::Confirm => return,
    };

    let [box_area, hint_area] =
        Layout::vertical([Constraint::Length(3), Constraint::Fill(1)]).areas(area);
    let block = pane(title).border_style(Style::new().fg(ACCENT));
    let width = block.inner(box_area).width as usize;
    f.render_widget(
        Paragraph::new(Line::from(input_spans(input, width))).block(block),
        box_area,
    );
    f.render_widget(
        Paragraph::new(Line::styled(hint, dim()))
            .wrap(Wrap { trim: true })
            .block(Block::new().padding(Padding::horizontal(2))),
        hint_area,
    );
}

const VERIFY: [(&str, &str); 2] = [
    (
        "GitHub signature",
        "X-Hub-Signature-256, sent by GitHub webhooks",
    ),
    ("Shared token", "X-Webhookr-Key header, from any sender"),
];

fn verify_label(mode: &str) -> &'static str {
    VERIFY[usize::from(mode == "token")].0
}

pub(crate) fn render_choices(f: &mut Frame, area: Rect, title: &str, options: &[(&str, &str)], chosen: usize) {
    let lines: Vec<Line> = options
        .iter()
        .enumerate()
        .flat_map(|(i, (name, description))| {
            let (mark, style) = if i == chosen {
                ("◉ ", accent())
            } else {
                ("○ ", Style::new())
            };
            [
                Line::styled(format!("{mark}{name}"), style),
                Line::styled(format!("  {description}"), dim()),
            ]
        })
        .collect();
    let block = pane(title).border_style(Style::new().fg(ACCENT));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_triggers(f: &mut Frame, area: Rect, w: &Wizard) {
    let toggle = |key: &str, on: bool, name: &str, description: &str| {
        Line::from(vec![
            Span::styled(format!("{key} "), accent()),
            Span::styled(
                format!("{} {name:<7}", if on { "[x]" } else { "[ ]" }),
                if on { bold() } else { Style::new() },
            ),
            Span::styled(description.to_string(), dim()),
        ])
    };
    let block = pane("Which deliveries deploy").border_style(Style::new().fg(ACCENT));
    let width = (block.inner(area).width as usize).saturating_sub(2);
    let mut sources = vec![Span::raw("  ")];
    if w.merge_edit {
        sources.extend(input_spans(&w.merge_sources, width));
    } else if w.merge_sources.value().trim().is_empty() {
        sources.push(Span::styled("any branch", dim()));
    } else {
        sources.push(Span::raw(w.merge_sources.value().to_string()));
    }
    let lines = vec![
        toggle("1", w.trigger_push, "Push", "a push to the branch"),
        toggle(
            "2",
            w.trigger_merge,
            "Merge",
            "a pull request merged into it",
        ),
        Line::styled(
            if w.trigger_push || w.trigger_merge {
                "Everything else is ignored."
            } else {
                "With neither ticked, every delivery deploys."
            },
            dim(),
        ),
        Line::raw(""),
        Line::styled(
            "Only merges from these branches (Tab to edit)",
            if w.merge_edit { bold() } else { Style::new() },
        ),
        Line::from(sources),
    ];
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
}

fn render_browser(f: &mut Frame, area: Rect, b: &DirBrowser) {
    let items: Vec<ListItem> = b
        .entries
        .iter()
        .map(|entry| match entry {
            DirEntry::Current => ListItem::new(Span::styled("Use this folder", accent())),
            DirEntry::Up => ListItem::new("../"),
            DirEntry::Dir(path) => {
                let name = path.file_name().unwrap_or(path.as_os_str());
                ListItem::new(format!("{}/", name.to_string_lossy()))
            }
        })
        .collect();
    let mut block = pane(&b.cwd.display().to_string()).border_style(Style::new().fg(ACCENT));
    if let Some(error) = &b.error {
        block = block.title_bottom(error_line(error));
    }
    let list = List::new(items)
        .block(block)
        .highlight_style(bold())
        .highlight_symbol(Span::styled("▌ ", accent()));
    let mut state = ListState::default().with_selected(Some(b.selected));
    f.render_stateful_widget(list, area, &mut state);
}

fn wizard_hints(w: &Wizard) -> Line<'static> {
    if w.browser.is_some() {
        return key_hints(&[
            ("enter", "open"),
            ("c", "choose"),
            ("h", "up"),
            ("/", "root"),
            ("~", "home"),
            ("esc", "back"),
        ]);
    }
    let next = if w.from_review { "done" } else { "next" };
    let back = match w.step {
        Step::Name if !w.from_review => "cancel",
        Step::Confirm if w.editing.is_some() => "discard",
        _ => "back",
    };
    let mut hints: Vec<(&str, &str)> = match w.step {
        Step::Path | Step::WorkDir => vec![("tab", "browse")],
        Step::Preset | Step::Verify => vec![("j/k", "choose")],
        Step::Triggers => vec![("1/2", "toggle"), ("tab", "edit branches")],
        Step::Confirm => vec![("j/k", "move")],
        _ => vec![],
    };
    if w.step != Step::Confirm {
        hints.push(("enter", next));
    } else if w.review == REVIEW_SAVE {
        hints.push(("enter", "save"));
    } else {
        hints.extend([("enter", "change"), ("s", "save")]);
    }
    hints.push(("esc", back));
    key_hints(&hints)
}

// ----- server settings and cache --------------------------------------------

fn render_server_settings(f: &mut Frame, s: &ServerSettings) {
    let [header, body, message, hints] = screen_rows(f, 2);
    f.render_widget(
        Paragraph::new(Line::styled("Server settings", bold())),
        header,
    );

    let block = pane("Web UI, ports and domain");
    let width = (block.inner(body).width as usize).saturating_sub(20);
    let label = |row: usize, text: &str| {
        if s.focused == row {
            [
                Span::styled("▌ ", accent()),
                Span::styled(format!("{text:<18}"), bold()),
            ]
        } else {
            [Span::raw("  "), Span::raw(format!("{text:<18}"))]
        }
    };
    let input = |row: usize, text: &str, input: &Input, blank: &'static str| {
        let mut spans = label(row, text).to_vec();
        if s.focused == row {
            spans.extend(input_spans(input, width));
        } else if input.value().trim().is_empty() {
            spans.push(Span::styled(blank, dim()));
        } else {
            spans.push(Span::raw(input.value().to_string()));
        }
        Line::from(spans)
    };
    let note = |text: String| Line::styled(format!("{:20}{text}", ""), dim());

    let mut web = label(0, "Web UI").to_vec();
    web.push(if s.web_enabled {
        Span::styled("[x] on", bold())
    } else {
        Span::raw("[ ] off")
    });
    let domain_note = match config::validate_domain(s.domain.value()) {
        Ok(Some(domain)) => {
            let base = config::domain_base_url(&domain).unwrap_or(domain);
            note(format!("URLs: {base}/hooks/<id>"))
        }
        Ok(None) => note("Such as hooks.example.com. Blank uses the listen address.".into()),
        Err(error) => Line::styled(format!("{:20}{error:#}", ""), Style::new().fg(BAD)),
    };
    let lines = vec![
        Line::from(web),
        note(if s.web_password {
            "Asks for the admin password.".into()
        } else {
            "Has no password, so keep it private. `webhookr init` sets one.".into()
        }),
        Line::raw(""),
        input(1, "Web UI address", &s.web_addr, "not set"),
        note("A port, or host:port such as 127.0.0.1:9001".into()),
        Line::raw(""),
        input(2, "Webhook address", &s.listen_addr, "not set"),
        note("A port, or host:port such as 0.0.0.0:9000".into()),
        Line::raw(""),
        input(3, "Public domain", &s.domain, "not set"),
        domain_note,
        Line::raw(""),
        Line::from(vec![
            Span::styled(if s.focused == 4 { "▌ " } else { "  " }, accent()),
            Span::styled("Save changes", accent()),
        ]),
    ];
    f.render_widget(Paragraph::new(lines).block(block), body);

    if let Some(error) = &s.error {
        f.render_widget(Paragraph::new(error_line(error)), message);
    }
    let enter = match s.focused {
        0 => "toggle",
        4 => "save",
        _ => "next",
    };
    f.render_widget(
        Paragraph::new(key_hints(&[
            ("tab", "move"),
            ("enter", enter),
            ("esc", "discard"),
        ])),
        hints,
    );
}

fn render_clear_cache(f: &mut Frame, all_images: bool) {
    let mut lines = vec![
        Line::raw("Removes the Docker build cache, stopped containers, dangling images, unused networks, and old run logs. Running containers and volumes are never touched."),
        Line::raw(""),
    ];
    for space in disk::monitored_filesystems() {
        lines.push(field(
            "Free",
            &format!(
                "{} of {} on {}",
                disk::human_bytes(space.available_bytes),
                disk::human_bytes(space.total_bytes),
                space.path.display()
            ),
        ));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        format!(
            "{} Also remove every unused image",
            if all_images { "[x]" } else { "[ ]" }
        ),
        if all_images { bold() } else { Style::new() },
    ));
    popup(
        f,
        "Clear cache?",
        72,
        lines,
        &[
            ("enter", "clear"),
            ("d", "dry run"),
            ("a", "toggle unused images"),
            ("esc", "cancel"),
        ],
    );
}

// ----- building blocks ------------------------------------------------------

/// The rows shared by full-screen views: header, body, message, key hints.
pub(crate) fn screen_rows(f: &Frame, header: u16) -> [Rect; 4] {
    Layout::vertical([
        Constraint::Length(header),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(f.area().inner(Margin::new(1, 0)))
}

pub(crate) fn pane(title: &str) -> Block<'static> {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(dim())
        .padding(Padding::horizontal(1));
    if title.is_empty() {
        block
    } else {
        block.title(Span::styled(format!(" {title} "), bold()))
    }
}

fn popup_block(title: &str) -> Block<'static> {
    pane(title).border_style(Style::new().fg(ACCENT))
}

/// A centred rectangle of this size, or as much of it as fits.
fn popup_area(f: &Frame, width: u16, height: u16) -> Rect {
    let screen = f.area();
    let width = width.min(screen.width);
    let height = height.min(screen.height);
    Rect {
        x: (screen.width - width) / 2,
        y: (screen.height - height) / 2,
        width,
        height,
    }
}

/// A box over the current screen, as tall as its wrapped text needs, with the
/// keys that answer it on its last row.
pub(crate) fn popup(f: &mut Frame, title: &str, width: u16, lines: Vec<Line>, keys: &[(&str, &str)]) {
    let block = popup_block(title);
    let text = Paragraph::new(lines).wrap(Wrap { trim: true });
    // Two border and two padding columns either side of the text.
    let inner_width = width.min(f.area().width).saturating_sub(4).max(1);
    let rows = wrapped_height(&text, inner_width);
    let area = popup_area(f, width, rows + 4);
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let [text_area, _, key_area] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    f.render_widget(text, text_area);
    f.render_widget(Paragraph::new(key_hints(keys)), key_area);
}

/// How many rows a paragraph takes at this width, found by drawing it off
/// screen: ratatui wraps at words, and its own row count is still unstable.
fn wrapped_height(text: &Paragraph, width: u16) -> u16 {
    let area = Rect::new(0, 0, width, 40);
    let mut buffer = Buffer::empty(area);
    text.render(area, &mut buffer);
    let used = |y: &u16| (0..width).any(|x| buffer[(x, *y)].symbol() != " ");
    (0..area.height).rev().find(used).map_or(0, |y| y + 1)
}

pub(crate) fn field(label: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{label:<11}"), dim()),
        Span::raw(value.to_string()),
    ])
}

pub(crate) fn error_line(error: &str) -> Line<'static> {
    Line::styled(error.to_string(), bold().fg(BAD))
}

/// An error in the one-line message row, or in a box over the bottom of the
/// body when it is too long for that: Cloudflare's and Docker's often are.
pub(crate) fn render_error(f: &mut Frame, body: Rect, message: Rect, error: &str) {
    let text = Paragraph::new(error_line(error)).wrap(Wrap { trim: true });
    if error.chars().count() <= message.width as usize {
        f.render_widget(text, message);
        return;
    }
    let rows = wrapped_height(&text, body.width.saturating_sub(4).max(1));
    let height = (rows + 2).min(body.height);
    // At the bottom, so the answer being corrected stays visible.
    let area = Rect {
        y: body.y + body.height - height,
        height,
        ..body
    };
    f.render_widget(Clear, area);
    f.render_widget(
        text.block(pane("That did not work").border_style(Style::new().fg(BAD))),
        area,
    );
}

pub(crate) fn key_hints(hints: &[(&str, &str)]) -> Line<'static> {
    let mut spans = Vec::new();
    for (i, (key, action)) in hints.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(key.to_string(), accent()));
        spans.push(Span::styled(format!(" {action}"), dim()));
    }
    Line::from(spans)
}

/// A text field's visible part with a block cursor. A value longer than the
/// field scrolls so the cursor is always in view.
pub(crate) fn input_spans(input: &Input, width: usize) -> Vec<Span<'static>> {
    let chars: Vec<char> = input.value().chars().collect();
    let start = (input.cursor + 1).saturating_sub(width.max(1));
    let end = (start + width).min(chars.len());
    let text = |from: usize, to: usize| -> String {
        chars.get(from..to).unwrap_or_default().iter().collect()
    };
    let under = chars.get(input.cursor).copied().unwrap_or(' ');
    vec![
        Span::raw(text(start, input.cursor)),
        Span::styled(
            under.to_string(),
            Style::new().add_modifier(Modifier::REVERSED),
        ),
        Span::raw(text(input.cursor + 1, end)),
    ]
}

/// Shorten to `width` characters, marking the cut.
pub(crate) fn clip(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    if width > 0 {
        out.push('…');
    }
    out
}

/// Split text into rows of at most `width` characters.
pub(crate) fn wrap_rows(text: &str, width: usize) -> Vec<&str> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut rest = line;
        while let Some((cut, _)) = rest.char_indices().nth(width) {
            let (row, tail) = rest.split_at(cut);
            rows.push(row);
            rest = tail;
        }
        rows.push(rest);
    }
    rows
}
