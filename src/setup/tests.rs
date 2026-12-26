//! Validation and engine tests. The machine and the network are faked; the
//! config file is real, in a temporary directory.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use anyhow::{bail, Result};

use super::engine::{run, Ops, Restart};
use super::*;
use crate::config::{ProjectConfig, Route, TunnelConfig};
use crate::host::Log;
use crate::util;

const TOKEN: &str = "cf-token-for-tests";
const PASSWORD: &str = "correct horse battery";

/// Points the config at an empty directory for as long as it lives.
pub(super) struct TempConfig {
    dir: PathBuf,
    previous: Option<std::ffi::OsString>,
    _guard: MutexGuard<'static, ()>,
}

impl TempConfig {
    pub(super) fn new() -> Self {
        let guard = util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("webhookr-setup-{}", util::new_run_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let previous = std::env::var_os("WEBHOOKR_CONFIG_DIR");
        // Safety: serialized under CONFIG_DIR_TEST_LOCK for the test binary.
        unsafe { std::env::set_var("WEBHOOKR_CONFIG_DIR", &dir) };
        Self {
            dir,
            previous,
            _guard: guard,
        }
    }
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        // Safety: as above; the lock is still held.
        match self.previous.take() {
            Some(value) => unsafe { std::env::set_var("WEBHOOKR_CONFIG_DIR", value) },
            None => unsafe { std::env::remove_var("WEBHOOKR_CONFIG_DIR") },
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn zone() -> Zone {
    Zone {
        id: "z1".into(),
        name: "example.com".into(),
        account_id: "a1".into(),
    }
}

pub(super) fn ubuntu() -> HostInfo {
    HostInfo {
        os: "Ubuntu 24.04 LTS".into(),
        arch: "x86_64".into(),
        supported: true,
        can_elevate: true,
        ..HostInfo::default()
    }
}

/// Everything switched on.
pub(super) fn full_plan() -> Plan {
    Plan {
        upgrade_os: true,
        auto_updates: true,
        reboot_at: Some("04:00".into()),
        install_docker: true,
        cloudflare: Some(CloudflarePlan {
            token: TOKEN.into(),
            zone: zone(),
            hooks_hostname: Some("hooks.example.com".into()),
        }),
        registry: Some(InstallOptions {
            hostname: "registry.example.com".into(),
            port: 5443,
            acme_email: String::new(),
            dynamic_dns: true,
        }),
        admin: Some(AdminPlan {
            password: PASSWORD.into(),
            hostname: Some("admin.example.com".into()),
        }),
    }
}

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<String>>,
    /// Call that fails, by its first word.
    fails: Option<&'static str>,
    panics: Option<&'static str>,
    restart: Option<Restart>,
    /// What the admin UI's port answers, one entry per question; then nothing.
    open: Mutex<Vec<bool>>,
}

impl Fake {
    fn call(&self, text: impl Into<String>) -> Result<()> {
        let text = text.into();
        let name = text.split(' ').next().unwrap_or_default().to_string();
        self.calls.lock().unwrap().push(text);
        if self.panics == Some(&name) {
            panic!("boom");
        }
        if self.fails == Some(&name) {
            bail!("{name} failed for {TOKEN} and {PASSWORD}");
        }
        Ok(())
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl Ops for Fake {
    fn validate(&self, plan: &Plan) -> Result<()> {
        plan.check(&ubuntu(), &config::load_config()?)
    }
    fn upgrade_os(&self, log: Log) -> Result<()> {
        log(&format!("a line quoting {TOKEN}"));
        self.call("upgrade")
    }
    fn install_docker(&self, _: Log) -> Result<()> {
        self.call("docker")
    }
    fn enable_auto_updates(&self, reboot_at: Option<&str>, _: Log) -> Result<()> {
        self.call(format!("auto {reboot_at:?}"))
    }
    fn connect(&self, plan: &CloudflarePlan, _: Log) -> Result<()> {
        self.call(format!("connect {}", plan.zone.name))
    }
    fn add_route(&self, route: Route) -> Result<()> {
        let config = config::load_config()?;
        self.call(format!(
            "route {} {} password={}",
            route.hostname,
            route.service,
            !config.web.password_hash.is_empty()
        ))
    }
    fn hash_password(&self, password: &str) -> Result<String> {
        assert_eq!(password, PASSWORD);
        self.call("hash")?;
        Ok("hashed".into())
    }
    fn install_registry(&self, options: &InstallOptions, _: Log) -> Result<Credentials> {
        self.call(format!("registry {}", options.hostname))?;
        Ok(Credentials {
            username: "ci".into(),
            password: "once".into(),
        })
    }
    fn restart_service(&self, _: Log) -> Result<Restart> {
        self.call("restart")?;
        Ok(self.restart.unwrap_or(Restart::Done))
    }
    fn admin_open(&self, _: &str) -> Option<bool> {
        self.open.lock().unwrap().pop()
    }
    fn reboot_required(&self) -> bool {
        true
    }
    fn registry_reachability(&self) -> Result<crate::registry::Reachability> {
        self.call("reachable")?;
        Ok(crate::registry::Reachability::Closed("No answer on 203.0.113.7.".into()))
    }
    fn answers(&self, hostname: &str) -> bool {
        self.call(format!("answers {hostname}")).is_ok()
    }
}

/// Run a plan, returning its outcome and the events as short strings.
fn play(fake: &Fake, plan: Plan) -> (Outcome, Vec<String>) {
    let events = Mutex::new(Vec::new());
    let outcome = run(fake, plan, &|event| {
        events.lock().unwrap().push(match event {
            Event::Started(step) => format!("start {step:?}"),
            Event::Log(step, text) => format!("log {step:?} {text}"),
            Event::Finished(step) => format!("finish {step:?}"),
            Event::Failed(step, error) => format!("fail {step:?} {error}"),
            Event::Done(outcome) => format!("done {}", outcome.ok),
        });
    });
    (outcome, events.into_inner().unwrap())
}

fn project() -> ProjectConfig {
    ProjectConfig::new(
        "site".into(),
        "Site".into(),
        "/srv/site".into(),
        "main".into(),
        "./deploy.sh".into(),
        "secret".into(),
        "github".into(),
    )
}

// ----- engine ---------------------------------------------------------------

#[test]
fn a_full_run_goes_in_order_and_saves_the_password_before_any_admin_route() {
    let _config = TempConfig::new();
    let fake = Fake::default();
    let (outcome, events) = play(&fake, full_plan());

    assert!(outcome.ok);
    assert_eq!(
        fake.calls(),
        [
            "upgrade",
            "docker",
            "auto Some(\"04:00\")",
            "connect example.com",
            "route hooks.example.com http://localhost:9000 password=false",
            "hash",
            "route admin.example.com http://localhost:9001 password=true",
            "registry registry.example.com",
            "restart",
            "answers hooks.example.com",
            "reachable",
        ]
    );
    let order: Vec<&String> = events.iter().filter(|e| !e.starts_with("log")).collect();
    let expected: Vec<String> = full_plan()
        .steps()
        .iter()
        .flat_map(|step| [format!("start {step:?}"), format!("finish {step:?}")])
        .chain(["done true".to_string()])
        .collect();
    assert_eq!(order, expected.iter().collect::<Vec<_>>());

    let saved = config::load_config().unwrap();
    assert_eq!(saved.domain.as_deref(), Some("hooks.example.com"));
    assert_eq!(saved.listen_addr, "127.0.0.1:9000");
    assert!(saved.web.enabled);
    assert_eq!(saved.web.listen_addr, "127.0.0.1:9001");
    assert_eq!(saved.web.password_hash, "hashed");
    assert_eq!(saved.web.hostname.as_deref(), Some("admin.example.com"));

    assert_eq!(outcome.registry_credentials.unwrap().password, "once");
    let notes = outcome.notes.join("\n");
    assert!(notes.contains("open TCP port 5443") || notes.contains("Open TCP port 5443"));
    assert!(notes.contains("sudo reboot"));
}

#[test]
fn a_failure_stops_the_run_with_one_done_and_no_secrets() {
    let _config = TempConfig::new();
    let fake = Fake {
        fails: Some("connect"),
        ..Fake::default()
    };
    let (outcome, events) = play(&fake, full_plan());
    assert!(!outcome.ok);
    assert!(outcome.notes[0].contains("Connect the Cloudflare Tunnel"));
    // Docker did finish, so the daemon still restarts to pick up its group.
    let calls = fake.calls();
    assert_eq!(calls[3..], ["connect example.com", "restart"]);
    assert_eq!(events.iter().filter(|e| e.starts_with("done")).count(), 1);
    assert_eq!(events.last().unwrap(), "done false");

    let all = events.join("\n") + &outcome.notes.join("\n");
    assert!(all.contains("[hidden]"), "{all}");
    assert!(!all.contains(TOKEN) && !all.contains(PASSWORD), "{all}");
}

#[test]
fn a_failed_hash_or_route_never_leaves_an_open_admin_address() {
    for fails in ["hash", "route"] {
        let _config = TempConfig::new();
        let fake = Fake {
            fails: Some(fails),
            ..Fake::default()
        };
        let mut plan = full_plan();
        plan.cloudflare.as_mut().unwrap().hooks_hostname = None;
        let (outcome, _) = play(&fake, plan);
        assert!(!outcome.ok);
        let saved = config::load_config().unwrap();
        assert_eq!(saved.web.hostname, None);
        assert_eq!(saved.web.enabled, !saved.web.password_hash.is_empty());
    }
}

#[test]
fn a_panicking_step_is_a_failed_step() {
    let _config = TempConfig::new();
    let fake = Fake {
        panics: Some("docker"),
        ..Fake::default()
    };
    let (outcome, events) = play(&fake, full_plan());
    assert!(!outcome.ok);
    assert!(events.contains(&"fail Docker internal error: boom".to_string()));
    assert_eq!(events.last().unwrap(), "done false");
}

#[test]
fn an_invalid_plan_runs_nothing() {
    let _config = TempConfig::new();
    let fake = Fake::default();
    let mut plan = full_plan();
    plan.admin.as_mut().unwrap().password = "short".into();
    let (outcome, events) = play(&fake, plan);
    assert!(!outcome.ok && outcome.notes[0].contains("12 characters"));
    assert_eq!(events, ["done false"]);
    assert!(fake.calls().is_empty());
}

#[test]
fn running_twice_works_and_gives_the_same_config() {
    let _config = TempConfig::new();
    assert!(play(&Fake::default(), full_plan()).0.ok);
    // As `add_route` would have recorded them.
    config::update_config(|config| {
        let route = |hostname: &str, port: u16| Route {
            hostname: hostname.into(),
            service: format!("http://localhost:{port}"),
            project_id: String::new(),
        };
        config.cloudflare_tunnel = Some(TunnelConfig {
            zone_name: "example.com".into(),
            routes: vec![
                route("hooks.example.com", 9000),
                route("admin.example.com", 9001),
            ],
            ..TunnelConfig::default()
        });
        Ok(())
    })
    .unwrap();
    let first = std::fs::read_to_string(config::config_path()).unwrap();
    let (outcome, _) = play(&Fake::default(), full_plan());
    assert!(outcome.ok, "{:?}", outcome.notes);
    assert_eq!(
        first,
        std::fs::read_to_string(config::config_path()).unwrap()
    );
}

#[test]
fn a_server_with_projects_keeps_its_listener() {
    let _config = TempConfig::new();
    config::update_config(|config| {
        config.projects.push(project());
        Ok(())
    })
    .unwrap();
    let (outcome, _) = play(&Fake::default(), full_plan());
    let saved = config::load_config().unwrap();
    assert_eq!(saved.listen_addr, "0.0.0.0:9000");
    assert_eq!(saved.domain.as_deref(), Some("hooks.example.com"));
    assert_eq!(saved.projects.len(), 1);
    assert!(outcome.notes.iter().any(|n| n.contains("Port 9000 still")));
}

#[test]
fn an_admin_ui_without_a_password_restarts_before_it_is_published() {
    let _config = TempConfig::new();
    let open = || {
        config::update_config(|config| {
            config.web.enabled = true;
            config.web.password_hash.clear();
            Ok(())
        })
        .unwrap();
    };
    let mut plan = full_plan();
    plan.cloudflare.as_mut().unwrap().hooks_hostname = None;
    plan.registry = None;

    open();
    let fake = Fake::default();
    assert!(play(&fake, plan.clone()).0.ok);
    let calls = fake.calls();
    let at = |name: &str| calls.iter().position(|c| c.starts_with(name)).unwrap();
    assert!(at("hash") < at("restart") && at("restart") < at("route"));

    open();
    let busy = Fake {
        restart: Some(Restart::Busy),
        ..Fake::default()
    };
    assert!(!play(&busy, plan.clone()).0.ok);
    assert!(!busy.calls().iter().any(|c| c.starts_with("route")));

    // The second run finds a password in the config, but the daemon has still
    // not restarted; or there is no service to restart; or the restart did not
    // help, because that daemon reads another config.
    for (restart, open) in [
        (Restart::Busy, vec![true]),
        (Restart::NoService, vec![true, true]),
        (Restart::Done, vec![true, true]),
    ] {
        let fake = Fake {
            restart: Some(restart),
            open: Mutex::new(open),
            ..Fake::default()
        };
        assert!(!play(&fake, plan.clone()).0.ok, "{restart:?}");
        assert!(!fake.calls().iter().any(|c| c.starts_with("route")));
    }
    let fixed = Fake {
        open: Mutex::new(vec![false, true]),
        ..Fake::default()
    };
    assert!(play(&fixed, plan).0.ok);
}

#[test]
fn restart_outcomes_become_notes() {
    for (restart, text) in [
        (Restart::NoService, "No webhookr service"),
        (Restart::Busy, "A deploy is running"),
    ] {
        let _config = TempConfig::new();
        let fake = Fake {
            restart: Some(restart),
            ..Fake::default()
        };
        let (outcome, _) = play(&fake, full_plan());
        assert!(outcome.ok);
        assert!(outcome.notes.iter().any(|n| n.starts_with(text)));
        assert!(!fake.calls().iter().any(|c| c.starts_with("answers")));
    }
}

#[test]
fn updates_alone_do_not_restart_the_service() {
    let _config = TempConfig::new();
    let fake = Fake::default();
    let plan = Plan {
        upgrade_os: true,
        ..Plan::default()
    };
    assert!(play(&fake, plan).0.ok);
    assert_eq!(fake.calls(), ["upgrade"]);
}

// ----- validation -----------------------------------------------------------

/// The complaint about `full_plan` after `change`, or "" when it is accepted.
fn complaint(change: impl FnOnce(&mut Plan)) -> String {
    complaint_with(&ubuntu(), &AppConfig::default(), change)
}

fn complaint_with(host: &HostInfo, config: &AppConfig, change: impl FnOnce(&mut Plan)) -> String {
    let mut plan = full_plan();
    change(&mut plan);
    match plan.check(host, config) {
        Ok(()) => String::new(),
        Err(error) => format!("{error:#}"),
    }
}

fn hooks(plan: &mut Plan, hostname: &str) {
    plan.cloudflare.as_mut().unwrap().hooks_hostname = Some(hostname.into());
}

#[test]
fn a_complete_plan_is_valid() {
    assert_eq!(complaint(|_| {}), "");
    assert_eq!(complaint(|p| *p = Plan::default()), "");
    // Forms send blanks for "not set", and people type capitals.
    assert_eq!(complaint(|p| hooks(p, "  ")), "");
    assert_eq!(complaint(|p| hooks(p, "Hooks.Example.com")), "");
    let mut blank = full_plan();
    hooks(&mut blank, " ");
    assert!(!blank.steps().contains(&StepId::HooksRoute));
}

#[test]
fn hostnames_must_be_valid_distinct_and_in_the_zone() {
    for bad in [
        "hooks.other.com",
        "notexample.com",
        "hooks",
        "-a.example.com",
        "a..example.com",
        "a_b.example.com",
        "https://hooks.example.com",
        "hooks.example.com/x",
        "hooks.example.com:80",
    ] {
        assert_ne!(complaint(|p| hooks(p, bad)), "", "{bad}");
    }
    let long = format!("{}.example.com", "a".repeat(64));
    assert_ne!(complaint(|p| hooks(p, &long)), "");
    assert!(complaint(|p| hooks(p, "ADMIN.example.com")).contains("cannot both use"));
    assert!(complaint(|p| hooks(p, "registry.example.com")).contains("cannot both use"));
}

#[test]
fn cloudflare_parts_need_a_connection_and_docker() {
    assert!(complaint(|p| p.cloudflare = None).contains("needs a Cloudflare connection"));
    let no_docker = |p: &mut Plan| p.install_docker = false;
    assert!(complaint(no_docker).contains("needs Docker"));
    let with_docker = HostInfo {
        docker: Some("27.1".into()),
        ..ubuntu()
    };
    let config = AppConfig::default();
    assert_eq!(complaint_with(&with_docker, &config, no_docker), "");

    // A connection made by an earlier run is as good as a planned one.
    let connected = AppConfig {
        cloudflare_tunnel: Some(TunnelConfig {
            zone_name: "example.com".into(),
            ..TunnelConfig::default()
        }),
        ..AppConfig::default()
    };
    let drop = |p: &mut Plan| p.cloudflare = None;
    assert_eq!(complaint_with(&ubuntu(), &connected, drop), "");
}

#[test]
fn an_address_that_serves_an_app_is_not_taken_over() {
    let mut config = AppConfig {
        cloudflare_tunnel: Some(TunnelConfig {
            zone_name: "example.com".into(),
            routes: vec![Route {
                hostname: "hooks.example.com".into(),
                service: "http://localhost:3000".into(),
                project_id: "site".into(),
            }],
            ..TunnelConfig::default()
        }),
        ..AppConfig::default()
    };
    assert!(complaint_with(&ubuntu(), &config, |_| {}).contains("already serves"));
    config.domain = Some("hooks.example.com".into());
    assert_eq!(complaint_with(&ubuntu(), &config, |_| {}), "");

    // Routed by hand before setup ran.
    config.domain = None;
    config.cloudflare_tunnel.as_mut().unwrap().routes[0].service = "http://localhost:9000".into();
    assert_eq!(complaint_with(&ubuntu(), &config, |_| {}), "");
}

#[test]
fn passwords_times_ports_and_emails_are_checked() {
    let password = |text: &str| {
        let text = text.to_string();
        complaint(move |p| p.admin.as_mut().unwrap().password = text)
    };
    assert_ne!(password("elevenchars"), "");
    assert_eq!(password("twelve chars"), "");
    assert_ne!(password(&"x".repeat(73)), "");

    for (time, ok) in [
        ("00:00", true),
        ("23:59", true),
        ("24:00", false),
        ("4:00", false),
        ("04:60", false),
        ("04:0", false),
        ("+4:00", false),
        ("0400", false),
    ] {
        let found = complaint(|p| p.reboot_at = Some(time.into()));
        assert_eq!(found.is_empty(), ok, "{time}: {found}");
    }

    for (port, ok) in [
        (5443, true),
        (0, false),
        (80, false),
        (443, false),
        (9000, false),
        (9001, false),
        (WEB_PORT, false),
    ] {
        let found = complaint(|p| p.registry.as_mut().unwrap().port = port);
        assert_eq!(found.is_empty(), ok, "{port}: {found}");
    }
    let email = |text: &str| {
        let text = text.to_string();
        complaint(move |p| p.registry.as_mut().unwrap().acme_email = text)
    };
    assert_eq!(email("ops@example.com"), "");
    assert_ne!(email("ops"), "");
    assert_ne!(email("a b@example.com"), "");
}

#[test]
fn an_unsupported_system_only_refuses_what_it_cannot_do() {
    let other = HostInfo {
        supported: false,
        docker: Some("27.1".into()),
        ..ubuntu()
    };
    let config = AppConfig::default();
    assert!(complaint_with(&other, &config, |_| {}).contains("Debian and Ubuntu"));
    let rest = |p: &mut Plan| {
        p.upgrade_os = false;
        p.install_docker = false;
        p.auto_updates = false;
    };
    assert_eq!(complaint_with(&other, &config, rest), "");
}

#[test]
fn describing_a_plan_shows_no_secrets() {
    let text = format!("{:?}", full_plan().describe());
    assert!(text.contains("https://hooks.example.com"));
    assert!(text.contains("registry.example.com:5443"));
    assert!(!text.contains(TOKEN) && !text.contains(PASSWORD));
}
