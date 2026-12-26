//! Server settings.

use std::sync::Arc;

use anyhow::Result;
use axum::{
    extract::{Path, Query},
    http::StatusCode,
    response::{AppendHeaders, IntoResponse, Redirect, Response},
    Extension, Form,
};
use maud::{html, Markup};
use serde::Deserialize;

use crate::cache;
use crate::config;
use crate::disk;
use crate::update;
use crate::web::auth::{self, Auth, Origin};
use crate::web::views;
use crate::web::WebError;

#[derive(Default)]
struct SettingsExtras<'a> {
    /// Tab to open on; see [`settings_body`] for the default.
    tab: Option<&'static str>,
    notice: Option<&'a str>,
    error: Option<&'a str>,
    checked: Option<&'a Result<update::Build, String>>,
    tested: Option<&'a Result<String, String>>,
    cache_result: Option<&'a Result<cache::ClearReport, String>>,
}

/// `saved` is set by the redirect after a successful save.
#[derive(Default, Deserialize)]
pub struct SettingsQuery {
    pub saved: Option<String>,
    /// Set by the redirect after the admin password was set or removed.
    pub password: Option<String>,
}

pub async fn index(Query(query): Query<SettingsQuery>) -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    let extras = if query.password.is_some() {
        SettingsExtras {
            tab: Some("login"),
            // Said from what is stored, not from the query.
            notice: Some(if cfg.web.password_hash.is_empty() {
                "Password removed. The admin UI has no login now."
            } else {
                "Password saved. Every other browser has been signed out."
            }),
            ..Default::default()
        }
    } else {
        SettingsExtras {
            notice: query
                .saved
                .map(|_| "Settings saved. Restart webhookr if you changed a listen address."),
            ..Default::default()
        }
    };
    Ok(views::page(
        views::Nav::Settings,
        "Settings",
        settings_body(&cfg, extras),
    ))
}

#[derive(Deserialize)]
pub struct SettingsForm {
    pub listen_addr: String,
    #[serde(default)]
    pub domain: String,
    pub web_listen_addr: String,
    #[serde(default)]
    pub require_access_header: Option<String>,
    #[serde(default)]
    pub telegram_enabled: Option<String>,
    #[serde(default)]
    pub telegram_chat_id: String,
    #[serde(default)]
    pub telegram_bot_token: String,
    #[serde(default)]
    pub telegram_clear_bot_token: Option<String>,
}

/// Apply the Telegram fields of a submitted settings form.
///
/// The bot token follows the house secret rule: the form never round-trips it
/// through the browser, so a blank field means "keep what is stored" and a
/// separate checkbox is the only way to remove it.
fn apply_telegram(form: &SettingsForm, telegram: &mut config::TelegramConfig) {
    telegram.enabled = form.telegram_enabled.is_some();
    telegram.chat_id = form.telegram_chat_id.trim().to_string();
    let submitted = form.telegram_bot_token.trim();
    if form.telegram_clear_bot_token.is_some() {
        telegram.bot_token.clear();
    } else if !submitted.is_empty() {
        telegram.bot_token = submitted.to_string();
    }
}

pub async fn save(Form(form): Form<SettingsForm>) -> Result<Response, WebError> {
    let listen_addr = form.listen_addr.trim().to_string();
    let web_listen_addr = form.web_listen_addr.trim().to_string();
    let require_access_header = form.require_access_header.is_some();

    let outcome = config::update_config(|cfg| {
        if listen_addr.is_empty() || listen_addr.rsplit_once(':').is_none() {
            anyhow::bail!("webhook listen address must be host:port");
        }
        let domain = config::validate_domain(&form.domain)?;
        let mut web = cfg.web.clone();
        web.listen_addr = web_listen_addr.clone();
        web.require_access_header = require_access_header;
        web.validate(&listen_addr)?;

        let mut telegram = cfg.telegram.clone();
        apply_telegram(&form, &mut telegram);
        // Settings-save validation only: this never runs in the deploy path,
        // so a broken block can bounce the form but never a deploy.
        if let Some(problem) = telegram.problem() {
            anyhow::bail!("{problem}");
        }

        cfg.listen_addr = listen_addr.clone();
        cfg.domain = domain;
        cfg.web = web;
        cfg.telegram = telegram;
        Ok(())
    });

    match outcome {
        Ok(()) => Ok(Redirect::to("/settings?saved=1").into_response()),
        Err(error) => {
            let cfg = config::load_config()?;
            let err = format!("{error:#}");
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    views::Nav::Settings,
                    "Settings",
                    settings_body(
                        &cfg,
                        SettingsExtras {
                            error: Some(&err),
                            ..Default::default()
                        },
                    ),
                ),
            )
                .into_response())
        }
    }
}

fn settings_body(cfg: &config::AppConfig, extras: SettingsExtras<'_>) -> Markup {
    let tab = extras.tab.unwrap_or(if extras.cache_result.is_some() {
        "cache"
    } else if extras.checked.is_some() {
        "version"
    } else if extras.tested.is_some() {
        "telegram"
    } else {
        "listeners"
    });
    html! {
        section class="page-head" { h1 { "Settings" } }
        @if let Some(notice) = extras.notice { (views::alert("ok", notice)) }
        @if let Some(error) = extras.error { (views::alert("error", error)) }

        (views::tabs(tab, &[
            ("listeners", "Listeners"),
            ("login", "Login"),
            ("telegram", "Telegram"),
            ("github", "GitHub"),
            ("infisical", "Infisical"),
            ("cache", "Disk & cache"),
            ("version", "Version"),
        ]))

        // Listeners and Telegram are saved together, so one form spans both
        // tabs and either tab's button saves both.
        form method="post" action="/settings" class="form" {
            (views::panel(tab, "listeners", html! {
                section class="card" {
                    h2 { "Listeners" }
                    label {
                        span { "Webhook listen address" }
                        input type="text" name="listen_addr" value=(cfg.listen_addr) required;
                        span class="hint" { "Where GitHub delivers webhooks. Restart required after a change." }
                    }
                    label {
                        span { "Public domain" span class="optional" { "optional" } }
                        input type="text" name="domain"
                              value=(cfg.domain.as_deref().unwrap_or(""))
                              placeholder="hooks.example.com";
                        span class="hint" {
                            "Domain assigned to webhookr (e.g. hooks.example.com). Used to build \
                             every project's webhook URL across the CLI, TUI, and web UI. Leave \
                             blank to use the listen address."
                        }
                    }
                    label {
                        span { "Admin UI listen address" }
                        input type="text" name="web_listen_addr" value=(cfg.web.listen_addr) required;
                        span class="hint" {
                            "Keep this on 127.0.0.1 when sitting behind a local reverse proxy like \
                             Nginx, Caddy, or Traefik — loopback stays reachable from the proxy while \
                             keeping the port off the public interface."
                        }
                    }
                    (views::checkbox(
                        "require_access_header",
                        cfg.web.require_access_header,
                        "Require a Cloudflare Access header",
                        Some(
                            "Rejects requests without Cf-Access-Jwt-Assertion. A presence check \
                             only — it does not validate the token — so it is a safety net, not \
                             a replacement for an Access policy.",
                        ),
                    ))
                    (save_button())
                }
            }))
            (views::panel(tab, "telegram", html! {
                section class="card" {
                    h2 { "Telegram notifications" }
                    (views::checkbox(
                        "telegram_enabled",
                        cfg.telegram.enabled,
                        "Notify a Telegram chat about deploys",
                        Some(
                            "One bot and one chat for every project. Messages are posted \
                             when a run starts and when it ends; a failed run quotes the \
                             tail of its log.",
                        ),
                    ))
                    label {
                        span { "Chat id" }
                        input type="text" name="telegram_chat_id" value=(cfg.telegram.chat_id)
                              placeholder="-1001234567890";
                        span class="hint" {
                            "Group chats have negative ids. Add the bot to the group, send any \
                             message, then read the id from \
                             api.telegram.org/bot<token>/getUpdates. @channelname also works."
                        }
                    }
                    label {
                        span { "Bot token" }
                        input type="password" name="telegram_bot_token" autocomplete="off"
                              placeholder=(if cfg.telegram.bot_token.is_empty() {
                                  "123456789:AAF…"
                              } else {
                                  "stored — leave blank to keep it"
                              });
                        span class="hint" { "Create a bot with @BotFather on Telegram." }
                    }
                    @if !cfg.telegram.bot_token.is_empty() {
                        (views::checkbox("telegram_clear_bot_token", false, "Remove the stored bot token", None))
                    }
                    @if let Some(problem) = cfg.telegram.problem() {
                        span class="warn-inline" { (problem) }
                    }
                    (save_button())
                    div class="actions" {
                        // `form=` points at a form outside this one: a nested
                        // `<form>` is dropped by the HTML parser, which would
                        // silently retarget this button at "save settings".
                        button type="submit" class="button" form="telegram-test" {
                            "Send test message"
                        }
                        span class="hint" {
                            "Uses the saved settings, so save first — the test \
                             cannot see anything typed but unsaved above it."
                        }
                    }
                    @match extras.tested {
                        Some(Ok(msg)) => { (views::alert("ok", msg)) }
                        Some(Err(err)) => { (views::alert("error", err)) }
                        None => {}
                    }
                }
            }))
        }
        // The test button's target. Sibling of the settings form, like the
        // version-check form below, because nested forms are dropped by the
        // HTML parser — see the button inside the Telegram fieldset.
        form id="telegram-test" method="post" action="/settings/telegram-test" {}

        (views::panel(tab, "login", login_card(cfg)))
        (views::panel(tab, "github", html! {
            section class="card" {
                h2 { "GitHub accounts" }
                p class="hint" {
                    "Access tokens stored once here and referenced by projects, so a \
                     single PAT is not pasted into every project."
                }
                @for key in &cfg.github_keys {
                    div class="entry" {
                        div class="entry-head" {
                            h3 { (key.label) span class="muted small" { (key.host) } }
                            div class="actions" {
                                span id=(format!("test-{}", key.id)) {}
                                button type="button" class="button small"
                                       hx-post=(format!("/settings/github-keys/{}/test", key.id))
                                       hx-target=(format!("#test-{}", key.id)) { "Test" }
                                form method="post"
                                     action=(format!("/settings/github-keys/{}/delete", key.id)) {
                                    button type="submit" class="button small danger"
                                           data-confirm="Delete this GitHub account? Projects using it lose access to private repositories." { "Delete" }
                                }
                            }
                        }
                    }
                }
                @if cfg.github_keys.is_empty() {
                    p class="muted" { "No GitHub accounts stored yet." }
                }
                form method="post" action="/settings/github-keys/add" class="form" {
                    fieldset {
                        legend { "Add an account" }
                        label {
                            span { "Label" span class="optional" { "optional" } }
                            input type="text" name="label"
                                  placeholder="auto-filled from the token if left blank";
                        }
                        label {
                            span { "Host" }
                            input type="text" name="host" placeholder="github.com";
                        }
                        label {
                            span { "Token" }
                            input type="password" name="token" required autocomplete="off"
                                  placeholder="ghp_… or github_pat_…";
                        }
                    }
                    div class="form-actions" {
                        button type="submit" class="button primary" { "Add account" }
                    }
                }
            }
        }))

        (views::panel(tab, "infisical", infisical_card(cfg)))
        (views::panel(tab, "cache", cache_card(extras.cache_result)))
        (views::panel(tab, "version", html! {
            (version_card(extras.checked))
            section class="card" {
                h2 { "Paths" }
                (views::code_field("Config", &config::config_path().display().to_string()))
                (views::code_field("State", &config::state_dir().display().to_string()))
                (views::code_field("Logs", &config::log_dir().display().to_string()))
            }
        }))
    }
}

/// The settings form's submit, once per tab it spans.
fn save_button() -> Markup {
    html! {
        div class="form-actions" {
            button type="submit" class="button primary" { "Save settings" }
        }
    }
}

// ----- admin login --------------------------------------------------------

fn login_card(cfg: &config::AppConfig) -> Markup {
    let is_set = !cfg.web.password_hash.is_empty();
    let current = html! {
        label {
            span { "Current password" }
            input type="password" name="current" required autocomplete="current-password";
        }
    };
    html! {
        section class="card" {
            h2 { "Admin password" }
            p class="hint" {
                @if is_set {
                    "Every page here asks for this password. Webhooks do not need it. \
                     If you forget it, run "
                    code class="mono" { "webhookr web password" }
                    " on the server."
                } @else {
                    "No password is set, so anyone who can open this page can run commands \
                     on this server. A password is required before the admin UI can get a domain."
                }
            }
            form method="post" action="/settings/password" class="form" {
                @if is_set { (current) }
                label {
                    span { "New password" }
                    input type="password" name="password" required minlength="12"
                          autocomplete="new-password";
                    span class="hint" { "At least 12 characters." }
                }
                label {
                    span { "Repeat it" }
                    input type="password" name="repeat" required autocomplete="new-password";
                }
                div class="form-actions" {
                    button type="submit" class="button primary" {
                        @if is_set { "Change password" } @else { "Set password" }
                    }
                }
            }
        }
        @if is_set {
            section class="card" {
                h2 { "Remove the password" }
                @if let Some(route) = auth::admin_route(cfg) {
                    p class="hint" {
                        span class="mono" { (route.hostname) }
                        " publishes this admin UI, so it has to keep its password. "
                        a href="/domains" { "Remove that domain" }
                        " first."
                    }
                } @else {
                    p class="hint" {
                        "Only do this when something else in front of the admin UI asks for a login."
                    }
                    form method="post" action="/settings/password/remove" class="form"
                         data-confirm="Remove the password? Anyone who can reach this page can then run commands on this server." {
                        (current)
                        div class="form-actions" {
                            button type="submit" class="button danger" { "Remove password" }
                        }
                    }
                }
            }
        }
    }
}

/// `current` is absent from the form while no password is set.
#[derive(Deserialize)]
pub struct PasswordForm {
    #[serde(default)]
    pub current: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub repeat: String,
}

/// The settings page on its Login tab, with why the change was refused.
fn login_refused(message: &str) -> Result<Response, WebError> {
    let cfg = config::load_config()?;
    let extras = SettingsExtras {
        tab: Some("login"),
        error: Some(message),
        ..Default::default()
    };
    let page = views::page(views::Nav::Settings, "Settings", settings_body(&cfg, extras));
    Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
}

/// Set or change the admin password. Ends every session, then opens a new one
/// for the browser that made the change.
pub async fn set_password(
    Extension(auth): Extension<Arc<Auth>>,
    origin: Origin,
    Form(form): Form<PasswordForm>,
) -> Result<Response, WebError> {
    let stored = config::load_config()?.web.password_hash;
    if form.password != form.repeat {
        return login_refused("The new passwords do not match.");
    }
    if !stored.is_empty() {
        if let Err(refused) = auth.confirm(&origin, form.current, &stored).await {
            return login_refused(&format!("Current password: {}", refused.message()));
        }
    }
    let saved = tokio::task::spawn_blocking(move || {
        auth::set_password(&form.password, Some(&stored))
    })
    .await?;
    match saved {
        Ok(hash) => Ok((
            AppendHeaders(auth.signed_in(&origin, &hash)),
            Redirect::to("/settings?password=1"),
        )
            .into_response()),
        Err(error) => login_refused(&format!("{error:#}")),
    }
}

pub async fn remove_password(
    Extension(auth): Extension<Arc<Auth>>,
    origin: Origin,
    Form(form): Form<PasswordForm>,
) -> Result<Response, WebError> {
    let stored = config::load_config()?.web.password_hash;
    if stored.is_empty() {
        return Ok(Redirect::to("/settings?password=1").into_response());
    }
    if let Err(refused) = auth.confirm(&origin, form.current, &stored).await {
        return login_refused(&format!("Current password: {}", refused.message()));
    }
    match auth::clear_password(Some(&stored)) {
        Ok(()) => Ok(Redirect::to("/settings?password=1").into_response()),
        Err(error) => login_refused(&format!("{error:#}")),
    }
}

// ----- Infisical connections ---------------------------------------------

/// The Infisical card: stored machine identities, the add/update form, and
/// the Test button. Follows the GitHub accounts card above — same listing,
/// same stored-secret rule, same htmx test fragment.
fn infisical_card(cfg: &config::AppConfig) -> Markup {
    html! {
        section class="card" {
            h2 { "Infisical" }
            p class="hint" {
                "Machine identities (Universal Auth) that projects import deploy \
                 secrets from. The client secret is stored and never shown — \
                 not even masked."
            }
            @for conn in &cfg.infisical_connections {
                div class="entry" {
                    div class="entry-head" {
                        h3 {
                            (if conn.label.trim().is_empty() { conn.id.as_str() } else { conn.label.as_str() })
                        }
                        div class="actions" {
                            span id=(format!("infisical-test-{}", conn.id)) {}
                            button type="button" class="button small"
                                   hx-post=(format!("/settings/infisical/{}/test", conn.id))
                                   hx-target=(format!("#infisical-test-{}", conn.id)) {
                                "Test"
                            }
                            form method="post"
                                 action=(format!("/settings/infisical/{}/delete", conn.id)) {
                                button type="submit" class="button small danger"
                                       data-confirm="Delete this Infisical connection?" {
                                    "Delete"
                                }
                            }
                        }
                    }
                    (views::code_field("Id", &conn.id))
                    (views::code_field("Site", &conn.site_url))
                    (views::code_field("Client id", &conn.client_id))
                    @if !conn.organization_slug.trim().is_empty() {
                        (views::field("Organization", &conn.organization_slug))
                    }
                    (views::field("Used by", &used_by_projects(cfg, &conn.id)))
                }
            }
            @if cfg.infisical_connections.is_empty() {
                p class="muted" { "No Infisical connections stored yet." }
            }
            form method="post" action="/settings/infisical/add" class="form" {
                fieldset {
                    legend { "Add or update a connection" }
                    label {
                        span { "Id" }
                        input type="text" name="id" required placeholder="cloud";
                        span class="hint" {
                            "Lowercase letters, digits and '-', 1–64 characters. \
                             Submitting an existing id updates that connection."
                        }
                    }
                    label {
                        span { "Label" span class="optional" { "optional" } }
                        input type="text" name="label" placeholder="Production Infisical";
                    }
                    label {
                        span { "Site URL" }
                        input type="text" name="site_url"
                              value=(config::default_infisical_site())
                              placeholder="https://app.infisical.com";
                        span class="hint" {
                            "The EU cloud is https://eu.infisical.com; a self-hosted \
                             instance uses its own URL."
                        }
                    }
                    label {
                        span { "Client id" }
                        input type="text" name="client_id" required autocomplete="off"
                              placeholder="Universal Auth client id";
                    }
                    label {
                        span { "Client secret" }
                        input type="password" name="client_secret" autocomplete="off"
                              placeholder="uc_cst_…";
                        span class="hint" {
                            "Blank on an update keeps that connection's stored secret. \
                             Once saved it is never shown again."
                        }
                    }
                    label {
                        span { "Organization slug" span class="optional" { "optional" } }
                        input type="text" name="organization_slug" placeholder="acme";
                        span class="hint" {
                            "Sent on login only when the identity belongs to a \
                             sub-organization."
                        }
                    }
                }
                div class="form-actions" {
                    button type="submit" class="button primary" { "Save connection" }
                }
            }
        }
    }
}

/// Which projects import through a connection, for the card's "used by" line.
fn used_by_projects(cfg: &config::AppConfig, id: &str) -> String {
    let users = cfg.projects_using_infisical(id);
    if users.is_empty() {
        "no projects".to_string()
    } else {
        users.join(", ")
    }
}

#[derive(Deserialize)]
pub struct InfisicalForm {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub site_url: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub organization_slug: String,
}

/// The connection to store for a submitted form.
///
/// `stored_secret` is the client secret of the connection with this id, when
/// one exists. The client secret follows the house secret rule (see the
/// Telegram bot token): the form never round-trips it through the browser, so
/// a blank field keeps what is stored — and a blank field with nothing stored
/// is refused, because a connection cannot log in without one. An empty site
/// URL is the model's default, not a validation failure.
fn connection_from_form(
    form: &InfisicalForm,
    stored_secret: Option<&str>,
) -> Result<config::InfisicalConnection> {
    let client_secret = match form.client_secret.trim() {
        "" => stored_secret
            .filter(|secret| !secret.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "a client secret is required — a blank field keeps the stored \
                     one only when updating an existing connection"
                )
            })?
            .to_string(),
        submitted => submitted.to_string(),
    };
    let connection = config::InfisicalConnection {
        id: form.id.trim().to_string(),
        label: form.label.trim().to_string(),
        site_url: {
            let site = form.site_url.trim();
            if site.is_empty() {
                config::default_infisical_site()
            } else {
                site.to_string()
            }
        },
        client_id: form.client_id.trim().to_string(),
        client_secret,
        organization_slug: form.organization_slug.trim().to_string(),
    };
    connection.validate()?;
    Ok(connection)
}

/// Upsert a connection from the card's form.
pub async fn infisical_add(Form(form): Form<InfisicalForm>) -> Result<Response, WebError> {
    let outcome = config::update_config(|cfg| {
        let stored = cfg.infisical_connection(form.id.trim());
        let connection = connection_from_form(&form, stored.map(|c| c.client_secret.as_str()))?;
        cfg.upsert_infisical_connection(connection);
        Ok(())
    });

    match outcome {
        Ok(()) => Ok(Redirect::to("/settings#infisical").into_response()),
        Err(error) => {
            let cfg = config::load_config()?;
            let err = format!("{error:#}");
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    views::Nav::Settings,
                    "Settings",
                    settings_body(
                        &cfg,
                        SettingsExtras {
                            tab: Some("infisical"),
                            error: Some(&err),
                            ..Default::default()
                        },
                    ),
                ),
            )
                .into_response())
        }
    }
}

/// Remove a connection. Refused while any project's Infisical source still
/// names it, so no project is left pointing at a connection that does not
/// exist — the same rule the CLI's `infisical remove` applies.
pub async fn infisical_delete(Path(id): Path<String>) -> Result<Response, WebError> {
    let outcome = config::update_config(|cfg| {
        let using = cfg.projects_using_infisical(&id);
        if !using.is_empty() {
            anyhow::bail!(
                "the connection '{}' is still the Infisical source of {} — \
                 clear those projects' source first",
                id,
                using.join(", ")
            );
        }
        if cfg.remove_infisical_connection(&id).is_none() {
            anyhow::bail!("unknown connection '{id}'");
        }
        Ok(())
    });

    match outcome {
        Ok(()) => Ok(Redirect::to("/settings#infisical").into_response()),
        Err(error) => {
            let cfg = config::load_config()?;
            let err = format!("{error:#}");
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    views::Nav::Settings,
                    "Settings",
                    settings_body(
                        &cfg,
                        SettingsExtras {
                            tab: Some("infisical"),
                            error: Some(&err),
                            ..Default::default()
                        },
                    ),
                ),
            )
                .into_response())
        }
    }
}

/// Check a connection by authenticating with it. Returns a small fragment
/// swapped into the card by the Test button. Infisical errors never quote
/// credentials, so the fragment cannot leak the client secret either.
pub async fn infisical_test(Path(id): Path<String>) -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    let Some(connection) = cfg.infisical_connection(&id) else {
        return Ok(html! { span class="warn-inline" { "connection not found" } });
    };

    match crate::infisical::test_connection(connection).await {
        Ok(()) => Ok(html! { span class="hint good" { "✓ login ok" } }),
        Err(error) => Ok(html! { span class="warn-inline" { (format!("{error:#}")) } }),
    }
}

// ----- disk & cache cleanup ----------------------------------------------

#[derive(Deserialize)]
pub struct ClearCacheForm {
    #[serde(default)]
    pub build_cache: Option<String>,
    #[serde(default)]
    pub unused_docker: Option<String>,
    #[serde(default)]
    pub all_images: Option<String>,
    #[serde(default)]
    pub run_logs: Option<String>,
}

fn clear_options_from_form(form: &ClearCacheForm) -> cache::ClearOptions {
    let unused_docker = form.unused_docker.is_some();
    let all_images = form.all_images.is_some();
    cache::ClearOptions {
        build_cache: form.build_cache.is_some(),
        unused_containers: unused_docker,
        unused_images: unused_docker || all_images,
        all_images,
        unused_networks: unused_docker,
        run_logs: form.run_logs.is_some(),
    }
}

/// Disk free space, live Docker cache breakdown, and one-click cache cleanup.
fn cache_card(cache_result: Option<&Result<cache::ClearReport, String>>) -> Markup {
    let (filesystems, run_logs) = cache::inspect_local();
    let logs_summary = if run_logs.reclaimable_files > 0 {
        format!(
            "{} file(s), {} total — {} old/orphaned ({} reclaimable)",
            run_logs.total_files,
            disk::human_bytes(run_logs.total_bytes),
            run_logs.reclaimable_files,
            disk::human_bytes(run_logs.reclaimable_bytes),
        )
    } else {
        format!(
            "{} file(s), {} total (nothing old or orphaned)",
            run_logs.total_files,
            disk::human_bytes(run_logs.total_bytes),
        )
    };

    html! {
        section class="card" {
            div class="card-head" {
                h2 { "Disk & cache" }
                button type="button" class="button small"
                       hx-get="/f/cache-usage"
                       hx-target="#docker-usage"
                       hx-swap="innerHTML" {
                    "Refresh usage"
                }
            }
            p class="hint" {
                "Free up VPS disk space by pruning Docker build cache, unused containers, \
                 images, networks, and old run logs. Running containers and Docker volumes \
                 are never touched."
            }
            @for fs_space in &filesystems {
                (views::code_field(
                    "Free space",
                    &format!(
                        "{} free of {} ({})",
                        disk::human_bytes(fs_space.available_bytes),
                        disk::human_bytes(fs_space.total_bytes),
                        fs_space.path.display()
                    ),
                ))
            }
            (views::field("Run logs", &logs_summary))

            // Loaded asynchronously so GET /settings never blocks if the Docker
            // daemon is slow or unavailable.
            div id="docker-usage" hx-get="/f/cache-usage" hx-trigger="load" hx-swap="innerHTML" {
                p class="muted small" { "Checking Docker disk usage…" }
            }

            @match cache_result {
                Some(Ok(report)) => {
                    (views::alert(
                        if report.has_failures() { "warn" } else { "ok" },
                        &report.summary(),
                    ))
                    div class="table-scroll" {
                        table {
                            thead { tr {
                                th { "Target" }
                                th { "Status" }
                                th { "Result" }
                            } }
                            tbody {
                                @for step in &report.steps {
                                    @let (badge_cls, badge_txt) = match step.status {
                                        cache::StepStatus::Cleaned => ("badge-ok", "cleaned"),
                                        cache::StepStatus::Skipped => ("badge-none", "skipped"),
                                        cache::StepStatus::Failed => ("badge-fail", "failed"),
                                    };
                                    tr {
                                        td { (step.label) }
                                        td { span class={ "badge " (badge_cls) } { (badge_txt) } }
                                        td class="small" { (step.detail) }
                                    }
                                }
                            }
                        }
                    }
                }
                Some(Err(err)) => {
                    (views::alert("error", err))
                }
                None => {}
            }

            form method="post" action="/settings/clear-cache" class="form" {
                fieldset {
                    legend { "Clear cache" }
                    (views::checkbox(
                        "build_cache",
                        true,
                        "Docker build cache",
                        Some("Runs `docker builder prune --all --force` to clear cached BuildKit layers."),
                    ))
                    (views::checkbox(
                        "unused_docker",
                        true,
                        "Stopped containers, dangling images & unused networks",
                        Some("Removes exited containers, untagged <none> images, and unused networks."),
                    ))
                    (views::checkbox(
                        "all_images",
                        false,
                        "All unused Docker images (aggressive)",
                        Some("Also removes tagged images not used by any container. Frees more space; the next deploy may re-pull or rebuild."),
                    ))
                    (views::checkbox(
                        "run_logs",
                        true,
                        "Old & orphaned webhookr run logs",
                        Some("Keeps active runs and the newest 50 run logs; removes older and orphaned log files."),
                    ))
                }
                div class="form-actions" {
                    button type="submit" class="button primary"
                           data-confirm="Clear the selected caches? Running containers and Docker volumes will not be touched." {
                        "Clear cache"
                    }
                }
            }
        }
    }
}

/// htmx fragment showing live `docker system df` usage.
pub async fn cache_usage_fragment() -> Result<Markup, WebError> {
    let snap = cache::inspect().await;
    Ok(render_docker_usage(&snap))
}

fn render_docker_usage(snap: &cache::CacheSnapshot) -> Markup {
    html! {
        @if !snap.docker_available {
            p class="hint" {
                "Docker usage unavailable: "
                (snap.docker_error.as_deref().unwrap_or("docker not reachable"))
            }
        } @else if snap.docker_rows.is_empty() {
            p class="muted small" { "Docker reported no disk usage data." }
        } @else {
            div class="table-scroll" {
                table {
                    thead { tr {
                        th { "Docker type" }
                        th { "Active / Total" }
                        th { "Size" }
                        th { "Reclaimable" }
                    } }
                    tbody {
                        @for row in &snap.docker_rows {
                            tr {
                                td { (row.kind) }
                                td class="mono small" { (row.active) " / " (row.total_count) }
                                td class="mono small" { (row.size) }
                                td class="mono small" {
                                    (row.reclaimable)
                                    @if row.kind.eq_ignore_ascii_case("Local Volumes") {
                                        " " span class="muted" { "(never pruned)" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            p class="hint" {
                "Estimated reclaimable (excluding volumes): "
                strong { (disk::human_bytes(snap.estimated_reclaimable_bytes())) }
            }
        }
    }
}

pub async fn clear_cache(Form(form): Form<ClearCacheForm>) -> Result<Response, WebError> {
    let cfg = config::load_config()?;
    let opts = clear_options_from_form(&form);
    match cache::clear(&opts).await {
        Ok(report) => {
            let outcome = Ok(report);
            Ok(views::page(
                views::Nav::Settings,
                "Settings",
                settings_body(
                    &cfg,
                    SettingsExtras {
                        cache_result: Some(&outcome),
                        ..Default::default()
                    },
                ),
            )
            .into_response())
        }
        Err(error) => {
            let outcome: Result<cache::ClearReport, String> = Err(format!("{error:#}"));
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    views::Nav::Settings,
                    "Settings",
                    settings_body(
                        &cfg,
                        SettingsExtras {
                            cache_result: Some(&outcome),
                            ..Default::default()
                        },
                    ),
                ),
            )
                .into_response())
        }
    }
}

// ----- version & updates -------------------------------------------------

/// Running build, published build, and the button between them.
///
/// `checked` is the result of an on-demand comparison — the page does not check
/// on every load, because that would put a network call in front of a settings
/// page that has to work when GitHub does not.
fn version_card(checked: Option<&Result<update::Build, String>>) -> Markup {
    let current = update::Build::current();
    html! {
        section class="card" {
            h2 { "Version" }
            (views::code_field("Running", &current.label()))

            @match checked {
                None => {
                    p class="hint" {
                        "A release is a single rolling tag, so the commit in brackets is what \
                         actually identifies a build. Check it against what is published to \
                         see whether this server is up to date."
                    }
                }
                Some(Ok(latest)) => {
                    (views::code_field("Published", &latest.label()))
                    @if *latest == current {
                        p class="field-value" { "Up to date." }
                    } @else {
                        p class="warn-inline" { "An update is available." }
                        form method="post" action="/settings/update" {
                            button type="submit" class="button primary"
                                   data-confirm="Replace the binary and restart the daemon?" {
                                "Update and restart"
                            }
                            span class="hint" {
                                "Downloads the published build, verifies its checksum, replaces \
                                 this binary and exits so the service manager starts it again. \
                                 If you are running webhookr in a terminal rather than under \
                                 systemd, it will not come back by itself."
                            }
                        }
                    }
                }
                Some(Err(error)) => (views::alert("error", error)),
            }

            p {
                button type="submit" class="button" form="version-check" { "Check for updates" }
            }
            form id="version-check" method="post" action="/settings/check-update" {}
        }
    }
}

pub async fn check_update() -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    let checked = update::latest().await.map_err(|error| format!("{error:#}"));
    Ok(views::page(
        views::Nav::Settings,
        "Settings",
        settings_body(
            &cfg,
            SettingsExtras {
                checked: Some(&checked),
                ..Default::default()
            },
        ),
    ))
}

/// Fire one real message through the saved bot and chat, so a configuration
/// can be proven before a deploy depends on it.
///
/// POST like every state-changing route, though it changes no state: the CSRF
/// guard exempts GET, and a prefetched link must not post to a chat.
pub async fn telegram_test() -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    // Validation inside `send_test` requires a chat id, so the success path
    // always has one to name.
    let tested = crate::telegram::send_test(crate::telegram::TELEGRAM_API, &cfg.telegram)
        .await
        .map(|()| {
            format!(
                "Test message sent to chat {} — check Telegram.",
                cfg.telegram.chat_id.trim()
            )
        })
        .map_err(|error| format!("{error:#}"));
    Ok(views::page(
        views::Nav::Settings,
        "Settings",
        settings_body(
            &cfg,
            SettingsExtras {
                tested: Some(&tested),
                ..Default::default()
            },
        ),
    ))
}

pub async fn self_update() -> Result<Response, WebError> {
    let cfg = config::load_config()?;
    match update::install().await {
        Ok(update::Outcome::UpToDate(build)) => {
            let notice = format!("Already running the published build: {}", build.label());
            Ok(views::page(
                views::Nav::Settings,
                "Settings",
                settings_body(
                    &cfg,
                    SettingsExtras {
                        tab: Some("version"),
                        notice: Some(&notice),
                        ..Default::default()
                    },
                ),
            )
            .into_response())
        }
        Ok(update::Outcome::Replaced { from, to, path }) => {
            println!(
                "webhookr: replaced {} ({} -> {}); exiting so the service restarts",
                path.display(),
                from.label(),
                to.label()
            );
            // Respond first, then go. The new binary only starts running when
            // this process ends, and the operator should see why it happened.
            tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_millis(750)).await;
                std::process::exit(update::RESTART_EXIT_CODE);
            });
            let notice = format!(
                "Updated to {}. Restarting — reload this page in a few seconds.",
                to.label()
            );
            Ok(views::page(
                views::Nav::Settings,
                "Settings",
                settings_body(
                    &cfg,
                    SettingsExtras {
                        tab: Some("version"),
                        notice: Some(&notice),
                        ..Default::default()
                    },
                ),
            )
            .into_response())
        }
        Err(error) => {
            let err = format!("{error:#}");
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    views::Nav::Settings,
                    "Settings",
                    settings_body(
                        &cfg,
                        SettingsExtras {
                            tab: Some("version"),
                            error: Some(&err),
                            ..Default::default()
                        },
                    ),
                ),
            )
                .into_response())
        }
    }
}

// ----- GitHub accounts ---------------------------------------------------

#[derive(Deserialize)]
pub struct GithubKeyForm {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub host: String,
    pub token: String,
}

/// Add a GitHub account key. A fresh id is generated; a blank host defaults to
/// `github.com`; a blank label is best-effort filled from `whoami`, so a network
/// failure never blocks the save — the token is what matters.
pub async fn github_keys_add(Form(form): Form<GithubKeyForm>) -> Result<Response, WebError> {
    let token = form.token.trim().to_string();
    if token.is_empty() {
        let cfg = config::load_config()?;
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            views::page(
                views::Nav::Settings,
                "Settings",
                settings_body(
                    &cfg,
                    SettingsExtras {
                        tab: Some("github"),
                        error: Some("A GitHub access token is required."),
                        ..Default::default()
                    },
                ),
            ),
        )
            .into_response());
    }

    let host = {
        let host = form.host.trim();
        if host.is_empty() {
            "github.com".to_string()
        } else {
            host.to_string()
        }
    };

    let id = crate::util::generate_secret();
    let label = {
        let label = form.label.trim();
        if !label.is_empty() {
            label.to_string()
        } else {
            // Best-effort: name the key after the account login. A network
            // failure here is not a reason to refuse the save.
            crate::github::whoami(&token, &host)
                .await
                .unwrap_or_else(|_| host.clone())
        }
    };

    let outcome = config::update_config(|cfg| {
        cfg.upsert_key(config::GithubKey {
            id: id.clone(),
            label: label.clone(),
            host: host.clone(),
            token: token.clone(),
        });
        Ok(())
    });

    match outcome {
        Ok(()) => Ok(Redirect::to("/settings#github").into_response()),
        Err(error) => {
            let cfg = config::load_config()?;
            let err = format!("{error:#}");
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    views::Nav::Settings,
                    "Settings",
                    settings_body(
                        &cfg,
                        SettingsExtras {
                            tab: Some("github"),
                            error: Some(&err),
                            ..Default::default()
                        },
                    ),
                ),
            )
                .into_response())
        }
    }
}

pub async fn github_keys_delete(Path(id): Path<String>) -> Result<Response, WebError> {
    config::update_config(|cfg| {
        cfg.remove_key(&id);
        Ok(())
    })?;
    Ok(Redirect::to("/settings#github").into_response())
}

/// Validate a stored key by asking GitHub who the token belongs to. Returns a
/// small fragment swapped into the card by the Test button.
pub async fn github_keys_test(Path(id): Path<String>) -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    let key = cfg.github_keys.iter().find(|k| k.id == id);
    let Some(key) = key else {
        return Ok(html! { span class="warn-inline" { "key not found" } });
    };

    match crate::github::whoami(&key.token, &key.host).await {
        Ok(login) => Ok(html! { span class="hint good" { "✓ @" (login) } }),
        Err(error) => Ok(html! { span class="warn-inline" { (format!("{error:#}")) } }),
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_telegram, SettingsForm};
    use crate::config;

    fn form(enabled: bool, chat_id: &str, bot_token: &str, clear: bool) -> SettingsForm {
        SettingsForm {
            listen_addr: "127.0.0.1:9000".into(),
            domain: String::new(),
            web_listen_addr: "127.0.0.1:9001".into(),
            require_access_header: enabled.then(|| "1".into()),
            telegram_enabled: enabled.then(|| "1".into()),
            telegram_chat_id: chat_id.into(),
            telegram_bot_token: bot_token.into(),
            telegram_clear_bot_token: clear.then(|| "1".into()),
        }
    }

    #[test]
    fn a_stored_bot_token_survives_a_save_unless_cleared() {
        let stored = config::TelegramConfig {
            enabled: true,
            bot_token: "111:OLD".into(),
            chat_id: "-100123".into(),
        };

        // Blank means "keep what is stored": the secret never round-trips
        // through the browser.
        let mut kept = stored.clone();
        apply_telegram(&form(true, " -100123 ", "", false), &mut kept);
        assert_eq!(kept.bot_token, "111:OLD");
        assert_eq!(kept.chat_id, "-100123", "chat id is trimmed on save");

        // A filled field replaces it; a checked box removes it entirely.
        let mut replaced = stored.clone();
        apply_telegram(&form(true, "-100123", " 222:NEW ", false), &mut replaced);
        assert_eq!(replaced.bot_token, "222:NEW");

        let mut cleared = stored.clone();
        apply_telegram(&form(false, "-100123", "", true), &mut cleared);
        assert!(cleared.bot_token.is_empty());

        // Unticking the switch keeps the token and the chat, so re-enabling
        // is one click rather than a trip back to @BotFather.
        let mut disabled = stored.clone();
        apply_telegram(&form(false, "-100123", "", false), &mut disabled);
        assert!(!disabled.enabled);
        assert_eq!(disabled.bot_token, "111:OLD");
        assert_eq!(disabled.chat_id, "-100123");
    }

    fn infisical_form(id: &str, client_secret: &str) -> super::InfisicalForm {
        super::InfisicalForm {
            id: id.into(),
            label: String::new(),
            site_url: String::new(),
            client_id: " cid ".into(),
            client_secret: client_secret.into(),
            organization_slug: " acme ".into(),
        }
    }

    #[test]
    fn a_blank_client_secret_keeps_the_stored_one() {
        // Blank on an update: the stored secret survives and the blank site
        // URL falls back to the default.
        let kept =
            super::connection_from_form(&infisical_form("cloud", ""), Some("uc_stored")).unwrap();
        assert_eq!(kept.client_secret, "uc_stored");
        assert_eq!(kept.site_url, "https://app.infisical.com");
        assert_eq!(kept.client_id, "cid", "fields are trimmed");
        assert_eq!(kept.organization_slug, "acme");

        // A submitted secret replaces it, trimmed.
        let replaced =
            super::connection_from_form(&infisical_form("cloud", "  uc_new  "), Some("uc_old"))
                .unwrap();
        assert_eq!(replaced.client_secret, "uc_new");

        // Blank with nothing stored — a brand-new id — is refused: a
        // connection cannot log in without a secret.
        assert!(super::connection_from_form(&infisical_form("cloud", ""), None).is_err());
        // Blank with a connection whose stored secret is empty too.
        assert!(super::connection_from_form(&infisical_form("cloud", ""), Some("")).is_err());
    }

    /// The card renders everything but the secret. Config dir redirected, the
    /// way every test that touches `config::load_config` isolates itself.
    #[tokio::test]
    // The std guard spans the test's awaits on purpose: it must cover the
    // whole WEBHOOKR_CONFIG_DIR set/unset window, and nothing on this thread
    // ever re-locks it, so the await points are safe.
    #[allow(clippy::await_holding_lock)]
    async fn a_connection_is_listed_without_its_client_secret() {
        let _config_dir = crate::util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct UnsetConfigDir;
        impl Drop for UnsetConfigDir {
            fn drop(&mut self) {
                std::env::remove_var("WEBHOOKR_CONFIG_DIR");
                std::env::remove_var("WEBHOOKR_CONFIG");
            }
        }
        let root = std::env::temp_dir().join(format!(
            "webhookr-web-settings-{}",
            crate::util::new_run_id()
        ));
        std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
        std::env::set_var("WEBHOOKR_CONFIG", root.join("config.json"));
        let _unset = UnsetConfigDir;

        let mut cfg = config::AppConfig::default();
        cfg.upsert_infisical_connection(config::InfisicalConnection {
            id: "cloud".into(),
            label: "Cloud".into(),
            site_url: "https://app.infisical.com".into(),
            client_id: "uc_client".into(),
            client_secret: "uc_secret_zqx77".into(),
            organization_slug: String::new(),
        });
        let mut project = config::ProjectConfig::new(
            "webshop".into(),
            "Webshop".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );
        project.infisical.connection_id = "cloud".into();
        cfg.projects.push(project);
        config::save_config(&cfg).unwrap();

        // The handler is what actually renders the page.
        let response = super::index(Default::default()).await.unwrap();
        let rendered = response.0;
        assert!(rendered.contains("uc_client"), "client id is shown");
        assert!(
            rendered.contains("webshop"),
            "the card names the projects using the connection"
        );
        assert!(
            !rendered.contains("uc_secret_zqx77"),
            "the client secret must never be rendered"
        );
        assert!(
            !rendered.contains("uc_secret"),
            "not even a masked prefix of it"
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Deleting a connection in use is refused with the projects listed and
    /// nothing removed; once the source is cleared the delete goes through.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn deleting_an_in_use_connection_is_refused() {
        use axum::http::StatusCode;

        let _config_dir = crate::util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct UnsetConfigDir;
        impl Drop for UnsetConfigDir {
            fn drop(&mut self) {
                std::env::remove_var("WEBHOOKR_CONFIG_DIR");
                std::env::remove_var("WEBHOOKR_CONFIG");
            }
        }
        let root =
            std::env::temp_dir().join(format!("webhookr-web-infdel-{}", crate::util::new_run_id()));
        std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
        std::env::set_var("WEBHOOKR_CONFIG", root.join("config.json"));
        let _unset = UnsetConfigDir;

        let mut app = config::AppConfig::default();
        app.upsert_infisical_connection(config::InfisicalConnection {
            id: "cloud".into(),
            label: String::new(),
            site_url: "https://app.infisical.com".into(),
            client_id: "cid".into(),
            client_secret: "uc_secret".into(),
            organization_slug: String::new(),
        });
        let mut project = config::ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );
        project.infisical.connection_id = "cloud".into();
        project.infisical.project_id = "ip".into();
        project.infisical.environment = "prod".into();
        app.projects.push(project);
        config::save_config(&app).unwrap();

        let response = super::infisical_delete(axum::extract::Path("cloud".to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.contains("still the Infisical source of site"),
            "the refusal names the project: {text}"
        );
        assert!(
            config::load_config()
                .unwrap()
                .infisical_connection("cloud")
                .is_some(),
            "the connection survives the refusal"
        );

        // Clear the project's source and the delete goes through.
        config::update_config(|cfg| {
            cfg.get_mut("site").unwrap().infisical = config::InfisicalSource::default();
            Ok(())
        })
        .unwrap();
        let response = super::infisical_delete(axum::extract::Path("cloud".to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert!(
            config::load_config()
                .unwrap()
                .infisical_connection("cloud")
                .is_none(),
            "an unused connection is removed"
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn save_sets_validates_and_clears_public_domain() {
        use axum::http::StatusCode;

        let _config_dir = crate::util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct UnsetConfigDir;
        impl Drop for UnsetConfigDir {
            fn drop(&mut self) {
                std::env::remove_var("WEBHOOKR_CONFIG_DIR");
                std::env::remove_var("WEBHOOKR_CONFIG");
            }
        }
        let root =
            std::env::temp_dir().join(format!("webhookr-web-domain-{}", crate::util::new_run_id()));
        std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
        std::env::set_var("WEBHOOKR_CONFIG", root.join("config.json"));
        let _unset = UnsetConfigDir;

        config::save_config(&config::AppConfig::default()).unwrap();

        let mut save_form = form(false, "", "", false);
        save_form.domain = " https://Hooks.Example.com/ ".into();
        let response = super::save(axum::Form(save_form)).await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            config::load_config().unwrap().domain.as_deref(),
            Some("hooks.example.com")
        );

        // An invalid domain returns 422 and preserves the stored domain.
        let mut bad_form = form(false, "", "", false);
        bad_form.domain = "hooks.example.com/bad-path".into();
        let response = super::save(axum::Form(bad_form)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            config::load_config().unwrap().domain.as_deref(),
            Some("hooks.example.com")
        );

        // A blank domain clears it back to None.
        let mut clear_form = form(false, "", "", false);
        clear_form.domain = "   ".into();
        let response = super::save(axum::Form(clear_form)).await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(config::load_config().unwrap().domain, None);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn cloudflare_settings_route_is_removed() {
        use axum::{body::Body, http::{Request, StatusCode}};
        use tower::ServiceExt;

        let app = crate::web::router(crate::web::AppState {
            require_access_header: false,
        });

        let get_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/settings/cloudflare")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::NOT_FOUND);

        let post_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/settings/cloudflare")
                    .header("sec-fetch-site", "same-origin")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn clear_cache_form_maps_checkboxes_to_options() {
        let empty = super::ClearCacheForm {
            build_cache: None,
            unused_docker: None,
            all_images: None,
            run_logs: None,
        };
        assert!(!super::clear_options_from_form(&empty).any_enabled());

        let default_checked = super::ClearCacheForm {
            build_cache: Some("1".into()),
            unused_docker: Some("1".into()),
            all_images: None,
            run_logs: Some("1".into()),
        };
        assert_eq!(
            super::clear_options_from_form(&default_checked),
            crate::cache::ClearOptions::default()
        );

        // Checking only all_images enables image pruning with all_images=true.
        let images_only = super::ClearCacheForm {
            build_cache: None,
            unused_docker: None,
            all_images: Some("1".into()),
            run_logs: None,
        };
        let opts = super::clear_options_from_form(&images_only);
        assert!(opts.unused_images);
        assert!(opts.all_images);
        assert!(!opts.build_cache);
        assert!(!opts.unused_containers);
        assert!(!opts.unused_networks);
        assert!(!opts.run_logs);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn settings_page_renders_cache_card_and_clears_run_logs_via_post() {
        use axum::{
            body::Body,
            http::{header, Request, StatusCode},
        };
        use tower::ServiceExt;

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
            "webhookr-web-cache-{}",
            crate::util::new_run_id()
        ));
        std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
        std::env::set_var("WEBHOOKR_CONFIG", root.join("config.json"));
        std::env::set_var("WEBHOOKR_STATE_DIR", root.join("state"));
        let _unset = UnsetDirs;

        config::save_config(&config::AppConfig::default()).unwrap();
        let runs_dir = crate::state::runs_log_dir();
        std::fs::create_dir_all(&runs_dir).unwrap();
        let orphan = runs_dir.join("orphan-run.log");
        std::fs::write(&orphan, "stale build output").unwrap();

        let rendered = super::index(Default::default()).await.unwrap().0;
        assert!(rendered.contains("Disk &amp; cache"), "{rendered}");
        assert!(rendered.contains("/settings/clear-cache"), "{rendered}");
        assert!(rendered.contains("/f/cache-usage"), "{rendered}");

        let app = crate::web::router(crate::web::AppState {
            require_access_header: false,
        });

        // Empty selection is refused with 422.
        let empty_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/settings/clear-cache")
                    .header("sec-fetch-site", "same-origin")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(""))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Selecting run_logs deletes the orphaned log and returns 200 with summary.
        let ok_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/settings/clear-cache")
                    .header("sec-fetch-site", "same-origin")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("run_logs=1"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(ok_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("Reclaimed"), "{text}");
        assert!(text.contains("Old webhookr run logs"), "{text}");
        assert!(!orphan.exists(), "orphaned log should be deleted");

        std::fs::remove_dir_all(&root).unwrap();
    }
}
