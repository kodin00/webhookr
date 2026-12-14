//! Dashboard and health probe.

use maud::{html, Markup};
use std::collections::HashMap;

use crate::config;
use crate::state::{self, RunRecord};
use crate::web::views;
use crate::web::WebError;

/// Newest run per project, for the status badges.
fn latest_by_project() -> HashMap<String, RunRecord> {
    let mut latest: HashMap<String, RunRecord> = HashMap::new();
    // `load_runs` is newest-first, so the first entry seen per project wins.
    for run in state::load_runs() {
        latest.entry(run.project_id.clone()).or_insert(run);
    }
    latest
}

pub async fn index() -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    let body = html! {
        section class="page-head" {
            h1 { "Dashboard" }
            a class="button primary" href="/projects/new" { "Add project" }
        }

        @if cfg.projects.is_empty() {
            section class="card empty" {
                h2 { "No projects yet" }
                p { "Add a project to give it a webhook URL and a deploy command." }
                p { a class="button primary" href="/projects/new" { "Add your first project" } }
            }
        } @else {
            // Polls itself so in-flight deploys update without a manual refresh.
            div id="project-grid" hx-get="/f/projects" hx-trigger="every 5s" hx-swap="outerHTML" {
                (project_grid(&cfg))
            }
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
    Ok(views::page("Dashboard", body))
}

/// The polled fragment. Returns the same element it replaces, so htmx keeps
/// polling without any client-side state.
pub async fn projects_fragment() -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    Ok(html! {
        div id="project-grid" hx-get="/f/projects" hx-trigger="every 5s" hx-swap="outerHTML" {
            (project_grid(&cfg))
        }
    })
}

fn project_grid(cfg: &config::AppConfig) -> Markup {
    let latest = latest_by_project();
    html! {
        div class="grid" {
            @for project in &cfg.projects {
                @let run = latest.get(&project.id);
                article class="card project-card" {
                    header class="project-card-head" {
                        h3 { a href={ "/projects/" (project.id) } { (project.name) } }
                        (views::status_badge(run))
                    }
                    p class="muted mono small" { (project.branch_names().join(", ")) " · " (project.preset_label()) }
                    @if let Some(run) = run {
                        p class="summary" { (run.message) }
                        p class="muted small" {
                            span class="mono" { (views::run_branch(run, project)) }
                            " · "
                            (views::jakarta_time(&run.started_at))
                            @if let Some(author) = run.author.as_deref() {
                                " · " (author)
                            }
                            @if let Some(trigger) = run.triggered_by.as_deref() {
                                " · " (trigger)
                            }
                            " · " (views::duration(run))
                            " · " a href={ "/runs/" (run.id) } { "log" }
                        }
                    } @else {
                        p class="muted small" { "Not deployed yet." }
                    }
                    footer class="actions" {
                        form method="post" action={ "/projects/" (project.id) "/update-app" } {
                            button type="submit" class="button primary" { "Pull & deploy" }
                        }
                        form method="post" action={ "/projects/" (project.id) "/deploy" } {
                            button type="submit" class="button" { "Redeploy" }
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
