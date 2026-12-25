//! Run history and the live log view.

use axum::{
    extract::{Path, Query},
    response::{IntoResponse, Redirect, Response},
};
use maud::{html, Markup};
use serde::Deserialize;

use crate::config::ProjectConfig;
use crate::executor;
use crate::state::{self, RunRecord, TelegramDelivery};
use crate::util;
use crate::web::views;
use crate::web::WebError;

/// How much of a log to show while tailing. Build logs can reach megabytes and
/// the tail is the interesting part.
const TAIL_BYTES: u64 = 64 * 1024;

#[derive(Deserialize)]
pub struct RunFilter {
    pub project: Option<String>,
    pub status: Option<String>,
}

/// Statuses the filter offers; what the executor and [`state`] write.
const STATUSES: [&str; 5] = ["success", "failed", "running", "cancelled", "interrupted"];

pub async fn index(Query(filter): Query<RunFilter>) -> Result<Markup, WebError> {
    // The filter form submits "any" as an empty value, which is no filter.
    let wanted = |value: &Option<String>| value.clone().filter(|v| !v.trim().is_empty());
    let (project, status) = (wanted(&filter.project), wanted(&filter.status));
    let filtered = project.is_some() || status.is_some();
    let runs: Vec<RunRecord> = state::load_runs()
        .into_iter()
        .filter(|run| {
            project.as_ref().is_none_or(|want| &run.project_id == want)
                && status.as_ref().is_none_or(|want| &run.status == want)
        })
        .collect();

    let cfg = crate::config::load_config()?;
    let body = html! {
        section class="page-head" {
            h1 { "Runs" }
            form method="get" action="/runs" class="filters" data-autosubmit {
                select name="project" aria-label="Project" {
                    option value="" { "All projects" }
                    @for p in &cfg.projects {
                        option value=(p.id) selected[project.as_deref() == Some(p.id.as_str())] { (p.name) }
                    }
                }
                select name="status" aria-label="Status" {
                    option value="" { "Any status" }
                    @for s in STATUSES {
                        option value=(s) selected[status.as_deref() == Some(s)] { (s) }
                    }
                }
                noscript { button type="submit" class="button" { "Filter" } }
                @if filtered { a class="button ghost" href="/runs" { "Clear" } }
            }
        }
        @if runs.is_empty() {
            section class="card empty" {
                @if filtered {
                    p { "No runs match these filters." }
                } @else {
                    p { "No runs recorded yet. Deploy a project and its run shows up here." }
                }
            }
        } @else {
            section class="card flush" {
                div class="table-scroll" {
                    table {
                        thead { tr {
                            th { "Status" } th { "Project" } th { "Result" } th { "Commit" }
                            th { "Trigger" } th { "Started" } th { "Duration" }
                        } }
                        tbody {
                            @for run in &runs {
                                tr {
                                    td class="nowrap" {
                                        (views::status_badge(Some(run)))
                                        (rollback_badge(run))
                                    }
                                    td {
                                        a href={ "/projects/" (run.project_id) } { (run.project_id) }
                                        div class="mono muted" {
                                            // Runs from before branch targets show the
                                            // project's primary branch.
                                            @match cfg.get(&run.project_id) {
                                                Some(project) => (views::run_branch(run, project)),
                                                None => (run.branch.as_deref().unwrap_or("—")),
                                            }
                                        }
                                    }
                                    td class="result" {
                                        a href={ "/runs/" (run.id) } {
                                            @if run.message.is_empty() { "View log" } @else { (run.message) }
                                        }
                                    }
                                    td title=[run.commit.as_deref()] {
                                        span class="mono" { (short_sha(run)) }
                                        @if let Some(author) = run.author.as_deref() {
                                            div class="muted small" { (author) }
                                        }
                                    }
                                    // Who or what started this run; runs from
                                    // before the field was recorded show a dash.
                                    td class="small" { (run.triggered_by.as_deref().unwrap_or("—")) }
                                    td class="nowrap small" { (views::when(&run.started_at)) }
                                    td class="nowrap small" { (views::duration(run)) }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(views::page(views::Nav::Runs, "Runs", body))
}

fn find_run(run_id: &str) -> Result<RunRecord, WebError> {
    state::load_runs()
        .into_iter()
        .find(|r| r.id == run_id)
        .ok_or_else(|| WebError::not_found("run"))
}

/// A sha clipped to the seven characters GitHub itself prints, so the column
/// stays narrow; the full value rides along in the cell's tooltip.
fn short_sha(run: &RunRecord) -> String {
    match run.commit.as_deref() {
        // Char-boundary-safe against a hand-edited history file.
        Some(sha) => sha.chars().take(7).collect(),
        None => "—".to_string(),
    }
}

/// The marker shown beside a run's status when the run was itself a rollback.
///
/// `rollback_to` is set only on runs a rollback produced, so its presence is
/// the whole test. The neutral badge colour keeps it informational — the
/// outcome it accompanies is whatever the deploy itself did, which the status
/// badge already says.
fn rollback_badge(run: &RunRecord) -> Markup {
    match run.rollback_to.as_deref() {
        Some(_) => html! { " " span class="badge badge-none" { "rollback" } },
        None => html! {},
    }
}

/// Whether the chat was actually notified about this run, and if not, why.
///
/// Rendered from the record rather than the log because the page stops
/// polling the log before the `# telegram:` note is written.
fn telegram_field(delivery: &TelegramDelivery) -> Markup {
    html! {
        div class="field" {
            span class="field-label" { "Telegram" }
            span class="field-value" {
                @if delivery.sent {
                    span class="badge badge-ok" { "sent" }
                } @else {
                    span class="badge badge-fail" { "not sent" }
                    @if !delivery.detail.is_empty() {
                        " "
                        span class="warn-inline" { (delivery.detail) }
                    }
                }
            }
        }
    }
}

pub async fn detail(Path(run_id): Path<String>) -> Result<Markup, WebError> {
    let run = find_run(&run_id)?;
    let project = run_project(&run);
    let body = html! {
        (run_header(&run, project.as_ref(), false))
        section class="card" {
            div class="card-head" {
                h2 { "Output" }
                div class="actions" {
                    // Autoscroll only means something while output is still
                    // arriving, so finished runs get no toggle. It sits outside
                    // #log-pane on purpose: the pane replaces itself every poll
                    // and would take a focused or mid-click checkbox with it.
                    @if run.status == "running" {
                        label class="log-toggle" for="autoscroll" {
                            input id="autoscroll" type="checkbox" checked {}
                            "Auto-scroll"
                        }
                    }
                    a class="button small" href={ "/runs/" (run.id) "/raw" } { "Raw log" }
                }
            }
            (log_block(&run))
        }
        // The only page with bespoke behaviour; log.js keeps the output pane
        // pinned to the newest line. Loaded here rather than in every page
        // head, and versioned like the other assets so upgrades bust caches.
        script src={ "/static/log.js?v=" (env!("CARGO_PKG_VERSION")) } defer {}
    };
    let nav = match &project {
        Some(project) => views::Nav::Project(&project.id),
        None => views::Nav::Runs,
    };
    Ok(views::page(nav, "Run", body))
}

/// The project a run belongs to, unless it has since been deleted.
fn run_project(run: &RunRecord) -> Option<ProjectConfig> {
    crate::config::load_config().ok()?.get(&run.project_id).cloned()
}

/// Everything above the log: outcome, actions, and the facts of the run.
///
/// Its own element so the last log poll can replace it out of band (`oob`):
/// otherwise the page would still say "running", and still offer Cancel, under
/// the log of a deploy that has finished.
fn run_header(run: &RunRecord, project: Option<&ProjectConfig>, oob: bool) -> Markup {
    html! {
        div id="run-header" hx-swap-oob=[oob.then_some("true")] {
            section class="page-head" {
                div {
                    h1 {
                        @match project {
                            Some(project) => a href={ "/projects/" (project.id) } { (project.name) },
                            None => (run.project_id),
                        }
                        (views::status_badge(Some(run)))
                        (rollback_badge(run))
                    }
                    p class="meta" {
                        span { "Started " (views::when(&run.started_at)) }
                        @if run.status != "running" { span { "took " (views::duration(run)) } }
                        @if let Some(trigger) = run.triggered_by.as_deref() { span { (trigger) } }
                    }
                }
                div class="actions" {
                    // The only way to stop a deploy mid-flight without killing the
                    // daemon. Shown only while a run is genuinely in progress, so a
                    // stale page can never cancel an already-finished one.
                    @if run.status == "running" {
                        form method="post" action={ "/runs/" (run.id) "/cancel" }
                             data-confirm="Cancel this run? The running deploy process will be killed." {
                            button type="submit" class="button danger" { "Cancel run" }
                        }
                    }
                    // Only a successful run with a recorded commit has something
                    // to replay. The link carries no data-confirm because it lands
                    // on a confirm page that spells out the database side too.
                    @if run.status == "success" && run.commit.is_some() {
                        a class="button"
                           href={ "/projects/" (run.project_id) "/rollback?to=" (run.id) } {
                            "Roll back to this run"
                        }
                    }
                }
            }
            section class="card facts" {
                @if !run.message.is_empty() { (views::field("Result", &run.message)) }
                @match project {
                    Some(project) => (views::code_field("Branch", views::run_branch(run, project))),
                    None => @if let Some(branch) = run.branch.as_deref() { (views::code_field("Branch", branch)) },
                }
                // The target this rollback replayed, so the trail reads
                // "rolled back to <run>" without hunting through the history.
                @if let Some(target) = run.rollback_to.as_deref() {
                    (views::code_field("Rolled back to", target))
                }
                @if let Some(sha) = &run.commit {
                    (views::code_field("Commit", sha))
                }
                @if let Some(author) = &run.author {
                    (views::field("Author", author))
                }
                (views::field("Started", &views::jakarta_time(&run.started_at)))
                @if let Some(finished) = &run.finished_at {
                    (views::field("Finished", &views::jakarta_time(finished)))
                }
                @if let Some(delivery) = &run.telegram {
                    (telegram_field(delivery))
                }
                (views::code_field("Run id", &run.id))
            }
        }
    }
}

/// The self-terminating log tail.
///
/// The element replaces itself on every poll. Once the run is no longer
/// `running` the returned markup simply omits `hx-get`/`hx-trigger`, so polling
/// stops on its own — no timer to cancel and no JavaScript of our own.
fn log_block(run: &RunRecord) -> Markup {
    let finished = run.status != "running";
    let text = util::strip_ansi(&state::read_run_log_tail(&run.id, TAIL_BYTES));
    html! {
        div id="log-pane"
            hx-get=[(!finished).then(|| format!("/f/runs/{}/log", run.id))]
            hx-trigger=[(!finished).then_some("load delay:2s")]
            hx-swap="outerHTML" {
            @if text.trim().is_empty() {
                p class="muted" { "No output yet." }
            } @else {
                pre class="log" { (text) }
            }
            @if !finished {
                p class="muted small" { "Live. Refreshes every 2 seconds." }
            }
        }
    }
}

pub async fn log_fragment(Path(run_id): Path<String>) -> Result<Markup, WebError> {
    let run = find_run(&run_id)?;
    Ok(html! {
        (log_block(&run))
        // Only the poll that finds the run finished; replacing the header on
        // every tick would pull the Cancel button from under the pointer.
        @if run.status != "running" {
            (run_header(&run, run_project(&run).as_ref(), true))
        }
    })
}

pub async fn raw(Path(run_id): Path<String>) -> Result<Response, WebError> {
    let run = find_run(&run_id)?;
    let text = state::read_run_log(&run.id);
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        text,
    )
        .into_response())
}

/// Cancel an in-flight run. When this daemon owns the run, its cancel signal is
/// tripped and the run marks itself `cancelled`. When it does not (a CLI run in
/// another process, or a record orphaned by a crash), force-close the record
/// instead — otherwise the button would silently do nothing and the run would
/// sit as `running` forever. A still-running CLI run self-heals by overwriting
/// the record when its own `finalize` lands.
pub async fn cancel(Path(run_id): Path<String>) -> Result<Response, WebError> {
    if !executor::cancel_run(&run_id) {
        // On a full disk the record is still closed in memory, so the run
        // page shows it cancelled and the banner says why nothing saved.
        if let Err(error) = crate::state::force_cancel_run(&run_id) {
            if !crate::disk::is_disk_full(&error) {
                return Err(error.into());
            }
        }
    }
    Ok(Redirect::to(&format!("/runs/{run_id}")).into_response())
}

#[cfg(test)]
mod tests {
    use axum::extract::Query;

    use super::{index, log_fragment, Path, RunFilter};
    use crate::state::{append_run, RunRecord};

    fn run(id: &str, status: &str) -> RunRecord {
        RunRecord {
            id: id.into(),
            project_id: "site".into(),
            started_at: crate::util::now_iso(),
            finished_at: None,
            status: status.into(),
            duration_ms: 1200,
            message: format!("message of {id}"),
            commit: None,
            author: None,
            triggered_by: None,
            telegram: None,
            rollback_to: None,
            branch: Some("main".into()),
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn filters_treat_blank_as_any_and_the_last_poll_updates_the_header() {
        let _config = crate::util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = crate::util::STATE_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct UnsetDirs;
        impl Drop for UnsetDirs {
            fn drop(&mut self) {
                std::env::remove_var("WEBHOOKR_CONFIG_DIR");
                std::env::remove_var("WEBHOOKR_CONFIG");
                std::env::remove_var("WEBHOOKR_STATE_DIR");
            }
        }
        let root =
            std::env::temp_dir().join(format!("webhookr-web-runs-{}", crate::util::new_run_id()));
        std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
        std::env::set_var("WEBHOOKR_CONFIG", root.join("config.json"));
        std::env::set_var("WEBHOOKR_STATE_DIR", root.join("state"));
        let _unset = UnsetDirs;

        append_run(run("good", "success")).unwrap();
        append_run(run("bad", "failed")).unwrap();
        append_run(run("busy", "running")).unwrap();

        // What the filter form submits with only a status chosen.
        let page = index(Query(RunFilter {
            project: Some(String::new()),
            status: Some("failed".into()),
        }))
        .await
        .unwrap()
        .0;
        assert!(page.contains("message of bad"), "{page}");
        assert!(!page.contains("message of good"), "{page}");

        // While running, the poll leaves the header (and its Cancel button)
        // alone; the poll that finds the run finished replaces it.
        let live = log_fragment(Path("busy".into())).await.unwrap().0;
        assert!(live.contains("hx-trigger") && !live.contains("run-header"), "{live}");
        let done = log_fragment(Path("good".into())).await.unwrap().0;
        assert!(done.contains(r#"id="run-header" hx-swap-oob="true""#), "{done}");
        assert!(!done.contains("hx-trigger"), "{done}");

        std::fs::remove_dir_all(&root).unwrap();
    }
}
