//! Subdomains served through the Cloudflare Tunnel.

use anyhow::{bail, Context, Result};
use axum::{
    extract::Query,
    http::{StatusCode, Uri},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use maud::{html, Markup};
use serde::Deserialize;

use crate::cloudflare;
use crate::config::{self, AppConfig, Route, TunnelConfig};
use crate::web::auth;
use crate::web::views;
use crate::web::WebError;

#[derive(Default, Deserialize)]
pub struct DomainsQuery {
    pub added: Option<String>,
    pub removed: Option<String>,
}

pub async fn index(Query(query): Query<DomainsQuery>) -> Result<Markup, WebError> {
    let cfg = config::load_config()?;
    let has = |hostname: &str| {
        cfg.cloudflare_tunnel
            .as_ref()
            .is_some_and(|t| t.routes.iter().any(|r| r.hostname == hostname))
    };
    // Checked against what is stored: a link with a made-up query must not be
    // able to make this page claim something.
    let notice = if let Some(host) = query.added.filter(|host| has(host)) {
        Some(format!("{host} is set up. It can take a minute to work."))
    } else {
        query.removed.map(|_| "Domain removed.".to_string())
    };
    Ok(page(&cfg, &RouteForm::default(), notice.as_deref(), None))
}

/// Why adding a domain did not work.
struct AddError {
    message: String,
    /// The name already has a DNS record webhookr did not create, so the form
    /// offers to replace it.
    taken: bool,
}

fn page(
    cfg: &AppConfig,
    form: &RouteForm,
    notice: Option<&str>,
    error: Option<&AddError>,
) -> Markup {
    let body = html! {
        section class="page-head" { h1 { "Domains" } }
        @if let Some(notice) = notice { (views::alert("ok", notice)) }
        @if let Some(tunnel) = &cfg.cloudflare_tunnel {
            @if let Some(error) = error { (views::alert("error", &error.message)) }
            (routes_card(cfg, tunnel))
            (add_card(cfg, tunnel, form, error.is_some_and(|e| e.taken)))
            section class="card" {
                h2 { "Cloudflare Tunnel" }
                (views::field("Zone", &tunnel.zone_name))
                (views::code_field("Tunnel", &tunnel.tunnel_name))
                // Asks Docker about the connector, so it must not hold up the page.
                div id="tunnel-status" hx-get="/f/tunnel" hx-trigger="load" {
                    p class="muted small" { "Checking the tunnel…" }
                }
            }
            (dynamic_dns_card(tunnel))
        } @else {
            section class="card empty" {
                h2 { "Not connected to Cloudflare" }
                p {
                    "Connect a Cloudflare Tunnel to give your projects subdomains. No ports \
                     need to be open on this server for it."
                }
                p { "Run this on the server and follow the steps:" }
                p { code class="mono selectable" { "webhookr init" } }
            }
        }
    };
    views::page(views::Nav::Domains, "Domains", body)
}

fn routes_card(cfg: &AppConfig, tunnel: &TunnelConfig) -> Markup {
    html! {
        section class="card flush" {
            @if tunnel.routes.is_empty() {
                p class="muted pad" { "No domains yet. Add the first one below." }
            } @else {
                ul class="route-list" {
                    @for route in &tunnel.routes {
                        li {
                            div class="route-main" {
                                a href={ "https://" (route.hostname) } target="_blank" rel="noreferrer" { (route.hostname) }
                                span class="meta" {
                                    span class="mono" { (route.service) }
                                    (purpose(cfg, route))
                                }
                            }
                            form method="post" action="/domains/remove"
                                 data-confirm=(removal_question(cfg, route)) {
                                input type="hidden" name="hostname" value=(route.hostname);
                                button type="submit" class="button small danger"
                                       aria-label={ "Remove " (route.hostname) } { "Remove" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Whether a route is where webhooks arrive.
fn is_webhook_route(cfg: &AppConfig, route: &Route) -> bool {
    cfg.domain
        .as_deref()
        .and_then(config::domain_base_url)
        .is_some_and(|base| base == format!("https://{}", route.hostname))
}

/// What a route is for: a project, or webhookr itself.
fn purpose(cfg: &AppConfig, route: &Route) -> Markup {
    html! {
        @if auth::reaches_admin(cfg, route) {
            span { "This admin UI" }
        } @else if is_webhook_route(cfg, route) {
            span { "Webhooks" }
        } @else if let Some(project) = cfg.get(&route.project_id) {
            a href={ "/projects/" (project.id) } { (project.name) }
        }
    }
}

fn removal_question(cfg: &AppConfig, route: &Route) -> String {
    let consequence = if auth::reaches_admin(cfg, route) {
        "This admin UI will no longer be reachable there; you will need an SSH tunnel to open it."
    } else if is_webhook_route(cfg, route) {
        "Webhooks sent to it, including the ones GitHub is set up with, will stop arriving."
    } else {
        "It stops working right away, and its DNS record is deleted."
    };
    format!("Remove {}? {consequence}", route.hostname)
}

fn add_card(cfg: &AppConfig, tunnel: &TunnelConfig, form: &RouteForm, taken: bool) -> Markup {
    let projects: Vec<(&str, &str)> = std::iter::once(("", "None"))
        .chain(
            cfg.projects
                .iter()
                .map(|p| (p.id.as_str(), p.name.as_str())),
        )
        .collect();
    html! {
        section class="card" {
            h2 { "Add a domain" }
            form method="post" action="/domains" class="form" {
                label {
                    span { "Subdomain" }
                    span class="input-row" {
                        input type="text" name="subdomain" class="mono" required value=(form.subdomain)
                              placeholder="app" autocapitalize="none" autocomplete="off" spellcheck="false";
                        span class="suffix mono" { "." (tunnel.zone_name) }
                    }
                }
                label {
                    span { "Port or address" }
                    input type="text" name="target" class="mono" required value=(form.target)
                          placeholder="3000" autocapitalize="none" autocomplete="off" spellcheck="false";
                    span class="hint" {
                        "The port your app publishes on this server, or an address like \
                         http://localhost:3000. The app itself does not need HTTPS."
                    }
                }
                @if !cfg.projects.is_empty() {
                    div class="form-field" {
                        span class="form-label" { "Project" span class="optional" { "optional" } }
                        (views::dropdown("project_id", &form.project_id, &projects))
                        span class="hint" { "Only a label, so you can see what a domain belongs to." }
                    }
                }
                @if taken {
                    (views::checkbox(
                        "takeover",
                        false,
                        "Replace the existing DNS record",
                        Some(
                            "Whatever uses this name now stops working. Check the record in the \
                             Cloudflare dashboard first if you are not sure what it is for.",
                        ),
                    ))
                }
                div class="form-actions" {
                    button type="submit" class="button primary" { "Add domain" }
                }
            }
        }
    }
}

fn dynamic_dns_card(tunnel: &TunnelConfig) -> Markup {
    html! {
        @if !tunnel.direct_records.is_empty() {
            section class="card" {
                h2 { "Direct DNS records" }
                p class="hint" {
                    "These names point straight at this server instead of going through the \
                     tunnel. The image registry needs that, because Cloudflare limits uploads."
                }
                @for record in &tunnel.direct_records {
                    div class="field" {
                        code class="field-value mono" { (record.hostname) }
                        span class="muted" {
                            @if record.dynamic { "Follows this server's IP address" } @else { "Fixed address" }
                        }
                    }
                }
            }
        }
    }
}

/// Fragment: connector and dynamic DNS state.
pub async fn status_fragment() -> Result<Markup, WebError> {
    let status = tokio::task::spawn_blocking(cloudflare::status).await?;
    let has_dynamic = config::load_config()?
        .cloudflare_tunnel
        .is_some_and(|t| t.direct_records.iter().any(|r| r.dynamic));
    Ok(html! {
        div class="field" {
            span class="field-label" { "Connector" }
            span class="field-value" {
                @if status.connector_running {
                    span class="badge badge-ok" { "running" }
                } @else {
                    span class="badge badge-fail" { "not running" }
                    span class="hint" {
                        "No domain works until it runs. On the server, "
                        code class="mono" { "webhookr cloudflare status" } " says more."
                    }
                }
            }
        }
        @if !status.token_stored {
            p class="warn-inline" {
                "The Cloudflare token is missing, so domains cannot be changed. Run "
                code class="mono" { "webhookr init" } " to enter it again."
            }
        }
        @if has_dynamic {
            (views::code_field(
                "Dynamic DNS",
                status.ddns_ip.as_deref().unwrap_or("not checked yet"),
            ))
        }
        @if let Some(error) = &status.last_error {
            (views::alert("error", error))
        }
    })
}

// ----- changes -----------------------------------------------------------

#[derive(Default, Deserialize)]
pub struct RouteForm {
    #[serde(default)]
    pub subdomain: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub project_id: String,
    pub takeover: Option<String>,
}

impl RouteForm {
    fn route(&self, cfg: &AppConfig, tunnel: &TunnelConfig) -> Result<Route> {
        let route = Route {
            hostname: hostname_in_zone(&self.subdomain, &tunnel.zone_name)?,
            service: parse_service(&self.target)?,
            project_id: self.project_id.trim().to_string(),
        };
        if !route.project_id.is_empty() && cfg.get(&route.project_id).is_none() {
            bail!("that project no longer exists");
        }
        // Also refused by `cloudflare::add_route`; checked here to say where
        // to fix it.
        if cfg.web.password_hash.is_empty() && auth::reaches_admin(cfg, &route) {
            bail!("that is this admin UI. Set a password under Settings → Login before giving it a domain");
        }
        Ok(route)
    }
}

/// Turn what was typed as a subdomain into a full name inside the zone. The
/// full name is accepted too, and `@` is the zone itself.
pub(crate) fn hostname_in_zone(input: &str, zone: &str) -> Result<String> {
    let input = input.trim().trim_end_matches('.').to_ascii_lowercase();
    let zone = zone.to_ascii_lowercase();
    if input == "@" || input == zone {
        return Ok(zone);
    }
    let name = input
        .strip_suffix(&zone)
        .and_then(|rest| rest.strip_suffix('.'))
        .unwrap_or(&input);
    if name.is_empty() {
        bail!("enter a subdomain");
    }
    let valid = |label: &str| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    if !name.split('.').all(valid) {
        bail!("'{name}' is not a valid subdomain: use letters, digits and '-'");
    }
    let hostname = format!("{name}.{zone}");
    if hostname.len() > 253 {
        bail!("that name is too long");
    }
    Ok(hostname)
}

/// A port, `host:port` or `http(s)://host[:port]`, as the tunnel wants it.
fn parse_service(input: &str) -> Result<String> {
    let input = input.trim().trim_end_matches('/');
    if input.bytes().all(|b| b.is_ascii_digit()) {
        return match input.parse::<u16>() {
            Ok(port) if port > 0 => Ok(format!("http://localhost:{port}")),
            _ => bail!("enter the port your app listens on (1-65535), or its address"),
        };
    }
    let with_scheme = if input.contains("://") {
        input.to_string()
    } else {
        format!("http://{input}")
    };
    let uri: Uri = with_scheme
        .parse()
        .ok()
        .with_context(|| format!("'{input}' is not an address like http://localhost:3000"))?;
    let scheme = uri.scheme_str().unwrap_or("");
    if scheme != "http" && scheme != "https" {
        bail!("the address must start with http:// or https://");
    }
    let authority = uri.authority().context("the address has no host")?;
    if authority.as_str().contains('@') {
        bail!("the address may not contain a username or password");
    }
    if uri
        .path_and_query()
        .is_some_and(|path| path.as_str() != "/")
    {
        bail!("the address may not contain a path");
    }
    // `:0` and `:99999` parse as an authority without a usable port.
    let has_port = authority.as_str().len() > authority.host().len();
    if has_port && authority.port_u16().is_none_or(|port| port == 0) {
        bail!("enter a port between 1 and 65535");
    }
    Ok(format!("{scheme}://{authority}"))
}

pub async fn add(Form(form): Form<RouteForm>) -> Result<Response, WebError> {
    let cfg = config::load_config()?;
    let Some(tunnel) = &cfg.cloudflare_tunnel else {
        return Ok(Redirect::to("/domains").into_response());
    };
    let takeover = form.takeover.is_some();
    let outcome = match form.route(&cfg, tunnel) {
        Ok(route) if tunnel.routes.iter().any(|r| r.hostname == route.hostname) => Err(AddError {
            message: format!(
                "{} is already in use here. Remove it first to point it somewhere else.",
                route.hostname
            ),
            taken: false,
        }),
        Ok(route) => {
            let hostname = route.hostname.clone();
            tokio::task::spawn_blocking(move || cloudflare::add_route(route, takeover))
                .await?
                .map(|()| hostname)
                .map_err(|error| describe(&error, takeover))
        }
        Err(error) => Err(AddError {
            message: format!("{error:#}"),
            taken: false,
        }),
    };
    match outcome {
        Ok(hostname) => Ok(Redirect::to(&format!("/domains?added={hostname}")).into_response()),
        Err(error) => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            page(&cfg, &form, None, Some(&error)),
        )
            .into_response()),
    }
}

/// Word a failure from Cloudflare, spotting the one that has a way forward on
/// this page: a DNS record somebody else created.
///
/// `add_route` has no error type for it, so this goes by its wording. A miss
/// costs the takeover checkbox, never an unwanted takeover.
fn describe(error: &anyhow::Error, takeover: bool) -> AddError {
    let message = format!("{error:#}");
    let lower = message.to_lowercase();
    let taken = !takeover
        && lower.contains("record")
        && ["exist", "already", "force", "not created by", "managed by"]
            .iter()
            .any(|word| lower.contains(word));
    AddError {
        message: if taken {
            format!(
                "{message}. To use the name anyway, tick “Replace the existing DNS record” below."
            )
        } else {
            message
        },
        taken,
    }
}

#[derive(Deserialize)]
pub struct RemoveForm {
    pub hostname: String,
}

pub async fn remove(Form(form): Form<RemoveForm>) -> Result<Response, WebError> {
    let result =
        tokio::task::spawn_blocking(move || cloudflare::remove_route(form.hostname.trim())).await?;
    match result {
        Ok(()) => Ok(Redirect::to("/domains?removed=1").into_response()),
        Err(error) => {
            let error = AddError {
                message: format!("{error:#}"),
                taken: false,
            };
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                page(
                    &config::load_config()?,
                    &RouteForm::default(),
                    None,
                    Some(&error),
                ),
            )
                .into_response())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subdomains_become_names_inside_the_zone() {
        for (input, expected) in [
            ("app", "app.example.com"),
            (" App. ", "app.example.com"),
            ("app.example.com", "app.example.com"),
            ("a.b", "a.b.example.com"),
            ("@", "example.com"),
            // Not a suffix at a label boundary, so a subdomain like any other.
            ("notexample", "notexample.example.com"),
        ] {
            assert_eq!(hostname_in_zone(input, "example.com").unwrap(), expected);
        }
        for bad in ["", ".", "-a", "a-", "a b", "a_b", "a..b", "a/b", "*", "é"] {
            assert!(hostname_in_zone(bad, "example.com").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_target_is_a_port_or_an_origin() {
        for (input, expected) in [
            ("3000", "http://localhost:3000"),
            ("localhost:3000", "http://localhost:3000"),
            ("http://localhost:3000/", "http://localhost:3000"),
            ("https://10.0.0.2", "https://10.0.0.2"),
            ("http://[::1]:80", "http://[::1]:80"),
        ] {
            assert_eq!(parse_service(input).unwrap(), expected, "{input}");
        }
        for bad in [
            "",
            "0",
            "70000",
            "localhost:0",
            "localhost:70000",
            "ftp://localhost",
            "http://localhost:3000/path",
            "http://user:pw@localhost:3000",
            "unix:/run/app.sock",
        ] {
            assert!(parse_service(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_a_foreign_dns_record_offers_a_takeover() {
        let conflict = anyhow::anyhow!("app.example.com already has a DNS record (A 192.0.2.1)");
        assert!(describe(&conflict, false).taken);
        assert!(!describe(&conflict, true).taken, "it was already allowed");
        assert!(!describe(&anyhow::anyhow!("Cloudflare is unreachable"), false).taken);
    }
}
