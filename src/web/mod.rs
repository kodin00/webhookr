//! Browser admin UI.
//!
//! Server-rendered HTML with [htmx](https://htmx.org) for the interactive bits,
//! served on its own port from the same process as the webhook listener. It is
//! disabled unless explicitly switched on. With `web.password_hash` set it has
//! a login of its own ([`auth`]); without one it is expected to sit behind a
//! reverse proxy with authentication.
//!
//! Handlers deliberately read and write `config.json` per request (via
//! [`crate::config::update_config`]) rather than holding an in-memory copy, so
//! the CLI, the TUI and this UI never disagree about the current state.
//!
//! Page markup lives beside its handler in `routes::*`; [`views`] holds only
//! the shared layout and the components used by more than one page.

mod assets;
pub mod auth;
mod error;
mod forms;
mod routes;
pub mod setup;
mod views;

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{
    extract::Request,
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
    Extension, Router,
};

pub use error::WebError;

/// Content-Security-Policy for every HTML response.
///
/// `script-src 'self'` forbids inline script, which is why nothing in this UI
/// uses htmx's `hx-on:*` attributes — they evaluate inline JavaScript. Every
/// interaction here is expressible with `hx-get`/`hx-post`/`hx-target`/
/// `hx-swap`/`hx-trigger` plus out-of-band swaps, or by a listener in `ui.js`.
///
/// `connect-src 'self'` is load-bearing: htmx issues its swaps over XHR, and
/// `default-src 'none'` would otherwise block every one of them. That failure
/// is invisible to `curl`, which does not enforce CSP — it only shows up in a
/// real browser, where the entire UI silently stops updating.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                   connect-src 'self'; img-src 'self' data:; form-action 'self'; \
                   base-uri 'none'; frame-ancestors 'none'";

/// Whether an unauthenticated Access header check is required, captured once at
/// startup so handlers don't re-read config just to answer it.
#[derive(Clone)]
pub struct AppState {
    pub require_access_header: bool,
}

/// Build the admin router.
pub fn router(state: AppState) -> Router {
    let require_access = state.require_access_header;

    // The admin surface is gated; the webhook surface is not, and must not be.
    // GitHub sends no `Sec-Fetch-Site` header and cannot complete an
    // interactive login, so putting either guard in front of `/webhook` would
    // reject every real delivery. Those routes carry their own HMAC/token check.
    //
    // Within the admin surface everything needs a session, including the 404,
    // so a route added to `routes` cannot be forgotten. The exceptions are the
    // sign-in page and the assets it loads, which are public in the repository.
    let admin = Router::new()
        .merge(routes::pages())
        .merge(routes::fragments())
        .route("/logout", post(auth::logout))
        .fallback(routes::not_found)
        .layer(middleware::from_fn(auth::require_session))
        .route("/login", get(auth::login_form).post(auth::login))
        .route("/static/{file}", get(assets::asset))
        .layer(Extension(Arc::new(auth::Auth::default())))
        .layer(middleware::from_fn(same_origin_only))
        .layer(middleware::from_fn(move |req, next| {
            access_header_gate(require_access, req, next)
        }));

    Router::new()
        .merge(admin)
        .merge(crate::server::webhook_router())
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

/// Bind and serve the admin UI. Returns only on error or shutdown.
pub async fn serve(addr: &str, state: AppState) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind admin UI on {addr}"))?;
    // The peer address is what sign-in attempts are counted by.
    let service = router(state).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, service)
        .await
        .context("admin UI listener stopped")
}

/// Reject state-changing requests that did not originate from this UI.
///
/// A reverse proxy's auth session does not prevent CSRF: its cookie rides along
/// on cross-site form POSTs, so without this a page the operator visits
/// elsewhere could create a project whose command is arbitrary shell and then
/// trigger it. `Sec-Fetch-Site` is set by the browser and cannot be forged from
/// script.
///
/// A missing header is rejected rather than allowed — every browser that can
/// run this UI sends it, so absence means a non-browser client.
async fn same_origin_only(req: Request, next: Next) -> Result<Response, StatusCode> {
    if matches!(*req.method(), Method::GET | Method::HEAD) {
        return Ok(next.run(req).await);
    }
    match req
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
    {
        // "none" covers a form submitted from a page the user typed directly.
        Some("same-origin") | Some("none") => Ok(next.run(req).await),
        _ => Err(StatusCode::FORBIDDEN),
    }
}

/// Optional presence check for Cloudflare Access' JWT header.
///
/// Deliberately *not* a JWT validation: it only catches the case where the
/// admin port is reached without passing through Access at all.
async fn access_header_gate(
    required: bool,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    if required && !req.headers().contains_key("cf-access-jwt-assertion") {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(req).await)
}

/// Apply hardening headers to every response that isn't a cacheable asset.
async fn security_headers(req: Request, next: Next) -> Response {
    let is_asset = req.uri().path().starts_with("/static/");
    let mut response = next.run(req).await;
    let headers = response.headers_mut();

    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if !is_asset {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        );
        // Pages can contain webhook secrets; never let them sit in a cache.
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// Shared by the router tests: a throwaway config and state directory, and
/// requests that look like a browser's.
#[cfg(test)]
pub(crate) mod testing {
    use axum::{
        body::Body,
        http::{header, HeaderMap, Request, StatusCode},
        Router,
    };
    use std::sync::MutexGuard;
    use tower::ServiceExt;

    pub struct Env {
        root: std::path::PathBuf,
        _guards: [MutexGuard<'static, ()>; 2],
    }

    impl Env {
        pub fn new(tag: &str) -> Self {
            let guards = [
                &crate::util::CONFIG_DIR_TEST_LOCK,
                &crate::util::STATE_DIR_TEST_LOCK,
            ]
            .map(|lock| lock.lock().unwrap_or_else(|e| e.into_inner()));
            let root = std::env::temp_dir()
                .join(format!("webhookr-web-{tag}-{}", crate::util::new_run_id()));
            std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
            std::env::set_var("WEBHOOKR_CONFIG", root.join("config.json"));
            std::env::set_var("WEBHOOKR_STATE_DIR", root.join("state"));
            Self {
                root,
                _guards: guards,
            }
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            for name in ["WEBHOOKR_CONFIG_DIR", "WEBHOOKR_CONFIG", "WEBHOOKR_STATE_DIR"] {
                std::env::remove_var(name);
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    pub struct Reply {
        pub status: StatusCode,
        pub headers: HeaderMap,
        pub body: String,
    }

    impl Reply {
        pub fn location(&self) -> &str {
            self.headers
                .get(header::LOCATION)
                .map_or("", |v| v.to_str().unwrap())
        }

        /// The cookies set, as a browser would send them back.
        pub fn cookies(&self) -> String {
            self.headers
                .get_all(header::SET_COOKIE)
                .iter()
                .map(|v| v.to_str().unwrap().split(';').next().unwrap())
                .collect::<Vec<_>>()
                .join("; ")
        }
    }

    pub async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        form: &str,
    ) -> Reply {
        let mut request = Request::builder().method(method).uri(uri);
        let has = |name: &str| headers.iter().any(|(n, _)| *n == name);
        if !has("host") {
            request = request.header("host", "localhost:29992");
        }
        if !has("sec-fetch-site") {
            request = request.header("sec-fetch-site", "same-origin");
        }
        if method == "POST" {
            request = request.header("content-type", "application/x-www-form-urlencoded");
        }
        for (name, value) in headers.iter().filter(|(_, value)| !value.is_empty()) {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(form.to_string())).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::testing::{send, Env, Reply};
    use super::*;
    use crate::config::{self, AppConfig, ProjectConfig, RegistryConfig, Route, TunnelConfig};

    const PASSWORD: &str = "correct horse battery";

    fn app() -> Router {
        router(AppState {
            require_access_header: false,
        })
    }

    /// A config with one of everything the pages show, and secrets to look for.
    fn full_config() -> AppConfig {
        let mut cfg = AppConfig {
            domain: Some("hooks.example.com".into()),
            cloudflare_tunnel: Some(TunnelConfig {
                zone_name: "example.com".into(),
                tunnel_name: "vps".into(),
                routes: vec![Route {
                    hostname: "hooks.example.com".into(),
                    service: "http://localhost:9000".into(),
                    project_id: String::new(),
                }],
                ..Default::default()
            }),
            registry: Some(RegistryConfig {
                hostname: "registry.example.com".into(),
                port: 5443,
                ..Default::default()
            }),
            ..Default::default()
        };
        cfg.web.enabled = true;
        cfg.projects.push(ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/".into(),
            "main".into(),
            "true".into(),
            "project-secret-zqx".into(),
            "token".into(),
        ));
        cfg
    }

    fn with_password(mut cfg: AppConfig) -> String {
        cfg.web.password_hash = auth::hash_password(PASSWORD).unwrap();
        config::save_config(&cfg).unwrap();
        cfg.web.password_hash
    }

    async fn sign_in(app: &Router, password: &str, headers: &[(&str, &str)]) -> Reply {
        let form: String = form_urlencoded::byte_serialize(password.as_bytes()).collect();
        send(app, "POST", "/login", headers, &format!("password={form}")).await
    }

    /// Every path in the route table, read from its source so that a route
    /// added later is covered without anyone remembering to list it here.
    fn every_path() -> Vec<String> {
        let source = include_str!("routes/mod.rs");
        let paths: Vec<String> = source
            .split(".route(")
            .skip(1)
            .map(|rest| rest.split('"').nth(1).unwrap().to_string())
            .map(|path| {
                let mut out = String::new();
                for part in path.split('/').skip(1) {
                    out.push('/');
                    out.push_str(if part.starts_with('{') { "site" } else { part });
                }
                out
            })
            .collect();
        assert!(paths.len() > 50, "{paths:?}");
        assert!(paths.iter().any(|p| p == "/f/projects/site/secret"));
        paths
    }

    #[tokio::test]
    async fn every_page_fragment_and_action_needs_a_session() {
        let _env = Env::new("every");
        with_password(full_config());
        let app = app();
        let mut paths = every_path();
        paths.extend(["/logout".into(), "/no-such-page".into()]);
        for path in &paths {
            for cookie in ["", "webhookr_session=made-up", "webhookr_known=a.b"] {
                for method in ["GET", "POST", "PUT"] {
                    let reply = send(&app, method, path, &[("cookie", cookie)], "").await;
                    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{method} {path}");
                    assert!(reply.location().starts_with("/login"), "{method} {path}");
                    assert!(reply.body.is_empty(), "{method} {path}");
                }
            }
            let headers = [
                ("hx-request", "true"),
                ("hx-current-url", "http://localhost:9001/runs?project=site"),
            ];
            let reply = send(&app, "GET", path, &headers, "").await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(reply.headers["hx-redirect"], "/login?next=%2Fruns%3Fproject%3Dsite");
        }

        // Still the same routes, not a wall: with a session they answer.
        let cookies = sign_in(&app, PASSWORD, &[]).await.cookies();
        for path in ["/", "/settings", "/domains", "/registry", "/projects/site/workflow", "/f/nav"] {
            let reply = send(&app, "GET", path, &[("cookie", &cookies)], "").await;
            assert_eq!(reply.status, StatusCode::OK, "{path}");
        }
        let reply = send(&app, "GET", "/no-such-page", &[("cookie", &cookies)], "").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn webhooks_and_probes_stay_outside_the_login() {
        let _env = Env::new("exempt");
        with_password(full_config());
        let app = app();
        // As GitHub or Zot sends them: no cookie, no Sec-Fetch-Site.
        let bare = [("sec-fetch-site", "")];
        let reply = send(&app, "GET", "/healthz", &bare, "").await;
        assert_eq!(reply.status, StatusCode::OK);
        for path in ["/webhook/site", "/hooks/site"] {
            let reply = send(&app, "POST", path, &bare, "").await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{path}");
            assert!(reply.body.contains("invalid signature"), "its own check: {}", reply.body);
        }
        let reply = send(&app, "POST", "/registry/events", &bare, "").await;
        assert!(reply.location().is_empty() && !reply.status.is_success());
    }

    #[tokio::test]
    async fn without_a_password_the_ui_stays_off_the_tunnels_addresses() {
        let _env = Env::new("published");
        config::save_config(&full_config()).unwrap();
        let app = app();
        // Whatever port the config says the UI is on: the request is here.
        for host in ["hooks.example.com", "HOOKS.example.com.", "hooks.example.com:443"] {
            for path in ["/", "/settings", "/f/nav"] {
                let reply = send(&app, "GET", path, &[("host", host)], "").await;
                assert_eq!(reply.status, StatusCode::FORBIDDEN, "{host}{path}");
            }
            let reply = send(&app, "POST", "/webhook/site", &[("host", host)], "").await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "webhooks still work");
        }
        // The owner's own proxy, set up before any of this existed.
        let reply = send(&app, "GET", "/", &[("host", "deploy.example.com")], "").await;
        assert_eq!(reply.status, StatusCode::OK);

        with_password(full_config());
        let reply = send(&app, "GET", "/", &[("host", "hooks.example.com")], "").await;
        assert_eq!(reply.location(), "/login");
    }

    #[tokio::test]
    async fn without_a_password_nothing_asks_for_one() {
        let _env = Env::new("open");
        config::save_config(&full_config()).unwrap();
        let app = app();
        for path in ["/", "/settings", "/domains", "/registry"] {
            let reply = send(&app, "GET", path, &[], "").await;
            assert_eq!(reply.status, StatusCode::OK, "{path}");
            assert!(!reply.body.contains("Sign out"));
        }
        assert_eq!(send(&app, "GET", "/login", &[], "").await.location(), "/");
        assert_eq!(sign_in(&app, "anything", &[]).await.cookies(), "");
    }

    #[tokio::test]
    async fn an_unreadable_config_does_not_open_the_ui() {
        let _env = Env::new("broken");
        with_password(full_config());
        std::fs::write(config::config_path(), "{ not json").unwrap();
        let app = app();
        for path in ["/", "/settings", "/f/nav"] {
            let reply = send(&app, "GET", path, &[], "").await;
            assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
            assert!(!reply.body.contains("Dashboard"));
        }
    }

    #[tokio::test]
    async fn signing_in_and_out() {
        let _env = Env::new("login");
        with_password(full_config());
        let app = app();

        let reply = sign_in(&app, "wrong password", &[]).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert_eq!(reply.cookies(), "");
        assert!(reply.body.contains("Wrong password"));
        assert!(!reply.body.contains("wrong password"), "never echoed");

        let cross = [("sec-fetch-site", "cross-site")];
        let reply = sign_in(&app, PASSWORD, &cross).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);

        let form = "password=correct+horse+battery&next=%2Fruns";
        let reply = send(&app, "POST", "/login", &[], form).await;
        assert_eq!(reply.location(), "/runs");
        for cookie in reply.headers.get_all(header::SET_COOKIE) {
            let cookie = cookie.to_str().unwrap();
            assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"), "{cookie}");
            assert!(!cookie.contains("Secure"), "plain http: {cookie}");
        }
        let cookies = reply.cookies();
        let home = send(&app, "GET", "/", &[("cookie", &cookies)], "").await;
        assert!(home.body.contains("Sign out"));

        send(&app, "POST", "/logout", &[("cookie", &cookies)], "").await;
        let reply = send(&app, "GET", "/", &[("cookie", &cookies)], "").await;
        assert_eq!(reply.location(), "/login", "the session is gone, not just the cookie");

        let reply = sign_in(&app, PASSWORD, &[("x-forwarded-proto", "https")]).await;
        for cookie in reply.headers.get_all(header::SET_COOKIE) {
            assert!(cookie.to_str().unwrap().ends_with("; Secure"), "{cookie:?}");
        }
    }

    #[tokio::test]
    async fn guessing_does_not_lock_the_owner_out() {
        let _env = Env::new("throttle");
        with_password(full_config());
        let app = app();
        let attacker = [("x-forwarded-for", "203.0.113.9")];
        let known = sign_in(&app, PASSWORD, &attacker).await.cookies();
        for _ in 0..8 {
            sign_in(&app, "guess guess guess", &attacker).await;
        }
        let reply = sign_in(&app, PASSWORD, &attacker).await;
        assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS, "even the right one waits");
        assert!(reply.headers.contains_key(header::RETRY_AFTER));

        // Somewhere else, or in a browser that signed in before: no wait.
        let reply = sign_in(&app, PASSWORD, &[("x-forwarded-for", "198.51.100.4")]).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
        let headers = [attacker[0], ("cookie", known.as_str())];
        let reply = sign_in(&app, PASSWORD, &headers).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
    }

    #[tokio::test]
    async fn setting_changing_and_removing_the_password() {
        let _env = Env::new("password");
        config::save_config(&full_config()).unwrap();
        let app = app();
        let post = |path: &'static str, cookies: String, form: &'static str| {
            let app = app.clone();
            async move { send(&app, "POST", path, &[("cookie", &cookies)], form).await }
        };

        let form = "password=first+password+1&repeat=different";
        let reply = post("/settings/password", String::new(), form).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        let reply = post("/settings/password", String::new(), "password=short&repeat=short").await;
        assert!(reply.body.contains("at least 12"), "{}", reply.body);

        // None set yet, so no current password is asked for.
        let form = "password=first+password+1&repeat=first+password+1";
        let reply = post("/settings/password", String::new(), form).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
        let first = reply.cookies();
        let other = sign_in(&app, "first password 1", &[]).await.cookies();
        assert!(!other.is_empty());

        let form = "current=nope&password=second+password&repeat=second+password";
        let reply = post("/settings/password", first.clone(), form).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);

        let form = "current=first+password+1&password=second+password&repeat=second+password";
        let second = post("/settings/password", first.clone(), form).await.cookies();
        for old in [&first, &other] {
            let reply = send(&app, "GET", "/", &[("cookie", old)], "").await;
            assert_eq!(reply.location(), "/login", "a change ends every session");
        }
        let reply = send(&app, "GET", "/settings", &[("cookie", &second)], "").await;
        assert_eq!(reply.status, StatusCode::OK, "except the one that made it");

        // Changed from outside this process, as the CLI does.
        auth::set_password("third password", None).unwrap();
        let reply = send(&app, "GET", "/", &[("cookie", &second)], "").await;
        assert_eq!(reply.location(), "/login");
        let third = sign_in(&app, "third password", &[]).await.cookies();

        // Published through the tunnel: the password has to stay.
        let publish = |on: bool| {
            config::update_config(|cfg| {
                let routes = &mut cfg.cloudflare_tunnel.as_mut().unwrap().routes;
                routes.retain(|r| r.hostname != "admin.example.com");
                if on {
                    routes.push(Route {
                        hostname: "admin.example.com".into(),
                        service: "http://localhost:9001".into(),
                        project_id: String::new(),
                    });
                }
                Ok(())
            })
            .unwrap();
        };
        publish(true);
        let form = "current=third+password";
        let reply = post("/settings/password/remove", third.clone(), form).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(reply.body.contains("admin.example.com publishes the admin UI"));
        assert!(auth::clear_password(None).is_err(), "nor from the CLI");

        publish(false);
        let reply = post("/settings/password/remove", third.clone(), "current=wrong").await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        let reply = post("/settings/password/remove", third, form).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
        assert_eq!(send(&app, "GET", "/", &[], "").await.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_admin_ui_cannot_be_published_without_a_password() {
        let _env = Env::new("publish");
        config::save_config(&full_config()).unwrap();
        let app = app();
        for target in ["9001", "http%3A%2F%2F127.0.0.1%3A9001", "http%3A%2F%2F%5B%3A%3A1%5D%3A9001"] {
            let form = format!("subdomain=admin&target={target}");
            let reply = send(&app, "POST", "/domains", &[], &form).await;
            assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{target}");
            assert!(reply.body.contains("Set a password"), "{target}");
        }
    }

    #[tokio::test]
    async fn pages_never_contain_secrets_or_inline_script() {
        let _env = Env::new("secrets");
        let hash = with_password(full_config());
        crate::vault::set(crate::vault::CLOUDFLARE_API_TOKEN, "cf-token-zqx").unwrap();
        let app = app();
        let cookies = sign_in(&app, PASSWORD, &[]).await.cookies();
        for path in every_path().iter().filter(|p| *p != "/f/projects/site/secret") {
            let reply = send(&app, "GET", path, &[("cookie", &cookies)], "").await;
            for secret in ["project-secret-zqx", "cf-token-zqx", &hash, PASSWORD] {
                assert!(!reply.body.contains(secret), "{path} contains {secret}");
            }
            for inline in [" style=", " onclick=", " hx-on", "<style", "javascript:"] {
                assert!(!reply.body.contains(inline), "{path} contains {inline}");
            }
            assert_eq!(reply.headers[header::CACHE_CONTROL], "no-store", "{path}");
            assert!(reply.headers.contains_key(header::CONTENT_SECURITY_POLICY));
        }
    }

    #[tokio::test]
    async fn image_triggers_are_saved_and_change_the_workflow() {
        let _env = Env::new("triggers");
        config::save_config(&full_config()).unwrap();
        let app = app();
        let page = send(&app, "GET", "/projects/site/workflow", &[], "").await.body;
        assert!(page.contains("https://hooks.example.com/hooks/site"), "{page}");
        assert!(page.contains("secrets.WEBHOOKR_SECRET"));

        let form = "images=registry.example.com%3A5443%2Fsite%3Alatest";
        let reply = send(&app, "POST", "/projects/site/workflow", &[], form).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        let stored = config::load_config().unwrap().projects[0].image_triggers.clone();
        assert_eq!(stored, ["site:latest"]);
        let page = send(&app, "GET", "/projects/site/workflow", &[], "").await.body;
        assert!(!page.contains("secrets.WEBHOOKR_SECRET"));

        let reply = send(&app, "POST", "/projects/site/workflow", &[], "images=Bad%20Name%21").await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(reply.body.contains("Bad Name!"), "what was typed is still there");
    }
}
