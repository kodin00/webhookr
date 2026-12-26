//! The self-hosted image registry.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use maud::{html, Markup};

use crate::config::{self, AppConfig};
use crate::registry::{self, Credentials};
use crate::web::views;
use crate::web::WebError;

pub async fn index() -> Result<Markup, WebError> {
    Ok(page(&config::load_config()?, html! {}))
}

fn page(cfg: &AppConfig, top: Markup) -> Markup {
    let body = html! {
        section class="page-head" { h1 { "Registry" } }
        (top)
        @if let Some(registry) = &cfg.registry {
            section class="card" {
                h2 { "Image registry" }
                div class="field" {
                    span class="field-label" { "Address" }
                    span class="field-value copy-row" {
                        code class="mono" { (registry.address()) }
                        (views::copy_button(&registry.address()))
                    }
                }
                // Asks Docker and reads the certificate, so it loads after the page.
                div id="registry-status" hx-get="/f/registry" hx-trigger="load" {
                    p class="muted small" { "Checking the registry…" }
                }
            }
            section class="card" {
                h2 { "Push password" }
                p class="hint" {
                    "GitHub Actions signs in with this to push images. It is shown once, when it \
                     is created; only a hash is kept. If you lost it, make a new one and update \
                     the secret in your repositories."
                }
                form method="post" action="/registry/rotate" {
                    button type="submit" class="button danger"
                           data-confirm="Make a new push password? The current one stops working immediately, so workflows fail until you update their secret." {
                        "New password"
                    }
                }
            }
            section class="card" {
                h2 { "Deploy when an image is pushed" }
                p class="hint" {
                    "Each project has a page with the workflow file for it, and where you choose \
                     which images deploy it."
                }
                @if cfg.projects.is_empty() {
                    p { a class="button" href="/projects/new" { "Add a project" } }
                } @else {
                    ul class="link-list" {
                        @for project in &cfg.projects {
                            li {
                                a href={ "/projects/" (project.id) "/workflow" } { (project.name) }
                                span class="muted small" {
                                    @if project.image_triggers.is_empty() {
                                        "no images"
                                    } @else {
                                        (project.image_triggers.join(", "))
                                    }
                                }
                            }
                        }
                    }
                }
            }
        } @else {
            section class="card empty" {
                h2 { "No registry installed" }
                p {
                    "webhookr can run an image registry on this server, so GitHub Actions builds \
                     your images and this server only has to pull them."
                }
                p { "Run this on the server and choose the registry step:" }
                p { code class="mono selectable" { "webhookr init" } }
                @if cfg.cloudflare_tunnel.is_none() {
                    p class="muted" { "It needs a domain on Cloudflare, which the same command connects." }
                }
            }
        }
    };
    views::page(views::Nav::Registry, "Registry", body)
}

/// Fragment: whether it runs, and how long its certificate lasts.
pub async fn status_fragment() -> Result<Markup, WebError> {
    let status = tokio::task::spawn_blocking(registry::status).await?;
    Ok(html! {
        div class="field" {
            span class="field-label" { "State" }
            span class="field-value" {
                @if status.running {
                    span class="badge badge-ok" { "running" }
                } @else {
                    span class="badge badge-fail" { "not running" }
                    span class="hint" {
                        "Images cannot be pushed or pulled. On the server, "
                        code class="mono" { "webhookr registry status" } " says more."
                    }
                }
            }
        }
        div class="field" {
            span class="field-label" { "Certificate" }
            span class="field-value" {
                @match status.cert_expires.as_deref() {
                    Some(expires) => { (expiry(expires, chrono::Utc::now())) }
                    None => { "unknown" }
                }
            }
        }
        @if let Some(error) = &status.last_error {
            (views::alert("error", error))
        }
    })
}

/// When the certificate runs out. It renews itself long before, so one that is
/// close means renewal is failing.
fn expiry(expires: &str, now: chrono::DateTime<chrono::Utc>) -> Markup {
    let Ok(at) = chrono::DateTime::parse_from_rfc3339(expires) else {
        return html! { (expires) };
    };
    let days = at.to_utc().signed_duration_since(now).num_days();
    html! {
        @if at.to_utc() <= now {
            span class="error" { "expired" }
        } @else if days < 14 {
            span class="warn-inline" { "expires in " (days) " days; renewal should have happened by now" }
        } @else {
            "valid for " (days) " more days"
        }
        " "
        time class="muted small" datetime=(expires) { (views::jakarta_time(expires)) }
    }
}

/// Replace the push password and show the new one. This response is the only
/// place it ever appears, hence no redirect.
pub async fn rotate() -> Result<Response, WebError> {
    if config::load_config()?.registry.is_none() {
        return Err(WebError::not_found("registry"));
    }
    let rotated = tokio::task::spawn_blocking(registry::rotate_ci_password).await?;
    let cfg = config::load_config()?;
    Ok(match rotated {
        Ok(credentials) => page(&cfg, credentials_card(&credentials)).into_response(),
        Err(error) => (
            StatusCode::BAD_GATEWAY,
            page(&cfg, views::alert("error", &format!("{error:#}"))),
        )
            .into_response(),
    })
}

/// Push credentials, for the one time they are shown.
pub(crate) fn credentials_card(credentials: &Credentials) -> Markup {
    html! {
        section class="card once" {
            h2 { "Save these now" }
            p { "The password is not stored and cannot be shown again." }
            div class="field" {
                span class="field-label" { "Username" }
                span class="field-value copy-row" {
                    code class="mono selectable" { (credentials.username) }
                    (views::copy_button(&credentials.username))
                }
            }
            div class="field" {
                span class="field-label" { "Password" }
                span class="field-value copy-row" {
                    code class="mono selectable" { (credentials.password) }
                    (views::copy_button(&credentials.password))
                }
            }
            p class="hint" {
                "In GitHub, add them under Settings → Secrets and variables → Actions as "
                code class="mono" { "REGISTRY_USERNAME" } " and "
                code class="mono" { "REGISTRY_PASSWORD" } "."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_certificate_close_to_expiry_stands_out() {
        let now = "2026-12-26T00:00:00Z".parse().unwrap();
        assert!(expiry("2027-03-01T00:00:00Z", now)
            .0
            .contains("valid for 65 more days"));
        assert!(expiry("2026-12-30T00:00:00Z", now)
            .0
            .contains("expires in 4 days"));
        assert!(expiry("2026-12-25T00:00:00Z", now).0.contains("expired"));
        assert!(expiry("soon", now).0.contains("soon"));
    }
}
