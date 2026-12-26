//! The whole registry against real Zot, lego, Docker and a local ACME server.
//!
//! Ignored by default: it changes `/etc/hosts`, ufw and Docker, so it only runs
//! in the throwaway container that `testdata/live.sh` starts.

use super::acme::Acme;
use super::install::{Installer, Renewal, System};
use super::{events, InstallOptions, Reachability};
use crate::config::{self, ProjectConfig, TunnelConfig};
use crate::host::Log;
use crate::vault;
use anyhow::{bail, Result};
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

const HOST: &str = "registry.whr.test";
const CF_TOKEN: &str = "cf-test-token-0123456789";

/// sudo for real, DNS records on paper.
#[derive(Clone, Default)]
struct Lab {
    records: Arc<Mutex<Vec<String>>>,
}

impl System for Lab {
    fn privileged(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<&[u8]>,
        log: Log,
    ) -> Result<()> {
        let mut child = Command::new("sudo")
            .arg("-n")
            .arg(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.unwrap_or_default())?;
        let output = child.wait_with_output()?;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .for_each(log);
        if !output.status.success() {
            bail!("{program}: {}", String::from_utf8_lossy(&output.stderr));
        }
        Ok(())
    }
    fn set_record(&self, hostname: &str, _: bool, _: bool) -> Result<()> {
        let mut records = self.records.lock().unwrap();
        records.retain(|r| r != hostname);
        records.push(hostname.to_string());
        Ok(())
    }
    fn remove_record(&self, hostname: &str) -> Result<()> {
        self.records.lock().unwrap().retain(|r| r != hostname);
        Ok(())
    }
    fn public_ip(&self) -> Result<Ipv4Addr> {
        Ok(Ipv4Addr::LOCALHOST)
    }
}

/// Run a command as root with its own Docker login; stdout and stderr.
fn sh(login: &Path, script: &str) -> (bool, String) {
    let output = Command::new("sudo")
        .args(["-n", "env"])
        .arg(format!("DOCKER_CONFIG={}", login.display()))
        .args(["sh", "-c", script])
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

fn ok(login: &Path, script: &str) -> String {
    let (success, text) = sh(login, script);
    assert!(success, "{script}\n{text}");
    text
}

fn http(user: &str, method: &str, url: &str) -> String {
    let auth = if user.is_empty() {
        String::new()
    } else {
        format!("-u {user}")
    };
    ok(
        Path::new("/tmp"),
        &format!("curl -sk {auth} -X {method} -o /dev/null -w '%{{http_code}}' {url}"),
    )
}

#[test]
#[ignore = "needs the container from testdata/live.sh"]
fn the_whole_registry_works() {
    let root = PathBuf::from(std::env::var("WHR_LIVE_ROOT").expect("run testdata/live.sh"));
    std::env::set_var("WEBHOOKR_CONFIG_DIR", root.join("config"));
    std::env::set_var("WEBHOOKR_STATE_DIR", root.join("state"));
    let logins = root.join("logins");
    std::fs::create_dir_all(&logins).unwrap();
    let hosts_before = std::fs::read_to_string("/etc/hosts").unwrap();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let serve = |port: u16| {
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", port)))
            .unwrap();
        runtime.spawn(async move {
            axum::serve(listener, crate::server::webhook_router())
                .await
                .unwrap()
        });
    };
    serve(9000);
    config::update_config(|cfg| {
        cfg.listen_addr = "127.0.0.1:9000".into();
        cfg.cloudflare_tunnel = Some(TunnelConfig {
            zone_name: "whr.test".into(),
            ..Default::default()
        });
        Ok(())
    })
    .unwrap();
    vault::set(vault::CLOUDFLARE_API_TOKEN, CF_TOKEN).unwrap();

    let lab = Lab::default();
    let mut installer = Installer::production();
    installer.system = Box::new(lab.clone());
    installer.trust = Some(std::fs::read("/lab/pebble-root.pem").unwrap());
    installer.acme = Acme {
        server: Some("https://127.0.0.1:14000/dir".into()),
        docker_args: [
            "--network",
            "host",
            "--env",
            "CLOUDFLARE_BASE_URL=http://127.0.0.1:18080",
        ]
        .map(String::from)
        .to_vec(),
        lego_args: [
            "--tls-skip-verify",
            "--dns.resolvers",
            "127.0.0.1:8054",
            "--dns.propagation.disable-ans",
        ]
        .map(String::from)
        .to_vec(),
    };
    let options = InstallOptions {
        hostname: HOST.into(),
        port: 5443,
        acme_email: String::new(),
        dynamic_dns: true,
    };
    let lines = Mutex::new(Vec::new());
    let clock = std::time::Instant::now();
    let log = |line: &str| {
        eprintln!("  {:>5.1}s {line}", clock.elapsed().as_secs_f32());
        lines.lock().unwrap().push(line.to_string());
    };

    // Install. The first password must stop working after the second run.
    let first = installer.install(&options, false, &log).unwrap();
    let ci = installer.install(&options, false, &log).unwrap();
    assert_ne!(first.password, ci.password);
    assert_eq!(*lab.records.lock().unwrap(), [HOST]);
    let status = installer.status();
    assert!(status.installed && status.running, "{status:?}");
    assert!(status.cert_expires.is_some());
    assert_eq!(status.last_error, None);
    let hosts = std::fs::read_to_string("/etc/hosts").unwrap();
    assert_eq!(
        hosts,
        format!("{hosts_before}127.0.0.1 {HOST} # webhookr registry\n")
    );
    let ufw = ok(&logins, "ufw status");
    assert!(ufw.contains("5443/tcp"), "{ufw}");

    // Accounts.
    log("-- Accounts");
    let address = format!("{HOST}:5443");
    let base = format!("https://{address}/v2");
    let ci_login = format!("ci:{}", ci.password);
    assert_eq!(http("", "GET", &format!("{base}/")), "401");
    assert_eq!(http("", "GET", &format!("{base}/_catalog")), "401");
    assert_eq!(
        http(
            &format!("ci:{}", first.password),
            "GET",
            &format!("{base}/")
        ),
        "401"
    );
    assert_eq!(http(&ci_login, "GET", &format!("{base}/")), "200");

    // A project that is only a compose file, deployed by pushing its image.
    log("-- A project that is only");
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("compose.yaml"),
        format!("services:\n  web:\n    image: {address}/team/app:main\n    container_name: whr-reg-app\n    stop_grace_period: 0s\n"),
    )
    .unwrap();
    let mut project = ProjectConfig::new(
        "live-app".into(),
        "Live".into(),
        app.to_string_lossy().into_owned(),
        String::new(),
        String::new(),
        "s".into(),
        "token".into(),
    );
    // Must pull even so: see `deploy_view`.
    project.deploy_preset = "compose_up".into();
    project.image_triggers = vec!["team/app:main".into()];
    config::update_config(|cfg| {
        cfg.upsert(project);
        Ok(())
    })
    .unwrap();

    let push = |version: &str| {
        ok(
            &logins,
            &format!(
                "printf 'FROM busybox:stable\\nENV V={version}\\nCMD [\"sleep\",\"9999\"]\\n' | docker build -q -t {address}/team/app:main - && docker push -q {address}/team/app:main && docker rmi {address}/team/app:main"
            ),
        );
        // The event is sent before the push returns or shortly after.
        std::thread::sleep(std::time::Duration::from_secs(1));
        runtime.block_on(events::idle("live-app")).unwrap();
    };
    let running = |version: &str| {
        // As the service user this needs the `docker` group, like in real use.
        let run = crate::state::latest_run("live-app").expect("no run was started");
        assert_eq!(
            run.triggered_by.as_deref(),
            Some("registry push (team/app:main)")
        );
        let log = crate::state::read_run_log(&run.id);
        assert_eq!(run.status, "success", "{log}");
        let env = ok(&logins, "docker inspect -f '{{.Config.Env}}' whr-reg-app");
        assert!(env.contains(&format!("V={version}")), "{env}\n{log}");
    };
    ok(
        &logins,
        &format!(
            "echo {} | docker login {address} -u ci --password-stdin",
            ci.password
        ),
    );
    let can_deploy = Command::new("docker")
        .arg("ps")
        .output()
        .unwrap()
        .status
        .success();
    push("1");
    if can_deploy {
        running("1");
        push("2");
        running("2");
    }

    // `ci` cannot delete; `deploy` can pull and not push.
    log("-- `ci` cannot delete");
    let manifest = format!("{base}/team/app/manifests/main");
    assert_eq!(http(&ci_login, "DELETE", &manifest), "403");
    let home = dirs::home_dir().unwrap().join(".docker");
    ok(&home, &format!("docker pull -q {address}/team/app:main"));
    let (pushed, text) = sh(
        &home,
        &format!("docker tag {address}/team/app:main {address}/team/app:evil && docker push {address}/team/app:evil"),
    );
    assert!(!pushed && text.contains("denied"), "{text}");

    // A new password works at once and the old one stops.
    log("-- A new password works");
    let rotated = installer.rotate().unwrap();
    assert_eq!(http(&ci_login, "GET", &format!("{base}/")), "401");
    let ci_login = format!("ci:{}", rotated.password);
    assert_eq!(http(&ci_login, "GET", &format!("{base}/")), "200");

    // Renewal reaches clients without a restart.
    log("-- Renewal reaches");
    let started = || {
        ok(
            &logins,
            "docker inspect -f '{{.State.StartedAt}}' webhookr-registry",
        )
    };
    let serial = || {
        ok(
            &logins,
            &format!("openssl s_client -connect {address} </dev/null 2>/dev/null | openssl x509 -noout -serial"),
        )
    };
    let (started_before, serial_before) = (started(), serial());
    let round = installer.maintain(true).unwrap();
    assert_eq!((round.renewal, round.problem), (Renewal::Done, None));
    assert_eq!(serial(), serial_before, "renewed although it was not due");
    installer.acme.lego_args.push("--renew-force".into());
    let round = installer.maintain(true).unwrap();
    assert_eq!((round.renewal, round.problem), (Renewal::Done, None));
    assert_ne!(serial(), serial_before);
    assert_eq!(started(), started_before);
    installer.acme.lego_args.pop();

    // A failing renewal is reported, and a passing check does not hide it.
    log("-- A failing renewal");
    let server = installer
        .acme
        .server
        .replace("https://127.0.0.1:1/dir".into());
    let round = installer.maintain(true).unwrap();
    assert_eq!(round.renewal, Renewal::Failed);
    let error = round.problem.unwrap();
    assert!(
        error.contains("could not get a certificate") && !error.contains(CF_TOKEN),
        "{error}"
    );
    assert_eq!(
        installer.maintain(false).unwrap().problem.as_ref(),
        Some(&error)
    );
    assert_eq!(installer.status().last_error, Some(error));
    installer.acme.server = server;
    installer.maintain(true).unwrap();
    assert_eq!(installer.status().last_error, None);

    // A new webhook port reaches Zot by itself.
    log("-- A new webhook port");
    serve(9001);
    config::update_config(|cfg| {
        cfg.listen_addr = "127.0.0.1:9001".into();
        Ok(())
    })
    .unwrap();
    installer.maintain(false).unwrap();
    assert_ne!(started(), started_before);
    let settings = ok(
        &logins,
        &format!("cat {}", installer.root.join("conf/config.json").display()),
    );
    assert!(settings.contains("127.0.0.1:9001/registry/events"));

    // Nothing secret where others could read it.
    log("-- Nothing secret where");
    let visible = ok(
        &logins,
        "docker inspect webhookr-registry; docker logs webhookr-registry 2>&1",
    );
    let event_token = vault::get(vault::REGISTRY_EVENT_TOKEN).unwrap().unwrap();
    for secret in [
        &event_token,
        &rotated.password,
        &ci.password,
        &CF_TOKEN.to_string(),
    ] {
        assert!(!visible.contains(secret));
        assert!(!lines.lock().unwrap().join("\n").contains(secret));
    }
    let open = ok(
        &logins,
        &format!(
            "find {} -type f -perm /077 -not -path '*/data/*' -not -name .lock",
            installer.root.display()
        ),
    );
    assert_eq!(open, "", "readable by others");
    let user = ok(
        &logins,
        "docker inspect -f '{{.Config.User}}' webhookr-registry",
    );
    assert!(!user.starts_with("0:"), "{user}");

    // This server's own address proves nothing about the outside.
    assert!(matches!(
        installer.reachability().unwrap(),
        Reachability::Unknown(_)
    ));

    // Moving: the old name, firewall rule and login go away.
    log("-- Moving: the");
    let moved = InstallOptions {
        hostname: "images.whr.test".into(),
        port: 5444,
        ..options.clone()
    };
    installer.install(&moved, false, &log).unwrap();
    assert_eq!(*lab.records.lock().unwrap(), ["images.whr.test"]);
    let ufw = ok(&logins, "ufw status");
    assert!(
        ufw.contains("5444/tcp") && !ufw.contains("5443/tcp"),
        "{ufw}"
    );
    let logged_in = std::fs::read_to_string(home.join("config.json")).unwrap();
    assert!(logged_in.contains("images.whr.test:5444") && !logged_in.contains(HOST));

    // Removal leaves the machine as it was, images aside.
    log("-- Removal leaves");
    installer.uninstall(false, &log).unwrap();
    assert_eq!(std::fs::read_to_string("/etc/hosts").unwrap(), hosts_before);
    assert!(lab.records.lock().unwrap().is_empty());
    assert!(!ok(&logins, "ufw status").contains("5444/tcp"));
    assert!(!installer.status().installed);
    assert!(vault::get(vault::REGISTRY_EVENT_TOKEN).unwrap().is_none());
    assert!(!sh(&logins, "docker inspect webhookr-registry").0);
    ok(
        &logins,
        &format!("test -d {}/data/team/app", installer.root.display()),
    );

    // The kept images are served again, and then deleted for good.
    log("-- The kept images");
    let ci = installer.install(&options, false, &log).unwrap();
    assert_eq!(
        http(&format!("ci:{}", ci.password), "GET", &manifest),
        "200"
    );
    installer.uninstall(true, &log).unwrap();
    assert!(!installer.root.join("data").exists());
    installer.uninstall(true, &log).unwrap();
}
