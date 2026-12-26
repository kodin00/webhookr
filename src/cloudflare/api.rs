//! The few Cloudflare API calls webhookr needs.
//!
//! Secrets discipline: the token travels only in the `Authorization` header.
//! Errors quote Cloudflare's own `errors[].message` with the token scrubbed
//! out, never a response body (tunnel responses carry connector secrets).

use super::{Zone, DNS_PERMISSION, TUNNEL_PERMISSION, ZONE_PERMISSION};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::blocking::Client;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

pub const API_BASE: &str = "https://api.cloudflare.com/client/v4";

/// Marks the DNS records webhookr created, and may therefore change.
pub const MANAGED: &str = "Managed by webhookr";

/// Record types that decide where a hostname points. Anything else at the same
/// name (TXT, MX, ...) is none of our business.
const ADDRESS_TYPES: [&str; 3] = ["A", "AAAA", "CNAME"];

/// A request Cloudflare answered with a failure.
#[derive(Debug)]
pub struct Rejected {
    pub status: u16,
    message: String,
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Rejected {}

/// The HTTP status behind an error, when Cloudflare answered at all.
pub fn status_of(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<Rejected>().map(|r| r.status)
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    errors: Vec<Message>,
}

#[derive(Deserialize)]
struct Message {
    code: Option<u64>,
    #[serde(default)]
    message: String,
}

/// One DNS record. `raw` keeps what is needed to put it back.
#[derive(Debug, Clone)]
pub struct Record {
    pub id: String,
    pub kind: String,
    pub content: String,
    pub proxied: bool,
    pub managed: bool,
    raw: Value,
}

impl Record {
    fn parse(raw: Value) -> Option<Self> {
        let text = |key: &str| raw[key].as_str().unwrap_or_default().to_string();
        let record = Self {
            id: text("id"),
            kind: text("type"),
            content: text("content"),
            proxied: raw["proxied"].as_bool().unwrap_or(false),
            managed: raw["comment"].as_str().map(str::trim) == Some(MANAGED),
            raw,
        };
        (!record.id.is_empty()).then_some(record)
    }

    pub fn describe(&self) -> String {
        format!("{} {}", self.kind, self.content)
    }

    /// The writable fields, for restoring a record after a failed change.
    fn body(&self) -> Value {
        let mut body = serde_json::Map::new();
        for key in ["type", "name", "content", "ttl", "proxied", "comment"] {
            if !self.raw[key].is_null() {
                body.insert(key.into(), self.raw[key].clone());
            }
        }
        // Plan-gated: sending even an empty one can be refused.
        if self.raw["tags"].as_array().is_some_and(|t| !t.is_empty()) {
            body.insert("tags".into(), self.raw["tags"].clone());
        }
        if self.raw["settings"]
            .as_object()
            .is_some_and(|s| !s.is_empty())
        {
            body.insert("settings".into(), self.raw["settings"].clone());
        }
        Value::Object(body)
    }
}

/// A set of record changes Cloudflare applies in one transaction, so replacing
/// a record never leaves the name without one.
#[derive(Debug, Default)]
pub struct DnsChange {
    pub delete: Vec<Record>,
    /// A record and the fields to change; its other fields are kept.
    pub patch: Option<(Record, Value)>,
    pub post: Vec<Value>,
}

impl DnsChange {
    pub fn is_empty(&self) -> bool {
        self.delete.is_empty() && self.patch.is_none() && self.post.is_empty()
    }
}

pub struct Api {
    client: Client,
    base: String,
    token: String,
}

impl Api {
    pub fn new(base: &str, token: &str) -> Result<Self> {
        let token = token.trim();
        if token.is_empty() {
            bail!("a Cloudflare API token is required");
        }
        // Caught here because a stray newline or quote would otherwise surface
        // as an opaque header error.
        if !token.chars().all(|c| c.is_ascii_graphic()) {
            bail!("that does not look like a Cloudflare API token: it contains spaces or other unexpected characters");
        }
        let client = Client::builder()
            .user_agent(concat!("webhookr/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("failed to create the Cloudflare API client")?;
        Ok(Self {
            client,
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
        })
    }

    /// Send one request. `action` completes "Cloudflare refused to ...", and
    /// `permission` is what the token needs for it.
    fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
        action: &str,
        permission: &str,
    ) -> Result<Value> {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .query(query);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .map_err(|e| anyhow!("could not reach Cloudflare to {action}: {}", root_cause(&e)))?;
        let status = response.status();
        let text = response
            .text()
            .map_err(|e| anyhow!("could not read Cloudflare's answer: {}", root_cause(&e)))?;
        // serde's error can quote the offending value; drop it.
        let envelope: Option<Envelope> = serde_json::from_str(&text).ok();
        match envelope {
            Some(e) if status.is_success() && e.success => Ok(e.result),
            other => {
                let errors = other.map(|e| e.errors).unwrap_or_default();
                Err(self.rejected(status.as_u16(), &errors, action, permission))
            }
        }
    }

    fn rejected(
        &self,
        status: u16,
        errors: &[Message],
        action: &str,
        permission: &str,
    ) -> anyhow::Error {
        let mut detail = errors
            .iter()
            .map(|e| match e.code {
                Some(code) => format!("{} (code {code})", e.message.trim()),
                None => e.message.trim().to_string(),
            })
            .collect::<Vec<_>>()
            .join("; ")
            .replace(&self.token, "[token]");
        if detail.is_empty() {
            detail = format!("HTTP {status}");
        }
        let message = match status {
            401 | 403 => format!(
                "Cloudflare refused to {action}: {detail}. Check that the API token is still valid and has the permission \"{permission}\" for this account and zone"
            ),
            429 => format!("Cloudflare is rate limiting this token; try again in a few minutes ({detail})"),
            _ => format!("Cloudflare could not {action}: {detail}"),
        };
        Rejected { status, message }.into()
    }

    fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        action: &str,
        permission: &str,
    ) -> Result<T> {
        let value = self.call(Method::GET, path, query, None, action, permission)?;
        parse(value, action)
    }

    // ---- zones ----

    /// Every active zone the token can see.
    pub fn zones(&self) -> Result<Vec<Zone>> {
        #[derive(Deserialize)]
        struct Item {
            id: String,
            name: String,
            account: Account,
        }
        #[derive(Deserialize)]
        struct Account {
            id: String,
        }
        const PER_PAGE: usize = 50;
        let mut zones = Vec::new();
        for page in 1..=40 {
            let items: Vec<Item> = self.get(
                "/zones",
                &[
                    ("status", "active"),
                    ("per_page", &PER_PAGE.to_string()),
                    ("page", &page.to_string()),
                ],
                "list your domains",
                ZONE_PERMISSION,
            )?;
            let last = items.len() < PER_PAGE;
            zones.extend(items.into_iter().map(|z| Zone {
                id: z.id,
                name: z.name,
                account_id: z.account.id,
            }));
            if last {
                break;
            }
        }
        Ok(zones)
    }

    /// Fails when the token cannot see tunnels in this account.
    pub fn probe_tunnels(&self, account: &str) -> Result<()> {
        self.call(
            Method::GET,
            &format!("/accounts/{account}/cfd_tunnel"),
            &[("per_page", "1"), ("is_deleted", "false")],
            None,
            "list tunnels",
            TUNNEL_PERMISSION,
        )
        .map(drop)
    }

    /// Fails when the token cannot see DNS records in this zone.
    pub fn probe_dns(&self, zone: &str) -> Result<()> {
        self.call(
            Method::GET,
            &format!("/zones/{zone}/dns_records"),
            &[("per_page", "1")],
            None,
            "list DNS records",
            DNS_PERMISSION,
        )
        .map(drop)
    }

    // ---- tunnels ----

    pub fn find_tunnel(&self, account: &str, name: &str) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Item {
            id: String,
            name: String,
        }
        let items: Vec<Item> = self.get(
            &format!("/accounts/{account}/cfd_tunnel"),
            &[("name", name), ("is_deleted", "false")],
            "look up the tunnel",
            TUNNEL_PERMISSION,
        )?;
        Ok(items.into_iter().find(|t| t.name == name).map(|t| t.id))
    }

    pub fn create_tunnel(&self, account: &str, name: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Created {
            id: String,
        }
        let action = "create the tunnel";
        let value = self.call(
            Method::POST,
            &format!("/accounts/{account}/cfd_tunnel"),
            &[],
            Some(&json!({ "name": name, "config_src": "cloudflare" })),
            action,
            TUNNEL_PERMISSION,
        )?;
        parse::<Created>(value, action).map(|t| t.id)
    }

    /// Whether a tunnel exists and has not been deleted.
    pub fn tunnel_exists(&self, account: &str, tunnel: &str) -> Result<bool> {
        let found = self.call(
            Method::GET,
            &format!("/accounts/{account}/cfd_tunnel/{tunnel}"),
            &[],
            None,
            "look up the tunnel",
            TUNNEL_PERMISSION,
        );
        match found {
            Ok(value) => Ok(value["deleted_at"].is_null()),
            Err(e) if status_of(&e) == Some(404) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn tunnel_token(&self, account: &str, tunnel: &str) -> Result<String> {
        self.get(
            &format!("/accounts/{account}/cfd_tunnel/{tunnel}/token"),
            &[],
            "read the tunnel's connector token",
            TUNNEL_PERMISSION,
        )
    }

    pub fn delete_tunnel(&self, account: &str, tunnel: &str) -> Result<()> {
        let path = format!("/accounts/{account}/cfd_tunnel/{tunnel}");
        // A tunnel with live connections cannot be deleted, and a connector
        // that was just stopped still counts for a while.
        self.call(
            Method::DELETE,
            &format!("{path}/connections"),
            &[],
            None,
            "close the tunnel's connections",
            TUNNEL_PERMISSION,
        )?;
        self.call(
            Method::DELETE,
            &path,
            &[],
            None,
            "delete the tunnel",
            TUNNEL_PERMISSION,
        )
        .map(drop)
    }

    /// The tunnel's `config` object as stored: ingress plus any settings made
    /// in the dashboard. Empty object for a tunnel never configured.
    pub fn tunnel_config(&self, account: &str, tunnel: &str) -> Result<Value> {
        let value = self.call(
            Method::GET,
            &format!("/accounts/{account}/cfd_tunnel/{tunnel}/configurations"),
            &[],
            None,
            "read the tunnel's routes",
            TUNNEL_PERMISSION,
        )?;
        Ok(match value.get("config") {
            Some(config) if config.is_object() => config.clone(),
            _ => json!({}),
        })
    }

    /// Replaces the whole configuration; pass a modified [`Self::tunnel_config`].
    pub fn put_tunnel_config(&self, account: &str, tunnel: &str, config: &Value) -> Result<()> {
        self.call(
            Method::PUT,
            &format!("/accounts/{account}/cfd_tunnel/{tunnel}/configurations"),
            &[],
            Some(&json!({ "config": config })),
            "update the tunnel's routes",
            TUNNEL_PERMISSION,
        )
        .map(drop)
    }

    // ---- DNS ----

    /// The records that decide where `hostname` points.
    pub fn address_records(&self, zone: &str, hostname: &str) -> Result<Vec<Record>> {
        let items: Vec<Value> = self.get(
            &format!("/zones/{zone}/dns_records"),
            &[("name.exact", hostname), ("per_page", "100")],
            "list DNS records",
            DNS_PERMISSION,
        )?;
        Ok(items
            .into_iter()
            // Never act on a neighbour, whatever the filter returned.
            .filter(|r| {
                r["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(hostname))
            })
            .filter_map(Record::parse)
            .filter(|r| ADDRESS_TYPES.contains(&r.kind.as_str()))
            .collect())
    }

    /// Apply a change atomically and return the change that undoes it.
    pub fn change_dns(&self, zone: &str, change: DnsChange) -> Result<DnsChange> {
        if change.is_empty() {
            return Ok(DnsChange::default());
        }
        let mut body = serde_json::Map::new();
        if !change.delete.is_empty() {
            let ids: Vec<Value> = change
                .delete
                .iter()
                .map(|r| json!({ "id": r.id }))
                .collect();
            body.insert("deletes".into(), ids.into());
        }
        if let Some((record, new)) = &change.patch {
            let mut new = new.clone();
            new["id"] = json!(record.id);
            body.insert("patches".into(), json!([new]));
        }
        if !change.post.is_empty() {
            body.insert("posts".into(), change.post.clone().into());
        }
        let result = self.call(
            Method::POST,
            &format!("/zones/{zone}/dns_records/batch"),
            &[],
            Some(&Value::Object(body)),
            "update DNS records",
            DNS_PERMISSION,
        )?;
        let created = result["posts"].as_array().cloned().unwrap_or_default();
        Ok(DnsChange {
            delete: created.into_iter().filter_map(Record::parse).collect(),
            patch: change.patch.map(|(old, _)| {
                let body = old.body();
                (old, body)
            }),
            post: change.delete.iter().map(Record::body).collect(),
        })
    }
}

fn parse<T: DeserializeOwned>(value: Value, action: &str) -> Result<T> {
    // The serde error is dropped on purpose: it can quote a secret.
    serde_json::from_value(value)
        .map_err(|_| anyhow!("Cloudflare sent an unexpected answer when asked to {action}"))
}

/// The innermost cause: reqwest's outer message is only the URL.
pub fn root_cause(error: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = error;
    while let Some(next) = cause.source() {
        cause = next;
    }
    if error.is_timeout() {
        return "timed out".to_string();
    }
    cause.to_string()
}
