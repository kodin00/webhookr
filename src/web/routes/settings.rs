//! Server settings and Cloudflare Tunnel provisioning.

use anyhow::Result;
use axum::{
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    Form,
};
use maud::{html, Markup};
use serde::Deserialize;

use crate::cloudflare;
use crate::config;
use crate::update;
use crate::web::views;
use crate::web::WebError;

pub async fn index() -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    Ok(views::page(
        "Settings",
        settings_body(&cfg, None, None, None, None),
    ))
}

#[derive(Deserialize)]
pub struct SettingsForm {
    pub listen_addr: String,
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
        cfg.web = web;
        cfg.telegram = telegram;
        Ok(())
    });

    match outcome {
        Ok(()) => Ok(Redirect::to("/settings?saved=1").into_response()),
        Err(error) => {
            let cfg = config::load_config()?;
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    "Settings",
                    settings_body(&cfg, None, Some(&format!("{error:#}")), None, None),
                ),
            )
                .into_response())
        }
    }
}

fn settings_body(
    cfg: &config::AppConfig,
    notice: Option<&str>,
    error: Option<&str>,
    checked: Option<&Result<update::Build, String>>,
    tested: Option<&Result<String, String>>,
) -> Markup {
    html! {
        section class="page-head" { h1 { "Settings" } }
        @if let Some(notice) = notice { (views::alert("ok", notice)) }
        @if let Some(error) = error { (views::alert("error", error)) }

        form method="post" action="/settings" class="card form" {
            fieldset {
                legend { "Listeners" }
                label {
                    span { "Webhook listen address" }
                    input type="text" name="listen_addr" value=(cfg.listen_addr) required;
                    span class="hint" { "Where GitHub delivers webhooks. Restart required after a change." }
                }
                label {
                    span { "Admin UI listen address" }
                    input type="text" name="web_listen_addr" value=(cfg.web.listen_addr) required;
                    span class="hint" {
                        "Keep this on 127.0.0.1 unless you know otherwise: cloudflared connects \
                         from this same host, so loopback still works through the tunnel while \
                         keeping the port off the public interface."
                    }
                }
                label class="checkbox" {
                    input type="checkbox" name="require_access_header" value="1"
                          checked[cfg.web.require_access_header];
                    span {
                        strong { "Require a Cloudflare Access header" }
                        span class="hint" {
                            "Rejects requests without Cf-Access-Jwt-Assertion. A presence check \
                             only — it does not validate the token — so it is a safety net, not \
                             a replacement for an Access policy."
                        }
                    }
                }
            }
            fieldset {
                legend { "Telegram notifications" }
                label class="checkbox" {
                    input type="checkbox" name="telegram_enabled" value="1"
                          checked[cfg.telegram.enabled];
                    span {
                        strong { "Notify a Telegram chat about deploys" }
                        span class="hint" {
                            "One bot and one chat for every project. Messages are posted \
                             when a run starts and when it ends; a failed run quotes the \
                             tail of its log."
                        }
                    }
                }
                label {
                    span { "Chat id" }
                    input type="text" name="telegram_chat_id" value=(cfg.telegram.chat_id)
                          placeholder="-1001234567890";
                    span class="hint" {
                        "Group chats have negative ids. Add the bot to the group, send any \
                         message, then read the id from \
                         api.telegram.org/bot&lt;token&gt;/getUpdates. @channelname also works."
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
                    label class="checkbox" {
                        input type="checkbox" name="telegram_clear_bot_token" value="1";
                        span { "Remove the stored bot token" }
                    }
                }
                @if let Some(problem) = cfg.telegram.problem() {
                    span class="warn-inline" { (problem) }
                }
                p {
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
                @match tested {
                    Some(Ok(msg)) => { (views::alert("ok", msg)) }
                    Some(Err(err)) => { (views::alert("error", err)) }
                    None => {}
                }
            }
            div class="form-actions" {
                button type="submit" class="button primary" { "Save settings" }
            }
        }
        // The test button's target. Sibling of the settings form, like the
        // version-check form below, because nested forms are dropped by the
        // HTML parser — see the button inside the Telegram fieldset.
        form id="telegram-test" method="post" action="/settings/telegram-test" {}

        section class="card" {
            h2 { "Cloudflare Tunnel" }
            @match &cfg.cloudflare {
                Some(tunnel) => {
                    (views::code_field("Webhook hostname", &tunnel.hostname))
                    @match &tunnel.admin_hostname {
                        Some(host) => (views::code_field("Admin hostname", host)),
                        None => p class="muted" { "No admin hostname routed yet." }
                    }
                    (views::code_field("Tunnel", &tunnel.tunnel_name))
                }
                None => p class="muted" { "Not configured." }
            }
            p { a class="button" href="/settings/cloudflare" { "Configure tunnel" } }
        }

        section class="card" {
            h2 { "GitHub accounts" }
            p class="hint" {
                "Access tokens stored once here and referenced by projects, so a \
                 single PAT is not pasted into every project."
            }
            @for key in &cfg.github_keys {
                div class="key-entry" {
                    (views::field("Label", &key.label))
                    (views::field("Host", &key.host))
                    // The token itself is never echoed back — presence only.
                    (views::field("Token", "stored — leave blank to keep it"))
                    div class="actions" {
                        button type="button" class="button small"
                               hx-post=(format!("/settings/github-keys/{}/test", key.id))
                               hx-target=(format!("#test-{}", key.id)) { "Test" }
                        span id=(format!("test-{}", key.id)) {}
                        form method="post"
                             action=(format!("/settings/github-keys/{}/delete", key.id)) {
                            button type="submit" class="button small danger"
                                   hx-confirm="Delete this GitHub account?" { "Delete" }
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

        (infisical_card(cfg))

        (version_card(checked))

        section class="card" {
            h2 { "Paths" }
            (views::code_field("Config", &config::config_path().display().to_string()))
            (views::code_field("State", &config::state_dir().display().to_string()))
            (views::code_field("Logs", &config::log_dir().display().to_string()))
        }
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
                div class="key-entry" {
                    (views::field(
                        "Label",
                        if conn.label.trim().is_empty() { "—" } else { conn.label.as_str() },
                    ))
                    (views::field("Id", &conn.id))
                    (views::code_field("Site", &conn.site_url))
                    (views::code_field("Client id", &conn.client_id))
                    @if !conn.organization_slug.trim().is_empty() {
                        (views::field("Organization", &conn.organization_slug))
                    }
                    (views::field("Used by", &used_by_projects(cfg, &conn.id)))
                    p {
                        button type="button" class="button"
                               hx-post=(format!("/settings/infisical/{}/test", conn.id))
                               hx-target=(format!("#infisical-test-{}", conn.id)) {
                            "Test"
                        }
                        span id=(format!("infisical-test-{}", conn.id)) {}
                        form method="post"
                             action=(format!("/settings/infisical/{}/delete", conn.id)) {
                            button type="submit" class="button"
                                   hx-confirm="Delete this Infisical connection?" {
                                "Delete"
                            }
                        }
                    }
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
        Ok(()) => Ok(Redirect::to("/settings").into_response()),
        Err(error) => {
            let cfg = config::load_config()?;
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    "Settings",
                    settings_body(&cfg, None, Some(&format!("{error:#}")), None, None),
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
        Ok(()) => Ok(Redirect::to("/settings").into_response()),
        Err(error) => {
            let cfg = config::load_config()?;
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    "Settings",
                    settings_body(&cfg, None, Some(&format!("{error:#}")), None, None),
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

// ----- version & updates -------------------------------------------------

/// Running build, published build, and the button between them.
///
/// `checked` is the result of an on-demand comparison — the page does not check
/// on every load, because that would put a network call in front of a settings
/// page that has to work when GitHub does not.
fn version_card(checked: Option<&Result<update::Build, String>>) -> Markup {
    let current = update::Build::current();
    html! {
        section id="version" class="card" {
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
                                   hx-confirm="Replace the binary and restart the daemon?" {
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
        "Settings",
        settings_body(&cfg, None, None, Some(&checked), None),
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
        "Settings",
        settings_body(&cfg, None, None, None, Some(&tested)),
    ))
}

pub async fn self_update() -> Result<Response, WebError> {
    let cfg = config::load_config()?;
    match update::install().await {
        Ok(update::Outcome::UpToDate(build)) => {
            let notice = format!("Already running the published build: {}", build.label());
            Ok(views::page(
                "Settings",
                settings_body(&cfg, Some(&notice), None, None, None),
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
                "Settings",
                settings_body(&cfg, Some(&notice), None, None, None),
            )
            .into_response())
        }
        Err(error) => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            views::page(
                "Settings",
                settings_body(&cfg, None, Some(&format!("{error:#}")), None, None),
            ),
        )
            .into_response()),
    }
}

// ----- Cloudflare --------------------------------------------------------

#[derive(Deserialize)]
pub struct CloudflareForm {
    pub api_token: String,
    pub hostname: String,
    #[serde(default)]
    pub admin_hostname: String,
}

pub async fn cloudflare_form() -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    Ok(views::page(
        "Cloudflare Tunnel",
        cloudflare_body(&cfg, None),
    ))
}

pub async fn cloudflare_save(Form(form): Form<CloudflareForm>) -> Result<Response, WebError> {
    let cfg = config::load_config()?;
    let token = form.api_token.trim().to_string();
    let hostname = form.hostname.trim().to_string();
    let admin = form.admin_hostname.trim().to_string();
    let hostname_opt = (!hostname.is_empty()).then(|| hostname.clone());
    let admin_opt = (!admin.is_empty()).then(|| admin.clone());

    if token.is_empty() {
        return Ok(render_cloudflare_error(&cfg, "An API token is required."));
    }
    if hostname_opt.is_none() && admin_opt.is_none() {
        return Ok(render_cloudflare_error(
            &cfg,
            "Enter at least one hostname. Using only the admin hostname serves \
             the dashboard and webhooks from that single host.",
        ));
    }

    // `cloudflare::provision` uses the blocking reqwest client and makes
    // several 30s-timeout calls. Running it inline would pin a runtime worker
    // for minutes, stalling the webhook listener sharing this process.
    let probe = cfg.clone();
    let provisioned = tokio::task::spawn_blocking(move || {
        cloudflare::provision(
            &token,
            hostname_opt.as_deref(),
            admin_opt.as_deref(),
            &probe,
        )
    })
    .await
    .map_err(|error| WebError::new(StatusCode::INTERNAL_SERVER_ERROR, error.into()))?;

    match provisioned {
        Ok(provisioned) => {
            // Re-read under the lock so we don't clobber a concurrent edit.
            config::update_config(|cfg| {
                cfg.web.hostname = provisioned.config.admin_hostname.clone();
                cloudflare::apply(provisioned, cfg)
            })?;
            Ok(Redirect::to("/settings").into_response())
        }
        Err(error) => Ok(render_cloudflare_error(&cfg, &format!("{error:#}"))),
    }
}

fn render_cloudflare_error(cfg: &config::AppConfig, message: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        views::page("Cloudflare Tunnel", cloudflare_body(cfg, Some(message))),
    )
        .into_response()
}

fn cloudflare_body(cfg: &config::AppConfig, error: Option<&str>) -> Markup {
    let hostname = cfg
        .cloudflare
        .as_ref()
        .map(|c| c.hostname.clone())
        .unwrap_or_default();
    let admin_hostname = cfg
        .cloudflare
        .as_ref()
        .and_then(|c| c.admin_hostname.clone())
        .or_else(|| cfg.web.hostname.clone())
        .unwrap_or_default();

    html! {
        section class="page-head" { h1 { "Cloudflare Tunnel" } }
        @if let Some(error) = error { (views::alert("error", error)) }

        section class="card" {
            p {
                "Publishes this server at real HTTPS hostnames without opening a port. \
                 The API token is used once and never stored — only the narrower runtime \
                 tunnel token is saved."
            }
            p class="hint" {
                "The token needs Zone Read, DNS Write, and Cloudflare Tunnel Write for the \
                 target account and zone."
            }
        }

        form method="post" action="/settings/cloudflare" class="card form" {
            fieldset {
                legend { "Hostnames" }
                label {
                    span { "Webhook hostname" }
                    input type="text" name="hostname" value=(hostname) required
                          placeholder="hooks.example.com";
                    span class="hint" { "Where GitHub sends webhooks." }
                }
                label {
                    span { "Admin hostname" span class="optional" { "optional" } }
                    input type="text" name="admin_hostname" value=(admin_hostname)
                          placeholder="deploy.example.com";
                    span class="hint" {
                        "Separate hostname for this UI. It must be separate: putting Access on \
                         the webhook hostname would break GitHub, which cannot log in."
                    }
                }
                label {
                    span { "API token" }
                    input type="password" name="api_token" required autocomplete="off"
                          placeholder="scoped Cloudflare API token";
                }
            }
            div class="form-actions" {
                button type="submit" class="button primary" { "Provision tunnel" }
                a class="button" href="/settings" { "Cancel" }
            }
        }

        section class="card warn-card" {
            h2 { "Before you expose the admin hostname" }
            p {
                "This UI has no login of its own. Anyone who can reach it can set a project's \
                 deploy command and run it. Add a Cloudflare Access policy on the admin \
                 hostname before using it."
            }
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
                "Settings",
                settings_body(
                    &cfg,
                    None,
                    Some("A GitHub access token is required."),
                    None,
                    None,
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
        Ok(()) => Ok(Redirect::to("/settings").into_response()),
        Err(error) => {
            let cfg = config::load_config()?;
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                views::page(
                    "Settings",
                    settings_body(&cfg, None, Some(&format!("{error:#}")), None, None),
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
    Ok(Redirect::to("/settings").into_response())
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
        let response = super::index().await.unwrap();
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
}
