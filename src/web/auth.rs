//! Password login for the admin UI.
//!
//! Active only while `web.password_hash` is set; without one the UI behaves as
//! it always has, open to whoever can reach it.
//!
//! Sessions live in this process and remember which password hash they were
//! opened under. The hash is compared on every request, so changing the
//! password anywhere (this UI, the CLI, the config file) ends them all without
//! any of those places having to know about sessions. A restart ends them too.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use axum::{
    extract::{ConnectInfo, Query, Request},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
    Extension, Form,
};
use hmac::{Hmac, Mac};
use maud::{html, Markup};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use super::views;
use crate::cloudflare;
use crate::config::{self, AppConfig, Route};
use crate::setup::MAX_PASSWORD_BYTES;
use crate::util;

const SESSION_COOKIE: &str = "webhookr_session";
/// Marks a browser that has signed in before. It is no credential: it only
/// moves that browser's attempts to a lane of their own, see [`Throttle`].
const KNOWN_COOKIE: &str = "webhookr_known";

const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const KNOWN_TTL: Duration = Duration::from_secs(180 * 24 * 60 * 60);
/// Only a correct password creates a session, so this bounds memory rather
/// than defending against anyone.
const MAX_SESSIONS: usize = 64;

#[cfg(not(test))]
const COST: u32 = bcrypt::DEFAULT_COST;
#[cfg(test)]
const COST: u32 = 4;

// ----- password ----------------------------------------------------------

/// Hash an admin password, refusing ones that are too short to be worth
/// having or too long for bcrypt to read whole.
pub fn hash_password(password: &str) -> Result<String> {
    crate::setup::check_password(password)?;
    bcrypt::hash(password, COST).context("could not hash the password")
}

fn verify_password(password: &str, hash: &str) -> bool {
    // An over-long password can never have been set, and letting bcrypt
    // truncate it would accept a correct prefix with anything after it.
    if password.len() > MAX_PASSWORD_BYTES {
        return false;
    }
    bcrypt::verify(password, hash).unwrap_or_else(|_| {
        eprintln!(
            "webhookr: the stored admin password hash is not valid; \
             set the password again with 'webhookr web password'"
        );
        false
    })
}

/// Store a new admin password. Blocking (bcrypt).
///
/// `expected` is the hash the caller checked the current password against, so
/// two changes at once cannot both succeed. `None` skips that check: the CLI,
/// whose user can edit the config file anyway.
pub fn set_password(password: &str, expected: Option<&str>) -> Result<String> {
    let hash = hash_password(password)?;
    config::update_config(|cfg| {
        ensure_unchanged(cfg, expected)?;
        cfg.web.password_hash = hash.clone();
        Ok(())
    })?;
    Ok(hash)
}

/// Remove the admin password, going back to no login.
///
/// Refused while a tunnel route reaches the admin UI: that would put a page
/// which runs shell commands on the public internet with nothing in front.
pub fn clear_password(expected: Option<&str>) -> Result<()> {
    config::update_config(|cfg| {
        ensure_unchanged(cfg, expected)?;
        if let Some(route) = admin_route(cfg) {
            bail!(
                "{} publishes the admin UI; remove that domain before removing the password",
                route.hostname
            );
        }
        cfg.web.password_hash.clear();
        Ok(())
    })
}

fn ensure_unchanged(cfg: &AppConfig, expected: Option<&str>) -> Result<()> {
    match expected {
        Some(expected) if expected != cfg.web.password_hash => {
            bail!("the password was changed meanwhile; try again")
        }
        _ => Ok(()),
    }
}

/// The tunnel route that reaches the admin UI, if there is one.
pub fn admin_route(cfg: &AppConfig) -> Option<&Route> {
    cfg.cloudflare_tunnel
        .as_ref()?
        .routes
        .iter()
        .find(|route| reaches_admin(cfg, route))
}

/// Whether a route leads to the admin UI, by name or by address.
pub fn reaches_admin(cfg: &AppConfig, route: &Route) -> bool {
    let named = cfg
        .web
        .hostname
        .as_deref()
        .is_some_and(|host| host.eq_ignore_ascii_case(&route.hostname));
    named || cloudflare::is_admin_service(cfg, &route.service)
}

/// `::ffff:127.0.0.1` is 127.0.0.1.
fn canonical(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}

// ----- sessions and throttling -------------------------------------------

struct Session {
    expires: Instant,
    /// The `password_hash` this session was opened under.
    password_hash: String,
}

/// Failed attempts by one client.
struct Attempts {
    failures: u32,
    blocked_until: Option<Instant>,
    last: Instant,
}

/// Slows down guessing without giving a guesser a way to shut the owner out.
///
/// Each client has its own count, and the wait is capped at a minute, so
/// nobody is ever locked out for good. A browser that signed in before is
/// counted by its own cookie rather than its address, so an attacker behind
/// the same proxy or network cannot use up its attempts.
#[derive(Default)]
struct Throttle {
    clients: HashMap<String, Attempts>,
}

const FREE_ATTEMPTS: u32 = 5;
/// For everyone behind one address on the local network together.
const SHARED_ATTEMPTS: u32 = 100;
const MAX_WAIT: Duration = Duration::from_secs(60);
const FORGET_AFTER: Duration = Duration::from_secs(15 * 60);
const MAX_CLIENTS: usize = 10_000;

impl Throttle {
    /// Count an attempt before it is checked. Counting afterwards would let a
    /// burst of parallel requests all in before the first one failed.
    fn begin(
        &mut self,
        client: &str,
        free: u32,
        now: Instant,
    ) -> std::result::Result<(), Duration> {
        self.clients
            .retain(|_, seen| now.duration_since(seen.last) < FORGET_AFTER);
        if self.clients.len() >= MAX_CLIENTS && !self.clients.contains_key(client) {
            if let Some(oldest) = self
                .clients
                .iter()
                .min_by_key(|(_, seen)| seen.last)
                .map(|(key, _)| key.clone())
            {
                self.clients.remove(&oldest);
            }
        }
        let seen = self.clients.entry(client.to_string()).or_insert(Attempts {
            failures: 0,
            blocked_until: None,
            last: now,
        });
        if let Some(until) = seen.blocked_until.filter(|until| *until > now) {
            return Err(until - now);
        }
        seen.last = now;
        seen.failures += 1;
        if seen.failures >= free {
            let wait = Duration::from_secs(1 << (seen.failures - free + 1).min(6));
            seen.blocked_until = Some(now + wait.min(MAX_WAIT));
        }
        Ok(())
    }

    fn succeeded(&mut self, client: &str) {
        self.clients.remove(client);
    }
}

/// Who is trying to sign in.
struct Client {
    key: String,
    known: bool,
    /// The neighbour whose word `key` rests on. It is either a proxy or
    /// somebody making up addresses, so its attempts are also counted together.
    /// Not used for this machine itself, which includes the tunnel.
    via: Option<String>,
}

/// Why a password was not accepted.
#[derive(Debug)]
pub enum Refused {
    Wrong,
    Wait(Duration),
}

impl Refused {
    pub fn message(&self) -> String {
        match self {
            Self::Wrong => "Wrong password.".to_string(),
            Self::Wait(wait) => format!(
                "Too many attempts. Try again in {} seconds.",
                wait.as_secs().max(1)
            ),
        }
    }

    fn status(&self) -> StatusCode {
        match self {
            Self::Wrong => StatusCode::UNAUTHORIZED,
            Self::Wait(_) => StatusCode::TOO_MANY_REQUESTS,
        }
    }
}

pub struct Auth {
    sessions: Mutex<HashMap<[u8; 32], Session>>,
    throttle: Mutex<Throttle>,
    /// bcrypt is meant to be slow, so the number running at once is bounded.
    /// Known browsers have their own slot: a flood of guesses can fill the
    /// general ones but not that.
    general: Semaphore,
    known: Semaphore,
}

impl Default for Auth {
    fn default() -> Self {
        Self {
            sessions: Mutex::default(),
            throttle: Mutex::default(),
            general: Semaphore::new(2),
            known: Semaphore::new(1),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// 244 random bits.
pub(super) fn random_token() -> String {
    format!("{}{}", util::generate_secret(), util::generate_secret())
}

pub(super) fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl Auth {
    fn open_session(&self, password_hash: &str) -> String {
        let token = random_token();
        let now = Instant::now();
        let mut sessions = lock(&self.sessions);
        sessions.retain(|_, s| s.expires > now && s.password_hash == password_hash);
        if sessions.len() >= MAX_SESSIONS {
            if let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, s)| s.expires)
                .map(|(key, _)| *key)
            {
                sessions.remove(&oldest);
            }
        }
        sessions.insert(
            digest(&token),
            Session {
                expires: now + SESSION_TTL,
                password_hash: password_hash.to_string(),
            },
        );
        token
    }

    fn has_session(&self, headers: &HeaderMap, password_hash: &str) -> bool {
        let sessions = lock(&self.sessions);
        // Any of them: an app on a sibling subdomain can plant a second cookie
        // of the same name, which must not sign the owner out.
        cookies(headers, SESSION_COOKIE).any(|token| {
            sessions
                .get(&digest(token))
                .is_some_and(|s| s.expires > Instant::now() && s.password_hash == password_hash)
        })
    }

    fn close_session(&self, headers: &HeaderMap) {
        let mut sessions = lock(&self.sessions);
        for token in cookies(headers, SESSION_COOKIE) {
            sessions.remove(&digest(token));
        }
    }

    /// Check a password against `hash`, off the async runtime.
    async fn check(
        &self,
        client: &Client,
        password: String,
        hash: &str,
    ) -> std::result::Result<(), Refused> {
        {
            let mut throttle = lock(&self.throttle);
            let now = Instant::now();
            if let Some(via) = &client.via {
                throttle
                    .begin(via, SHARED_ATTEMPTS, now)
                    .map_err(Refused::Wait)?;
            }
            throttle
                .begin(&client.key, FREE_ATTEMPTS, now)
                .map_err(Refused::Wait)?;
        }
        let lane = if client.known {
            &self.known
        } else {
            &self.general
        };
        let permit = tokio::time::timeout(Duration::from_secs(10), lane.acquire())
            .await
            .map_err(|_| Refused::Wait(Duration::from_secs(10)))?;
        let hash = hash.to_string();
        let correct = tokio::task::spawn_blocking(move || verify_password(&password, &hash))
            .await
            .unwrap_or(false);
        drop(permit);
        if !correct {
            return Err(Refused::Wrong);
        }
        let mut throttle = lock(&self.throttle);
        throttle.succeeded(&client.key);
        if let Some(via) = &client.via {
            throttle.succeeded(via);
        }
        Ok(())
    }

    /// Check the current password for a change made from the settings page.
    /// Counted like a sign-in, so a borrowed session cannot be used to guess.
    pub async fn confirm(
        &self,
        origin: &Origin,
        password: String,
        hash: &str,
    ) -> std::result::Result<(), Refused> {
        self.check(&origin.client(hash), password, hash).await
    }

    /// Cookies for a browser that has just proved it knows the password.
    pub fn signed_in(
        &self,
        origin: &Origin,
        password_hash: &str,
    ) -> [(header::HeaderName, HeaderValue); 2] {
        let token = self.open_session(password_hash);
        let id = random_token();
        let known = format!("{id}.{}", known_tag(&id, password_hash));
        [
            set_cookie(SESSION_COOKIE, &token, SESSION_TTL, origin.https),
            set_cookie(KNOWN_COOKIE, &known, KNOWN_TTL, origin.https),
        ]
    }
}

/// The known-browser cookie is signed with the password hash, so it needs no
/// storage and stops counting once the password changes.
fn known_tag(id: &str, password_hash: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(password_hash.as_bytes())
        .expect("HMAC accepts a key of any length");
    mac.update(b"webhookr known browser ");
    mac.update(id.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

// ----- requests ----------------------------------------------------------

/// What a request says about where it came from. An extractor, so handlers can
/// use it beside a form.
pub struct Origin {
    peer: Option<IpAddr>,
    headers: HeaderMap,
    https: bool,
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Origin {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        Ok(Self {
            peer: parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|info| canonical(info.0.ip())),
            https: is_https(&parts.headers),
            headers: parts.headers.clone(),
        })
    }
}

impl Origin {
    fn client(&self, password_hash: &str) -> Client {
        let known = cookies(&self.headers, KNOWN_COOKIE).find_map(|value| {
            let (id, tag) = value.split_once('.')?;
            util::constant_time_eq(tag.as_bytes(), known_tag(id, password_hash).as_bytes())
                .then(|| hex::encode(digest(id)))
        });
        match known {
            Some(id) => Client {
                key: format!("known {id}"),
                known: true,
                via: None,
            },
            None => Client {
                key: self.address(),
                known: false,
                via: self
                    .peer
                    .filter(|ip| !ip.is_loopback() && self.headers.contains_key("x-forwarded-for"))
                    .map(|ip| format!("via {ip}")),
            },
        }
    }

    /// The address to count attempts under.
    ///
    /// Behind a proxy on this machine or network the peer is the proxy, so the
    /// last `X-Forwarded-For` entry is used: that is the one the proxy itself
    /// appended (cloudflared passes on Cloudflare's), while anything before it
    /// is whatever the client claimed.
    fn address(&self) -> String {
        let proxied = self.peer.is_none_or(|ip| match ip {
            IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
            IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
        });
        let forwarded = || {
            self.headers
                .get_all("x-forwarded-for")
                .iter()
                .next_back()?
                .to_str()
                .ok()?
                .rsplit(',')
                .next()?
                .trim()
                .parse::<IpAddr>()
                .ok()
        };
        let ip = if proxied {
            forwarded().or(self.peer)
        } else {
            self.peer
        };
        match ip.map(canonical) {
            Some(IpAddr::V4(ip)) => ip.to_string(),
            // One IPv6 customer has a whole /64 to pick addresses from.
            Some(IpAddr::V6(ip)) => {
                let [a, b, c, d, ..] = ip.segments();
                format!("{a:x}:{b:x}:{c:x}:{d:x}::/64")
            }
            None => "unknown".to_string(),
        }
    }
}

fn cookies<'a>(headers: &'a HeaderMap, name: &'a str) -> impl Iterator<Item = &'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(move |(key, _)| *key == name)
        .map(|(_, value)| value)
}

fn set_cookie(
    name: &str,
    value: &str,
    ttl: Duration,
    https: bool,
) -> (header::HeaderName, HeaderValue) {
    // Lax rather than Strict: the "Details" link GitHub shows on a commit
    // status leads here, and Strict would ask for the password every time.
    // Every state-changing route is a POST behind `same_origin_only`.
    let cookie = format!(
        "{name}={value}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax{}",
        ttl.as_secs(),
        if https { "; Secure" } else { "" }
    );
    (
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("cookie values are hex"),
    )
}

/// Whether the browser reached this over HTTPS. The listener itself is always
/// plain HTTP, so only the proxy in front can say.
fn is_https(headers: &HeaderMap) -> bool {
    forwarded_proto(headers).is_some_and(|proto| proto.eq_ignore_ascii_case("https"))
}

fn forwarded_proto(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get("x-forwarded-proto")?.to_str().ok()?;
    value.split(',').next().map(str::trim)
}

/// Require a session for everything behind this layer while a password is set.
pub async fn require_session(
    Extension(auth): Extension<Arc<Auth>>,
    req: Request,
    next: Next,
) -> Response {
    let hash = match config::load_config() {
        // Adding such a route is refused, but the port or the password can
        // change afterwards. This holds whatever led here.
        Ok(cfg) if cfg.web.password_hash.is_empty() && is_public(&cfg, &req) => {
            return (
                StatusCode::FORBIDDEN,
                views::bare(
                    "Password needed",
                    html! {
                        h1 { "Set a password first" }
                        p {
                            "This admin UI has no password, so it does not answer on a public \
                             address. On the server, run "
                            code class="mono" { "webhookr web password" } "."
                        }
                    },
                ),
            )
                .into_response();
        }
        Ok(cfg) => cfg.web.password_hash,
        // Fail closed: without the config there is no telling whether a
        // password is set, so say nothing beyond that it cannot be read.
        Err(error) => {
            eprintln!("webhookr: admin UI refused a request: {error:#}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                views::bare(
                    "Error",
                    html! {
                        h1 { "Configuration cannot be read" }
                        p { "The webhookr log on the server says why." }
                    },
                ),
            )
                .into_response();
        }
    };
    if hash.is_empty() || auth.has_session(req.headers(), &hash) {
        return next.run(req).await;
    }

    // htmx would swap a login page into whatever fragment it was refreshing;
    // this header makes it navigate instead.
    if req.headers().contains_key("hx-request") {
        let page = req
            .headers()
            .get("hx-current-url")
            .and_then(|url| url.to_str().ok())
            .and_then(|url| url.parse::<Uri>().ok())
            .and_then(|url| url.path_and_query().map(|p| p.as_str().to_string()));
        return (
            StatusCode::UNAUTHORIZED,
            [("hx-redirect", login_url(page.as_deref()))],
        )
            .into_response();
    }
    let page = matches!(*req.method(), Method::GET | Method::HEAD)
        .then(|| req.uri().path_and_query().map(|p| p.as_str().to_string()))
        .flatten();
    Redirect::to(&login_url(page.as_deref())).into_response()
}

/// Whether a request came in on an address our own tunnel publishes. Someone
/// else's proxy in front of the UI is theirs to protect.
fn is_public(cfg: &AppConfig, req: &Request) -> bool {
    let host = req.headers().get(header::HOST);
    host.and_then(|host| host.to_str().ok())
        .or_else(|| req.uri().host())
        .is_some_and(|host| cloudflare::is_published(cfg, host))
}

fn login_url(next: Option<&str>) -> String {
    match next.map(|next| local_path(Some(next))) {
        None | Some("/") => "/login".to_string(),
        Some(next) => {
            let next: String = form_urlencoded::byte_serialize(next.as_bytes()).collect();
            format!("/login?next={next}")
        }
    }
}

/// Where to go after signing in: only ever a path on this site.
fn local_path(next: Option<&str>) -> &str {
    next.filter(|next| {
        next.starts_with('/')
            // `//host` and `/\host` are other sites to a browser.
            && !next[1..].starts_with(['/', '\\'])
            && next.bytes().all(|b| b.is_ascii_graphic())
            && !next.starts_with("/login")
    })
    .unwrap_or("/")
}

// ----- pages -------------------------------------------------------------

#[derive(Default, Deserialize)]
pub struct LoginQuery {
    pub next: Option<String>,
}

pub async fn login_form(
    Extension(auth): Extension<Arc<Auth>>,
    Query(query): Query<LoginQuery>,
    origin: Origin,
) -> Result<Response, super::WebError> {
    let cfg = config::load_config()?;
    let hash = &cfg.web.password_hash;
    let next = local_path(query.next.as_deref());
    if hash.is_empty() || auth.has_session(&origin.headers, hash) {
        return Ok(Redirect::to(next).into_response());
    }
    Ok(login_page(next, None, https_url(&cfg, &origin)).into_response())
}

#[derive(Deserialize)]
pub struct LoginForm {
    pub password: String,
    pub next: Option<String>,
}

pub async fn login(
    Extension(auth): Extension<Arc<Auth>>,
    origin: Origin,
    Form(form): Form<LoginForm>,
) -> Result<Response, super::WebError> {
    let cfg = config::load_config()?;
    let hash = &cfg.web.password_hash;
    let next = local_path(form.next.as_deref());
    if hash.is_empty() {
        return Ok(Redirect::to("/").into_response());
    }
    match auth.check(&origin.client(hash), form.password, hash).await {
        Ok(()) => {
            let cookies = auth.signed_in(&origin, hash);
            Ok((axum::response::AppendHeaders(cookies), Redirect::to(next)).into_response())
        }
        Err(refused) => {
            let page = login_page(next, Some(&refused.message()), None);
            let mut response = (refused.status(), page).into_response();
            if let Refused::Wait(wait) = refused {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, wait.as_secs().max(1).into());
            }
            Ok(response)
        }
    }
}

pub async fn logout(Extension(auth): Extension<Arc<Auth>>, origin: Origin) -> Response {
    auth.close_session(&origin.headers);
    (
        axum::response::AppendHeaders([set_cookie(
            SESSION_COOKIE,
            "",
            Duration::ZERO,
            origin.https,
        )]),
        Redirect::to("/login"),
    )
        .into_response()
}

/// The HTTPS address of this page, when it was opened over plain HTTP through
/// the public hostname. Cloudflare serves both unless told otherwise, and over
/// HTTP the password would travel in the clear (and the form be refused, since
/// browsers leave out `Sec-Fetch-Site` there).
fn https_url(cfg: &AppConfig, origin: &Origin) -> Option<String> {
    let host = cfg.web.hostname.as_deref()?;
    let asked = origin.headers.get(header::HOST)?.to_str().ok()?;
    let plain = forwarded_proto(&origin.headers)?.eq_ignore_ascii_case("http");
    (plain && asked.eq_ignore_ascii_case(host)).then(|| format!("https://{host}/login"))
}

fn login_page(next: &str, error: Option<&str>, https: Option<String>) -> Markup {
    views::bare(
        "Sign in",
        html! {
            section class="card" {
                h1 { "Sign in" }
                @if let Some(error) = error { (views::alert("error", error)) }
                @if let Some(url) = https {
                    p class="alert alert-warn" {
                        "This page was opened without encryption. "
                        a href=(url) { "Use the https address" }
                        "."
                    }
                }
                form method="post" action="/login" class="form" {
                    input type="hidden" name="next" value=(next);
                    // Password managers file an entry under a username.
                    input type="text" name="username" value="admin" autocomplete="username" hidden;
                    label {
                        span { "Password" }
                        input type="password" name="password" required autofocus
                              autocomplete="current-password";
                    }
                    div class="form-actions" {
                        button type="submit" class="button primary" { "Sign in" }
                    }
                }
                details {
                    summary { "Forgot the password?" }
                    p class="hint" {
                        "Set a new one on the server: "
                        code class="mono" { "webhookr web password" }
                    }
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with(listen: &str, routes: &[(&str, &str)]) -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.web.listen_addr = listen.into();
        cfg.cloudflare_tunnel = Some(config::TunnelConfig {
            routes: routes
                .iter()
                .map(|(hostname, service)| Route {
                    hostname: hostname.to_string(),
                    service: service.to_string(),
                    project_id: String::new(),
                })
                .collect(),
            ..Default::default()
        });
        cfg
    }

    #[test]
    fn passwords_are_bounded_and_never_truncated() {
        assert!(hash_password("short").is_err());
        assert!(hash_password(&"a".repeat(73)).is_err());
        // Counted in bytes, which is what bcrypt sees.
        assert!(hash_password(&"é".repeat(37)).is_err());

        let longest = "a".repeat(72);
        let hash = hash_password(&longest).unwrap();
        assert!(verify_password(&longest, &hash));
        assert!(
            !verify_password(&format!("{longest}anything"), &hash),
            "a correct prefix is not the password"
        );
        assert!(!verify_password("whatever-it-is", "not a hash"));
    }

    #[test]
    fn the_admin_listener_is_recognised_however_it_is_spelled() {
        let cfg = cfg_with("127.0.0.1:9001", &[]);
        for service in [
            "http://localhost:9001",
            "http://LOCALHOST:9001",
            "http://localhost.:9001",
            "http://127.0.0.1:9001",
            "http://127.9.9.9:9001",
            "http://0.0.0.0:9001",
            "http://[::1]:9001",
            "http://[::]:9001",
            "http://[::ffff:127.0.0.1]:9001",
        ] {
            assert!(cloudflare::is_admin_service(&cfg, service), "{service}");
        }
        for service in [
            "http://localhost:3000",
            "http://10.0.0.5:9001",
            "http://localhost",
            "nonsense",
        ] {
            assert!(!cloudflare::is_admin_service(&cfg, service), "{service}");
        }
        assert!(cloudflare::is_admin_service(
            &cfg_with("127.0.0.1:80", &[]),
            "http://localhost"
        ));

        let mut cfg = cfg_with(
            "127.0.0.1:9001",
            &[("admin.example.com", "http://proxy:80")],
        );
        assert!(admin_route(&cfg).is_none());
        cfg.web.hostname = Some("admin.example.com".into());
        assert!(admin_route(&cfg).is_some(), "by name");
    }

    #[test]
    fn guessing_slows_down_but_the_wait_is_capped() {
        let mut throttle = Throttle::default();
        let mut now = Instant::now();
        for _ in 0..FREE_ATTEMPTS {
            throttle.begin("a", FREE_ATTEMPTS, now).unwrap();
        }
        assert!(throttle.begin("a", FREE_ATTEMPTS, now).is_err());
        assert!(throttle.begin("b", FREE_ATTEMPTS, now).is_ok(), "others are not affected");

        for _ in 0..40 {
            now += MAX_WAIT;
            throttle
                .begin("a", FREE_ATTEMPTS, now)
                .expect("a minute is always long enough");
        }
        let wait = throttle.begin("a", FREE_ATTEMPTS, now).unwrap_err();
        assert!(wait <= MAX_WAIT, "{wait:?}");

        throttle.succeeded("a");
        assert!(throttle.begin("a", FREE_ATTEMPTS, now).is_ok());
        now += FORGET_AFTER;
        throttle.begin("c", FREE_ATTEMPTS, now).unwrap();
        assert_eq!(throttle.clients.len(), 1, "old entries are dropped");
    }

    fn origin(peer: &str, headers: &[(&'static str, &str)]) -> Origin {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(*name, value.parse().unwrap());
        }
        Origin {
            peer: Some(peer.parse().unwrap()),
            https: is_https(&map),
            headers: map,
        }
    }

    #[test]
    fn attempts_are_counted_per_real_client() {
        // Only what the local proxy appended counts, not the client's claim.
        let forwarded = [("x-forwarded-for", "1.1.1.1, 203.0.113.9")];
        assert_eq!(origin("127.0.0.1", &forwarded).address(), "203.0.113.9");
        assert_eq!(origin("172.18.0.2", &forwarded).address(), "203.0.113.9");
        // A direct client cannot rename itself.
        assert_eq!(origin("198.51.100.7", &forwarded).address(), "198.51.100.7");
        assert_eq!(origin("127.0.0.1", &[]).address(), "127.0.0.1");
        // One IPv6 network is one client.
        let a = origin("127.0.0.1", &[("x-forwarded-for", "2001:db8:1:2::1")]).address();
        let b = origin("127.0.0.1", &[("x-forwarded-for", "2001:db8:1:2:ffff::9")]).address();
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn a_neighbour_cannot_make_up_addresses_forever() {
        let auth = Auth::default();
        let mut waits = 0;
        for n in 0..SHARED_ATTEMPTS + 5 {
            let from = format!("203.0.113.{n}");
            let client = origin("192.168.1.9", &[("x-forwarded-for", from.as_str())]).client("");
            let refused = auth.check(&client, "guess".into(), "").await.unwrap_err();
            waits += u32::from(matches!(refused, Refused::Wait(_)));
        }
        assert_eq!(waits, 5);
        // Through the tunnel, one guesser must not hold up everybody else.
        let tunnel = origin("127.0.0.1", &[("x-forwarded-for", "203.0.113.1")]);
        assert_eq!(tunnel.client("").via, None);
    }

    #[test]
    fn a_known_browser_has_its_own_lane_until_the_password_changes() {
        let id = "abc";
        let cookie = format!("{KNOWN_COOKIE}={id}.{}", known_tag(id, "hash-1"));
        let from = origin("127.0.0.1", &[("cookie", &cookie)]);
        assert!(from.client("hash-1").known);
        assert!(!from.client("hash-2").known);
        let forged = origin("127.0.0.1", &[("cookie", "webhookr_known=abc.def")]);
        assert!(!forged.client("hash-1").known);
    }

    #[test]
    fn sessions_end_with_the_password_and_survive_a_planted_cookie() {
        let auth = Auth::default();
        let token = auth.open_session("hash-1");
        let headers = origin(
            "127.0.0.1",
            &[(
                "cookie",
                &format!("{SESSION_COOKIE}=planted; {SESSION_COOKIE}={token}"),
            )],
        )
        .headers;
        assert!(auth.has_session(&headers, "hash-1"));
        assert!(!auth.has_session(&headers, "hash-2"));
        auth.close_session(&headers);
        assert!(!auth.has_session(&headers, "hash-1"));
    }

    #[test]
    fn login_only_ever_leads_back_to_this_site() {
        for bad in [
            "https://evil.example",
            "//evil.example",
            "/\\evil.example",
            "javascript:alert(1)",
            "/a\nb",
            "/login",
            "",
        ] {
            assert_eq!(local_path(Some(bad)), "/", "{bad:?}");
        }
        assert_eq!(local_path(Some("/runs?project=a")), "/runs?project=a");
        assert_eq!(login_url(Some("/runs?a=b")), "/login?next=%2Fruns%3Fa%3Db");
    }
}
