//! Zot's configuration file and accounts.

use anyhow::{Context, Result};
use serde_json::json;

/// The full image, not `zot-minimal`: only the full one has the events
/// extension. Pinned by digest because it is reachable from the internet and
/// should change only with a webhookr release.
pub const IMAGE: &str = "ghcr.io/project-zot/zot:v2.1.24@sha256:d8e106547699efc16c0267d7ff29efd7b17d93ecfc8c3b4d76437c2a690d9030";

/// Pushes images; cannot delete them.
pub const CI_USER: &str = "ci";
/// Pulls images; used by this server.
pub const DEPLOY_USER: &str = "deploy";

/// Version-like tags kept per repository, newest pushes first.
const KEEP_PUSHED: u32 = 30;
/// Also kept: the tags pulled most recently, which includes what runs here.
const KEEP_PULLED: u32 = 10;

/// Paths inside the container.
pub const CONF_DIR: &str = "/etc/zot/conf";
pub const TLS_DIR: &str = "/etc/zot/tls";
pub const DATA_DIR: &str = "/var/lib/registry";

/// Render `config.json`. Contains the event token, so the file is private.
pub fn render_config(port: u16, events_url: &str, event_token: &str) -> String {
    let config = json!({
        "distSpecVersion": "1.1.1",
        "storage": {
            "rootDirectory": DATA_DIR,
            "dedupe": true,
            "gc": true,
            // Longer than a slow upload: blobs of an unfinished push are
            // unreferenced until its manifest arrives.
            "gcDelay": "2h",
            "gcInterval": "24h",
            "retention": {
                "delay": "24h",
                "policies": [{
                    "repositories": ["**"],
                    "deleteReferrers": true,
                    "deleteUntagged": true,
                    // The first rule whose pattern matches decides, and a tag
                    // no rule matches is DELETED, so the last one must match
                    // everything. Names without a digit (`latest`, `main`,
                    // `production`) are moving pointers that may be pushed
                    // rarely and are still in use: always kept.
                    "keepTags": [
                        { "patterns": ["^[^0-9]+$"] },
                        {
                            "patterns": [".*"],
                            "mostRecentlyPushedCount": KEEP_PUSHED,
                            "mostRecentlyPulledCount": KEEP_PULLED,
                        },
                    ],
                }],
            },
        },
        "http": {
            "address": "0.0.0.0",
            "port": port.to_string(),
            "realm": "webhookr registry",
            // Without this Zot refuses the manifests a plain `docker push`
            // sends; it accepts only OCI ones by default.
            "compat": ["docker2s2"],
            "tls": {
                "cert": format!("{TLS_DIR}/tls.crt"),
                "key": format!("{TLS_DIR}/tls.key"),
            },
            "auth": {
                "htpasswd": { "path": format!("{CONF_DIR}/htpasswd") },
                // Seconds to hold back the answer to a wrong password.
                "failDelay": 2,
            },
            "accessControl": {
                "repositories": {
                    "**": {
                        "policies": [
                            {
                                "users": [CI_USER],
                                // `read`: a push first asks which layers exist.
                                // `update`: moving a tag such as `latest`.
                                "actions": ["read", "create", "update"],
                            },
                            { "users": [DEPLOY_USER], "actions": ["read"] },
                        ],
                        // No `anonymousPolicy`, and nothing for unlisted users.
                        "defaultPolicy": [],
                    },
                },
            },
        },
        "log": { "level": "info" },
        "extensions": {
            "events": {
                "enable": true,
                "sinks": [{
                    "type": "http",
                    "address": events_url,
                    "timeout": "10s",
                    "credentials": { "token": event_token },
                }],
            },
        },
    });
    serde_json::to_string_pretty(&config).unwrap_or_default()
}

/// Where Zot reaches the webhook listener. The container shares the host's
/// network, so a wildcard or loopback listener is at loopback.
pub fn events_url(listen_addr: &str) -> String {
    let port = crate::config::listen_port(listen_addr);
    let host = listen_addr
        .rsplit_once(':')
        .map(|(host, _)| host.trim())
        .unwrap_or_default();
    let host = match host {
        "" | "0.0.0.0" | "[::]" | "localhost" => "127.0.0.1",
        other => other,
    };
    format!("http://{host}:{port}/registry/events")
}

/// One `htpasswd` line.
pub fn account(username: &str, password: &str) -> Result<String> {
    // Zot checks the hash on every request of every push, so a high cost makes
    // pushes slow. The passwords are random 122-bit values, which no cost
    // factor makes easier or harder to guess.
    const COST: u32 = 6;
    let hash = bcrypt::hash(password, COST).context("failed to hash the registry password")?;
    Ok(format!("{username}:{hash}"))
}

/// Replace one account's line, leaving the others as they are.
pub fn replace_account(htpasswd: &str, username: &str, line: &str) -> String {
    let prefix = format!("{username}:");
    let mut out: Vec<&str> = htpasswd
        .lines()
        .filter(|l| !l.starts_with(&prefix) && !l.trim().is_empty())
        .collect();
    out.push(line);
    out.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered() -> serde_json::Value {
        serde_json::from_str(&render_config(
            5443,
            "http://127.0.0.1:9000/registry/events",
            "tok",
        ))
        .unwrap()
    }

    #[test]
    fn nobody_gets_in_without_an_account_and_nobody_can_delete() {
        let config = rendered();
        let access = &config["http"]["accessControl"];
        assert!(access.get("adminPolicy").is_none());
        let repos = &access["repositories"]["**"];
        assert!(repos.get("anonymousPolicy").is_none());
        assert_eq!(repos["defaultPolicy"], json!([]));
        assert!(!repos.to_string().contains("delete"));
        assert_eq!(repos["policies"][1]["actions"], json!(["read"]));
    }

    #[test]
    fn the_last_retention_rule_matches_every_tag() {
        let config = rendered();
        let rules = config["storage"]["retention"]["policies"][0]["keepTags"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(rules.last().unwrap()["patterns"], json!([".*"]));
    }

    #[test]
    fn events_go_to_the_address_the_daemon_listens_on() {
        for addr in ["0.0.0.0:9000", "127.0.0.1:9000", "[::]:9000"] {
            assert_eq!(events_url(addr), "http://127.0.0.1:9000/registry/events");
        }
        assert_eq!(
            events_url("10.0.0.5:81"),
            "http://10.0.0.5:81/registry/events"
        );
        assert_eq!(
            events_url("[::1]:9000"),
            "http://[::1]:9000/registry/events"
        );
    }

    #[test]
    fn rotating_one_account_keeps_the_other() {
        let line = account("ci", "new").unwrap();
        let out = replace_account("ci:old\ndeploy:kept\n", "ci", &line);
        assert!(out.contains("deploy:kept\n"));
        assert!(!out.contains("ci:old"));
        let hash = out
            .lines()
            .find_map(|l| l.strip_prefix("ci:"))
            .unwrap()
            .to_string();
        assert!(bcrypt::verify("new", &hash).unwrap());
    }
}
