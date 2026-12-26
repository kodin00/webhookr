//! Installing, maintaining and removing the registry.

use super::acme::{self, Acme};
use super::docker::{tail, Docker};
use super::zot::{self, CI_USER, DEPLOY_USER};
use super::{hosts, Credentials, InstallOptions, Reachability, Status};
use crate::config::{self, AppConfig, RegistryConfig};
use crate::host::Log;
use crate::vault;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Label with a hash of everything the container was created from, so drift
/// shows without comparing settings one by one.
const SPEC_LABEL: &str = "webhookr.spec";

/// User the container runs as when webhookr itself runs as root.
const UNPRIVILEGED: u32 = 65532;

/// The parts that reach outside this module, replaceable in tests.
pub trait System: Send + Sync {
    fn privileged(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<&[u8]>,
        log: Log,
    ) -> Result<()>;
    fn set_record(&self, hostname: &str, dynamic: bool, force: bool) -> Result<()>;
    fn remove_record(&self, hostname: &str) -> Result<()>;
    fn public_ip(&self) -> Result<Ipv4Addr>;
}

struct RealSystem;

impl System for RealSystem {
    fn privileged(
        &self,
        program: &str,
        args: &[&str],
        stdin: Option<&[u8]>,
        log: Log,
    ) -> Result<()> {
        crate::host::run_privileged(program, args, stdin, log)
    }
    fn set_record(&self, hostname: &str, dynamic: bool, force: bool) -> Result<()> {
        crate::cloudflare::set_direct_record(hostname, dynamic, force)
    }
    fn remove_record(&self, hostname: &str) -> Result<()> {
        // An install that stopped before the record was made, or a connection
        // removed since, leaves nothing to undo.
        let known = config::load_config()?.cloudflare_tunnel.is_some_and(|t| {
            t.direct_records
                .iter()
                .any(|r| r.hostname.eq_ignore_ascii_case(hostname))
        });
        if !known {
            return Ok(());
        }
        crate::cloudflare::remove_direct_record(hostname)
    }
    fn public_ip(&self) -> Result<Ipv4Addr> {
        crate::cloudflare::public_ip()
    }
}

/// An address the registry has, or had before it was moved.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Placement {
    hostname: String,
    port: u16,
    /// webhookr added the ufw rule for `port`; an existing one is not ours to
    /// delete.
    #[serde(default)]
    ufw: bool,
}

/// `state.json`: what has been changed outside the registry's own directory.
/// Written before each change, so an interrupted install can be cleaned up.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    current: Option<Placement>,
    /// Earlier addresses whose record, login and firewall rule may remain.
    #[serde(default)]
    stale: Vec<Placement>,
    /// Renewal and the other daily jobs. Kept apart from `check_error`: the
    /// frequent checks passing does not mean the last renewal worked.
    #[serde(default)]
    daily_error: Option<String>,
    #[serde(default)]
    check_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Renewal {
    NotTried,
    /// Renewed, or looked at and not due.
    Done,
    Failed,
}

/// What one [`Installer::maintain`] round found.
pub struct Round {
    pub renewal: Renewal,
    /// What is wrong at the moment, as [`Installer::status`] reports it.
    pub problem: Option<String>,
}

struct Probe {
    status: u16,
    certificate: Vec<u8>,
}

pub struct Installer {
    pub root: PathBuf,
    pub container: String,
    pub hosts_file: PathBuf,
    pub acme: Acme,
    /// Extra CA to trust, in PEM; for tests with a local CA.
    pub trust: Option<Vec<u8>>,
    pub system: Box<dyn System>,
}

impl Installer {
    pub fn production() -> Self {
        Self {
            root: config::state_dir().join("registry"),
            container: "webhookr-registry".to_string(),
            hosts_file: PathBuf::from("/etc/hosts"),
            acme: Acme::default(),
            trust: None,
            system: Box::new(RealSystem),
        }
    }

    pub fn install(
        &self,
        options: &InstallOptions,
        force_dns: bool,
        log: Log,
    ) -> Result<Credentials> {
        let _lock = self.lock()?;
        let options = InstallOptions {
            hostname: options
                .hostname
                .trim()
                .trim_end_matches('.')
                .to_ascii_lowercase(),
            acme_email: options.acme_email.trim().to_string(),
            ..options.clone()
        };
        let cfg = config::load_config()?;
        check_options(&options, &cfg)?;
        let token = cloudflare_token()?;
        let docker = Docker::connect(self.system.as_ref())?;
        let running_on = cfg.registry.as_ref().map(|r| r.port);
        if !(running_on == Some(options.port) && self.container_spec(&docker)?.is_some()) {
            check_port_free(options.port)?;
        }
        for image in [acme::IMAGE, zot::IMAGE] {
            pull(&docker, image, log)?;
        }

        let mut state = self.load_state();
        let placement = Placement {
            hostname: options.hostname.clone(),
            port: options.port,
            ufw: state
                .current
                .as_ref()
                .is_some_and(|c| c.port == options.port && c.ufw),
        };
        if let Some(old) = state.current.replace(placement) {
            if old.hostname != options.hostname || old.port != options.port {
                state.stale.push(old);
            }
        }
        self.save_state(&state)?;

        log(&format!("Pointing {} at this server", options.hostname));
        self.system
            .set_record(&options.hostname, options.dynamic_dns, force_dns)
            .context("failed to create the DNS record")?;

        // Before anything a running registry uses is touched: this is the step
        // most likely to fail, and a re-run must not break what works.
        self.prepare_dirs()?;
        log("Getting a certificate (this can take a few minutes)");
        self.obtain_certificate(&docker, &options.hostname, &options.acme_email, &token)?;
        self.publish_certificate(&options.hostname)?;

        let ci = Credentials {
            username: CI_USER.to_string(),
            password: crate::util::generate_secret(),
        };
        let deploy_password = crate::util::generate_secret();
        let accounts = format!(
            "{}\n{}\n",
            zot::account(CI_USER, &ci.password)?,
            zot::account(DEPLOY_USER, &deploy_password)?
        );
        self.write(&self.root.join("conf/htpasswd"), accounts.as_bytes())?;

        if let Err(error) = hosts::set(
            self.system.as_ref(),
            &self.hosts_file,
            &options.hostname,
            log,
        ) {
            log(&format!(
                "Skipped the hosts entry, so pulls on this server depend on public DNS: {error:#}"
            ));
        }
        self.open_firewall(&mut state, log)?;

        log("Starting the registry");
        let registry = RegistryConfig {
            hostname: options.hostname.clone(),
            port: options.port,
            acme_email: options.acme_email.clone(),
            dynamic_dns: options.dynamic_dns,
        };
        self.start(&docker, &registry, &cfg.listen_addr)?;
        self.wait_ready(&docker, &registry, Some(&deploy_password))?;

        // Docker caches the hosts file for a few seconds and may not see the new
        // entry at once.
        self.wait_until(Duration::from_secs(20), || {
            docker
                .run(
                    &[
                        "login",
                        &registry.address(),
                        "-u",
                        DEPLOY_USER,
                        "--password-stdin",
                    ],
                    Some(deploy_password.as_bytes()),
                )
                .map(drop)
        })
        .context("the registry works, but this server could not log in to it")?;
        config::update_config(|cfg| {
            cfg.registry = Some(registry.clone());
            Ok(())
        })?;

        state.daily_error = None;
        state.check_error = None;
        for problem in self.clean_stale(&docker, &mut state, log) {
            log(&format!("Left over from the previous address: {problem}"));
        }
        self.save_state(&state)?;
        log(&format!("The registry answers at {}", registry.address()));
        Ok(ci)
    }

    pub fn rotate(&self) -> Result<Credentials> {
        let _lock = self.lock()?;
        let registry = installed_registry()?;
        let path = self.root.join("conf/htpasswd");
        let current = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let ci = Credentials {
            username: CI_USER.to_string(),
            password: crate::util::generate_secret(),
        };
        let line = zot::account(CI_USER, &ci.password)?;
        self.write(
            &path,
            zot::replace_account(&current, CI_USER, &line).as_bytes(),
        )?;
        // Zot watches the file. Only hand out the password once it works, or
        // at once when nothing is running to try it against.
        let docker = Docker::connect(self.system.as_ref())?;
        if !matches!(self.container_spec(&docker)?, Some((true, _))) {
            return Ok(ci);
        }
        let accepted = |wait| {
            self.wait_until(wait, || {
                let probe = self.probe_local(&registry, Some((CI_USER, &ci.password)))?;
                (probe.status == 200)
                    .then_some(())
                    .with_context(|| format!("it answered {}", probe.status))
            })
        };
        if accepted(Duration::from_secs(20)).is_err() {
            docker.run(&["restart", &self.container], None)?;
            accepted(Duration::from_secs(40))
                .context("the registry does not accept the new password; try again")?;
        }
        Ok(ci)
    }

    pub fn uninstall(&self, purge: bool, log: Log) -> Result<()> {
        let _lock = self.lock()?;
        let docker = Docker::connect(self.system.as_ref())?;
        if self.container_spec(&docker)?.is_some() {
            log("Stopping the registry");
            docker.run(&["rm", "-f", &self.container], None)?;
        }

        let mut state = self.load_state();
        // Installed settings without a state file: still clean up after them.
        if state.current.is_none() {
            state.current = config::load_config()?.registry.map(|r| Placement {
                hostname: r.hostname,
                port: r.port,
                ufw: false,
            });
        }
        state.stale.extend(state.current.take());
        let mut problems = self.clean_stale(&docker, &mut state, log);
        if let Err(error) = hosts::remove(self.system.as_ref(), &self.hosts_file, log) {
            problems.push(format!("{error:#}"));
        }

        config::update_config(|cfg| {
            cfg.registry = None;
            Ok(())
        })?;
        vault::remove(vault::REGISTRY_EVENT_TOKEN)?;

        // The certificate is kept with the images: installing again would
        // otherwise count against the CA's weekly limit.
        let mut doomed = vec!["conf", "tls"];
        if purge {
            log("Deleting all stored images");
            doomed.extend(["data", "lego"]);
        }
        for name in doomed {
            remove_dir(&self.root.join(name))?;
        }
        if !problems.is_empty() {
            // What could not be undone stays recorded, for another try.
            self.save_state(&state)?;
            bail!(
                "the registry is gone, but some of its traces are not: {}. Run this again to retry",
                problems.join("; ")
            );
        }
        let _ = fs::remove_file(self.state_path());
        if !purge {
            log(&format!(
                "Images are kept in {}",
                self.root.join("data").display()
            ));
        }
        Ok(())
    }

    pub fn status(&self) -> Status {
        let Some(registry) = config::load_config().ok().and_then(|c| c.registry) else {
            return Status::default();
        };
        let state = self.load_state();
        // Direct only: a status page must never end in a password prompt. If
        // Docker does not let us ask, see whether something listens.
        let running = match self.container_spec(&Docker::Direct) {
            Ok(spec) => matches!(spec, Some((true, _))),
            Err(_) => TcpStream::connect_timeout(
                &SocketAddr::from((Ipv4Addr::LOCALHOST, registry.port)),
                Duration::from_secs(1),
            )
            .is_ok(),
        };
        Status {
            installed: true,
            running,
            address: Some(registry.address()),
            cert_expires: fs::read_to_string(self.root.join("tls/tls.crt"))
                .ok()
                .and_then(|pem| acme::not_after(&acme::leaf(&pem).ok()?).ok())
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            last_error: state.check_error.or(state.daily_error),
        }
    }

    /// One round of the daemon loop; `daily` adds the slower jobs, certificate
    /// renewal first of all.
    pub fn maintain(&self, daily: bool) -> Result<Round> {
        let idle = Round {
            renewal: Renewal::NotTried,
            problem: None,
        };
        if config::load_config()?.registry.is_none() {
            return Ok(idle);
        }
        // An install or removal is going on in another process.
        let Some(_lock) = self.try_lock()? else {
            return Ok(Round {
                problem: self.status().last_error,
                ..idle
            });
        };
        // Read again: a removal may have finished just before we got the lock.
        let cfg = config::load_config()?;
        let Some(registry) = &cfg.registry else {
            return Ok(idle);
        };

        let docker = Docker::connect(self.system.as_ref())?;
        let checked = self.reconcile(&docker, registry, &cfg.listen_addr);
        let mut state = self.load_state();
        let before = (state.check_error.clone(), state.daily_error.clone());
        state.check_error = checked.err().map(|e| format!("{e:#}"));
        let mut renewal = Renewal::NotTried;
        if daily {
            let renewed = self.renew(&docker, registry);
            renewal = if renewed.is_ok() {
                Renewal::Done
            } else {
                Renewal::Failed
            };
            state.daily_error = renewed
                .and_then(|()| self.keep_hosts_entry(registry))
                .err()
                .map(|e| format!("{e:#}"));
        }
        if before != (state.check_error.clone(), state.daily_error.clone()) {
            self.save_state(&state)?;
        }
        Ok(Round {
            renewal,
            problem: state.check_error.or(state.daily_error),
        })
    }

    /// Bring the container in line with the settings.
    fn reconcile(
        &self,
        docker: &Docker,
        registry: &RegistryConfig,
        listen_addr: &str,
    ) -> Result<()> {
        let wanted = self.container_args(registry, listen_addr)?.1;
        match self.container_spec(docker)? {
            // Stopped by hand: `unless-stopped` respects that, and so do we.
            Some((false, _)) => Ok(()),
            Some((true, spec)) if spec == wanted => Ok(()),
            // The webhook port changed, this webhookr brings another Zot, or
            // the container was pruned.
            _ => {
                pull(docker, zot::IMAGE, &|_| {})?;
                self.start(docker, registry, listen_addr)?;
                self.wait_ready(docker, registry, None)
            }
        }
    }

    /// cloud-init rewrites the hosts file at boot on some providers.
    fn keep_hosts_entry(&self, registry: &RegistryConfig) -> Result<()> {
        hosts::set(
            self.system.as_ref(),
            &self.hosts_file,
            &registry.hostname,
            &|_| {},
        )
    }

    fn renew(&self, docker: &Docker, registry: &RegistryConfig) -> Result<()> {
        let token = cloudflare_token()?;
        pull(docker, acme::IMAGE, &|_| {})?;
        self.obtain_certificate(docker, &registry.hostname, &registry.acme_email, &token)?;
        if !self.publish_certificate(&registry.hostname)? {
            return Ok(());
        }
        self.ensure_served(docker, registry)
    }

    /// Zot reloads its certificate when the file changes. Check that it did,
    /// rather than find out at expiry.
    fn ensure_served(&self, docker: &Docker, registry: &RegistryConfig) -> Result<()> {
        if !matches!(self.container_spec(docker)?, Some((true, _))) {
            return Ok(());
        }
        let expected = acme::leaf(&fs::read_to_string(self.root.join("tls/tls.crt"))?)?;
        let served = |wait| {
            self.wait_until(wait, || {
                let probe = self.probe_local(registry, None)?;
                (probe.certificate == expected)
                    .then_some(())
                    .context("it still serves the old certificate")
            })
        };
        if served(Duration::from_secs(20)).is_err() {
            docker.run(&["restart", &self.container], None)?;
            served(Duration::from_secs(60))
                .context("the certificate was renewed, but the registry does not serve it")?;
        }
        Ok(())
    }

    fn obtain_certificate(
        &self,
        docker: &Docker,
        hostname: &str,
        email: &str,
        token: &str,
    ) -> Result<()> {
        let store = self.root.join("lego");
        let args = acme::docker_args(
            &self.acme,
            &store.to_string_lossy(),
            &container_user(),
            hostname,
            email,
        );
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        docker
            .run(&args, Some(format!("{token}\n").as_bytes()))
            .map_err(|error| anyhow::anyhow!(acme::explain(&error, token)))?;
        Ok(())
    }

    /// Copy lego's certificate to where Zot reads it; Zot does not get to see
    /// the ACME account key. `true` when it changed.
    fn publish_certificate(&self, hostname: &str) -> Result<bool> {
        let source = self.root.join("lego/certificates");
        let read = |extension: &str| {
            let path = source.join(format!("{hostname}.{extension}"));
            fs::read(&path).with_context(|| format!("failed to read {}", path.display()))
        };
        let (certificate, key) = (read("crt")?, read("key")?);
        let target = self.root.join("tls/tls.crt");
        if fs::read(&target).is_ok_and(|current| current == certificate) {
            return Ok(false);
        }
        // Key first. Zot waits for changes to settle and keeps the old pair
        // while the two do not match.
        self.write(&self.root.join("tls/tls.key"), &key)?;
        self.write(&target, &certificate)?;
        Ok(true)
    }

    /// Everything after `docker`, and the hash that identifies it. Also
    /// returns the configuration file it was computed from.
    fn container_args(
        &self,
        registry: &RegistryConfig,
        listen_addr: &str,
    ) -> Result<(Vec<String>, String, String)> {
        let token = event_token()?;
        let file = zot::render_config(registry.port, &zot::events_url(listen_addr), &token);
        let mount = |name: &str, target: &str, suffix: &str| {
            format!(
                "type=bind,source={},target={target}{suffix}",
                self.root.join(name).display()
            )
        };
        let user = container_user();
        let mounts = [
            mount("conf", zot::CONF_DIR, ",readonly"),
            mount("tls", zot::TLS_DIR, ",readonly"),
            mount("data", zot::DATA_DIR, ""),
        ];
        let config_path = format!("{}/config.json", zot::CONF_DIR);
        let args: Vec<String> = [
            "--name",
            &self.container,
            "--restart",
            "unless-stopped",
            // Not a published port: Docker would open that past ufw. It also
            // lets Zot reach a webhook listener bound to loopback.
            "--network",
            "host",
            "--user",
            &user,
            "--read-only",
            "--tmpfs",
            "/tmp",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--log-driver",
            "json-file",
            "--log-opt",
            "max-size=10m",
            "--log-opt",
            "max-file=3",
            "--mount",
            &mounts[0],
            "--mount",
            &mounts[1],
            "--mount",
            &mounts[2],
            zot::IMAGE,
            "serve",
            &config_path,
        ]
        .map(String::from)
        .to_vec();
        let mut hash = Sha256::new();
        for part in args.iter().chain([&file]) {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        Ok((args, hex::encode(hash.finalize()), file))
    }

    /// Create the container, replacing an earlier one.
    fn start(&self, docker: &Docker, registry: &RegistryConfig, listen_addr: &str) -> Result<()> {
        let (args, spec, file) = self.container_args(registry, listen_addr)?;
        self.write(&self.root.join("conf/config.json"), file.as_bytes())?;
        if self.container_spec(docker)?.is_some() {
            docker.run(&["rm", "-f", &self.container], None)?;
        }
        let label = format!("{SPEC_LABEL}={spec}");
        let mut full = vec!["run", "-d", "--label", &label];
        full.extend(args.iter().map(String::as_str));
        docker
            .run(&full, None)
            .context("failed to start the registry")?;
        Ok(())
    }

    /// Whether the container runs and its spec label; `None` without one.
    fn container_spec(&self, docker: &Docker) -> Result<Option<(bool, String)>> {
        let format =
            format!("whr {{{{.State.Running}}}} {{{{index .Config.Labels \"{SPEC_LABEL}\"}}}}");
        match docker.run(
            &["container", "inspect", "--format", &format, &self.container],
            None,
        ) {
            Ok(out) => {
                let line = out
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("whr "))
                    .unwrap_or_default();
                let (running, spec) = line.split_once(' ').unwrap_or((line, ""));
                Ok(Some((running == "true", spec.to_string())))
            }
            Err(error) if format!("{error:#}").to_lowercase().contains("no such") => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn wait_ready(
        &self,
        docker: &Docker,
        registry: &RegistryConfig,
        deploy_password: Option<&str>,
    ) -> Result<()> {
        self.wait_until(Duration::from_secs(60), || {
            let anonymous = self.probe_local(registry, None)?.status;
            if anonymous != 401 {
                bail!("it answered {anonymous} without a login, expected 401");
            }
            let Some(password) = deploy_password else {
                return Ok(());
            };
            let known = self
                .probe_local(registry, Some((DEPLOY_USER, password)))?
                .status;
            if known != 200 {
                bail!("it answered {known} to the deploy account");
            }
            Ok(())
        })
        .map_err(|error| {
            let logs = docker
                .run(&["logs", "--tail", "50", &self.container], None)
                .unwrap_or_default();
            let logs: Vec<&str> = logs
                .lines()
                .filter(|l| {
                    ["error", "fatal", "panic"]
                        .iter()
                        .any(|level| l.contains(&format!("\"level\":\"{level}\"")))
                })
                .collect();
            let detail = tail(&logs.join("\n"), 2);
            let error = error.context("the registry did not come up");
            if detail.is_empty() {
                error
            } else {
                error.context(detail)
            }
        })
    }

    /// Retry `attempt` until it works; the last error when time is up.
    fn wait_until(&self, limit: Duration, attempt: impl Fn() -> Result<()>) -> Result<()> {
        let deadline = Instant::now() + limit;
        loop {
            match attempt() {
                Ok(()) => return Ok(()),
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => std::thread::sleep(Duration::from_millis(500)),
            }
        }
    }

    fn probe_local(&self, registry: &RegistryConfig, login: Option<(&str, &str)>) -> Result<Probe> {
        self.probe(registry, IpAddr::V4(Ipv4Addr::LOCALHOST), login)
    }

    /// `GET /v2/` at a given address, checking the certificate against the
    /// registry's name.
    fn probe(
        &self,
        registry: &RegistryConfig,
        address: IpAddr,
        login: Option<(&str, &str)>,
    ) -> Result<Probe> {
        let mut builder = reqwest::blocking::Client::builder()
            .no_proxy()
            .tls_info(true)
            .timeout(Duration::from_secs(10))
            .resolve(&registry.hostname, SocketAddr::new(address, registry.port));
        if let Some(pem) = &self.trust {
            builder = builder.tls_certs_merge([reqwest::Certificate::from_pem(pem)?]);
        }
        let mut request = builder
            .build()?
            .get(format!("https://{}/v2/", registry.address()));
        if let Some((user, password)) = login {
            request = request.basic_auth(user, Some(password));
        }
        let response = request.send()?;
        Ok(Probe {
            status: response.status().as_u16(),
            certificate: response
                .extensions()
                .get::<reqwest::tls::TlsInfo>()
                .and_then(|info| info.peer_certificate())
                .unwrap_or_default()
                .to_vec(),
        })
    }

    pub fn reachability(&self) -> Result<Reachability> {
        let registry = installed_registry()?;
        let ip = self.system.public_ip()?;
        let result = self.probe(&registry, IpAddr::V4(ip), None);
        let answered = match &result {
            Ok(probe) if probe.status == 401 => Ok(()),
            Ok(probe) => Err(format!("it answered {}", probe.status)),
            Err(error) => Err(format!("{:#}", anyhow::anyhow!("{error:#}"))),
        };
        // Binding works only for an address one of our interfaces has. A
        // connection to such an address never leaves the machine.
        let local = TcpListener::bind((ip, 0)).is_ok();
        Ok(judge_reachability(&registry.address(), ip, local, answered))
    }

    fn open_firewall(&self, state: &mut State, log: Log) -> Result<()> {
        if !ufw_active(self.system.as_ref()) {
            return Ok(());
        }
        let Some(current) = state.current.as_mut() else {
            return Ok(());
        };
        let rule = format!("{}/tcp", current.port);
        let output = std::sync::Mutex::new(String::new());
        self.system
            .privileged(
                "env",
                &[
                    "LC_ALL=C",
                    "ufw",
                    "allow",
                    &rule,
                    "comment",
                    "webhookr registry",
                ],
                None,
                &|line| {
                    output
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push_str(line)
                },
            )
            .context("ufw is active, but the registry port could not be opened")?;
        let existed = output
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
            .contains("Skipping");
        current.ufw |= !existed;
        log(&format!("Opened port {} in ufw", current.port));
        self.save_state(state)
    }

    /// Undo what earlier addresses left behind, except what the current one
    /// still uses. Returns what did not work; those entries stay listed.
    fn clean_stale(&self, docker: &Docker, state: &mut State, log: Log) -> Vec<String> {
        let mut problems = Vec::new();
        let current = state.current.clone();
        let mut remaining = Vec::new();
        for old in std::mem::take(&mut state.stale) {
            let mut failed = false;
            let same_host = current.as_ref().is_some_and(|c| c.hostname == old.hostname);
            let same_port = current.as_ref().is_some_and(|c| c.port == old.port);
            if !same_host {
                log(&format!("Removing the DNS record for {}", old.hostname));
                if let Err(error) = self.system.remove_record(&old.hostname) {
                    problems.push(format!("DNS record {}: {error:#}", old.hostname));
                    failed = true;
                }
            }
            if !(same_host && same_port) {
                // Fails when never logged in, which is just as good.
                let address = format!("{}:{}", old.hostname, old.port);
                let _ = docker.run(&["logout", &address], None);
            }
            if old.ufw && !same_port {
                let rule = format!("{}/tcp", old.port);
                if let Err(error) =
                    self.system
                        .privileged("ufw", &["delete", "allow", &rule], None, &|_| {})
                {
                    problems.push(format!("firewall rule {rule}: {error:#}"));
                    failed = true;
                }
            }
            if failed {
                remaining.push(old);
            }
        }
        state.stale = remaining;
        problems
    }

    fn prepare_dirs(&self) -> Result<()> {
        private_dir(&self.root)?;
        for name in ["conf", "tls", "data", "lego"] {
            let path = self.root.join(name);
            private_dir(&path)?;
            give_to_container(&path)?;
        }
        Ok(())
    }

    /// Write a file only the container's user can read.
    fn write(&self, path: &Path, contents: &[u8]) -> Result<()> {
        vault::write_private(path, contents)?;
        give_to_container(path)
    }

    fn state_path(&self) -> PathBuf {
        self.root.join("state.json")
    }

    fn load_state(&self) -> State {
        fs::read_to_string(self.state_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save_state(&self, state: &State) -> Result<()> {
        vault::write_private(&self.state_path(), &serde_json::to_vec_pretty(state)?)
    }

    fn lock_file(&self) -> Result<fs::File> {
        private_dir(&self.root)?;
        let path = self.root.join(".lock");
        fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open {}", path.display()))
    }

    /// Held for the whole operation, across processes: the daemon renews while
    /// someone may be running the CLI. Released when the file is dropped.
    fn lock(&self) -> Result<fs::File> {
        let file = self.lock_file()?;
        file.lock().context("failed to lock the registry")?;
        Ok(file)
    }

    fn try_lock(&self) -> Result<Option<fs::File>> {
        let file = self.lock_file()?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e).context("failed to lock the registry"),
        }
    }
}

fn installed_registry() -> Result<RegistryConfig> {
    config::load_config()?
        .registry
        .context("the registry is not installed")
}

fn cloudflare_token() -> Result<String> {
    vault::get(vault::CLOUDFLARE_API_TOKEN)?
        .context("no Cloudflare token is stored; connect Cloudflare first (webhookr init)")
}

/// The token Zot presents with its events, created on first use.
fn event_token() -> Result<String> {
    if let Some(token) = vault::get(vault::REGISTRY_EVENT_TOKEN)? {
        return Ok(token);
    }
    let token = crate::util::generate_secret();
    vault::set(vault::REGISTRY_EVENT_TOKEN, &token)?;
    Ok(token)
}

fn check_options(options: &InstallOptions, cfg: &AppConfig) -> Result<()> {
    let zone = cfg
        .cloudflare_tunnel
        .as_ref()
        .context("connect Cloudflare first: the registry needs a DNS record and a certificate")?;
    RegistryConfig {
        hostname: options.hostname.clone(),
        port: options.port,
        acme_email: options.acme_email.clone(),
        dynamic_dns: options.dynamic_dns,
    }
    .validate()?;
    if !options
        .hostname
        .strip_suffix(&zone.zone_name.to_ascii_lowercase())
        .is_some_and(|rest| rest.len() > 1 && rest.ends_with('.'))
    {
        bail!(
            "{} is not a subdomain of {}, the connected zone",
            options.hostname,
            zone.zone_name
        );
    }
    if let Some(route) = zone
        .routes
        .iter()
        .find(|r| r.hostname.eq_ignore_ascii_case(&options.hostname))
    {
        bail!(
            "{} already serves {} through the tunnel; the registry needs its own name",
            route.hostname,
            route.service
        );
    }
    check_port(options.port, cfg)
}

/// A port the registry may have, as far as the settings tell. Whether another
/// program holds it shows at install.
pub fn check_port(port: u16, cfg: &AppConfig) -> Result<()> {
    config::validate_registry_port(port)?;
    let reserved = [
        (
            config::listen_port(&cfg.listen_addr),
            "the webhook listener",
        ),
        (config::listen_port(&cfg.web.listen_addr), "the admin UI"),
        (crate::setup::WEB_PORT, "browser setup"),
    ];
    if let Some((port, owner)) = reserved.iter().find(|(reserved, _)| *reserved == port) {
        bail!("port {port} belongs to {owner}; choose another one");
    }
    Ok(())
}

fn check_port_free(port: u16) -> Result<()> {
    TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
        .map(drop)
        .with_context(|| format!("port {port} is in use by another program; choose another one"))
}

fn pull(docker: &Docker, image: &str, log: Log) -> Result<()> {
    if docker.run(&["image", "inspect", image], None).is_ok() {
        return Ok(());
    }
    log(&format!(
        "Downloading {}",
        image.split('@').next().unwrap_or(image)
    ));
    docker.run(&["pull", "--quiet", image], None)?;
    Ok(())
}

fn ufw_active(system: &dyn System) -> bool {
    // Checked first so servers without ufw are not asked for a password.
    if !["/usr/sbin/ufw", "/sbin/ufw"]
        .iter()
        .any(|p| Path::new(p).exists())
    {
        return false;
    }
    let active = std::sync::atomic::AtomicBool::new(false);
    let _ = system.privileged("env", &["LC_ALL=C", "ufw", "status"], None, &|line| {
        if line.trim() == "Status: active" {
            active.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    });
    active.into_inner()
}

fn judge_reachability(
    address: &str,
    ip: Ipv4Addr,
    local: bool,
    answered: Result<(), String>,
) -> Reachability {
    let check = format!("To check, open https://{address}/v2/ from another network: a login prompt or error 401 means it works.");
    match (answered, local) {
        (Ok(()), true) => Reachability::Unknown(format!(
            "The registry answers here, but {ip} is this server's own address, so this does not \
             test your provider's firewall. {check}"
        )),
        (Ok(()), false) => Reachability::Open(format!(
            "The registry answers on {ip} through your router or provider network. Other \
             networks should reach it too, though a router can treat its own side differently."
        )),
        (Err(error), true) => Reachability::Closed(format!(
            "The registry does not answer on this server's own address {ip}: {error}"
        )),
        (Err(error), false) => Reachability::Closed(format!(
            "No answer on {ip}: {error}. Either the port is closed in the provider firewall or \
             not forwarded, or this network cannot reach its own public address. {check}"
        )),
    }
}

/// `uid:gid` for the containers: this user, so both sides can use the files,
/// or an unprivileged one when webhookr is root.
fn container_user() -> String {
    let (uid, gid) = container_ids();
    format!("{uid}:{gid}")
}

fn container_ids() -> (u32, u32) {
    // SAFETY: both calls only read process attributes and cannot fail.
    match unsafe { (libc::geteuid(), libc::getegid()) } {
        (0, _) => (UNPRIVILEGED, UNPRIVILEGED),
        ids => ids,
    }
}

fn give_to_container(path: &Path) -> Result<()> {
    // SAFETY: as above.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    let (uid, gid) = container_ids();
    std::os::unix::fs::chown(path, Some(uid), Some(gid))
        .with_context(|| format!("failed to set the owner of {}", path.display()))
}

fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path)
        .and_then(|()| fs::set_permissions(path, fs::Permissions::from_mode(0o700)))
        .with_context(|| format!("failed to create {}", path.display()))
}

fn remove_dir(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("failed to delete {}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Route, TunnelConfig};

    fn options(hostname: &str, port: u16) -> InstallOptions {
        InstallOptions {
            hostname: hostname.into(),
            port,
            acme_email: String::new(),
            dynamic_dns: true,
        }
    }

    fn connected() -> AppConfig {
        AppConfig {
            cloudflare_tunnel: Some(TunnelConfig {
                zone_name: "example.com".into(),
                routes: vec![Route {
                    hostname: "app.example.com".into(),
                    service: "http://localhost:3000".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_address_is_checked_before_anything_happens() {
        let cfg = connected();
        check_options(&options("registry.example.com", 5443), &cfg).unwrap();
        for (host, port) in [
            ("registry.other.com", 5443),
            ("example.com", 5443),
            ("evilexample.com", 5443),
            ("app.example.com", 5443),
            ("regi stry.example.com", 5443),
            ("registry.example.com", 443),
            ("registry.example.com", 80),
            (
                "registry.example.com",
                config::listen_port(&cfg.listen_addr),
            ),
            (
                "registry.example.com",
                config::listen_port(&cfg.web.listen_addr),
            ),
            ("registry.example.com", crate::setup::WEB_PORT),
        ] {
            assert!(
                check_options(&options(host, port), &cfg).is_err(),
                "{host}:{port}"
            );
        }
        let error = check_options(
            &options("registry.example.com", 5443),
            &AppConfig::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("connect Cloudflare first"));
    }

    #[test]
    fn a_port_someone_listens_on_is_refused() {
        let taken = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        assert!(check_port_free(taken.local_addr().unwrap().port()).is_err());
    }

    #[test]
    fn reaching_our_own_address_is_not_called_open() {
        let ip = Ipv4Addr::new(203, 0, 113, 7);
        let judge = |local, answered| judge_reachability("r.example.com:5443", ip, local, answered);
        assert!(matches!(judge(true, Ok(())), Reachability::Unknown(_)));
        assert!(matches!(judge(false, Ok(())), Reachability::Open(_)));
        for local in [true, false] {
            assert!(matches!(
                judge(local, Err("timeout".into())),
                Reachability::Closed(_)
            ));
        }
    }
}
