//! Editing a tunnel's ingress list without disturbing what is already there.
//!
//! Cloudflare replaces the whole configuration on every write, and rules are
//! matched top to bottom, so both content and order have to survive.

use anyhow::Result;
use serde_json::{json, Value};

fn rules(config: &Value) -> Vec<Value> {
    config["ingress"].as_array().cloned().unwrap_or_default()
}

fn text<'a>(rule: &'a Value, key: &str) -> &'a str {
    rule[key].as_str().unwrap_or_default()
}

/// A rule for every path. Path rules are always the user's: webhookr never
/// creates one.
fn whole_host(rule: &Value) -> bool {
    text(rule, "path").is_empty()
}

fn is_for(rule: &Value, hostname: &str) -> bool {
    text(rule, "hostname").eq_ignore_ascii_case(hostname)
}

/// Whether `rule` would swallow all traffic for `hostname` without naming it:
/// the catch-all, or a wildcard above it.
fn shadows(rule: &Value, hostname: &str) -> bool {
    if !whole_host(rule) {
        return false;
    }
    let pattern = text(rule, "hostname").to_ascii_lowercase();
    match pattern.strip_prefix('*') {
        Some(suffix) => hostname.ends_with(suffix),
        None => pattern.is_empty(),
    }
}

/// Send `hostname` to `service`, keeping every other rule and any
/// `originRequest` settings on this one. A rule webhookr does not know about
/// (`!ours`) is only replaced with `force`.
pub fn set(
    config: &mut Value,
    hostname: &str,
    service: &str,
    ours: bool,
    force: bool,
) -> Result<()> {
    let mut rules = rules(config);
    let current = rules
        .iter()
        .position(|r| is_for(r, hostname) && whole_host(r));
    let mut rule = match current {
        Some(at) => {
            let existing = text(&rules[at], "service");
            if existing != service && !ours && !force {
                return Err(super::Taken(format!(
                    "{hostname} is already routed to {existing} by a rule webhookr did not create. \
                     Use another hostname, or remove that rule in the Cloudflare dashboard first"
                ))
                .into());
            }
            rules.remove(at)
        }
        None => json!({ "hostname": hostname }),
    };
    rule["service"] = json!(service);

    let shadow = rules
        .iter()
        .position(|r| shadows(r, hostname))
        .unwrap_or(rules.len());
    // Path rules for this host have to stay above it to keep working.
    let at = match current {
        Some(at) => at.min(shadow),
        None => shadow,
    };
    rules.insert(at, rule);
    store(config, rules);
    Ok(())
}

/// Drop the rule for `hostname`. Path rules for it were made by the user and
/// stay.
pub fn remove(config: &mut Value, hostname: &str) {
    let mut rules = rules(config);
    rules.retain(|r| !(is_for(r, hostname) && whole_host(r)));
    store(config, rules);
}

/// Hostnames with a rule, for telling the user's own rules from ours.
pub fn hostnames(config: &Value) -> Vec<String> {
    rules(config)
        .iter()
        .map(|r| text(r, "hostname").to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}

fn store(config: &mut Value, mut rules: Vec<Value>) {
    // cloudflared rejects a list that does not end in a catch-all. One the
    // user set to something other than 404 is kept.
    let closed = rules
        .last()
        .is_some_and(|r| text(r, "hostname").is_empty() && whole_host(r));
    if !closed {
        rules.push(json!({ "service": "http_status:404" }));
    }
    config["ingress"] = Value::Array(rules);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(config: &Value) -> Vec<String> {
        rules(config)
            .iter()
            .map(|r| {
                format!(
                    "{}{}={}",
                    text(r, "hostname"),
                    text(r, "path"),
                    text(r, "service")
                )
            })
            .collect()
    }

    #[test]
    fn the_first_rule_gets_a_404_catch_all_after_it() {
        let mut config = json!({});
        set(
            &mut config,
            "a.example.com",
            "http://localhost:1",
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            order(&config),
            ["a.example.com=http://localhost:1", "=http_status:404"]
        );
        remove(&mut config, "a.example.com");
        assert_eq!(order(&config), ["=http_status:404"]);
    }

    #[test]
    fn foreign_rules_settings_and_catch_all_survive() {
        let mut config = json!({
            "originRequest": { "connectTimeout": 10 },
            "warp-routing": { "enabled": true },
            "ingress": [
                { "hostname": "ssh.example.com", "service": "ssh://localhost:22" },
                { "hostname": "app.example.com", "path": "/api", "service": "http://localhost:7" },
                { "hostname": "*.example.com", "service": "http://localhost:80", "originRequest": { "noTLSVerify": true } },
                { "service": "http://localhost:81" },
            ]
        });
        set(
            &mut config,
            "app.example.com",
            "http://localhost:1",
            false,
            false,
        )
        .unwrap();
        // Above the wildcard, or it would never match; below its own path rule.
        assert_eq!(
            order(&config),
            [
                "ssh.example.com=ssh://localhost:22",
                "app.example.com/api=http://localhost:7",
                "app.example.com=http://localhost:1",
                "*.example.com=http://localhost:80",
                "=http://localhost:81",
            ]
        );
        assert_eq!(config["originRequest"]["connectTimeout"], 10);
        assert_eq!(config["warp-routing"]["enabled"], true);
        assert_eq!(config["ingress"][3]["originRequest"]["noTLSVerify"], true);

        remove(&mut config, "app.example.com");
        assert_eq!(
            order(&config),
            [
                "ssh.example.com=ssh://localhost:22",
                "app.example.com/api=http://localhost:7",
                "*.example.com=http://localhost:80",
                "=http://localhost:81",
            ]
        );
    }

    #[test]
    fn updating_keeps_origin_settings_and_position() {
        let mut config = json!({ "ingress": [
            { "hostname": "a.example.com", "service": "https://localhost:1", "originRequest": { "noTLSVerify": true } },
            { "hostname": "b.example.com", "service": "http://localhost:2" },
            { "service": "http_status:404" },
        ]});
        set(
            &mut config,
            "a.example.com",
            "https://localhost:9",
            true,
            false,
        )
        .unwrap();
        assert_eq!(config["ingress"][0]["service"], "https://localhost:9");
        assert_eq!(config["ingress"][0]["originRequest"]["noTLSVerify"], true);
        assert_eq!(config["ingress"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_foreign_rule_for_the_same_host_needs_force() {
        let original = json!({ "ingress": [
            { "hostname": "a.example.com", "service": "http://localhost:1" },
            { "service": "http_status:404" },
        ]});
        let mut config = original.clone();
        let error = set(
            &mut config,
            "a.example.com",
            "http://localhost:2",
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("http://localhost:1"), "{error}");
        assert_eq!(config, original);
        set(
            &mut config,
            "a.example.com",
            "http://localhost:2",
            false,
            true,
        )
        .unwrap();
        assert_eq!(config["ingress"][0]["service"], "http://localhost:2");
    }
}
