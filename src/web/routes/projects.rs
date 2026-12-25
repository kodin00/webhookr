//! Project CRUD, secrets, and deploy triggers.

use axum::{
    extract::{Path, Query},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    Form,
};
use maud::{html, Markup};
use serde::Deserialize;

use crate::backup;
use crate::config::{self, ProjectConfig, PRESETS};
use crate::executor;
use crate::state;
use crate::util;
use crate::web::forms::{self, row_key, BranchRow, ProjectForm};
use crate::web::views;
use crate::web::WebError;

fn load_project(id: &str) -> Result<(config::AppConfig, ProjectConfig), WebError> {
    let cfg = config::load_config()?;
    let project = cfg
        .get(id)
        .cloned()
        .ok_or_else(|| WebError::not_found("project"))?;
    Ok((cfg, project))
}

// ----- list & detail -----------------------------------------------------

pub async fn list() -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    let latest = state::latest_by_project();
    let body = html! {
        section class="page-head" {
            h1 { "Projects" }
            a class="button primary" href="/projects/new" { "Add project" }
        }
        @if cfg.projects.is_empty() {
            section class="card empty" {
                p { "No projects configured yet. Add one to get its webhook URL." }
            }
        } @else {
            section class="card flush" {
                div class="table-scroll" {
                    table {
                        thead { tr {
                            th { "Name" } th { "Last run" } th { "Branch" } th { "Deployment" }
                            th { "Webhook URL" }
                        } }
                        tbody {
                            @for project in &cfg.projects {
                                @let url = config::webhook_url(&cfg, &project.id);
                                @let run = latest.get(&project.id);
                                tr {
                                    td { a href={ "/projects/" (project.id) } { (project.name) } }
                                    td class="nowrap" {
                                        (views::status_badge(run))
                                        @if let Some(run) = run {
                                            " " span class="muted small" { (views::when(&run.started_at)) }
                                        }
                                    }
                                    td class="mono" { (project.branch_names().join(", ")) }
                                    td { (project.preset_label()) }
                                    td {
                                        div class="copy-row" {
                                            span class="mono" { (url) }
                                            (views::copy_button(&url))
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(views::page(views::Nav::Projects, "Projects", body))
}

pub async fn detail(
    Path(id): Path<String>,
    Query(started): Query<DetailQuery>,
) -> Result<Markup, WebError> {
    detail_body(&id, started.backed_up.is_some(), None).await
}

/// The whole project page.
///
/// Shared with the deploy-secrets routes below, which re-render it with an
/// error when a form fails validation — the same re-render-with-error pattern
/// the create/edit forms use, rather than throwing the operator at a bare
/// error page.
pub(crate) async fn detail_body(
    id: &str,
    backup_started: bool,
    error: Option<&str>,
) -> Result<Markup, WebError> {
    // Present only right after the "Back up now" button redirects back, so
    // the operator knows why the list below has not changed yet.
    let (cfg, project) = load_project(id)?;
    let runs: Vec<_> = state::load_runs()
        .into_iter()
        .filter(|r| r.project_id == id)
        .take(views::HISTORY_RUNS)
        .collect();
    let hook_url = config::webhook_url(&cfg, &project.id);
    // Which branch the shared worktree sits on right now — `Some("")` is a
    // detached HEAD (a rollback), `None` no checkout yet.
    let checked_out = crate::executor::current_branch(&project.path).await;
    // Tokens now come from the linked github key (set in Settings). Show the
    // key's label when one is linked; fall back to "stored (legacy)" for a
    // pre-existing per-project token, or "none" for a public repo.
    let credentials = match cfg.github_key(&project) {
        Some(key) => key.label.as_str(),
        None => {
            if !project.git_token.is_empty() {
                "stored (legacy)"
            } else {
                "none (public repo)"
            }
        }
    };
    // Probed per view rather than cached: one `docker compose config` keeps
    // this card honest about what a rollback here would actually restore.
    let database = backup::database_for(&project).await;
    // Every extra branch's own database, for its "Back up now" button: a
    // target's database block (and compose file) can differ from the primary's.
    let mut branch_databases = Vec::new();
    for target in project.targets().into_iter().skip(1) {
        let db = backup::database_for(&target).await;
        branch_databases.push((target.branch.clone(), db.is_some()));
    }
    let targets = project.targets();
    let backups = backup::load_index(&project.id);
    let database_label = {
        let label = match &database {
            Some(db) => format!("{} — service “{}”", db.kind.as_str(), db.service),
            None if project.database.mode == "off" => {
                "off — rollbacks restore code only".to_string()
            }
            None => "none detected — rollbacks restore code only".to_string(),
        };
        // Name the compose file detection is pinned to, when one is set: it
        // is the difference between "nothing there" and "wrong file", and
        // this card is what an operator reads before trusting a rollback.
        if project.database.compose_file.is_empty() {
            label
        } else {
            format!("{label} · {}", project.database.compose_file)
        }
    };
    let backups_label = if project.database.backups {
        format!("on, keeping the newest {}", project.database.keep)
    } else {
        "off".to_string()
    };
    // The project's stored deploy secrets (never their values) and the
    // connection options for the source form, "none" first.
    let store = crate::secrets::load()?;
    let project_secrets = store.project(&project.id);
    let connection_options: Vec<(String, String)> =
        std::iter::once((String::new(), "none — no Infisical source".to_string()))
            .chain(cfg.infisical_connections.iter().map(|c| {
                let label = if c.label.trim().is_empty() {
                    c.id.clone()
                } else {
                    format!("{} ({})", c.label, c.id)
                };
                (c.id.clone(), label)
            }))
            .collect();
    let connection_options: Vec<(&str, &str)> = connection_options
        .iter()
        .map(|(value, text)| (value.as_str(), text.as_str()))
        .collect();

    let running = runs.iter().any(|r| r.status == "running");
    let latest = runs.first();
    let history: Vec<&state::RunRecord> = runs.iter().collect();
    // GitHub's own page for adding the hook, when the repository is there.
    let github_hooks = crate::github::parse_repo(&project.repository)
        .filter(|repo| repo.host == "github.com")
        .map(|repo| format!("https://github.com/{}/{}/settings/hooks", repo.owner, repo.repo));

    // Every form that re-renders this page with an error lives on the Secrets
    // tab, so an error opens there, beside the form it is about.
    let tab = if error.is_some() {
        "secrets"
    } else if backup_started {
        "backups"
    } else {
        "runs"
    };
    let mut tabs = vec![("runs", "Runs")];
    if !project.branches.is_empty() {
        tabs.push(("branches", "Branches"));
    }
    tabs.extend([
        ("webhook", "Webhook"),
        ("secrets", "Secrets"),
        ("backups", "Backups"),
        ("configuration", "Configuration"),
    ]);

    let body = html! {
        section class="page-head" {
            div {
                h1 { (project.name) (views::status_badge(latest)) }
                p class="meta" {
                    @if let Some(run) = latest {
                        span { "Last run " (views::when(&run.started_at)) }
                    } @else {
                        span { "Not deployed yet" }
                    }
                    span class="mono" { (project.branch) }
                    span { (project.preset_label()) }
                }
            }
            div class="actions" {
                @if running {
                    form method="post" action={ "/projects/" (project.id) "/cancel" }
                         data-confirm="Cancel the running deploy? The process will be killed." {
                        button type="submit" class="button danger" { "Cancel run" }
                    }
                    // A direct link so the operator can watch the run they are
                    // about to stop, without navigating through the run list.
                    @if let Some(run) = runs.iter().find(|r| r.status == "running") {
                        a class="button primary" href={ "/runs/" (run.id) } { "View live run" }
                    }
                } @else {
                    form method="post" action={ "/projects/" (project.id) "/deploy" } {
                        button type="submit" class="button" title="Deploy again without pulling" { "Redeploy" }
                    }
                    form method="post" action={ "/projects/" (project.id) "/update-app" } {
                        button type="submit" class="button primary" { "Pull & deploy" }
                    }
                }
            }
        }
        @if let Some(error) = error { (views::alert("error", error)) }
        (views::history(&history, true))
        (views::tabs(tab, &tabs))

        (views::panel(tab, "runs", html! {
            section class="card flush" {
                @if runs.is_empty() {
                    p class="muted pad" {
                        "No runs yet. Deploy now, or set up the webhook so a push does it."
                    }
                } @else {
                    ul class="run-list" {
                        @for run in runs.iter().take(10) {
                            li {
                                (views::status_badge(Some(run)))
                                a class="run-result" href={ "/runs/" (run.id) } {
                                    @if run.message.is_empty() { "View log" } @else { (run.message) }
                                }
                                span class="meta" {
                                    span class="mono" { (views::run_branch(run, &project)) }
                                    @if let Some(author) = run.author.as_deref() {
                                        span { (author) }
                                    }
                                    @if let Some(trigger) = run.triggered_by.as_deref() {
                                        span { (trigger) }
                                    }
                                    @if run.status != "running" { span { (views::duration(run)) } }
                                    (views::when(&run.started_at))
                                }
                            }
                        }
                    }
                }
            }
            @if !runs.is_empty() {
                p { a href={ "/runs?project=" (project.id) } { "All runs of this project" } }
            }
        }))

        @if !project.branches.is_empty() {
            (views::panel(tab, "branches", html! {
                section class="card" {
                    h2 { "Branches" }
                    p class="hint" {
                        "One checkout and one webhook URL; a delivery for each branch checks it "
                        "out here and deploys with that branch's settings. The worktree is on "
                        @match checked_out.as_deref() {
                            Some("") => { "a detached commit (rollback)" }
                            Some(branch) => { span class="mono" { (branch) } }
                            None => { "nothing yet (not cloned)" }
                        }
                        ". Redeploy switches to a branch's last-pulled code without fetching."
                    }
                    @for target in &targets {
                        div class="entry" {
                            div class="entry-head" {
                                h3 {
                                    span class="mono" { (target.branch) }
                                    @if project.is_primary_branch(&target.branch) {
                                        span class="badge badge-none" { "primary" }
                                    }
                                    @if checked_out.as_deref() == Some(target.branch.as_str()) {
                                        span class="badge badge-none" title="The shared worktree is on this branch" { "checked out" }
                                    }
                                }
                                div class="actions" {
                                    form method="post"
                                         action={ "/projects/" (project.id) "/deploy" (branch_qs(&project, &target.branch)) } {
                                        button type="submit" class="button small"
                                               title="Deploy this branch's last-pulled code without fetching; switches the worktree to it if needed" { "Redeploy" }
                                    }
                                    form method="post"
                                         action={ "/projects/" (project.id) "/update-app" (branch_qs(&project, &target.branch)) } {
                                        button type="submit" class="button small primary" { "Pull & deploy" }
                                    }
                                }
                            }
                            (views::field("Deployment", target.preset_label()))
                            @if target.uses_compose() {
                                (views::code_field("Compose file", &target.compose_file))
                                (views::code_field(
                                    "Compose project",
                                    if target.compose_project.trim().is_empty() { "default" } else { &target.compose_project },
                                ))
                            }
                            @if !target.working_dir.trim().is_empty() {
                                (views::code_field("Working directory", &target.working_dir))
                            }
                            @if !target.env_file.trim().is_empty() {
                                (views::code_field("Env file", &target.env_file))
                            }
                            div class="field" {
                                span class="field-label" { "Runs" }
                                pre class="field-value log cmd-preview" { (config::deploy_command_preview(target)) }
                            }
                        }
                    }
                }
            }))
        }

        (views::panel(tab, "webhook", html! {
            section class="card" {
                h2 { "Webhook" }
                div class="field" {
                    span class="field-label" { "Payload URL" }
                    span class="field-value copy-row" {
                        code class="mono" { (hook_url) }
                        (views::copy_button(&hook_url))
                    }
                }
                (views::field("Verification", verify_label(&project.verify_mode)))
                (views::field("Triggers", &project.triggers_label()))

                @if project.status_reports {
                    (views::code_field("Commit status", &project.effective_status_context()))
                    @if let Some(problem) = cfg.status_report_problem(&project) {
                        div class="field" {
                            span class="field-label" {}
                            span class="field-value warn-inline" { (problem) }
                        }
                    }
                } @else {
                    (views::field("Commit status", "not reported"))
                }

                div class="field" {
                    span class="field-label" { "Secret" }
                    span class="field-value" {
                        // Kept out of the initial HTML so it is not sitting in a
                        // page left open on a second screen.
                        span id="secret" class="mono" { "••••••••••••" }
                        button class="button small"
                            hx-get={ "/f/projects/" (project.id) "/secret" }
                            hx-target="#secret" hx-swap="outerHTML" { "Reveal" }
                    }
                }

                @if let Some(url) = &github_hooks {
                    p {
                        a class="button" href=(url) target="_blank" rel="noreferrer" { "Open GitHub webhook settings" }
                        span class="hint" {
                            "Choose “Add webhook”, paste the payload URL and secret, and set the content type to application/json."
                        }
                    }
                }

                details {
                    summary { "Example request" }
                    pre class="log" { (curl_example(&project, &hook_url)) }
                }

                form method="post" action={ "/projects/" (project.id) "/secret/rotate" }
                     data-confirm="Rotate this secret? The old one stops working immediately." {
                    button type="submit" class="button danger small" { "Rotate secret" }
                }
            }
        }))

        (views::panel(tab, "secrets", html! {
            section class="card" {
                h2 { "Secrets" }
                p class="hint" {
                    "Deploy secrets: environment values injected into every run of \
                     this project and its branches. Values are never shown here — \
                     the run log names them and redacts them everywhere else."
                }
                @if let Some(secrets) = project_secrets {
                    @if !secrets.entries.is_empty() {
                        div class="table-scroll" {
                            table {
                                thead { tr {
                                    th { "Key" } th { "Source" } th { "Updated" } th {}
                                } }
                                tbody {
                                    @for (key, entry) in &secrets.entries {
                                        tr {
                                            td class="mono" { (key) }
                                            td { (secret_source_badge(entry.source)) }
                                            td class="mono small" title=(entry.updated_at) {
                                                (views::jakarta_time(&entry.updated_at))
                                            }
                                            td {
                                                form method="post"
                                                     action={ "/projects/" (project.id) "/secrets/" (key) "/delete" } {
                                                    button type="submit" class="button small danger"
                                                           data-confirm="Delete this secret?" {
                                                        "Delete"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } @else {
                        p class="muted" { "No secrets stored yet." }
                    }
                } @else {
                    p class="muted" { "No secrets stored yet." }
                }

                form method="post" action={ "/projects/" (project.id) "/secrets" } class="form" {
                    fieldset {
                        legend { "Set a secret" }
                        label {
                            span { "Key" }
                            input type="text" name="key" class="mono" required
                                  placeholder="DB_PASSWORD";
                            span class="hint" {
                                "Environment-variable style: letters, digits and '_' \
                                 starting with a letter or '_'. WEBHOOKR_* is reserved."
                            }
                        }
                        label {
                            span { "Value" }
                            textarea name="value" rows="3" required {}
                            span class="hint" {
                                "Stored as typed and never shown again — set it again to change it."
                            }
                        }
                    }
                    div class="form-actions" {
                        button type="submit" class="button primary" { "Set secret" }
                    }
                }

                @match project_secrets.and_then(|s| s.last_import.as_ref()) {
                    Some(info) => {
                        (views::code_field(
                            "Last import",
                            &format!(
                                "{} — imported {}, removed {}",
                                views::jakarta_time(&info.at),
                                info.imported,
                                info.removed
                            ),
                        ))
                        @if !info.skipped.is_empty() {
                            (views::field("Skipped", &info.skipped.join(", ")))
                        }
                        @if let Some(error) = &info.error {
                            p class="warn-inline" { (error) }
                        }
                    }
                    None => {}
                }

                @if project.infisical.is_configured() {
                    div class="actions" {
                        form method="post" action={ "/projects/" (project.id) "/secrets/import" } {
                            button type="submit" class="button" { "Import from Infisical" }
                        }
                    }
                    @if let Some(problem) = cfg.infisical_problem(&project) {
                        p class="warn-inline" { (problem) }
                    }
                }

                (views::fold(
                    "Infisical source",
                    if project.infisical.is_configured() { "configured" } else { "not set up" },
                    error.is_some(),
                    html! {
                        form method="post" action={ "/projects/" (project.id) "/infisical" } class="form" {
                            span class="hint" {
                                "Import the project's deploy secrets from Infisical. Every \
                                 branch shares this source; manual values always win over \
                                 imported ones."
                            }
                            label {
                                span { "Connection" }
                                (views::dropdown(
                                    "connection_id",
                                    &project.infisical.connection_id,
                                    &connection_options,
                                ))
                                span class="hint" {
                                    "\"none\" clears the source. Connections are managed \
                                     under Settings → Infisical."
                                }
                            }
                            label {
                                span { "Infisical project id" span class="optional" { "required when a connection is set" } }
                                input type="text" name="project_id" class="mono"
                                      value=(project.infisical.project_id);
                            }
                            label {
                                span { "Environment" span class="optional" { "required when a connection is set" } }
                                input type="text" name="environment" value=(project.infisical.environment)
                                      placeholder="prod";
                                span class="hint" { "The environment slug inside the Infisical project." }
                            }
                            label {
                                span { "Secret path" }
                                input type="text" name="secret_path" value=(project.infisical.secret_path)
                                      placeholder="/" required;
                                span class="hint" { "Folder the secrets are read from; \"/\" is the project root." }
                            }
                            (views::checkbox(
                                "recursive",
                                project.infisical.recursive,
                                "Include nested folders",
                                Some("Reads every folder under the secret path."),
                            ))
                            (views::checkbox(
                                "sync_on_deploy",
                                project.infisical.sync_on_deploy,
                                "Import at the start of every deploy",
                                Some(
                                    "A failed sync is logged and the run continues on the \
                                     last imported values.",
                                ),
                            ))
                            div class="form-actions" {
                                button type="submit" class="button primary" { "Save source" }
                            }
                        }
                    },
                ))
            }
        }))

        (views::panel(tab, "backups", html! {
            section class="card" {
                h2 { "Database & backups" }
                (views::field("Database", &database_label))
                (views::field("Pre-deploy backups", &backups_label))
                @if backup_started {
                    // The dump runs in the background, so the list below cannot
                    // have changed yet — say so instead of looking like a no-op.
                    p class="warn-inline" {
                        "Manual backup started — it appears in the list below when the dump "
                        "finishes (failures are narrated in manual.log under the project's "
                        "backups directory)."
                    }
                }
                div class="actions" {
                    @if database.is_some() {
                        form method="post" action={ "/projects/" (project.id) "/backup" } {
                            button type="submit" class="button small" {
                                "Back up now"
                                @if !project.branches.is_empty() { " (" (project.branch) ")" }
                            }
                        }
                    }
                    @for (branch, has_db) in &branch_databases {
                        @if *has_db {
                            form method="post"
                                 action={ "/projects/" (project.id) "/backup" (branch_qs(&project, branch)) } {
                                button type="submit" class="button small" { "Back up now (" (branch) ")" }
                            }
                        }
                    }
                }
                @if backups.is_empty() {
                    p class="muted" {
                        "No backups yet — the next deploy with backups on takes one"
                        @if database.is_none() {
                            " (none will be taken until a database is detected or configured)"
                        }
                        "."
                    }
                } @else {
                    div class="table-scroll" {
                        table {
                            thead { tr {
                                th { "Saved" } th { "Engine" } th { "Taken" } th { "File" } th { "Size" }
                            } }
                            tbody {
                                @for backup in &backups {
                                    tr {
                                        td class="mono small" title=(backup.created_at) {
                                            (views::jakarta_time(&backup.created_at))
                                        }
                                        td class="small" { (backup.kind) }
                                        td class="small" {
                                            (backup.label)
                                            @if !backup.before_run.is_empty() {
                                                " — "
                                                // The run whose undo restores this
                                                // dump; one hop to see what it was.
                                                a href={ "/runs/" (backup.before_run) } { "view run" }
                                            }
                                        }
                                        td class="mono small" { (backup.file) }
                                        td class="mono small" { (human_size(backup.size)) }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }))

        (views::panel(tab, "configuration", html! {
            section class="card" {
                div class="card-head" {
                    h2 { "Configuration" }
                    a class="button small" href={ "/projects/" (project.id) "/edit" } { "Edit" }
                }
                (views::code_field("ID", &project.id))
                (views::code_field("Path", &project.path))
                @if !project.working_dir.trim().is_empty() {
                    (views::code_field("Working directory", &project.working_dir))
                }
                @if !project.repository.is_empty() {
                    (views::code_field("Repository", &project.repository))
                    (views::field("GitHub key", credentials))
                }
                (views::code_field("Branch", &project.branch))
                (views::field("Deployment", project.preset_label()))
                @if project.uses_compose() {
                    (views::code_field("Compose file", &project.compose_file))
                    @if !project.compose_profiles.is_empty() {
                        (views::code_field("Profiles", &project.compose_profiles.join(", ")))
                    }
                    @if !project.env_file.trim().is_empty() {
                        (views::code_field("Env file", &project.env_file))
                    }
                    @if !project.compose_project.trim().is_empty() {
                        (views::code_field("Compose project", &project.compose_project))
                    }
                }
                div class="field" {
                    span class="field-label" { "Runs" }
                    span class="field-value" {
                        pre class="log cmd-preview" { (config::deploy_command_preview(&project)) }
                    }
                }
            }
            section class="card" {
                h2 { "Delete project" }
                p class="hint" {
                    "Removes the webhook route and its configuration. The checkout stays on disk."
                }
                div class="actions" {
                    a class="button danger" href={ "/projects/" (project.id) "/delete" } { "Delete project" }
                }
            }
        }))
    };
    Ok(views::page(views::Nav::Project(&project.id), &project.name, body))
}

/// `?branch=<name>` for a non-primary branch, empty for the primary, so the
/// per-branch buttons post to the same routes the primary ones always used.
fn branch_qs(project: &ProjectConfig, branch: &str) -> String {
    if project.is_primary_branch(branch) {
        return String::new();
    }
    let encoded: String = form_urlencoded::byte_serialize(branch.trim().as_bytes()).collect();
    format!("?branch={encoded}")
}

/// The `?branch=` query the trigger and backup routes accept. Absent means
/// the primary branch.
#[derive(Deserialize)]
pub struct BranchQuery {
    pub branch: Option<String>,
}

/// The effective config for the requested branch, or a 400 naming it.
fn resolve_target(
    project: &ProjectConfig,
    branch: Option<&str>,
) -> Result<ProjectConfig, WebError> {
    let branch = branch
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| project.branch.trim());
    project.target(branch).ok_or_else(|| {
        WebError::new(
            StatusCode::BAD_REQUEST,
            anyhow::anyhow!("'{}' does not deploy branch '{branch}'", project.id),
        )
    })
}

fn verify_label(mode: &str) -> &'static str {
    match mode {
        "token" => "Shared token (X-Webhookr-Key header)",
        _ => "GitHub signature (X-Hub-Signature-256)",
    }
}

fn curl_example(project: &ProjectConfig, url: &str) -> String {
    match project.verify_mode.as_str() {
        "token" => {
            let mut out = format!(
                "# {}\ncurl -X POST -H 'X-Webhookr-Key: <secret>' \\\n  {url}",
                if project.branches.is_empty() {
                    "Deploys the configured branch".to_string()
                } else {
                    format!("Primary branch ({})", project.branch)
                }
            );
            for extra in &project.branches {
                let branch: String =
                    form_urlencoded::byte_serialize(extra.branch.trim().as_bytes()).collect();
                out.push_str(&format!(
                    "\n\n# Branch {}\ncurl -X POST -H 'X-Webhookr-Key: <secret>' \\\n  '{url}?branch={branch}'",
                    extra.branch.trim()
                ));
            }
            out
        }
        _ => format!(
            "# GitHub sends this automatically once the secret is set.\n\
             # Settings -> Webhooks -> Add webhook\n\
             #   Payload URL:  {url}\n\
             #   Content type: application/json\n\
             #   Secret:       <secret>"
        ),
    }
}

/// Fragment: the plaintext secret, swapped in on demand.
pub async fn reveal_secret(Path(id): Path<String>) -> Result<Markup, WebError> {
    let (_, project) = load_project(&id)?;
    Ok(html! {
        span id="secret" class="copy-row" {
            span class="mono selectable" { (project.secret) }
            (views::copy_button(&project.secret))
        }
    })
}

// ----- create & edit -----------------------------------------------------

pub async fn new_form() -> Result<Markup, WebError> {
    let blank = ProjectForm {
        name: String::new(),
        id: String::new(),
        repository: String::new(),
        github_key_id: String::new(),
        path: String::new(),
        branch: "main".to_string(),
        command: String::new(),
        working_dir: String::new(),
        deploy_preset: "custom".to_string(),
        compose_file: "compose.yaml".to_string(),
        compose_profiles: String::new(),
        verify_mode: "github".to_string(),
        trigger_push: None,
        trigger_merge: None,
        merge_sources: String::new(),
        status_reports: None,
        status_context: String::new(),
        db_mode: String::new(),
        db_kind: String::new(),
        db_service: String::new(),
        db_compose_file: String::new(),
        db_backups: None,
        db_keep: String::new(),
        env_file: String::new(),
        compose_project: String::new(),
        bt: Default::default(),
    };
    Ok(views::page(
        views::Nav::Projects,
        "Add project",
        project_form("Add project", "/projects", &blank, None, None),
    ))
}

pub async fn edit_form(Path(id): Path<String>) -> Result<Markup, WebError> {
    let (_, project) = load_project(&id)?;
    let form = ProjectForm::from_project(&project);
    Ok(views::page(
        views::Nav::Project(&project.id),
        "Edit project",
        project_form(
            &format!("Edit {}", project.name),
            &format!("/projects/{}", project.id),
            &form,
            Some(&project.id),
            None,
        ),
    ))
}

pub async fn create(Form(form): Form<ProjectForm>) -> Result<Response, WebError> {
    let project = match form.to_project(None) {
        Ok(project) => project,
        // Re-render with what they typed rather than throwing it away.
        Err(error) => {
            return Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    views::Nav::Projects,
                    "Add project",
                    project_form(
                        "Add project",
                        "/projects",
                        &form,
                        None,
                        Some(&forms::explain(&error)),
                    ),
                ),
            )
                .into_response())
        }
    };

    let id = project.id.clone();
    let taken = config::update_config(|cfg| {
        if cfg.get(&id).is_some() {
            anyhow::bail!("a project with id '{id}' already exists");
        }
        ensure_path_free(cfg, &id, &project.path)?;
        cfg.upsert(project);
        Ok(())
    });

    match taken {
        Ok(()) => Ok(Redirect::to(&format!("/projects/{id}#webhook")).into_response()),
        Err(error) => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            views::page(
                views::Nav::Projects,
                "Add project",
                project_form(
                    "Add project",
                    "/projects",
                    &form,
                    None,
                    Some(&forms::explain(&error)),
                ),
            ),
        )
            .into_response()),
    }
}

pub async fn update(
    Path(id): Path<String>,
    Form(form): Form<ProjectForm>,
) -> Result<Response, WebError> {
    let (_, existing) = load_project(&id)?;

    let project = match form.to_project(Some(&existing)) {
        Ok(project) => project,
        Err(error) => {
            return Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    views::Nav::Project(&id),
                    "Edit project",
                    project_form(
                        &format!("Edit {}", existing.name),
                        &format!("/projects/{id}"),
                        &form,
                        Some(&id),
                        Some(&forms::explain(&error)),
                    ),
                ),
            )
                .into_response())
        }
    };

    config::update_config(|cfg| {
        ensure_path_free(cfg, &id, &project.path)?;
        cfg.upsert(project);
        Ok(())
    })?;
    Ok(Redirect::to(&format!("/projects/{id}#configuration")).into_response())
}

/// Refuse a project whose checkout path another project already uses.
///
/// Two projects sharing a path fight over one worktree: each run checks out
/// its own branch, so a redeploy of either ships the other's branch tip.
/// The branch guard on the redeploy path catches that at run time; this
/// catches it at save time, when the fix is obvious.
fn ensure_path_free(cfg: &config::AppConfig, id: &str, path: &str) -> anyhow::Result<()> {
    let path = path.trim();
    if path.is_empty() {
        return Ok(());
    }
    if let Some(other) = cfg
        .projects
        .iter()
        .find(|other| other.id != id && other.path.trim() == path)
    {
        anyhow::bail!(
            "project path '{path}' is already used by '{}' — \
             each project needs its own checkout directory",
            other.name
        );
    }
    Ok(())
}

/// The add/edit form: every field the TUI's nine-step wizard collects, at once.
fn project_form(
    title: &str,
    action: &str,
    form: &ProjectForm,
    existing_id: Option<&str>,
    error: Option<&str>,
) -> Markup {
    // The context the project will actually report under, so the placeholder
    // shows the real default rather than a generic example.
    let context_placeholder = match existing_id {
        Some(id) => format!("webhookr/{id}"),
        None => "webhookr/<slug>".to_string(),
    };
    // The database section's display defaults: a blank mode/keep (a fresh
    // form, or a validation re-render that never saw a value) shows as
    // auto/5 — what a save would actually store — rather than an empty
    // control that quietly means the same thing.
    let db_mode = if form.db_mode.trim().is_empty() {
        "auto"
    } else {
        form.db_mode.trim()
    };
    let db_keep = if form.db_keep.trim().is_empty() {
        "5"
    } else {
        form.db_keep.trim()
    };
    // Shared github keys, for the optional key dropdown next to the
    // repository URL. A config that cannot be read just hides the dropdown.
    let github_cfg = config::load_config().ok();
    let (has_github_keys, key_options) = match &github_cfg {
        Some(cfg) => {
            let options: Vec<(&str, &str)> = std::iter::once(("", "no key / public repo"))
                .chain(
                    cfg.github_keys
                        .iter()
                        .map(|key| (key.id.as_str(), key.label.as_str())),
                )
                .collect();
            (!cfg.github_keys.is_empty(), options)
        }
        None => (false, vec![("", "no key / public repo")]),
    };
    let branch_rows = form.branch_rows();
    let compose_project_default = match existing_id {
        Some(id) => format!("{id}-<branch>"),
        None => "<slug>-<branch>".to_string(),
    };
    // The optional sections start collapsed, each saying what it is set to. A
    // rejected save opens them all: the field at fault may be inside one.
    let has_error = error.is_some();
    let branches_note = match branch_rows.len() {
        0 => "none".to_string(),
        n => format!("{n} configured"),
    };
    let database_note = match (db_mode, form.db_backups.is_some()) {
        ("off", _) => "off",
        (_, true) => "before every deploy",
        (_, false) => "no backups",
    };
    let verify_note = if form.verify_mode == "token" {
        "shared token"
    } else {
        "GitHub signature"
    };
    let triggers_note = match (form.trigger_push.is_some(), form.trigger_merge.is_some()) {
        (true, true) => "push and merge",
        (true, false) => "push only",
        (false, true) => "merge only",
        (false, false) => "every delivery",
    };
    let status_note = if form.status_reports.is_some() {
        "reported"
    } else {
        "not reported"
    };
    let cancel_href = match existing_id {
        Some(id) => format!("/projects/{id}"),
        None => "/projects".to_string(),
    };
    html! {
        section class="page-head" { h1 { (title) } }
        @if let Some(error) = error { (views::alert("error", error)) }

        form method="post" action=(action) class="form project-form" {
            fieldset {
                legend { "Source" }

                label {
                    span { "Name" }
                    input type="text" name="name" value=(form.name) required
                          placeholder="My Site"
                          hx-get="/f/slug" hx-target="#slug" hx-swap="innerHTML"
                          hx-trigger="input changed delay:300ms";
                }
                @match existing_id {
                    Some(id) => {
                        p class="hint" { "URL slug: " code class="mono" { (id) } " (cannot be changed)" }
                        input type="hidden" name="id" value=(id);
                    }
                    None => p class="hint" {
                        "URL slug: " code id="slug" class="mono" {
                            @if form.name.is_empty() { "—" } @else { (crate::cli::slugify(&form.name)) }
                        }
                    }
                }

                // The repository is typed by hand; no repo listing is fetched.
                // The key dropdown appears only when shared github keys exist.
                label {
                    span { "Repository URL" span class="optional" { "optional if the path exists" } }
                    input type="url" name="repository" value=(form.repository)
                          placeholder="https://github.com/owner/repo.git";
                    span class="hint" {
                        "If set and the path below does not exist yet, webhookr clones it on the first run."
                    }
                }
                @if has_github_keys {
                    label {
                        span { "GitHub key" span class="optional" { "for a private repo" } }
                        (views::dropdown("github_key_id", &form.github_key_id, &key_options))
                        span class="hint" {
                            "Used for clone, pull and commit statuses."
                        }
                    }
                }

                label {
                    span { "Path on this server" }
                    span class="input-row" {
                        input type="text" id="path" name="path" value=(form.path) required
                              placeholder="/srv/my-site";
                        button type="button" class="button small"
                               hx-get="/f/browse" hx-target="#browser" hx-swap="innerHTML" { "Browse…" }
                        button type="button" class="button small"
                               hx-get="/f/path-check" hx-include="#path"
                               hx-target="#path-check" hx-swap="innerHTML" { "Check" }
                    }
                    span id="path-check" class="hint" {}
                }
                div id="browser" {}

                label {
                    span { "Branch" }
                    input type="text" name="branch" value=(form.branch) required placeholder="main";
                }
            }

            fieldset {
                legend { "Deployment" }
                div class="radio-group" {
                    @for (id, label, description) in PRESETS {
                        label class="radio" {
                            input type="radio" name="deploy_preset" value=(id)
                                  checked[form.deploy_preset == id]
                                  hx-get="/f/deploy-fields" hx-include="closest form"
                                  hx-target="#deploy-fields" hx-swap="innerHTML";
                            span class="radio-text" {
                                strong { (label) }
                                span class="hint" { (description) }
                            }
                        }
                    }
                }
                div id="deploy-fields" { (deploy_fields_markup(form)) }
                @let extras = [&form.working_dir, &form.env_file, &form.compose_project]
                    .iter()
                    .any(|value| !value.trim().is_empty());
                (views::fold("Working directory, env file, project name", if extras { "customised" } else { "defaults" }, has_error || extras, html! {
                    label {
                        span { "Working directory" span class="optional" { "optional" } }
                        input type="text" name="working_dir" class="mono" value=(form.working_dir)
                              placeholder="e.g. apps/api or deploy (blank = project root)";
                        span class="hint" {
                            "Directory where the deploy command runs — relative to the project path \
                             or an absolute path. Leave blank to run in the project root."
                        }
                    }
                    label {
                        span { "Env file" span class="optional" { "optional, compose presets" } }
                        input type="text" name="env_file" class="mono" value=(form.env_file)
                              placeholder=".env";
                        span class="hint" {
                            "Passed as " code class="mono" { "--env-file" }
                            ", relative to the checkout. Empty: Compose reads the default .env."
                        }
                    }
                    label {
                        span { "Compose project name" span class="optional" { "optional" } }
                        input type="text" name="compose_project" class="mono" value=(form.compose_project)
                              placeholder="Compose default";
                        span class="hint" {
                            "Passed as " code class="mono" { "-p" }
                            ". Empty: Compose's default (the checkout directory name)."
                        }
                    }
                }))
            }

            (views::fold("Extra branches", &branches_note, has_error || !branch_rows.is_empty(), html! {
            span class="hint" {
                "Deploy more branches from this same checkout, webhook URL and secret — "
                "for example a sandbox branch with its own compose file and env file. A "
                "delivery for one of these checks the branch out, pulls it, and deploys "
                "with that branch's settings. Token-mode senders pick the branch with "
                code class="mono" { "?branch=<name>" } "."
            }
            div id="branch-rows" data-next=(branch_rows.len()) {
                @for (index, row) in branch_rows.iter().enumerate() {
                    (branch_row(&index.to_string(), row, &compose_project_default))
                }
            }
            button type="button" class="button small" data-add-branch { "Add branch" }
            // Cloned by ui.js; the placeholder index is swapped for a
            // fresh number, so field names stay unique per row.
            template id="branch-template" {
                (branch_row("__i__", &BranchRow::default(), &compose_project_default))
            }
            }))

            (views::fold("Database backups", database_note, has_error, html! {
            span class="hint" {
                "\"auto\" detects the Postgres/MySQL/MariaDB service in the compose file, "
                "and powers the pre-deploy backups a rollback restores from."
            }
            label {
                span { "Mode" }
                (views::dropdown(
                    "db_mode",
                    db_mode,
                    &[
                        ("auto", "Auto-detect from the compose file"),
                        ("manual", "Manual — override what's detected"),
                        ("off", "Off — no backups, code-only rollbacks"),
                    ],
                ))
            }
            label {
                span { "Engine" span class="optional" { "manual mode only" } }
                (views::dropdown(
                    "db_kind",
                    &form.db_kind,
                    &[
                        ("", "Detect from the compose file"),
                        ("postgres", "Postgres"),
                        ("mysql", "MySQL"),
                        ("mariadb", "MariaDB"),
                    ],
                ))
                span class="hint" {
                    "Ignored in auto mode (detection decides at backup time) and when off. \
                     In manual mode, the detect option reads the engine from the file."
                }
            }
            label {
                span { "Database service" span class="optional" { "manual mode only" } }
                input type="text" name="db_service" value=(form.db_service)
                      placeholder="db";
                span class="hint" {
                    "The compose service running the database, e.g. "
                    code class="mono" { "db" } ". In manual mode, leaving it blank reads \
                     the service from the database compose file."
                }
            }
            label {
                span { "Database compose file" span class="optional" { "optional" } }
                span class="input-row" {
                    input type="text" id="db_compose_file" name="db_compose_file"
                          class="mono" value=(form.db_compose_file)
                          placeholder="docker-compose.yml";
                    // The picker browses inside the checkout, so without
                    // a path there is nothing to list — the button waits
                    // and the hint names what to fill in first.
                    button type="button" class="button small"
                           disabled[form.path.trim().is_empty()]
                           hx-get="/f/browse-files"
                           hx-vals=(browse_files_vals(form.path.trim()))
                           hx-target="#db-file-browser" hx-swap="innerHTML" { "Browse…" }
                }
                span class="hint" {
                    "The compose file auto-detect reads, relative to the checkout. "
                    "Leave empty to use the preset's compose file; a custom-command "
                    "project must name the file that defines the database service."
                    @if form.path.trim().is_empty() {
                        " Fill in the path on this server above to enable Browse."
                    }
                }
            }
            div id="db-file-browser" {}
            (views::checkbox(
                "db_backups",
                form.db_backups.is_some(),
                "Back up the database before every deploy",
                Some(
                    "This is what makes a rollback able to restore data as well as \
                     code. A failed dump fails the deploy before any code changes.",
                ),
            ))
            label {
                span { "Backups to keep" }
                input type="number" name="db_keep" value=(db_keep) min="1" step="1";
                span class="hint" {
                    "Dumps kept per project; the oldest are pruned after each new one."
                }
            }
            }))

            (views::fold("Webhook security", verify_note, has_error, html! {
            div class="radio-group" {
                label class="radio" {
                    input type="radio" name="verify_mode" value="github"
                          checked[form.verify_mode != "token"];
                    span class="radio-text" {
                        strong { "GitHub signature" }
                        span class="hint" {
                            "Verifies X-Hub-Signature-256. Use this for GitHub webhooks."
                        }
                    }
                }
                label class="radio" {
                    input type="radio" name="verify_mode" value="token"
                          checked[form.verify_mode == "token"];
                    span class="radio-text" {
                        strong { "Shared token" }
                        span class="hint" {
                            "Sender must pass the secret in an X-Webhookr-Key header."
                        }
                    }
                }
            }
            }))

            (views::fold("Deployment triggers", triggers_note, has_error, html! {
            span class="hint" {
                "Which GitHub deliveries start a deploy. Leave both unticked to deploy on "
                "every delivery (the default)."
            }
            (views::checkbox(
                "trigger_push",
                form.trigger_push.is_some(),
                "Push",
                Some(
                    "A push to the configured branch — including the merge commit \
                     pushed after a PR merge.",
                ),
            ))
            (views::checkbox(
                "trigger_merge",
                form.trigger_merge.is_some(),
                "Merge",
                Some(
                    "A pull request closed and merged. Needs the pull_request event \
                     enabled in your GitHub webhook settings; a ping never triggers \
                     a deploy.",
                ),
            ))

            label {
                span { "Merge from branches" span class="optional" { "optional" } }
                input type="text" name="merge_sources" value=(form.merge_sources)
                      placeholder="develop, staging";
                span class="hint" {
                    "Only merges whose pull request came from these branches trigger a "
                    "deploy. Comma-separated; empty means any merge."
                }
            }
            }))

            (views::fold("GitHub commit status", status_note, has_error, html! {

            (views::checkbox(
                "status_reports",
                form.status_reports.is_some(),
                "Report deploy results on the commit",
                Some(
                    "GitHub shows the pending dot, green check or red X beside the \
                     deployed commit on the repository page. Statuses are posted \
                     with the linked GitHub key (set in Settings).",
                ),
            ))

            label {
                span { "Context" span class="optional" { "optional" } }
                input type="text" name="status_context" value=(form.status_context)
                      placeholder=(context_placeholder);
                span class="hint" {
                    "The label GitHub shows beside the status. Defaults to one per "
                    "project, so two projects deploying from one repository do not "
                    "overwrite each other."
                }
            }
            }))

            div class="form-actions sticky" {
                button type="submit" class="button primary" { "Save project" }
                a class="button" href=(cancel_href) { "Cancel" }
            }
        }
    }
}

/// One extra-branch group. `index` is the row number baked into the field
/// names (`bt<index>_<field>`); the template uses the `__i__` placeholder.
///
/// Every field is always shown, whatever the preset: the command applies to
/// the custom preset, the compose file and profiles to the compose ones, and
/// the hints say so. That keeps the row free of preset-dependent re-rendering,
/// which a client-side add/remove list would otherwise have to coordinate.
fn branch_row(index: &str, row: &BranchRow, compose_project_default: &str) -> Markup {
    let key = |name: &str| row_key(index, name);
    let preset = if row.preset.trim().is_empty() {
        "custom"
    } else {
        row.preset.trim()
    };
    let presets: Vec<(&str, &str)> = PRESETS.iter().map(|(id, label, _)| (*id, *label)).collect();
    let db_mode = if row.db_mode.trim().is_empty() {
        "auto"
    } else {
        row.db_mode.trim()
    };
    html! {
        fieldset class="branch-row" data-branch-row {
            legend { "Branch target" }
            label {
                span { "Branch" }
                input type="text" name=(key("branch")) value=(row.branch) placeholder="sandbox";
            }
            label {
                span { "Deployment" }
                (views::dropdown(&key("preset"), preset, &presets))
            }
            label {
                span { "Command" span class="optional" { "custom preset" } }
                textarea name=(key("command")) rows="2" placeholder="./deploy-sandbox.sh" { (row.command) }
            }
            label {
                span { "Working directory" span class="optional" { "optional" } }
                input type="text" name=(key("working_dir")) class="mono" value=(row.working_dir)
                      placeholder="e.g. apps/api or deploy (blank = project root)";
                span class="hint" {
                    "Directory where this branch's deploy command runs — relative to the project \
                     path or an absolute path. Leave blank to run in the project root."
                }
            }
            label {
                span { "Compose file" span class="optional" { "compose presets" } }
                input type="text" name=(key("compose_file")) class="mono" value=(row.compose_file)
                      placeholder="docker-compose.sandbox.yml";
            }
            label {
                span { "Compose profiles" span class="optional" { "optional" } }
                input type="text" name=(key("profiles")) value=(row.profiles) placeholder="web, worker";
                span class="hint" { "Comma-separated." }
            }
            label {
                span { "Env file" span class="optional" { "optional" } }
                input type="text" name=(key("env_file")) class="mono" value=(row.env_file)
                      placeholder=".env.sandbox";
            }
            label {
                span { "Compose project name" span class="optional" { "optional" } }
                input type="text" name=(key("compose_project")) class="mono" value=(row.compose_project)
                      placeholder=(compose_project_default);
                span class="hint" {
                    "Empty derives a separate name from the project and branch, so this "
                    "stack never shares (or prunes) the primary branch's containers."
                }
            }
            label {
                span { "Merge from branches" span class="optional" { "optional" } }
                input type="text" name=(key("merge_sources")) value=(row.merge_sources)
                      placeholder="feature, hotfix";
                span class="hint" { "Comma-separated; empty means any merge into this branch." }
            }
            label {
                span { "Database" }
                (views::dropdown(
                    &key("db_mode"),
                    db_mode,
                    &[
                        ("auto", "Auto-detect from the compose file"),
                        ("manual", "Manual — keeps the stored engine and service"),
                        ("off", "Off — no backups, code-only rollbacks"),
                    ],
                ))
            }
            label {
                span { "Database compose file" span class="optional" { "optional" } }
                input type="text" name=(key("db_compose_file")) class="mono"
                      value=(row.db_compose_file) placeholder="docker-compose.sandbox.yml";
            }
            div class="form-actions" {
                button type="button" class="button small danger" data-remove-branch { "Remove branch" }
            }
        }
    }
}

/// JSON object for htmx's `hx-vals`, so the checkout path survives quoting
/// intact — same trick as the directory picker's select fragment.
fn browse_files_vals(root: &str) -> String {
    serde_json::json!({ "root": root }).to_string()
}

/// Fragment swapped in when the preset radio changes.
///
/// Rendered server-side so the page still works without JavaScript — the form
/// simply shows the fields for whichever preset is currently selected.
pub async fn deploy_fields(Query(query): Query<PresetQuery>) -> Markup {
    let form = ProjectForm {
        name: String::new(),
        id: String::new(),
        repository: String::new(),
        github_key_id: String::new(),
        path: String::new(),
        branch: String::new(),
        command: query.command.unwrap_or_default(),
        working_dir: String::new(),
        deploy_preset: query.deploy_preset.unwrap_or_else(|| "custom".to_string()),
        compose_file: query
            .compose_file
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "docker-compose.yml".to_string()),
        compose_profiles: query.compose_profiles.unwrap_or_default(),
        verify_mode: String::new(),
        trigger_push: None,
        trigger_merge: None,
        // The deploy-fields preview never renders the trigger fields.
        merge_sources: String::new(),
        status_reports: None,
        status_context: String::new(),
        // Nor the database section: the preview only answers for the preset.
        db_mode: String::new(),
        db_kind: String::new(),
        db_service: String::new(),
        db_compose_file: String::new(),
        db_backups: None,
        db_keep: String::new(),
        env_file: String::new(),
        compose_project: String::new(),
        bt: Default::default(),
    };
    deploy_fields_markup(&form)
}

/// The subset of the form the preview needs. Sent by `hx-include="closest form"`,
/// so every other field arrives too and is simply ignored.
#[derive(Deserialize)]
pub struct PresetQuery {
    pub deploy_preset: Option<String>,
    pub compose_file: Option<String>,
    pub compose_profiles: Option<String>,
    pub command: Option<String>,
}

/// The fields for the chosen preset, plus the command it will run.
///
/// The compose inputs refresh only the command preview, not this whole
/// fragment, so the field being typed in is never swapped out from under the
/// cursor.
fn deploy_fields_markup(form: &ProjectForm) -> Markup {
    let compose = form.deploy_preset.starts_with("compose_");
    html! {
        @if compose {
            label {
                span { "Compose file" }
                input type="text" name="compose_file" value=(form.compose_file)
                      placeholder="docker-compose.yml"
                      hx-get="/f/deploy-fields" hx-include="closest form"
                      hx-select="#cmd-preview-wrap" hx-target="#cmd-preview-wrap"
                      hx-swap="outerHTML" hx-trigger="input changed delay:400ms";
                span class="hint" {
                    "Path relative to the checkout — for example "
                    code class="mono" { "docker-compose.yml" } " or "
                    code class="mono" { "deploy/compose.prod.yml" } ". "
                    "It cannot use '..' to escape the project directory."
                }
            }
            label {
                span { "Compose profiles" span class="optional" { "optional" } }
                input type="text" name="compose_profiles" value=(form.compose_profiles)
                      placeholder="web, worker"
                      hx-get="/f/deploy-fields" hx-include="closest form"
                      hx-select="#cmd-preview-wrap" hx-target="#cmd-preview-wrap"
                      hx-swap="outerHTML" hx-trigger="input changed delay:400ms";
                span class="hint" { "Comma-separated." }
            }
        } @else {
            label {
                span { "Command" }
                textarea name="command" rows="3" placeholder="./deploy.sh" { (form.command) }
                span class="hint" { "Runs with sh -c from the project directory." }
            }
        }
        (command_preview(form))
    }
}

/// Show the exact command a deploy will run, built from the same helper the
/// project page uses, so the form is never a guess about what happens.
fn command_preview(form: &ProjectForm) -> Markup {
    let preview = config::deploy_command_preview(&ProjectConfig {
        deploy_preset: form.deploy_preset.clone(),
        compose_file: if form.compose_file.trim().is_empty() {
            "docker-compose.yml".to_string()
        } else {
            form.compose_file.trim().to_string()
        },
        compose_profiles: form
            .compose_profiles
            .split([',', '\n'])
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect(),
        command: form.command.clone(),
        ..ProjectConfig::new(
            "preview".into(),
            "preview".into(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            "github".into(),
        )
    });

    html! {
        div id="cmd-preview-wrap" {
            span class="field-label" { "Runs" }
            @if preview.trim().is_empty() {
                p class="hint" { "Fill in the command above." }
            } @else {
                pre id="cmd-preview" class="log cmd-preview" { (preview) }
            }
        }
    }
}

/// Fragment: live slug preview under the name field.
pub async fn slug_preview(Query(query): Query<SlugQuery>) -> Markup {
    let name = query.name.unwrap_or_default();
    html! {
        @if name.trim().is_empty() { "—" } @else { (crate::cli::slugify(&name)) }
    }
}

#[derive(Deserialize)]
pub struct SlugQuery {
    pub name: Option<String>,
}

// ----- destructive actions ----------------------------------------------

pub async fn delete_confirm(Path(id): Path<String>) -> Result<Markup, WebError> {
    let (_, project) = load_project(&id)?;
    let body = html! {
        section class="card" {
            h1 { "Delete " (project.name) "?" }
            p {
                "This removes the webhook route and its configuration. The checkout at "
                code class="mono" { (project.path) } " is left untouched."
            }
            div class="actions" {
                form method="post" action={ "/projects/" (project.id) "/delete" } {
                    button type="submit" class="button danger" { "Delete project" }
                }
                a class="button" href={ "/projects/" (project.id) } { "Cancel" }
            }
        }
    };
    Ok(views::page(views::Nav::Project(&project.id), "Delete project", body))
}

pub async fn delete(Path(id): Path<String>) -> Result<Redirect, WebError> {
    config::update_config(|cfg| {
        cfg.remove(&id)
            .ok_or_else(|| anyhow::anyhow!("unknown project '{id}'"))?;
        Ok(())
    })?;
    // The stored deploy secrets go with the project. The config is already
    // saved, so a failed cleanup is logged, not failed loudly.
    if let Err(error) = crate::secrets::update(|store| {
        store.remove_project(&id);
        Ok(())
    }) {
        eprintln!("webhookr: could not remove stored secrets for {id}: {error:#}");
    }
    Ok(Redirect::to("/projects"))
}

pub async fn rotate_secret(Path(id): Path<String>) -> Result<Redirect, WebError> {
    config::update_config(|cfg| {
        let project = cfg
            .get_mut(&id)
            .ok_or_else(|| anyhow::anyhow!("unknown project '{id}'"))?;
        project.secret = util::generate_secret();
        Ok(())
    })?;
    Ok(Redirect::to(&format!("/projects/{id}#webhook")))
}

// ----- deploy secrets ----------------------------------------------------
//
// Named environment values injected into deploys (secrets.json), entirely
// separate from the webhook `secret` above. Values are stored, never
// rendered: the card lists keys, sources and timestamps only.

/// The set-secret form. The value is deliberately not trimmed — surrounding
/// whitespace can be part of a real secret, and the CLI's stdin path does not
/// trim it either.
#[derive(Deserialize)]
pub struct SecretForm {
    pub key: String,
    #[serde(default)]
    pub value: String,
}

/// Re-render the project page with an error, at 422 like the create/edit
/// forms. The submitted value is lost, so the message must say exactly what
/// was wrong.
async fn detail_error(id: &str, message: &str) -> Result<Response, WebError> {
    let page = detail_body(id, false, Some(message)).await?;
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}

/// Store one deploy secret for the project.
pub async fn set_secret(
    Path(id): Path<String>,
    Form(form): Form<SecretForm>,
) -> Result<Response, WebError> {
    let (_, _) = load_project(&id)?;
    let key = form.key.trim().to_string();
    if key.is_empty() {
        return detail_error(&id, "A key name is required.").await;
    }
    if form.value.is_empty() {
        return detail_error(&id, "A value is required.").await;
    }

    let value = form.value;
    match crate::secrets::update(|store| {
        store.set(&id, &key, &value, crate::secrets::SecretSource::Manual)
    }) {
        Ok(()) => Ok(Redirect::to(&format!("/projects/{id}#secrets")).into_response()),
        Err(error) => detail_error(&id, &format!("{error:#}")).await,
    }
}

/// Remove one deploy secret. An unknown key is a no-op redirect — idempotent,
/// like the GitHub-key delete.
pub async fn delete_secret(Path((id, key)): Path<(String, String)>) -> Result<Response, WebError> {
    let (_, _) = load_project(&id)?;
    crate::secrets::update(|store| {
        store.unset(&id, &key);
        Ok(())
    })?;
    Ok(Redirect::to(&format!("/projects/{id}#secrets")).into_response())
}

/// Import the project's secrets from its Infisical source now.
///
/// On failure the attempt is already recorded as the project's last import
/// (the card shows it with the error); the error is also re-shown at the top
/// of the page like any other form error, so it cannot scroll past unseen.
pub async fn import_secrets(Path(id): Path<String>) -> Result<Response, WebError> {
    let (_, _) = load_project(&id)?;
    match crate::infisical::import_project(&id).await {
        Ok(_info) => Ok(Redirect::to(&format!("/projects/{id}#secrets")).into_response()),
        Err(error) => detail_error(&id, &format!("{error:#}")).await,
    }
}

/// The Infisical-source form: which connection imports, from where, and
/// whether every deploy syncs first. A blank connection is the "none" option:
/// the source resets to unconfigured.
#[derive(Deserialize)]
pub struct InfisicalSourceForm {
    #[serde(default)]
    pub connection_id: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub environment: String,
    #[serde(default)]
    pub secret_path: String,
    #[serde(default)]
    pub recursive: Option<String>,
    #[serde(default)]
    pub sync_on_deploy: Option<String>,
}

/// Save (or clear) the project's Infisical import source.
///
/// `ProjectConfig::validate` is the one authority on what a valid source
/// looks like — the connection named must exist and, when one is named, the
/// Infisical project id and environment are required. A blank secret path is
/// the model's default root, not a path the API would reject.
pub async fn save_infisical_source(
    Path(id): Path<String>,
    Form(form): Form<InfisicalSourceForm>,
) -> Result<Response, WebError> {
    let (_, _) = load_project(&id)?;
    let connection_id = form.connection_id.trim().to_string();

    let outcome = config::update_config(|cfg| {
        if cfg.get(&id).is_none() {
            anyhow::bail!("unknown project '{id}'");
        }
        let source = if connection_id.is_empty() {
            config::InfisicalSource::default()
        } else {
            if cfg.infisical_connection(&connection_id).is_none() {
                anyhow::bail!(
                    "the Infisical connection '{connection_id}' does not exist — \
                     pick a connection from the list"
                );
            }
            config::InfisicalSource {
                connection_id: connection_id.clone(),
                project_id: form.project_id.trim().to_string(),
                environment: form.environment.trim().to_string(),
                secret_path: {
                    let path = form.secret_path.trim();
                    if path.is_empty() {
                        config::InfisicalSource::default().secret_path
                    } else {
                        path.to_string()
                    }
                },
                recursive: form.recursive.is_some(),
                sync_on_deploy: form.sync_on_deploy.is_some(),
            }
        };
        let stored = cfg.get_mut(&id).expect("checked above");
        stored.infisical = source;
        stored.validate()?;
        Ok(())
    });

    match outcome {
        Ok(()) => Ok(Redirect::to(&format!("/projects/{id}#secrets")).into_response()),
        Err(error) => detail_error(&id, &format!("{error:#}")).await,
    }
}

/// Source pill for a stored key: where the value last came from.
fn secret_source_badge(source: crate::secrets::SecretSource) -> Markup {
    let (class, label) = match source {
        crate::secrets::SecretSource::Manual => ("badge-none", "manual"),
        crate::secrets::SecretSource::Infisical => ("badge-ok", "infisical"),
    };
    html! { span class={ "badge " (class) } { (label) } }
}

// ----- triggers ----------------------------------------------------------

pub async fn deploy(
    Path(id): Path<String>,
    Query(query): Query<BranchQuery>,
) -> Result<Response, WebError> {
    trigger(&id, false, query.branch.as_deref()).await
}

pub async fn update_app(
    Path(id): Path<String>,
    Query(query): Query<BranchQuery>,
) -> Result<Response, WebError> {
    trigger(&id, true, query.branch.as_deref()).await
}

/// Cancel the project's in-flight run, if there is one, and go watch it. A
/// run that is not actually `running` has no cancel signal to trip, so just
/// land the operator back on the project page.
pub async fn cancel(Path(id): Path<String>) -> Result<Response, WebError> {
    let running = state::load_runs()
        .into_iter()
        .find(|r| r.project_id == id && r.status == "running");
    match running {
        Some(run) => {
            executor::cancel_run(&run.id);
            Ok(Redirect::to(&format!("/runs/{}", run.id)).into_response())
        }
        None => Ok(Redirect::to(&format!("/projects/{id}")).into_response()),
    }
}

/// Start a run and send the browser to its log.
///
/// The executor's per-project lock means a second trigger while one is in
/// flight is refused rather than queued, so surface that as a message instead
/// of silently doing nothing.
async fn trigger(id: &str, sync_source: bool, branch: Option<&str>) -> Result<Response, WebError> {
    let (_, stored) = load_project(id)?;
    // The executor takes the effective config for one branch; the stored
    // project (with its branch list) never goes in.
    let project = resolve_target(&stored, branch)?;

    let before: std::collections::HashSet<String> =
        state::load_runs().into_iter().map(|r| r.id).collect();

    let handle = tokio::spawn(async move {
        // Labelled `web UI` so the run's history says a person clicked a
        // button here, as against a push, a workflow, or the CLI.
        let trigger = executor::Trigger {
            payload: None,
            source: Some("web UI".to_string()),
        };
        let result = if sync_source {
            executor::run_project_with(&project, trigger).await
        } else {
            executor::deploy_project_with(&project, trigger).await
        };
        if let Err(error) = &result {
            eprintln!("webhookr: run failed to start: {error:#}");
        }
        result
    });

    // Give the executor a moment to register its `running` record so we can
    // redirect straight to the live log instead of a stale list.
    for _ in 0..20 {
        if handle.is_finished() {
            return started_or_refused(handle.await);
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        if let Some(run) = state::load_runs()
            .into_iter()
            .find(|r| r.project_id == id && !before.contains(&r.id))
        {
            return Ok(Redirect::to(&format!("/runs/{}", run.id)).into_response());
        }
    }

    // Still starting and no record yet: point at the project so the state is
    // visible once it lands.
    Ok(Redirect::to(&format!("/projects/{id}")).into_response())
}

/// A run that ended inside the start-up window: send the browser to its log
/// when it ran, or show why it never started (a run already in progress, a
/// full disk) instead of a page where nothing seems to have happened.
fn started_or_refused(
    joined: Result<anyhow::Result<crate::state::RunRecord>, tokio::task::JoinError>,
) -> Result<Response, WebError> {
    match joined {
        Ok(Ok(run)) => Ok(Redirect::to(&format!("/runs/{}", run.id)).into_response()),
        Ok(Err(error)) => Err(WebError::new(StatusCode::CONFLICT, error)),
        Err(error) => Err(anyhow::anyhow!("the run crashed while starting: {error}").into()),
    }
}

// ----- rollback ------------------------------------------------------------

/// The project page's query flags. `backed-up` is set by the "Back up now"
/// redirect so the page can say a dump is on its way before it lands.
#[derive(Deserialize)]
pub struct DetailQuery {
    #[serde(rename = "backed-up")]
    pub backed_up: Option<String>,
}

/// The confirm page's query: which run to roll back to.
#[derive(Deserialize)]
pub struct RollbackQuery {
    pub to: Option<String>,
}

/// The confirm page's POST body: the chosen run, plus the restore checkbox.
/// `restore_db` follows the checkbox-presence pattern (see
/// [`ProjectForm::status_reports`]) — an unticked box sends no key at all.
#[derive(Deserialize)]
pub struct RollbackForm {
    pub run_id: String,
    pub restore_db: Option<String>,
}

/// Confirm rolling a project back to a recorded run.
///
/// A GET on purpose: the page itself changes nothing, and the destructive half
/// is the POST from it — so a prefetched or shared link can only ever show the
/// operator what is about to happen. That is also why the run page's rollback
/// button needs no `data-confirm` of its own.
pub async fn rollback_form(
    Path(id): Path<String>,
    Query(query): Query<RollbackQuery>,
) -> Result<Markup, WebError> {
    let (_, project) = load_project(&id)?;

    // The target run. An unknown (or missing) id is a broken link rather than
    // a broken rule, so it 404s like any other unknown run.
    let run_id = query.to.unwrap_or_default();
    let run = state::load_runs()
        .into_iter()
        .find(|r| r.id == run_id.trim())
        .ok_or_else(|| WebError::not_found("run"))?;

    // A rollback replays the commit a run deployed, so the target must be a
    // successful run of this project that recorded one. Anything else (a
    // failed run, a run from before commits were recorded, another project's
    // run) gets an explanation rather than a bare error — the run plainly
    // exists, so the operator followed a real link to get here.
    let target = if run.project_id == project.id {
        executor::target_for_run(&project, &run)
    } else {
        Err(anyhow::anyhow!("run belongs to another project"))
    };
    if target.is_err() || run.status != "success" || run.commit.is_none() {
        let body = html! {
            section class="card" {
                h1 { "Roll back " (project.name) }
                p {
                    "Rollback replays the commit a run deployed, so the target has to be "
                    "a successful run of this project with a recorded commit, on a branch "
                    "the project still deploys. That run does not qualify, so there is "
                    "nothing to roll back to."
                }
                div class="actions" {
                    a class="button" href={ "/runs/" (run.id) } { "Back to the run" }
                }
            }
        };
        return Ok(views::page(views::Nav::Project(&project.id), "Roll back", body));
    }

    // The data half, decided live rather than from a stored flag, so the page
    // states what a rollback would do *now*: detection reads the current
    // compose file, and the manifest says whether the dump this restore would
    // replay still exists. Backups switched off in the project's database
    // block skip detection entirely — there would be nothing to offer anyway.
    // `target` is the effective config for the branch the run deployed, so a
    // sandbox run is restored with sandbox settings (and its database block).
    let Ok(target) = target else {
        unreachable!("an unresolved target returned above")
    };
    let db = if target.database.backups {
        backup::database_for(&target).await
    } else {
        None
    };

    let sha = run.commit.clone().unwrap_or_default();
    // Char-boundary-safe, and the same seven characters GitHub prints.
    let short: String = sha.chars().take(7).collect();

    let body = html! {
        section class="card" {
            h1 { "Roll back " (project.name) }
            p {
                "The checkout returns to the commit this run deployed and the "
                "deployment runs again from it. Later runs stay in the history."
            }
            (views::code_field("Branch", &target.branch))
            (views::field("Roll back to", &short))
            (views::code_field("Commit", &sha))
            (views::field("Author", run.author.as_deref().unwrap_or("—")))
            (views::code_field("Started (WIB)", &views::jakarta_time(&run.started_at)))
            @if !run.message.is_empty() {
                (views::field("Summary", &run.message))
            }
        }

        section class="card" {
            h2 { "Database" }
            // The form wraps the whole section, not just the button: the
            // restore checkbox below only posts if it sits inside the
            // <form> element.
            form method="post" action={ "/projects/" (project.id) "/rollback" } {
                input type="hidden" name="run_id" value=(run.id);
                @match db {
                    None => {
                        // Either detection found nothing or backups are off in
                        // the project's database block — both mean there is no
                        // data half to offer, so no checkbox either.
                        p class="muted" {
                            "No database backups configured — this rollback restores "
                            "code only."
                        }
                    }
                    Some(db) => {
                        (views::field("Engine", db.kind.as_str()))
                        (views::code_field("Service", &db.service))
                        @match backup::backup_before_run(&project.id, &run.id) {
                            Some(dump) => {
                                (views::code_field(
                                    "Backup taken (WIB)",
                                    &views::jakarta_time(&dump.created_at),
                                ))
                                (views::code_field("Backup file", &dump.file))
                                (views::field("Backup size", &human_size(dump.size)))
                                (views::checkbox(
                                    "restore_db",
                                    true,
                                    "Restore the database backup taken before that deploy",
                                    Some(
                                        "Untick to move only the code back; the database \
                                         keeps everything the deploys since then wrote.",
                                    ),
                                ))
                            }
                            None => {
                                // The run predates backups (or its dump was
                                // pruned). Nothing to restore to that point,
                                // so the checkbox is simply absent — an
                                // absent checkbox cannot post restore_db.
                                p class="warn-inline" {
                                    "No backup was recorded before that run — the "
                                    "database cannot be restored to that point. The "
                                    "rollback will restore code only."
                                }
                            }
                        }
                    }
                }
                div class="actions" {
                    button type="submit" class="button danger" { "Roll back now" }
                    a class="button" href={ "/runs/" (run.id) } { "Cancel" }
                }
            }
        }
    };
    Ok(views::page(views::Nav::Project(&project.id), "Roll back", body))
}

/// Replay a recorded run: code to its commit, database to the dump taken
/// before it. Everything the confirm page checked is re-checked here, because
/// a POST can arrive stale (the history moved on) or hand-built.
pub async fn rollback(
    Path(id): Path<String>,
    Form(params): Form<RollbackForm>,
) -> Result<Response, WebError> {
    let (_, project) = load_project(&id)?;

    // The same rules the confirm page applied. A failure here is a bad
    // request, not a missing page: the project exists, the message is about
    // the run the form named.
    let run = state::load_runs()
        .into_iter()
        .find(|r| r.id == params.run_id.trim())
        .filter(|r| r.project_id == project.id && r.status == "success" && r.commit.is_some())
        .ok_or_else(|| {
            WebError::new(
                StatusCode::BAD_REQUEST,
                anyhow::anyhow!(
                    "rollback needs a successful run of this project with a recorded commit"
                ),
            )
        })?;

    // Only when the (untickable) box was ticked. The executor re-checks that
    // a usable dump exists, so a stale tick cannot restore a pruned file.
    let restore_db = params.restore_db.is_some();

    // The branch the run deployed decides the settings the rollback runs with.
    let project = executor::target_for_run(&project, &run)
        .map_err(|error| WebError::new(StatusCode::BAD_REQUEST, error))?;

    let before: std::collections::HashSet<String> =
        state::load_runs().into_iter().map(|r| r.id).collect();

    let handle = tokio::spawn(async move {
        // Labelled so the run's history says a person chose to replay this
        // deploy from the admin UI, as against a push, a manual run, or the CLI.
        let trigger = executor::Trigger {
            payload: None,
            source: Some("rollback (web UI)".to_string()),
        };
        let result = executor::rollback_project_with(&project, &run, restore_db, trigger).await;
        if let Err(error) = &result {
            eprintln!("webhookr: rollback failed to start: {error:#}");
        }
        result
    });

    // Give the executor a moment to register its `running` record so we can
    // redirect straight to the live log instead of a stale list.
    for _ in 0..20 {
        if handle.is_finished() {
            return started_or_refused(handle.await);
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        if let Some(run) = state::load_runs()
            .into_iter()
            .find(|r| r.project_id == id && !before.contains(&r.id))
        {
            return Ok(Redirect::to(&format!("/runs/{}", run.id)).into_response());
        }
    }

    // Still starting and no record yet: point at the project so the state is
    // visible once it lands.
    Ok(Redirect::to(&format!("/projects/{id}")).into_response())
}

/// Start a manual database dump in the background and return to the project
/// page. Fire-and-forget on purpose: a big database's dump runs for minutes,
/// and holding the request open for it would only time out at a reverse
/// proxy. The dump lands in the backups card (and `manual.log` in the
/// project's backups directory narrates failures).
pub async fn backup_now(
    Path(id): Path<String>,
    Query(query): Query<BranchQuery>,
) -> Result<Response, WebError> {
    let (_, stored) = load_project(&id)?;
    // Per branch: the dump follows that target's database block.
    let project = resolve_target(&stored, query.branch.as_deref())?;
    tokio::spawn(async move {
        if let Err(error) = executor::manual_backup(&project).await {
            eprintln!(
                "webhookr: manual backup of {} failed: {error:#}",
                project.id
            );
        }
    });
    Ok(Redirect::to(&format!("/projects/{id}?backed-up=1")).into_response())
}

/// Bytes as KiB/MiB for the confirm page: dump sizes span orders of
/// magnitude, and a raw byte count makes the operator do the math.
fn human_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let size = bytes as f64;
    if size >= KIB * KIB * KIB {
        format!("{:.1} GiB", size / (KIB * KIB * KIB))
    } else if size >= KIB * KIB {
        format!("{:.1} MiB", size / (KIB * KIB))
    } else if size >= KIB {
        format!("{:.1} KiB", size / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        config, delete_secret, detail_body, import_secrets, save_infisical_source, set_secret,
        InfisicalSourceForm, SecretForm,
    };
    use crate::config::{self as config_crate, InfisicalConnection};
    use axum::http::StatusCode;

    /// Redirect config and state into a fresh temp dir for the test's
    /// duration. Both env vars are process-wide, so the locks every
    /// env-redirecting test holds (see `crate::util`) guard the whole
    /// set/unset window; the guards live in the struct, so the Drop order is
    /// locks-last, env-unset-in-between.
    struct TestEnv {
        root: std::path::PathBuf,
        _config: std::sync::MutexGuard<'static, ()>,
        _state: std::sync::MutexGuard<'static, ()>,
    }

    impl TestEnv {
        fn new(tag: &str) -> Self {
            let _config = crate::util::CONFIG_DIR_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let _state = crate::util::STATE_DIR_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let root = std::env::temp_dir().join(format!(
                "webhookr-web-projects-{tag}-{}",
                crate::util::new_run_id()
            ));
            std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
            std::env::set_var("WEBHOOKR_CONFIG", root.join("config.json"));
            std::env::set_var("WEBHOOKR_STATE_DIR", root.join("state"));
            Self {
                root,
                _config,
                _state,
            }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            std::env::remove_var("WEBHOOKR_CONFIG_DIR");
            std::env::remove_var("WEBHOOKR_CONFIG");
            std::env::remove_var("WEBHOOKR_STATE_DIR");
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A minimal valid project: custom preset on /tmp, no compose, so the
    /// page's database detection has nothing to probe.
    fn site_project() -> config_crate::ProjectConfig {
        config_crate::ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        )
    }

    fn cloud_connection() -> InfisicalConnection {
        InfisicalConnection {
            id: "cloud".into(),
            label: String::new(),
            site_url: "https://app.infisical.com".into(),
            client_id: "cid".into(),
            client_secret: "uc_secret_zqx77".into(),
            organization_slug: String::new(),
        }
    }

    async fn body_text(response: axum::response::Response) -> String {
        String::from_utf8(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    /// The card lists keys, sources and the import button — and never a
    /// value, a masked prefix of one, or the connection's client secret.
    /// The "Back up now" redirect sends `?backed-up=1`; the field must read
    /// that spelling or the notice never shows.
    #[test]
    fn the_backup_redirect_flag_is_recognised() {
        let query: super::DetailQuery = serde_urlencoded::from_str("backed-up=1").unwrap();
        assert!(query.backed_up.is_some());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_secrets_card_lists_keys_but_never_values() {
        let _env = TestEnv::new("card");

        let mut app = config_crate::AppConfig::default();
        app.upsert_infisical_connection(cloud_connection());
        let mut project = site_project();
        project.infisical.connection_id = "cloud".into();
        project.infisical.project_id = "ip".into();
        project.infisical.environment = "prod".into();
        app.projects.push(project);
        config::save_config(&app).unwrap();

        crate::secrets::update(|store| {
            store.set(
                "site",
                "DB_PASSWORD",
                "hunter2",
                crate::secrets::SecretSource::Manual,
            )?;
            store.set(
                "site",
                "API_TOKEN",
                "registry-token-42",
                crate::secrets::SecretSource::Infisical,
            )?;
            Ok(())
        })
        .unwrap();

        let page = detail_body("site", false, None).await.unwrap().0;
        assert!(page.contains("DB_PASSWORD"), "keys are listed: {page}");
        assert!(page.contains("API_TOKEN"));
        assert!(page.contains("manual"), "the source badge is shown");
        assert!(page.contains("Import from Infisical"));
        assert!(
            !page.contains("hunter2"),
            "the value must never be rendered: {page}"
        );
        assert!(
            !page.contains("registry-token-42"),
            "the imported value must never be rendered"
        );
        assert!(
            !page.contains("registry"),
            "not even a masked prefix of a value"
        );
        assert!(
            !page.contains("uc_secret_zqx77"),
            "nor the connection's client secret"
        );
    }

    /// Set stores (trimmed key, verbatim value), the page shows the key but
    /// never the value, an invalid key is refused with its reason, and
    /// unset removes again.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn set_and_unset_a_secret_through_the_routes() {
        let _env = TestEnv::new("set");

        let mut app = config_crate::AppConfig::default();
        app.projects.push(site_project());
        config::save_config(&app).unwrap();

        let response = set_secret(
            axum::extract::Path("site".to_string()),
            axum::Form(SecretForm {
                key: " DB_PASSWORD ".into(),
                value: "hunter2".into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            crate::secrets::load().unwrap().env_for("site"),
            vec![("DB_PASSWORD".to_string(), "hunter2".to_string())],
        );

        let page = detail_body("site", false, None).await.unwrap().0;
        assert!(page.contains("DB_PASSWORD"), "{page}");
        assert!(!page.contains("hunter2"), "values are never rendered");
        assert!(
            !page.contains("Import from Infisical"),
            "no import button without a configured source"
        );

        let response = set_secret(
            axum::extract::Path("site".to_string()),
            axum::Form(SecretForm {
                key: "lower-case".into(),
                value: "x".into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let text = body_text(response).await;
        assert!(
            text.contains("environment variable"),
            "the refusal explains the name rule: {text}"
        );
        assert!(
            crate::secrets::load().unwrap().env_for("site").len() == 1,
            "the invalid key stored nothing"
        );

        let response = delete_secret(axum::extract::Path((
            "site".to_string(),
            "DB_PASSWORD".to_string(),
        )))
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert!(crate::secrets::load().unwrap().env_for("site").is_empty());
    }

    /// The source form saves a configured source (blank path = default root),
    /// refuses a missing Infisical project id and an unknown connection, and
    /// "none" clears it again.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_source_form_saves_validates_and_clears() {
        let _env = TestEnv::new("source");

        let mut app = config_crate::AppConfig::default();
        app.upsert_infisical_connection(cloud_connection());
        app.projects.push(site_project());
        config::save_config(&app).unwrap();

        let source_form = |connection: &str, project_id: &str| InfisicalSourceForm {
            connection_id: connection.into(),
            project_id: project_id.into(),
            environment: " prod ".into(),
            secret_path: "  ".into(),
            recursive: Some("1".into()),
            sync_on_deploy: None,
        };

        let response = save_infisical_source(
            axum::extract::Path("site".to_string()),
            axum::Form(source_form("cloud", "ip")),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let project = config::load_config().unwrap().get("site").unwrap().clone();
        assert_eq!(project.infisical.connection_id, "cloud");
        assert_eq!(project.infisical.environment, "prod", "fields are trimmed");
        assert_eq!(
            project.infisical.secret_path, "/",
            "a blank path is the root"
        );
        assert!(project.infisical.recursive);
        assert!(!project.infisical.sync_on_deploy);

        let response = save_infisical_source(
            axum::extract::Path("site".to_string()),
            axum::Form(source_form("cloud", " ")),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let text = body_text(response).await;
        assert!(text.contains("infisical project id is required"), "{text}");

        let response = save_infisical_source(
            axum::extract::Path("site".to_string()),
            axum::Form(source_form("gone", "ip")),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let text = body_text(response).await;
        assert!(text.contains("'gone' does not exist"), "{text}");

        let response = save_infisical_source(
            axum::extract::Path("site".to_string()),
            axum::Form(source_form("", "ip")),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let project = config::load_config().unwrap().get("site").unwrap().clone();
        assert!(!project.infisical.is_configured(), "none clears the source");
        assert_eq!(project.infisical.secret_path, "/");

        let response = import_secrets(axum::extract::Path("site".to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let text = body_text(response).await;
        assert!(
            text.contains("no Infisical source configured"),
            "importing without a source is refused with a clear error: {text}"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn detail_and_forms_show_working_dir() {
        let _env = TestEnv::new("working-dir");

        let mut app = config_crate::AppConfig::default();
        let mut project = site_project();
        project.working_dir = "apps/api".into();
        let mut extra = config_crate::BranchTarget::new("sandbox".into());
        extra.working_dir = "apps/sandbox".into();
        project.branches.push(extra);
        app.projects.push(project);
        config::save_config(&app).unwrap();

        let page = detail_body("site", false, None).await.unwrap().0;
        assert!(page.contains("Working directory"), "{page}");
        assert!(page.contains("apps/api"), "{page}");
        assert!(page.contains("apps/sandbox"), "{page}");

        let new_page = super::new_form().await.unwrap().0;
        assert!(new_page.contains(r#"name="working_dir""#), "{new_page}");
        assert!(
            new_page.contains(r#"name="bt__i___working_dir""#),
            "{new_page}"
        );

        let edit_page = super::edit_form(axum::extract::Path("site".to_string()))
            .await
            .unwrap()
            .0;
        assert!(edit_page.contains("apps/api"), "{edit_page}");
        assert!(edit_page.contains("apps/sandbox"), "{edit_page}");
    }
}
