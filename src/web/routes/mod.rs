//! Route table for the admin UI.
//!
//! Full pages live under their natural paths; htmx fragments are namespaced
//! under `/f/` so they can render fragment-shaped errors instead of swapping a
//! whole error page into a `<div>`.
//!
//! Every state-changing route is POST. That is not only REST tidiness: the CSRF
//! guard in [`super::same_origin_only`] exempts GET, and browsers prefetch
//! links, so a GET that deploys would be both prefetchable and forgeable.

pub mod browse;
pub mod dashboard;
pub mod domains;
pub mod projects;
pub mod registry;
pub mod runs;
pub mod settings;
pub mod workflow;

use axum::{
    routing::{get, post},
    Router,
};
use maud::html;

use super::views;
use super::AppState;

/// Full HTML pages.
pub fn pages() -> Router<AppState> {
    Router::new()
        // `/healthz` deliberately lives in `server::webhook_router`, which is
        // merged in alongside this — so both ports answer the same probe.
        .route("/", get(dashboard::index))
        .route("/projects", get(projects::list).post(projects::create))
        .route("/projects/new", get(projects::new_form))
        .route(
            "/projects/{id}",
            get(projects::detail).post(projects::update),
        )
        .route("/projects/{id}/edit", get(projects::edit_form))
        .route(
            "/projects/{id}/delete",
            get(projects::delete_confirm).post(projects::delete),
        )
        .route(
            "/projects/{id}/secret/rotate",
            post(projects::rotate_secret),
        )
        .route("/projects/{id}/deploy", post(projects::deploy))
        // A manual database dump outside any run; like the deploy trigger it
        // only starts work, the result lands in the project's backups list.
        .route("/projects/{id}/backup", post(projects::backup_now))
        // Rollback on the delete_confirm pattern: the GET confirm page changes
        // nothing (safe to prefetch and to share), the POST replays the run.
        .route(
            "/projects/{id}/rollback",
            get(projects::rollback_form).post(projects::rollback),
        )
        .route("/projects/{id}/update-app", post(projects::update_app))
        .route("/projects/{id}/cancel", post(projects::cancel))
        .route("/runs", get(runs::index))
        .route("/runs/{run_id}", get(runs::detail))
        .route("/runs/{run_id}/raw", get(runs::raw))
        .route("/runs/{run_id}/cancel", post(runs::cancel))
        // Subdomains served through the Cloudflare Tunnel.
        .route("/domains", get(domains::index).post(domains::add))
        .route("/domains/remove", post(domains::remove))
        .route("/registry", get(registry::index))
        // Its response shows the new password, once, so it is not a redirect.
        .route("/registry/rotate", post(registry::rotate))
        .route(
            "/projects/{id}/workflow",
            get(workflow::index).post(workflow::save),
        )
        .route("/settings", get(settings::index).post(settings::save))
        .route("/settings/password", post(settings::set_password))
        .route(
            "/settings/password/remove",
            post(settings::remove_password),
        )
        // POST, like every other state-changing route: the CSRF guard exempts
        // GET, and a prefetched link must never replace the binary or prune
        // Docker caches.
        .route("/settings/check-update", post(settings::check_update))
        .route("/settings/update", post(settings::self_update))
        .route("/settings/clear-cache", post(settings::clear_cache))
        // POST even though it changes no state: the CSRF guard exempts GET,
        // and a prefetched link must not post to a Telegram chat.
        .route("/settings/telegram-test", post(settings::telegram_test))
        // GitHub account credentials shared across projects: managed on the
        // Settings page so a PAT is not pasted into every project.
        .route("/settings/github-keys/add", post(settings::github_keys_add))
        .route(
            "/settings/github-keys/{id}/delete",
            post(settings::github_keys_delete),
        )
        .route(
            "/settings/github-keys/{id}/test",
            post(settings::github_keys_test),
        )
        // Infisical connections: app-level credentials projects import deploy
        // secrets through, managed beside the GitHub keys.
        .route("/settings/infisical/add", post(settings::infisical_add))
        .route(
            "/settings/infisical/{id}/delete",
            post(settings::infisical_delete),
        )
        .route(
            "/settings/infisical/{id}/test",
            post(settings::infisical_test),
        )
        // Deploy secrets (secrets.json), per project. `import` is a literal
        // path segment and never a key, so it cannot collide with the
        // `{key}/delete` route below it.
        .route("/projects/{id}/secrets", post(projects::set_secret))
        .route(
            "/projects/{id}/secrets/{key}/delete",
            post(projects::delete_secret),
        )
        .route(
            "/projects/{id}/secrets/import",
            post(projects::import_secrets),
        )
        .route(
            "/projects/{id}/infisical",
            post(projects::save_infisical_source),
        )
}

/// htmx fragments: bare markup, no page chrome.
pub fn fragments() -> Router<AppState> {
    Router::new()
        .route("/f/nav", get(dashboard::nav_fragment))
        .route("/f/projects", get(dashboard::projects_fragment))
        .route("/f/cache-usage", get(settings::cache_usage_fragment))
        .route("/f/tunnel", get(domains::status_fragment))
        .route("/f/registry", get(registry::status_fragment))
        .route("/f/projects/{id}/secret", get(projects::reveal_secret))
        .route("/f/runs/{run_id}/log", get(runs::log_fragment))
        .route("/f/deploy-fields", get(projects::deploy_fields))
        .route("/f/slug", get(projects::slug_preview))
        .route("/f/path-check", get(browse::check))
        .route("/f/browse", get(browse::list))
        .route("/f/browse/select", get(browse::select))
        // Compose-file picker for the database section: the directory
        // picker's pattern rooted at the project path, so it can only walk
        // inside the checkout, and the file it picks is what
        // #db_compose_file stores (relative to that root).
        .route("/f/browse-files", get(browse::files))
        .route("/f/browse-file-select", get(browse::file_select))
}

/// HTML 404 for anything unrouted.
pub async fn not_found() -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::NOT_FOUND,
        views::page(
            views::Nav::None,
            "Not found",
            html! {
                section class="card" {
                    h1 { "Not found" }
                    p { "That page does not exist." }
                    p { a class="button" href="/" { "Back to dashboard" } }
                }
            },
        ),
    )
        .into_response()
}
