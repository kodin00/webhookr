//! Dashboard and health probe.

use axum::extract::Query;
use maud::{html, Markup};
use serde::Deserialize;

use crate::config;
use crate::state::{self, RunRecord};
use crate::web::views;
use crate::web::WebError;

pub async fn index() -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    let body = html! {
        section class="page-head" {
            h1 { "Dashboard" }
            a class="button" href="/projects/new" { "Add project" }
        }

        @if cfg.projects.is_empty() {
            section class="card empty" {
                h2 { "No projects yet" }
                p {
                    "A project is a checkout on this server, a deploy command, and the "
                    "webhook URL that runs it."
                }
                p { a class="button primary" href="/projects/new" { "Add your first project" } }
            }
        } @else {
            (project_list(&cfg))
        }

        section class="card" {
            h2 { "Listener" }
            (views::code_field("Webhooks", &cfg.listen_addr))
            @if cfg.web.enabled {
                (views::code_field("Admin UI", &cfg.web.listen_addr))
            }
            @if let Some(base) = cfg.domain.as_deref().and_then(config::domain_base_url) {
                (views::code_field("Public domain", &base))
                @if let Some(host) = cfg.web.hostname.as_deref().filter(|h| !h.trim().is_empty()) {
                    (views::code_field("Admin hostname", host))
                }
            } @else {
                @if let Some(host) = cfg.web.hostname.as_deref().filter(|h| !h.trim().is_empty()) {
                    (views::code_field("Admin hostname", host))
                }
                p class="muted" {
                    "No public domain configured. "
                    a href="/settings" { "Set one in Settings" }
                    " to use your domain in webhook URLs."
                }
            }
        }
    };
    Ok(views::page(views::Nav::Dashboard, "Dashboard", body))
}

/// The polled fragment. Returns the same element it replaces, so htmx keeps
/// polling without any client-side state.
pub async fn projects_fragment() -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    Ok(project_list(&cfg))
}

#[derive(Deserialize)]
pub struct NavQuery {
    #[serde(default)]
    pub current: String,
}

/// The sidebar's project list, which polls itself on every page.
pub async fn nav_fragment(Query(query): Query<NavQuery>) -> Markup {
    views::project_nav(&query.current)
}

/// One row per project: what state it is in, how it has been going, and the
/// two ways to deploy it. Polls itself so in-flight deploys update without a
/// manual refresh.
fn project_list(cfg: &config::AppConfig) -> Markup {
    let all = state::load_runs();
    let runs_of = |id: &str| -> Vec<&RunRecord> {
        all.iter()
            .filter(|run| run.project_id == id)
            .take(views::HISTORY_RUNS)
            .collect()
    };
    html! {
        div id="project-grid" class="project-list"
            hx-get="/f/projects" hx-trigger="every 5s" hx-swap="outerHTML" {
            @for project in &cfg.projects {
                @let runs = runs_of(&project.id);
                @let latest = runs.first().copied();
                article class="project-row" {
                    div class="project-main" {
                        h2 {
                            a id={ "open-" (project.id) } href={ "/projects/" (project.id) } { (project.name) }
                            (views::status_badge(latest))
                        }
                        @if let Some(run) = latest {
                            p class="summary" {
                                a id={ "log-" (project.id) } href={ "/runs/" (run.id) } {
                                    @if run.message.is_empty() { "View log" } @else { (run.message) }
                                }
                            }
                            p class="meta" {
                                (views::when(&run.started_at))
                                span class="mono" { (views::run_branch(run, project)) }
                                @if let Some(trigger) = run.triggered_by.as_deref() {
                                    span { (trigger) }
                                }
                                @if run.status != "running" { span { (views::duration(run)) } }
                            }
                        } @else {
                            p class="meta" {
                                span { "Not deployed yet" }
                                span class="mono" { (project.branch_names().join(", ")) }
                                span { (project.preset_label()) }
                            }
                        }
                    }
                    (views::history(&runs, false))
                    // The ids let htmx hand keyboard focus back after a poll
                    // replaces the button it was on.
                    div class="actions" {
                        // A second deploy would be refused while one is in
                        // flight, so offer the thing that does work.
                        @if let Some(run) = latest.filter(|run| run.status == "running") {
                            a id={ "live-" (project.id) } class="button" href={ "/runs/" (run.id) } { "View live run" }
                        } @else {
                            form method="post" action={ "/projects/" (project.id) "/update-app" } {
                                button id={ "pull-" (project.id) } type="submit" class="button primary" { "Pull & deploy" }
                            }
                            form method="post" action={ "/projects/" (project.id) "/deploy" } {
                                button id={ "redeploy-" (project.id) } type="submit" class="button"
                                       title="Deploy again without pulling" { "Redeploy" }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config;

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn listener_card_shows_public_domain_or_prompt() {
        let _config_dir = crate::util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state_dir = crate::util::STATE_DIR_TEST_LOCK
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
        let root = std::env::temp_dir().join(format!(
            "webhookr-web-dash-{}",
            crate::util::new_run_id()
        ));
        std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
        std::env::set_var("WEBHOOKR_CONFIG", root.join("config.json"));
        std::env::set_var("WEBHOOKR_STATE_DIR", root.join("state"));
        let _unset = UnsetDirs;

        let mut cfg = config::AppConfig::default();
        config::save_config(&cfg).unwrap();

        let without_domain = super::index().await.unwrap().0;
        assert!(
            without_domain.contains("No public domain configured."),
            "{without_domain}"
        );
        assert!(without_domain.contains(r#"href="/settings""#));

        cfg.domain = Some("hooks.example.com".into());
        cfg.web.hostname = Some("admin.example.com".into());
        config::save_config(&cfg).unwrap();

        let with_domain = super::index().await.unwrap().0;
        assert!(with_domain.contains("Public domain"), "{with_domain}");
        assert!(with_domain.contains("https://hooks.example.com"));
        assert!(with_domain.contains("Admin hostname"));
        assert!(with_domain.contains("admin.example.com"));
        assert!(!with_domain.contains("No public domain configured."));

        std::fs::remove_dir_all(&root).unwrap();
    }
}
