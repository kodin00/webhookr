//! The whole module against a stand-in Cloudflare on loopback.

use super::*;
use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const TOKEN: &str = "cf-test-token-0123456789";
const TUNNEL_SECRET: &str = "eyJ-connector-secret";

#[derive(Default)]
struct World {
    zones: Vec<Value>,
    tunnels: BTreeMap<String, Value>,
    configs: BTreeMap<String, Value>,
    records: Vec<Value>,
    /// `METHOD path` of every API request.
    calls: Vec<String>,
    /// Requests whose `METHOD path` contains the key get this status.
    fail: BTreeMap<String, u16>,
    ips: [String; 2],
    next: usize,
}

impl World {
    fn record(&self, name: &str) -> Vec<&Value> {
        self.records.iter().filter(|r| r["name"] == name).collect()
    }
    fn add_record(&mut self, mut record: Value) {
        self.next += 1;
        record["id"] = json!(format!("rec{}", self.next));
        self.records.push(record);
    }
}

type Shared = Arc<Mutex<World>>;

fn ok(result: Value) -> (StatusCode, String) {
    (
        StatusCode::OK,
        json!({ "success": true, "errors": [], "result": result }).to_string(),
    )
}

fn refuse(status: u16, code: u32, message: &str) -> (StatusCode, String) {
    (
        StatusCode::from_u16(status).unwrap(),
        json!({ "success": false, "errors": [{ "code": code, "message": message }], "result": null }).to_string(),
    )
}

fn serve(
    world: &mut World,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: Value,
) -> (StatusCode, String) {
    let path = uri.path();
    if let Some(which) = path.strip_prefix("/ip/") {
        let ip = world.ips[which.parse::<usize>().unwrap()].clone();
        return if ip.is_empty() {
            (StatusCode::SERVICE_UNAVAILABLE, String::new())
        } else {
            (StatusCode::OK, format!("{ip}\n"))
        };
    }
    let call = format!("{method} {path}");
    world.calls.push(call.clone());
    let sent = headers["authorization"].to_str().unwrap();
    if sent != format!("Bearer {TOKEN}") {
        // Echoing the token is the worst a server could do to our errors.
        return refuse(403, 9109, &format!("Invalid access token {sent}"));
    }
    if let Some((_, status)) = world.fail.iter().find(|(key, _)| call.contains(*key)) {
        return refuse(*status, 10000, "Authentication error");
    }
    let query: BTreeMap<String, String> =
        serde_urlencoded::from_str(uri.query().unwrap_or_default()).unwrap();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method.as_str(), parts.as_slice()) {
        ("GET", ["zones"]) => ok(json!(world.zones)),
        ("GET", ["accounts", _, "cfd_tunnel"]) => ok(world
            .tunnels
            .values()
            .filter(|t| t["deleted_at"].is_null())
            .filter(|t| query.get("name").is_none_or(|n| t["name"] == *n))
            .cloned()
            .collect()),
        ("POST", ["accounts", _, "cfd_tunnel"]) => {
            assert_eq!(body["config_src"], "cloudflare");
            world.next += 1;
            let id = format!("tunnel-{}", world.next);
            let tunnel = json!({ "id": id, "name": body["name"], "deleted_at": null, "token": TUNNEL_SECRET });
            world.tunnels.insert(id, tunnel.clone());
            ok(tunnel)
        }
        ("GET", ["accounts", _, "cfd_tunnel", id]) => match world.tunnels.get(*id) {
            Some(tunnel) => ok(tunnel.clone()),
            None => refuse(404, 1003, "Tunnel not found"),
        },
        ("DELETE", ["accounts", _, "cfd_tunnel", id]) => {
            world.tunnels.get_mut(*id).unwrap()["deleted_at"] = json!("2026-01-01T00:00:00Z");
            ok(json!({}))
        }
        ("DELETE", ["accounts", _, "cfd_tunnel", _, "connections"]) => ok(Value::Null),
        ("GET", ["accounts", _, "cfd_tunnel", _, "token"]) => ok(json!(TUNNEL_SECRET)),
        ("GET", ["accounts", _, "cfd_tunnel", id, "configurations"]) => {
            ok(json!({ "tunnel_id": id, "config": world.configs.get(*id) }))
        }
        ("PUT", ["accounts", _, "cfd_tunnel", id, "configurations"]) => {
            let last = body["config"]["ingress"]
                .as_array()
                .unwrap()
                .last()
                .unwrap();
            assert!(last["hostname"].is_null(), "no catch-all at the end");
            world.configs.insert(id.to_string(), body["config"].clone());
            ok(body)
        }
        ("GET", ["zones", _, "dns_records"]) => ok(world
            .records
            .iter()
            .filter(|r| query.get("name.exact").is_none_or(|n| r["name"] == *n))
            .cloned()
            .collect()),
        ("POST", ["zones", _, "dns_records", "batch"]) => {
            for gone in body["deletes"].as_array().into_iter().flatten() {
                world.records.retain(|r| r["id"] != gone["id"]);
            }
            for new in body["patches"].as_array().into_iter().flatten() {
                let old = world.records.iter_mut().find(|r| r["id"] == new["id"]);
                let old = old.unwrap().as_object_mut().unwrap();
                old.extend(new.as_object().unwrap().clone());
            }
            let mut posts = Vec::new();
            for new in body["posts"].as_array().into_iter().flatten() {
                world.add_record(new.clone());
                posts.push(world.records.last().unwrap().clone());
            }
            ok(json!({ "posts": posts }))
        }
        _ => refuse(404, 7003, &format!("no such route in the mock: {call}")),
    }
}

#[derive(Default)]
struct FakeConnector {
    starts: Arc<Mutex<Vec<String>>>,
    fail: Arc<Mutex<bool>>,
}

impl Connector for FakeConnector {
    fn start(&self, token: &str, _log: Log) -> Result<()> {
        if *self.fail.lock().unwrap() {
            bail!("Docker is not installed");
        }
        self.starts.lock().unwrap().push(token.to_string());
        Ok(())
    }
    fn remove(&self, _log: Log) -> Result<()> {
        self.starts.lock().unwrap().clear();
        Ok(())
    }
    fn connected(&self) -> bool {
        !self.starts.lock().unwrap().is_empty()
    }
}

/// A mock Cloudflare, private config and state directories, and an [`Env`]
/// that talks to them.
struct Rig {
    env: Env,
    world: Shared,
    starts: Arc<Mutex<Vec<String>>>,
    no_docker: Arc<Mutex<bool>>,
    dir: std::path::PathBuf,
    _runtime: tokio::runtime::Runtime,
    _locks: [MutexGuard<'static, ()>; 2],
}

impl Rig {
    fn new() -> Self {
        let locks = [
            crate::util::CONFIG_DIR_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            crate::util::STATE_DIR_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        ];
        let dir = std::env::temp_dir().join(format!("webhookr-cf-{}", uuid::Uuid::new_v4()));
        std::env::set_var("WEBHOOKR_CONFIG_DIR", dir.join("config"));
        std::env::set_var("WEBHOOKR_STATE_DIR", dir.join("state"));

        let world: Shared = Arc::new(Mutex::new(World {
            zones: vec![
                json!({ "id": "zone1", "name": "example.com", "account": { "id": "acc1" } }),
            ],
            ips: ["8.8.8.8".into(), "8.8.8.8".into()],
            ..Default::default()
        }));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let shared = world.clone();
        runtime.spawn(async move {
            let app = axum::Router::new().fallback(
                move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| async move {
                    let body = serde_json::from_slice::<Value>(&body).unwrap_or_default();
                    let mut world = shared.lock().unwrap_or_else(|e| e.into_inner());
                    serve(&mut world, &method, &uri, &headers, body)
                },
            );
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
        let connector = FakeConnector::default();
        Self {
            starts: connector.starts.clone(),
            no_docker: connector.fail.clone(),
            env: Env {
                api_base: base.clone(),
                ip_sources: [format!("{base}/ip/0"), format!("{base}/ip/1")],
                connector: Box::new(connector),
            },
            world,
            dir,
            _runtime: runtime,
            _locks: locks,
        }
    }

    /// Already connected, with the request log cleared.
    fn connected() -> Self {
        let rig = Self::new();
        rig.connect().unwrap();
        rig.world().calls.clear();
        rig
    }

    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }

    fn connect(&self) -> Result<()> {
        self.env.connect(TOKEN, &zone(), &|_| {})
    }

    fn tunnel(&self) -> TunnelConfig {
        config::load_config().unwrap().cloudflare_tunnel.unwrap()
    }

    fn target(&self) -> String {
        target_of(&self.tunnel().tunnel_id)
    }

    fn ingress(&self) -> Vec<String> {
        let id = self.tunnel().tunnel_id;
        let world = self.world();
        let rules = world.configs[&id]["ingress"].as_array().unwrap();
        rules
            .iter()
            .map(|r| {
                format!(
                    "{}={}",
                    r["hostname"].as_str().unwrap_or("*"),
                    r["service"].as_str().unwrap()
                )
            })
            .collect()
    }

    fn add(&self, hostname: &str, service: &str, force: bool) -> Result<()> {
        let route = Route {
            hostname: hostname.into(),
            service: service.into(),
            project_id: String::new(),
        };
        self.env.add_route(route, force)
    }

    fn writes(&self) -> Vec<String> {
        self.world()
            .calls
            .iter()
            .filter(|c| !c.starts_with("GET"))
            .cloned()
            .collect()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        std::env::remove_var("WEBHOOKR_CONFIG_DIR");
        std::env::remove_var("WEBHOOKR_STATE_DIR");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn zone() -> Zone {
    Zone {
        id: "zone1".into(),
        name: "example.com".into(),
        account_id: "acc1".into(),
    }
}

fn foreign(kind: &str, name: &str, content: &str) -> Value {
    json!({ "type": kind, "name": name, "content": content, "proxied": false, "ttl": 300, "comment": "mine" })
}

#[test]
fn verify_lists_zones_and_names_what_is_missing() {
    let rig = Rig::new();
    assert_eq!(rig.env.verify_token(TOKEN).unwrap(), [zone()]);
    assert!(rig.writes().is_empty());

    for (path, permission) in [
        ("GET /accounts/acc1/cfd_tunnel", TUNNEL_PERMISSION),
        ("GET /zones/zone1/dns_records", DNS_PERMISSION),
    ] {
        rig.world().fail = [(path.to_string(), 403)].into();
        let error = format!("{:#}", rig.env.verify_token(TOKEN).unwrap_err());
        assert!(error.contains(permission), "{error}");
    }
    rig.world().fail.clear();
    rig.world().zones.clear();
    let error = format!("{:#}", rig.env.verify_token(TOKEN).unwrap_err());
    assert!(error.contains(ZONE_PERMISSION), "{error}");
}

#[test]
fn verify_skips_accounts_whose_tunnels_are_off_limits() {
    let rig = Rig::new();
    rig.world()
        .zones
        .push(json!({ "id": "zone2", "name": "other.com", "account": { "id": "acc2" } }));
    rig.world().fail = [("/accounts/acc2/".to_string(), 403)].into();
    assert_eq!(rig.env.verify_token(TOKEN).unwrap(), [zone()]);
}

#[test]
fn the_token_is_in_no_error_and_no_config_file() {
    let rig = Rig::new();
    let wrong = "wrong-token-abcdef";
    for result in [
        rig.env.verify_token(wrong).map(drop),
        rig.env.connect(wrong, &zone(), &|_| {}),
        rig.env.verify_token("two words").map(drop),
        rig.env.verify_token("").map(drop),
    ] {
        let error = result.unwrap_err();
        for text in [format!("{error:#}"), format!("{error:?}")] {
            assert!(
                !text.contains(wrong) && !text.contains("two words"),
                "{text}"
            );
        }
    }
    // A refused token must not replace a working one.
    assert_eq!(vault::get(vault::CLOUDFLARE_API_TOKEN).unwrap(), None);

    // An unreachable server.
    let offline = Env {
        api_base: "http://127.0.0.1:1".into(),
        ..Env::production()
    };
    let error = format!("{:?}", offline.verify_token(wrong).unwrap_err());
    assert!(!error.contains(wrong), "{error}");

    rig.connect().unwrap();
    for file in ["config/config.json", "config/vault.json"] {
        let text = std::fs::read_to_string(rig.dir.join(file)).unwrap();
        assert!(!text.contains(TOKEN) && !text.contains(TUNNEL_SECRET));
    }
    assert!(!format!("{:?}", rig.env.status()).contains(TOKEN));
}

#[test]
fn connecting_twice_keeps_one_tunnel() {
    let rig = Rig::new();
    rig.connect().unwrap();
    let first = rig.tunnel();
    rig.connect().unwrap();
    assert_eq!(rig.tunnel(), first);
    assert_eq!(rig.world().tunnels.len(), 1);
    assert_eq!(*rig.starts.lock().unwrap(), [TUNNEL_SECRET, TUNNEL_SECRET]);
    let status = rig.env.status();
    assert!(status.token_stored && status.connector_running);
    assert_eq!(status.zone.as_deref(), Some("example.com"));
}

#[test]
fn an_interrupted_connect_finds_its_tunnel_again() {
    let rig = Rig::new();
    *rig.no_docker.lock().unwrap() = true;
    assert!(rig.connect().is_err());
    assert_eq!(rig.world().tunnels.len(), 1);

    // Died after creating the tunnel, before its id was written down.
    config::update_config(|cfg| {
        tunnel_mut(cfg)?.tunnel_id.clear();
        Ok(())
    })
    .unwrap();
    assert!(rig
        .add("app.example.com", "http://localhost:3000", false)
        .is_err());

    *rig.no_docker.lock().unwrap() = false;
    rig.connect().unwrap();
    assert_eq!(rig.world().tunnels.len(), 1);
    assert!(!rig.tunnel().tunnel_id.is_empty());
}

#[test]
fn a_tunnel_deleted_in_the_dashboard_is_replaced_and_its_routes_restored() {
    let rig = Rig::connected();
    rig.add("app.example.com", "http://localhost:3000", false)
        .unwrap();
    let old = rig.tunnel().tunnel_id;
    rig.world().tunnels.get_mut(&old).unwrap()["deleted_at"] = json!("2026-01-01T00:00:00Z");
    rig.connect().unwrap();
    assert_ne!(rig.tunnel().tunnel_id, old);
    assert_eq!(
        rig.ingress(),
        ["app.example.com=http://localhost:3000", "*=http_status:404"]
    );
    let target = rig.target();
    assert_eq!(rig.world().record("app.example.com")[0]["content"], target);
}

#[test]
fn another_domain_is_refused_while_routes_exist() {
    let rig = Rig::connected();
    let other = Zone {
        id: "zone2".into(),
        name: "other.com".into(),
        account_id: "acc1".into(),
    };
    rig.add("app.example.com", "http://localhost:3000", false)
        .unwrap();
    assert!(rig.env.connect(TOKEN, &other, &|_| {}).is_err());
    assert_eq!(rig.tunnel().zone_name, "example.com");
    rig.env.remove_route("app.example.com").unwrap();
    rig.env.connect(TOKEN, &other, &|_| {}).unwrap();
    assert_eq!(rig.tunnel().zone_name, "other.com");
    assert_eq!(rig.world().tunnels.len(), 1);
}

#[test]
fn a_route_comes_and_goes_without_disturbing_the_dashboard() {
    let rig = Rig::connected();
    let id = rig.tunnel().tunnel_id;
    rig.world().configs.insert(
        id.clone(),
        json!({
            "originRequest": { "connectTimeout": 10 },
            "ingress": [
                { "hostname": "nas.example.com", "service": "http://10.0.0.9:80", "originRequest": { "noTLSVerify": true } },
                { "service": "http_status:404" },
            ]
        }),
    );
    let theirs = rig.world().configs[&id].clone();
    rig.world()
        .add_record(foreign("A", "www.example.com", "9.9.9.9"));

    rig.add("App.Example.com", "http://localhost:3000/", false)
        .unwrap();
    assert_eq!(
        rig.ingress(),
        [
            "nas.example.com=http://10.0.0.9:80",
            "app.example.com=http://localhost:3000",
            "*=http_status:404",
        ]
    );
    {
        let target = rig.target();
        let world = rig.world();
        let record = world.record("app.example.com")[0];
        assert_eq!(record["type"], "CNAME");
        assert_eq!(record["content"], target);
        assert_eq!(record["proxied"], true);
        assert_eq!(record["comment"], MANAGED);
        assert_eq!(world.configs[&id]["originRequest"], theirs["originRequest"]);
        assert_eq!(world.configs[&id]["ingress"][0], theirs["ingress"][0]);
    }

    // Changing the port touches the rule, not DNS.
    rig.world().calls.clear();
    rig.add("app.example.com", "http://localhost:4000", false)
        .unwrap();
    assert_eq!(
        rig.writes(),
        [format!("PUT /accounts/acc1/cfd_tunnel/{id}/configurations")]
    );
    assert_eq!(rig.tunnel().routes.len(), 1);
    assert_eq!(rig.tunnel().routes[0].service, "http://localhost:4000");

    // Repeating it touches nothing.
    rig.world().calls.clear();
    rig.add("app.example.com", "http://localhost:4000", false)
        .unwrap();
    assert!(rig.writes().is_empty());

    rig.env.remove_route("app.example.com").unwrap();
    assert_eq!(rig.world().configs[&id], theirs);
    assert!(rig.world().record("app.example.com").is_empty());
    assert_eq!(rig.world().record("www.example.com").len(), 1);
    assert!(rig.tunnel().routes.is_empty());
    assert!(rig.env.remove_route("app.example.com").is_err());
}

#[test]
fn foreign_dns_is_refused_until_forced() {
    let rig = Rig::connected();
    for record in [
        foreign("A", "app.example.com", "9.9.9.9"),
        foreign("AAAA", "app.example.com", "2001:4860:4860::8888"),
        foreign("TXT", "app.example.com", "keep me"),
    ] {
        rig.world().add_record(record);
    }
    let before = rig.world().records.clone();
    let error = rig
        .add("app.example.com", "http://localhost:3000", false)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("A 9.9.9.9") && error.contains("AAAA") && error.contains("did not create"),
        "{error}"
    );
    assert!(rig.writes().is_empty(), "wrote before checking");
    assert_eq!(rig.world().records, before);
    assert!(rig.tunnel().routes.is_empty());

    rig.add("app.example.com", "http://localhost:3000", true)
        .unwrap();
    let kinds: Vec<_> = rig
        .world()
        .record("app.example.com")
        .iter()
        .map(|r| r["type"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["TXT", "CNAME"]);
}

#[test]
fn another_servers_record_is_not_taken_but_a_dead_ones_is() {
    let rig = Rig::connected();
    rig.world().tunnels.insert(
        "other".into(),
        json!({ "id": "other", "name": "webhookr-b", "deleted_at": null }),
    );
    rig.world().add_record(json!({
        "type": "CNAME", "name": "app.example.com", "content": "other.cfargotunnel.com",
        "proxied": true, "ttl": 1, "comment": MANAGED,
    }));
    let error = rig
        .add("app.example.com", "http://localhost:3000", false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("another webhookr server"), "{error}");

    rig.world().tunnels.remove("other");
    rig.add("app.example.com", "http://localhost:3000", false)
        .unwrap();
    let target = rig.target();
    let world = rig.world();
    let records = world.record("app.example.com");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["content"], target);
}

#[test]
fn a_failure_halfway_puts_everything_back() {
    let rig = Rig::connected();
    let id = rig.tunnel().tunnel_id;
    rig.add("app.example.com", "http://localhost:3000", false)
        .unwrap();
    rig.world()
        .add_record(foreign("A", "new.example.com", "9.9.9.9"));
    let snapshot = |rig: &Rig| {
        let world = rig.world();
        (world.configs[&id].clone(), world.records.clone())
    };
    let before = snapshot(&rig);

    // DNS refuses after the rule was written.
    rig.world().fail = [("dns_records/batch".to_string(), 403)].into();
    let error = format!(
        "{:#}",
        rig.add("new.example.com", "http://localhost:4000", true)
            .unwrap_err()
    );
    assert!(error.contains(DNS_PERMISSION), "{error}");
    assert_eq!(snapshot(&rig), before);
    assert_eq!(rig.tunnel().routes.len(), 1);

    // The rule cannot be dropped after DNS was.
    rig.world().fail = [("PUT ".to_string(), 500)].into();
    assert!(rig.env.remove_route("app.example.com").is_err());
    rig.world().fail.clear();
    assert_eq!(rig.world().record("app.example.com").len(), 1);
    assert_eq!(rig.tunnel().routes.len(), 1);
    rig.env.remove_route("app.example.com").unwrap();
}

#[test]
fn the_admin_ui_is_not_published_without_a_password() {
    let rig = Rig::connected();
    for service in ["http://localhost:9001", "http://[::1]:9001"] {
        let error = rig
            .add("admin.example.com", service, true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("password"), "{error}");
    }
    assert!(rig.world().calls.is_empty(), "contacted Cloudflare");
    config::update_config(|cfg| {
        cfg.web.password_hash = "$2b$12$x".into();
        Ok(())
    })
    .unwrap();
    rig.add("admin.example.com", "http://localhost:9001", false)
        .unwrap();
    assert_eq!(rig.env.status().last_error, None);

    // Taking the password away again is flagged, and repair will not republish.
    config::update_config(|cfg| {
        cfg.web.password_hash.clear();
        Ok(())
    })
    .unwrap();
    assert!(rig
        .env
        .status()
        .last_error
        .unwrap()
        .contains("admin.example.com"));
}

#[test]
fn hostnames_outside_the_domain_are_refused() {
    let rig = Rig::connected();
    for hostname in ["app.other.com", "badexample.com", "app"] {
        assert!(rig.add(hostname, "http://localhost:3000", true).is_err());
        assert!(rig.env.set_direct_record(hostname, true, true).is_err());
    }
    assert!(rig.writes().is_empty());
}

#[test]
fn routes_added_at_once_all_survive() {
    let rig = Rig::connected();
    std::thread::scope(|scope| {
        for n in 0..6 {
            let rig = &rig.env;
            scope.spawn(move || {
                let route = Route {
                    hostname: format!("app{n}.example.com"),
                    service: format!("http://localhost:{}", 3000 + n),
                    project_id: String::new(),
                };
                rig.add_route(route, false).unwrap();
            });
        }
    });
    assert_eq!(rig.tunnel().routes.len(), 6);
    assert_eq!(rig.ingress().len(), 7);
}

#[test]
fn direct_records_are_dns_only_and_respect_owners() {
    let rig = Rig::connected();
    rig.env
        .set_direct_record("registry.example.com", true, false)
        .unwrap();
    {
        let world = rig.world();
        let record = world.record("registry.example.com")[0];
        assert_eq!(record["type"], "A");
        assert_eq!(record["content"], "8.8.8.8");
        assert_eq!(record["proxied"], false);
        assert_eq!(record["ttl"], 60);
    }
    assert!(rig
        .add("registry.example.com", "http://localhost:3000", true)
        .is_err());

    rig.world()
        .add_record(foreign("CNAME", "www.example.com", "elsewhere.net"));
    assert!(rig
        .env
        .set_direct_record("www.example.com", false, false)
        .is_err());
    rig.env
        .set_direct_record("www.example.com", false, true)
        .unwrap();
    assert_eq!(rig.world().record("www.example.com")[0]["type"], "A");

    rig.env
        .remove_direct_record("registry.example.com")
        .unwrap();
    assert!(rig.world().record("registry.example.com").is_empty());

    // Someone replaced the record by hand: forget it, but leave theirs.
    rig.world().records.clear();
    rig.world()
        .add_record(foreign("A", "www.example.com", "9.9.9.9"));
    rig.env.remove_direct_record("www.example.com").unwrap();
    assert_eq!(rig.world().record("www.example.com").len(), 1);
    assert!(rig.tunnel().direct_records.is_empty());
}

#[test]
fn public_ip_wants_agreement_and_a_public_address() {
    let rig = Rig::new();
    let with = |a: &str, b: &str| {
        rig.world().ips = [a.into(), b.into()];
        rig.env.public_ip().map(|ip| ip.to_string())
    };
    assert_eq!(with("8.8.8.8", "8.8.8.8").unwrap(), "8.8.8.8");
    assert_eq!(with("", "8.8.8.8").unwrap(), "8.8.8.8");
    assert_eq!(with("100.64.1.1", "8.8.8.8").unwrap(), "8.8.8.8");
    assert!(with("8.8.8.8", "9.9.9.9").is_err());
    assert!(with("", "10.0.0.1").is_err());
    assert!(with("<html>", "2001:db8::1").is_err());
}

#[test]
fn dynamic_dns_is_quiet_until_something_changes() {
    let rig = Rig::connected();
    let mut memory = ddns::Memory::default();
    let start = Instant::now();
    let minute = |n: u64| start + Duration::from_secs(60 * n);
    let api_calls = |rig: &Rig| std::mem::take(&mut rig.world().calls).len();

    // Nothing to do.
    ddns::tick(&rig.env, &mut memory, minute(0));
    assert_eq!(api_calls(&rig), 0);

    // Noticed without a restart.
    rig.env
        .set_direct_record("registry.example.com", true, false)
        .unwrap();
    api_calls(&rig);
    ddns::tick(&rig.env, &mut memory, minute(1));
    assert_eq!(rig.writes().len(), 0);
    assert_eq!(rig.env.status().ddns_ip.as_deref(), Some("8.8.8.8"));
    api_calls(&rig);

    for n in 2..30 {
        ddns::tick(&rig.env, &mut memory, minute(n));
    }
    assert_eq!(api_calls(&rig), 0, "called Cloudflare with nothing to say");

    // One provider alone cannot move the record.
    rig.world().ips[0] = "9.9.9.9".into();
    ddns::tick(&rig.env, &mut memory, minute(30));
    assert_eq!(api_calls(&rig), 0);
    assert!(rig.env.status().last_error.unwrap().contains("9.9.9.9"));

    // An outage of both, then the same address again: still nothing to say.
    rig.world().ips = [String::new(), String::new()];
    ddns::tick(&rig.env, &mut memory, minute(30));
    rig.world().ips = ["8.8.8.8".into(), "8.8.8.8".into()];
    ddns::tick(&rig.env, &mut memory, minute(30));
    assert_eq!(api_calls(&rig), 0);
    assert_eq!(rig.env.status().last_error, None);
    rig.world().ips[0] = "9.9.9.9".into();

    rig.world().ips[1] = "9.9.9.9".into();
    ddns::tick(&rig.env, &mut memory, minute(31));
    assert_eq!(
        rig.world().record("registry.example.com")[0]["content"],
        "9.9.9.9"
    );
    let status = rig.env.status();
    assert_eq!(status.ddns_ip.as_deref(), Some("9.9.9.9"));
    assert_eq!(status.last_error, None);
    api_calls(&rig);

    // An edit made elsewhere is repaired by the hourly pass.
    rig.world().records[0]["content"] = json!("1.1.1.1");
    ddns::tick(&rig.env, &mut memory, minute(60));
    assert_eq!(api_calls(&rig), 0);
    ddns::tick(&rig.env, &mut memory, minute(92));
    assert_eq!(
        rig.world().record("registry.example.com")[0]["content"],
        "9.9.9.9"
    );
}

#[test]
fn dynamic_dns_backs_off_and_leaves_foreign_records_alone() {
    let rig = Rig::connected();
    rig.env
        .set_direct_record("registry.example.com", true, false)
        .unwrap();
    let mut memory = ddns::Memory::default();
    let start = Instant::now();
    rig.world().fail = [("dns_records".to_string(), 500)].into();
    let mut attempts = 0;
    for n in 0..60 {
        rig.world().calls.clear();
        ddns::tick(&rig.env, &mut memory, start + Duration::from_secs(60 * n));
        attempts += usize::from(!rig.world().calls.is_empty());
    }
    assert!(
        (5..=9).contains(&attempts),
        "{attempts} attempts in an hour"
    );
    assert!(rig.env.status().last_error.is_some());

    // The user took the record over.
    rig.world().fail.clear();
    rig.world().records[0]["comment"] = json!("mine now");
    rig.world().records[0]["content"] = json!("1.1.1.1");
    let later = start + Duration::from_secs(7200);
    ddns::tick(&rig.env, &mut memory, later);
    assert_eq!(rig.world().records[0]["content"], "1.1.1.1");
    assert!(rig
        .env
        .status()
        .last_error
        .unwrap()
        .contains("did not create"));
}

#[test]
fn disconnect_removes_only_what_webhookr_made() {
    let rig = Rig::connected();
    rig.add("app.example.com", "http://localhost:3000", false)
        .unwrap();
    rig.env
        .set_direct_record("registry.example.com", true, false)
        .unwrap();
    rig.world()
        .add_record(foreign("A", "www.example.com", "9.9.9.9"));
    let id = rig.tunnel().tunnel_id;
    rig.env.disconnect(false, &|_| {}).unwrap();
    {
        let world = rig.world();
        assert_eq!(world.records.len(), 1);
        assert_eq!(world.records[0]["name"], "www.example.com");
        assert!(!world.tunnels[&id]["deleted_at"].is_null());
    }
    assert_eq!(config::load_config().unwrap().cloudflare_tunnel, None);
    assert_eq!(rig.env.status(), Status::default());
}

#[test]
fn disconnect_keeps_a_tunnel_with_the_users_own_routes() {
    let rig = Rig::connected();
    let id = rig.tunnel().tunnel_id;
    rig.world().configs.insert(
        id.clone(),
        json!({ "ingress": [
            { "hostname": "nas.example.com", "service": "http://10.0.0.9:80" },
            { "service": "http_status:404" },
        ]}),
    );
    rig.env.disconnect(false, &|_| {}).unwrap();
    assert!(rig.world().tunnels[&id]["deleted_at"].is_null());
}

#[test]
fn a_revoked_token_blocks_disconnect_unless_forced() {
    let rig = Rig::connected();
    rig.add("app.example.com", "http://localhost:3000", false)
        .unwrap();
    rig.world().fail = [("/".to_string(), 403)].into();
    assert!(rig.env.disconnect(false, &|_| {}).is_err());
    assert!(rig.env.status().connector_running);
    rig.env.disconnect(true, &|_| {}).unwrap();
    assert_eq!(rig.env.status(), Status::default());
}

#[test]
fn addresses_that_no_longer_lead_here_are_forgotten() {
    let mut cfg = config::AppConfig {
        domain: Some("hooks.example.com".into()),
        ..Default::default()
    };
    cfg.web.hostname = Some("https://admin.example.com/".into());
    forget_addresses(&mut cfg, &["app.example.com".into()]);
    assert!(cfg.domain.is_some() && cfg.web.hostname.is_some());
    forget_addresses(&mut cfg, &["hooks.example.com".into(), "admin.example.com".into()]);
    assert!(cfg.domain.is_none() && cfg.web.hostname.is_none());
}
