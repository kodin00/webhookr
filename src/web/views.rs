//! Shared page chrome and the components used by more than one page.
//!
//! Everything here goes through maud, which escapes interpolated values by
//! default. That matters more than it might look: deploy logs contain whatever
//! `git` and `docker` printed, including any filename in the repository, so raw
//! interpolation would be a stored-XSS hole on a page that displays webhook
//! secrets. `PreEscaped` must not appear anywhere in this module tree.

use maud::{html, Markup, DOCTYPE};

use crate::config::ProjectConfig;
use crate::state::RunRecord;
use crate::util::ago;

/// The branch a run deployed: its recorded branch, or the project's primary
/// branch for a run recorded before branch targets existed.
pub fn run_branch<'a>(run: &'a RunRecord, project: &'a ProjectConfig) -> &'a str {
    match run.branch.as_deref().map(str::trim) {
        Some(branch) if !branch.is_empty() => branch,
        _ => project.branch.trim(),
    }
}

/// Which sidebar entry a page belongs under.
#[derive(Clone, Copy)]
pub enum Nav<'a> {
    None,
    Dashboard,
    Projects,
    /// One project's own pages: its entry in the sidebar list is marked.
    Project(&'a str),
    Runs,
    Domains,
    Registry,
    Settings,
}

/// What every page puts in its `<head>`.
fn head(title: &str) -> Markup {
    let version = env!("CARGO_PKG_VERSION");
    html! {
        head {
            meta charset="utf-8";
            meta name="viewport" content="width=device-width, initial-scale=1";
            title { (title) " - webhookr" }
            // htmx otherwise injects a <style> block for its request
            // indicators, which `style-src 'self'` blocks. Turning it off
            // keeps the CSP strict instead of relaxing it to
            // 'unsafe-inline'; the indicator styling lives in app.css.
            meta name="htmx-config" content=r#"{"includeIndicatorStyles":false}"#;
            link rel="stylesheet" href={ "/static/app.css?v=" (version) };
            // Not deferred: it applies the saved theme and marks the page
            // as scripted before first paint, so neither the theme nor
            // the tabs flash the wrong state.
            script src={ "/static/boot.js?v=" (version) } {}
            script src={ "/static/htmx.min.js?v=" (version) } defer {}
            // Behaviour shared by every page: tabs, dropdowns, confirm
            // dialogs, copy buttons. Page-specific scripts like log.js
            // stay on the pages that need them.
            script src={ "/static/ui.js?v=" (version) } defer {}
        }
    }
}

/// One shared dialog; ui.js fills it for any form or button carrying
/// `data-confirm`. Without script the form submits directly, exactly as a
/// plain form would.
fn confirm_dialog() -> Markup {
    html! {
        dialog id="confirm" class="dialog" aria-labelledby="confirm-text" {
            p id="confirm-text" {}
            div class="actions" {
                button type="button" class="button" data-confirm-no { "Go back" }
                button type="button" class="button danger-solid" data-confirm-yes { "Continue" }
            }
        }
    }
}

/// A page outside the site shell: sign-in and first-run setup. It reads no
/// config and names no project, since whoever sees it may not be signed in.
pub fn bare(title: &str, body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            (head(title))
            body class="bare" {
                main id="main" {
                    p class="brand" { "webhookr" }
                    (body)
                }
                (confirm_dialog())
            }
        }
    }
}

/// Wrap page content in the site shell.
pub fn page(nav: Nav<'_>, title: &str, body: Markup) -> Markup {
    let version = env!("CARGO_PKG_VERSION");
    // Page chrome, so a config that cannot be read only costs the sign-out
    // button; the login itself fails closed, see `auth::require_session`.
    let has_login = crate::config::load_config().is_ok_and(|cfg| !cfg.web.password_hash.is_empty());
    let current = match nav {
        Nav::Project(id) => id,
        _ => "",
    };
    let link = |href: &str, label: &str, active: bool| {
        html! { a href=(href) aria-current=[active.then_some("page")] { (label) } }
    };
    html! {
        (DOCTYPE)
        html lang="en" {
            (head(title))
            body {
                a class="skip-link" href="#main" { "Skip to content" }
                header class="sidebar" {
                    a class="brand" href="/" { "webhookr" }
                    nav class="nav-main" aria-label="Main" {
                        (link("/", "Dashboard", matches!(nav, Nav::Dashboard)))
                        (link("/projects", "Projects", matches!(nav, Nav::Projects)))
                        (link("/runs", "Runs", matches!(nav, Nav::Runs)))
                        (link("/domains", "Domains", matches!(nav, Nav::Domains)))
                        (link("/registry", "Registry", matches!(nav, Nav::Registry)))
                        (link("/settings", "Settings", matches!(nav, Nav::Settings)))
                    }
                    (project_nav(current))
                    div class="sidebar-foot" {
                        button type="button" class="button small ghost" data-theme-toggle { "Theme: auto" }
                        @if has_login {
                            form method="post" action="/logout" {
                                button type="submit" class="button small ghost" { "Sign out" }
                            }
                        }
                        p { "webhookr " (version) }
                        @if !has_login {
                            p {
                                "This page has no login. "
                                a href="/settings#login" { "Set a password" }
                                " or keep it behind a reverse proxy with authentication."
                            }
                        }
                    }
                }
                main id="main" {
                    // Every page, so a full disk is visible before a deploy
                    // fails on it rather than only after.
                    @if let Some((full, message)) = crate::disk::status() {
                        p class={ "alert " (if full { "alert-error" } else { "alert-warn" }) } {
                            (message)
                            " "
                            a href="/settings#cache" { "Clear cache" }
                        }
                    }
                    (body)
                }
                (confirm_dialog())
            }
        }
    }
}

/// The sidebar's project list: every project one click away from any page,
/// with the status of its newest run. It re-polls itself, carrying `current`
/// so the marked entry survives the swap.
///
/// A config that cannot be read hides the list: this is page chrome, also
/// drawn around the error page that explains the broken config.
pub fn project_nav(current: &str) -> Markup {
    let projects = crate::config::load_config()
        .map(|cfg| cfg.projects)
        .unwrap_or_default();
    let latest = crate::state::latest_by_project();
    let query: String = form_urlencoded::byte_serialize(current.as_bytes()).collect();
    html! {
        nav id="project-nav" class="nav-projects" aria-label="Your projects"
            hx-get={ "/f/nav?current=" (query) } hx-trigger="every 10s" hx-swap="outerHTML" {
            @for project in &projects {
                @let (class, label) = status_of(latest.get(&project.id));
                // The id lets htmx hand keyboard focus back after a swap.
                a id={ "nav-" (project.id) } href={ "/projects/" (project.id) }
                  title={ (project.name) ": " (label) }
                  aria-current=[(project.id == current).then_some("page")] {
                    span class={ "dot dot-" (class) } aria-hidden="true" {}
                    span class="nav-name" { (project.name) }
                }
            }
        }
    }
}

/// A one-off notice at the top of a page.
pub fn alert(kind: &str, message: &str) -> Markup {
    html! { p class={ "alert alert-" (kind) } role="status" { (message) } }
}

/// Style suffix and wording for a run's status, with elapsed time while it is
/// still going.
fn status_of(record: Option<&RunRecord>) -> (&'static str, String) {
    let Some(record) = record else {
        return ("none", "never run".to_string());
    };

    match record.status.as_str() {
        "success" => ("ok", "success".to_string()),
        "failed" => ("fail", "failed".to_string()),
        "interrupted" => ("warn", "interrupted".to_string()),
        "cancelled" => ("warn", "cancelled".to_string()),
        "running" => {
            let mins = minutes_since(&record.started_at);
            // No deploy timeout exists yet, so a very old `running` record is
            // more likely a wedged command than genuine progress. Say so rather
            // than pretending it is fine.
            match mins {
                Some(m) if m >= 60 => ("warn", format!("running? ({}h)", m / 60)),
                Some(m) if m >= 1 => ("run", format!("running ({m}m)")),
                _ => ("run", "running".to_string()),
            }
        }
        other => ("none", other.to_string()),
    }
}

/// Status pill for a run.
pub fn status_badge(record: Option<&RunRecord>) -> Markup {
    let (class, text) = status_of(record);
    html! { span class={ "badge badge-" (class) } { (text) } }
}

/// How many runs a history strip shows.
pub const HISTORY_RUNS: usize = 24;

/// A project's recent runs as a strip of ticks, oldest on the left: colour is
/// the outcome, height is how long the run took relative to the slowest one
/// shown. A deploy that starts failing, or creeping up in duration, is visible
/// without opening anything.
///
/// `runs` is newest-first, as [`crate::state::load_runs`] returns it. Heights
/// are classes rather than inline styles because the CSP forbids the latter.
pub fn history(runs: &[&RunRecord], linked: bool) -> Markup {
    let shown = &runs[..runs.len().min(HISTORY_RUNS)];
    if shown.is_empty() {
        return html! {};
    }
    let slowest = shown.iter().map(|r| r.duration_ms).max().unwrap_or(0);
    let failed = shown.iter().filter(|r| r.status == "failed").count();
    let label = format!("Last {} runs, {failed} failed", shown.len());
    html! {
        div class="history" role=(if linked { "group" } else { "img" }) aria-label=(label) {
            @for run in shown.iter().rev() {
                @let (class, text) = status_of(Some(run));
                @let tick = format!("tick tick-{class} tick-h{}", tick_level(run, slowest));
                @let title = format!("{text}, {}, {}", ago(&run.started_at), duration(run));
                @if linked {
                    // Skipped by Tab: the run list below links the same runs.
                    a class=(tick) title=(title) aria-label=(title) tabindex="-1"
                      href={ "/runs/" (run.id) } {}
                } @else {
                    span class=(tick) title=(title) {}
                }
            }
        }
    }
}

/// Tick height from 1 to 5. A run still going has no duration yet, so it
/// stands at full height rather than reading as an instant one.
fn tick_level(run: &RunRecord, slowest: u64) -> u64 {
    if run.status == "running" || slowest == 0 {
        return 5;
    }
    (run.duration_ms * 5).div_ceil(slowest).clamp(1, 5)
}

/// In-page tabs over the `panel`s that follow. Plain anchors, so without
/// script the page is one long document with a table of contents.
pub fn tabs(active: &str, items: &[(&str, &str)]) -> Markup {
    html! {
        nav class="tabs" data-tabs aria-label="Sections" {
            @for (id, label) in items {
                a href={ "#" (id) } aria-current=[(*id == active).then_some("true")] { (label) }
            }
        }
    }
}

/// One tab's content; see [`tabs`].
pub fn panel(active: &str, id: &str, body: Markup) -> Markup {
    html! {
        div id=(id) class="panel" data-panel data-active[id == active] { (body) }
    }
}

/// A collapsed form section. `note` says what it is currently set to, so the
/// section only needs opening to change something.
pub fn fold(title: &str, note: &str, open: bool, body: Markup) -> Markup {
    html! {
        details class="fold" open[open] {
            summary {
                span class="fold-title" { (title) }
                span class="fold-note" { (note) }
            }
            div class="fold-body" { (body) }
        }
    }
}

/// A button that copies `text`; ui.js does the copying.
pub fn copy_button(text: &str) -> Markup {
    html! { button type="button" class="button small" data-copy=(text) { "Copy" } }
}

/// A timestamp as people scan for it, with the exact time on hover.
pub fn when(iso: &str) -> Markup {
    html! { time datetime=(iso) title=(jakarta_time(iso)) { (ago(iso)) } }
}

/// Whole-minutes elapsed since an RFC3339 timestamp.
fn minutes_since(started_at: &str) -> Option<i64> {
    let started = chrono::DateTime::parse_from_rfc3339(started_at).ok()?;
    let elapsed = chrono::Utc::now().signed_duration_since(started.to_utc());
    Some(elapsed.num_minutes().max(0))
}

/// A stored UTC timestamp rendered as Asia/Jakarta wall clock.
///
/// History keeps UTC — sortable, unambiguous — but every human-facing page
/// shows WIB. Jakarta has never observed DST, so a fixed +07:00 offset is
/// correct indefinitely and spares the binary a tz-database dependency.
/// A malformed timestamp (hand-edited history file) passes through untouched
/// rather than blanking the cell.
pub fn jakarta_time(iso: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(iso) {
        Ok(dt) => {
            let wib = chrono::FixedOffset::east_opt(7 * 3600).expect("7h is a valid offset");
            dt.with_timezone(&wib)
                .format("%Y-%m-%d %H:%M:%S WIB")
                .to_string()
        }
        Err(_) => iso.to_string(),
    }
}

/// Human-readable run duration.
pub fn duration(record: &RunRecord) -> String {
    if record.status == "running" {
        return "—".to_string();
    }
    let ms = record.duration_ms;
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// Labelled read-only value.
pub fn field(label: &str, value: &str) -> Markup {
    html! {
        div class="field" {
            span class="field-label" { (label) }
            span class="field-value" { (value) }
        }
    }
}

/// Copy-friendly monospace value.
pub fn code_field(label: &str, value: &str) -> Markup {
    html! {
        div class="field" {
            span class="field-label" { (label) }
            code class="field-value mono" { (value) }
        }
    }
}

/// A themed single-choice dropdown: a `<details>` menu of radios, so the value
/// POSTs natively with the form — no JavaScript needed to submit.
///
/// `options` is `(value, display-text)`; `current` is the stored value
/// (anything not in options renders as its own display text). Checking a
/// radio is all the form needs; `ui.js` only closes the menu afterwards.
pub fn dropdown(name: &str, current: &str, options: &[(&str, &str)]) -> Markup {
    let display = options
        .iter()
        .find(|(value, _)| *value == current)
        .map(|(_, text)| *text)
        .unwrap_or(current);
    html! {
        div class="select" data-select {
            details class="select-menu" {
                summary {
                    span class="select-value" { (display) }
                    span class="select-caret" aria-hidden="true" {}
                }
                div class="select-options" {
                    @for (value, text) in options {
                        label {
                            input type="radio" id=(option_id(name, value))
                                  name=(name) value=(value)
                                  checked[*value == current];
                            span { (text) }
                        }
                    }
                }
            }
        }
    }
}

/// A themed checkbox: a real input (presence semantics preserved — unchecked
/// posts nothing) made invisible, with a styled box + checkmark beside it.
///
/// Invisible rather than `display: none`: a hidden input keeps its focus, so
/// the control stays keyboard-operable; the visuals live on `.checkbox-box`
/// and react to the input through sibling selectors.
pub fn checkbox(name: &str, checked: bool, label: &str, hint: Option<&str>) -> Markup {
    html! {
        label class="checkbox" {
            input type="checkbox" class="checkbox-input" name=(name) value="1"
                  checked[checked];
            span class="checkbox-box" aria-hidden="true" {}
            span class="checkbox-label" {
                (label)
                @if let Some(hint) = hint {
                    span class="hint" { (hint) }
                }
            }
        }
    }
}

/// Stable id for a dropdown option's radio, derived from the field name and
/// value: only `[a-z0-9_-]` survives, so a page rendering two dropdowns — or
/// the same one twice — never gets duplicate element ids.
fn option_id(name: &str, value: &str) -> String {
    let sanitise = |ch: char| match ch {
        'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => ch.to_ascii_lowercase(),
        _ => '-',
    };
    let mut id = String::with_capacity(name.len() + value.len() + 1);
    id.extend(name.chars().map(sanitise));
    id.push('-');
    id.extend(value.chars().map(sanitise));
    id
}

#[cfg(test)]
mod tests {
    use super::{history, jakarta_time, option_id, tick_level, HISTORY_RUNS};
    use crate::state::RunRecord;

    fn run(id: &str, status: &str, duration_ms: u64) -> RunRecord {
        RunRecord {
            id: id.into(),
            project_id: "site".into(),
            started_at: "2026-09-01T00:00:42Z".into(),
            finished_at: None,
            status: status.into(),
            duration_ms,
            message: String::new(),
            commit: None,
            author: None,
            triggered_by: None,
            telegram: None,
            rollback_to: None,
            branch: None,
        }
    }

    #[test]
    fn tick_height_follows_duration_and_never_vanishes() {
        assert_eq!(tick_level(&run("a", "success", 1000), 1000), 5);
        assert_eq!(tick_level(&run("a", "success", 500), 1000), 3);
        assert_eq!(tick_level(&run("a", "success", 0), 1000), 1);
        assert_eq!(tick_level(&run("a", "running", 0), 1000), 5);
        assert_eq!(tick_level(&run("a", "success", 0), 0), 5);
    }

    #[test]
    fn history_is_capped_and_reads_oldest_to_newest() {
        let runs: Vec<RunRecord> = (0..HISTORY_RUNS + 6)
            .map(|i| run(&format!("run-{i}"), "success", 10))
            .collect();
        let refs: Vec<&RunRecord> = runs.iter().collect();
        let markup = history(&refs, true).0;
        assert_eq!(markup.matches("/runs/run-").count(), HISTORY_RUNS);
        let newest = markup.find("/runs/run-0\"").unwrap();
        let older = markup.find("/runs/run-1\"").unwrap();
        assert!(older < newest, "{markup}");
        assert!(history(&[], true).0.is_empty());
    }

    #[test]
    fn option_ids_survive_values_that_are_not_id_safe() {
        assert_eq!(option_id("db_mode", "auto"), "db_mode-auto");
        assert_eq!(option_id("Deploy Kind", "a/b c"), "deploy-kind-a-b-c");
    }

    #[test]
    fn utc_timestamps_render_as_wib() {
        assert_eq!(
            jakarta_time("2026-09-01T00:00:42Z"),
            "2026-09-01 07:00:42 WIB"
        );
    }

    #[test]
    fn conversion_crosses_day_and_year_boundaries() {
        // 17:30 UTC on New Year's Eve is already 1 January in Jakarta.
        assert_eq!(
            jakarta_time("2026-12-31T17:30:00Z"),
            "2027-01-01 00:30:00 WIB"
        );
    }

    #[test]
    fn unparseable_timestamps_pass_through() {
        assert_eq!(jakarta_time("whenever"), "whenever");
        assert_eq!(jakarta_time(""), "");
    }
}
