//! Preparing the machine itself: OS updates, Docker, and privileged commands.
//!
//! Only Debian and Ubuntu are managed. Everything here is safe to run again:
//! each step looks at what is already there and does the rest. Nothing prompts,
//! because the callers own the terminal (or have none) and a hidden question
//! would look like a hang.

use anyhow::{bail, Context, Result};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long to wait for another package manager. Fresh servers run cloud-init
/// and unattended-upgrades at first boot, which can take several minutes.
const APT_WAIT: Duration = Duration::from_secs(15 * 60);

/// Longest a read-only probe may take before its answer counts as "no".
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a freshly started Docker daemon gets to answer.
const DOCKER_START_TIMEOUT: Duration = Duration::from_secs(60);

/// Lines of output quoted when a command fails.
const TAIL_LINES: usize = 12;

const DOCKER_KEYRING: &str = "/etc/apt/keyrings/docker.asc";
const DOCKER_SOURCES: &str = "/etc/apt/sources.list.d/docker.sources";
const DOCKER_SOCKET: &str = "/var/run/docker.sock";
const DOCKER_PACKAGES: [&str; 5] = [
    "docker-ce",
    "docker-ce-cli",
    "containerd.io",
    "docker-buildx-plugin",
    "docker-compose-plugin",
];
/// Distribution add-ons Docker's documentation says to remove first. They hold
/// no containers or data. `containerd` and `runc` are on that list too, but may
/// be running something else, so those are left for the operator to decide.
const DOCKER_CONFLICTS: [&str; 5] = [
    "docker-compose",
    "docker-compose-v2",
    "docker-doc",
    "docker-buildx",
    "podman-docker",
];

/// Sorts after the distribution's `20auto-upgrades` and `50unattended-upgrades`,
/// so it wins without editing either.
const AUTO_UPDATES_CONF: &str = "/etc/apt/apt.conf.d/52webhookr-auto-updates";

/// What was found on this machine. Gathering it changes nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostInfo {
    /// `PRETTY_NAME` from os-release, e.g. `Ubuntu 24.04 LTS`.
    pub os: String,
    pub arch: String,
    /// Debian or Ubuntu: the only ones setup can manage.
    pub supported: bool,
    /// Root, or able to use sudo (possibly after a password: [`authorize`]).
    pub can_elevate: bool,
    /// Docker server version when the daemon answers *this user*. A daemon only
    /// root can reach counts as missing, because deploys could not use it;
    /// [`install_docker`] keeps it and grants access.
    pub docker: Option<String>,
    pub compose: bool,
    pub auto_updates: bool,
    pub reboot_required: bool,
}

/// Progress sink: one human-readable line at a time. Never receives secrets.
pub type Log<'a> = &'a (dyn Fn(&str) + Send + Sync);

pub fn inspect() -> HostInfo {
    let release = os_release();
    let docker = docker_version(false);
    HostInfo {
        os: release
            .pretty_name
            .clone()
            .unwrap_or_else(|| std::env::consts::OS.to_string()),
        arch: std::env::consts::ARCH.to_string(),
        supported: release.supported(),
        can_elevate: can_elevate(),
        compose: docker.is_some() && compose_works(false),
        docker,
        auto_updates: auto_updates_on(),
        reboot_required: reboot_required(),
    }
}

/// Refresh package lists and install all pending upgrades, non-interactively.
pub fn upgrade_os(log: Log) -> Result<()> {
    require_supported()?;
    log("Refreshing package lists");
    // By default apt reports success even when it reached no mirror at all, and
    // the upgrade after it would then "succeed" by finding nothing to do.
    apt(&["-o", "APT::Update::Error-Mode=any", "update"], log)
        .context("could not refresh the package lists")?;
    log("Installing updates");
    // What `apt upgrade` does: new packages (kernels) may be added, but nothing
    // is ever removed.
    apt(&["--with-new-pkgs", "upgrade"], log).context("could not install the updates")?;
    if reboot_required() {
        log("Updates are installed. A reboot is needed to finish applying them.");
    } else {
        log("The operating system is up to date");
    }
    Ok(())
}

/// Install Docker Engine + Compose when missing; a working install is kept.
pub fn install_docker(log: Log) -> Result<()> {
    let release = require_supported()?;

    // It answers to `docker` but is Podman, so it must go before asking whether
    // Docker works.
    if package_installed("podman-docker") {
        log("Removing podman-docker, which stands in for the docker command");
        apt(&["remove", "podman-docker"], log)?;
    }

    let mut version = docker_version(true);
    if version.is_none() && docker_service_exists() {
        log("Docker is installed but not running; starting it");
        run_privileged(
            "systemctl",
            &["enable", "--now", "docker.service"],
            None,
            log,
        )
        .context("Docker is installed but does not start; see `journalctl -u docker`")?;
        version = wait_for_docker();
        if version.is_none() {
            bail!("Docker is installed but does not answer; see `journalctl -u docker`");
        }
    }

    match version {
        Some(version) if compose_works(true) => {
            log(&format!(
                "Docker {version} is already installed; keeping it"
            ));
        }
        Some(version) => {
            log(&format!(
                "Docker {version} is already installed; adding the Compose plugin"
            ));
            add_docker_repository(&release, log)?;
            apt(&["--no-remove", "install", "docker-compose-plugin"], log)
                .context("could not install the Docker Compose plugin")?;
        }
        None => install_docker_engine(&release, log)?,
    }

    if docker_service_exists() {
        run_privileged(
            "systemctl",
            &["enable", "--now", "docker.service"],
            None,
            log,
        )
        .context("Docker is installed but does not start; see `journalctl -u docker`")?;
    }
    let version = wait_for_docker().context(if systemd_running() {
        "Docker was installed but does not answer; see `journalctl -u docker`"
    } else {
        "Docker was installed, but there is no systemd here to start it"
    })?;
    if !compose_works(true) {
        bail!("Docker {version} works, but `docker compose` does not");
    }
    allow_service_user(log)?;
    log(&format!("Docker {version} is ready"));
    Ok(())
}

/// Turn on unattended *security* updates. `reboot_at` is `Some("04:00")` when
/// the operator opted in to automatic reboots, `None` to never reboot.
pub fn enable_auto_updates(reboot_at: Option<&str>, log: Log) -> Result<()> {
    // Rendered first: a bad time must be refused before anything is installed.
    let conf = auto_updates_conf(reboot_at)?;
    require_supported()?;

    if !package_installed("unattended-upgrades") {
        log("Installing unattended-upgrades");
        apt_update(log)?;
        apt(&["install", "unattended-upgrades"], log)
            .context("could not install unattended-upgrades")?;
    }
    write_root_file(AUTO_UPDATES_CONF, conf.as_bytes(), 0o644, log)?;
    if systemd_running() {
        run_privileged(
            "systemctl",
            &[
                "enable",
                "--now",
                "apt-daily.timer",
                "apt-daily-upgrade.timer",
            ],
            None,
            log,
        )
        .context("could not turn on the daily update timers")?;
    }
    // apt reads every file in that directory, and a later one can undo this.
    if !auto_updates_on() {
        bail!("another file in /etc/apt/apt.conf.d turns automatic updates off (APT::Periodic)");
    }
    match reboot_at {
        Some(time) => log(&format!(
            "Security updates install daily; the server reboots at {time} when one needs it"
        )),
        None => log("Security updates install daily; the server never reboots by itself"),
    }
    Ok(())
}

/// Run a program as root (directly when already root, else through sudo),
/// optionally feeding `stdin`. Arguments are passed as-is, never via a shell.
/// Fails with the command's stderr tail on a non-zero exit.
///
/// Never prompts: when sudo wants a password this fails and says so. Interactive
/// callers run [`authorize`] first, while they still own the terminal.
pub fn run_privileged(program: &str, args: &[&str], stdin: Option<&[u8]>, log: Log) -> Result<()> {
    let label = std::iter::once(program)
        .chain(args.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    exec_privileged(&label, program, args, stdin, log).map_err(Into::into)
}

/// Make sure [`run_privileged`] will work, letting sudo ask for a password on
/// the terminal if it has to. Call it before switching to a full-screen UI.
/// sudo forgets after a while (15 minutes by default), so a long run should
/// call this or [`sudo_ready`] now and then to stay authorized.
pub fn authorize() -> Result<()> {
    if sudo_ready() {
        return Ok(());
    }
    if !has_sudo() {
        bail!("this needs root, and sudo is not installed; run it as root");
    }
    let status = Command::new("sudo")
        .arg("-v")
        .status()
        .context("could not run sudo")?;
    if !status.success() || !sudo_ready() {
        bail!("sudo did not grant access; run this as root or as a user who may use sudo");
    }
    Ok(())
}

/// Whether [`run_privileged`] works right now without a password. Also renews
/// sudo's memory of a password already given.
pub fn sudo_ready() -> bool {
    is_root() || probe("sudo", &["-n", "true"]).is_some()
}

/// Replace a root-owned file in one step, so a reader never sees half of it.
/// The contents are not logged and are never briefly more readable than `mode`.
pub fn write_root_file(path: &str, contents: &[u8], mode: u32, log: Log) -> Result<()> {
    let target = Path::new(path);
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        bail!("not a file path: {path}");
    };
    let tmp = dir.join(format!(".{}.webhookr-tmp", name.to_string_lossy()));
    let tmp = tmp.to_string_lossy();
    let mode = format!("{mode:04o}");
    let quiet: Log = &|_| {};

    let write = || -> Result<()> {
        // Created empty with its final mode first; `tee` keeps the mode.
        run_privileged("install", &["-m", &mode, "/dev/null", &tmp], None, log)?;
        // `tee` echoes what it writes, which must not reach the log.
        run_privileged("tee", &[&tmp], Some(contents), quiet)?;
        run_privileged("mv", &["-f", &tmp, path], None, log)
    };
    write()
        .inspect_err(|_| {
            let _ = run_privileged("rm", &["-f", &tmp], None, quiet);
        })
        .with_context(|| format!("could not write {path}"))
}

/// Check a daily reboot time: 24-hour `HH:MM`.
pub fn validate_reboot_time(time: &str) -> Result<()> {
    let valid = match time.as_bytes() {
        [h1, h2, b':', m1, m2] if [h1, h2, m1, m2].iter().all(|b| b.is_ascii_digit()) => {
            (h1 - b'0') * 10 + (h2 - b'0') < 24 && *m1 < b'6'
        }
        _ => false,
    };
    if !valid {
        bail!("the reboot time must look like 04:00 (24-hour HH:MM), not {time:?}");
    }
    Ok(())
}

// ---- Operating system ----

#[derive(Debug, Default, Clone, PartialEq)]
struct OsRelease {
    id: String,
    pretty_name: Option<String>,
    /// Release name as Docker's repository spells it, e.g. `noble`.
    codename: Option<String>,
}

impl OsRelease {
    /// Derivatives are left out on purpose: their codenames do not exist in
    /// Docker's repository and their security origins have other names.
    fn supported(&self) -> bool {
        matches!(self.id.as_str(), "debian" | "ubuntu")
    }
}

fn os_release() -> OsRelease {
    ["/etc/os-release", "/usr/lib/os-release"]
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .map(|text| parse_os_release(&text))
        .unwrap_or_default()
}

fn parse_os_release(text: &str) -> OsRelease {
    let mut fields: HashMap<&str, String> = text
        .lines()
        .filter_map(|line| line.trim().split_once('='))
        .map(|(key, value)| (key, unquote(value)))
        .filter(|(_, value)| !value.is_empty())
        .collect();
    OsRelease {
        id: fields.remove("ID").unwrap_or_default(),
        pretty_name: fields.remove("PRETTY_NAME"),
        codename: fields
            .remove("UBUNTU_CODENAME")
            .or_else(|| fields.remove("VERSION_CODENAME")),
    }
}

/// Undo the shell quoting os-release(5) allows.
fn unquote(value: &str) -> String {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' if quote == '"' => out.extend(chars.next()),
                    c => out.push(c),
                }
            }
            return out;
        }
    }
    value.to_string()
}

fn require_supported() -> Result<OsRelease> {
    let release = os_release();
    if !release.supported() {
        bail!(
            "only Debian and Ubuntu can be set up automatically, and this is {}",
            release
                .pretty_name
                .as_deref()
                .unwrap_or(std::env::consts::OS)
        );
    }
    Ok(release)
}

fn systemd_running() -> bool {
    // The check sd_booted(3) makes: systemctl can be installed without systemd
    // being in charge, as in a container.
    Path::new("/run/systemd/system").is_dir()
}

fn reboot_required() -> bool {
    if Path::new("/run/reboot-required").exists() || Path::new("/var/run/reboot-required").exists()
    {
        return true;
    }
    // Debian only writes that marker once unattended-upgrades is installed, so
    // also compare the running kernel with the newest installed one.
    let Ok(running) = std::fs::read_to_string("/proc/sys/kernel/osrelease") else {
        return false;
    };
    let newest = ["/vmlinuz", "/boot/vmlinuz"]
        .iter()
        .find_map(|link| std::fs::read_link(link).ok())
        .and_then(|target| Some(target.file_name()?.to_string_lossy().into_owned()));
    let running = running.trim();
    // A kernel the provider supplies from outside has no file here, and never
    // matches the installed one however often the server reboots.
    let from_package = Path::new("/boot")
        .join(format!("vmlinuz-{running}"))
        .exists();
    from_package && newest.is_some_and(|newest| newest != format!("vmlinuz-{running}"))
}

fn auto_updates_on() -> bool {
    Path::new("/usr/bin/unattended-upgrade").exists()
        && probe("apt-config", &["dump"]).is_some_and(|dump| periodic_upgrades_on(&dump))
}

/// Whether `apt-config dump` says the daily job installs upgrades.
fn periodic_upgrades_on(dump: &str) -> bool {
    let value = |key: &str| {
        dump.lines().rev().find_map(|line| {
            let (name, value) = line.split_once(' ')?;
            (name == key).then(|| value.trim_matches(['"', ';']).to_string())
        })
    };
    let on = |value: Option<String>| value.is_some_and(|v| !v.is_empty() && v != "0");
    on(value("APT::Periodic::Unattended-Upgrade"))
        && value("APT::Periodic::Enable").as_deref() != Some("0")
}

/// The drop-in for security updates. It clears the distribution's origin lists
/// because apt adds to lists instead of replacing them, and Debian's also
/// allows ordinary point-release updates.
fn auto_updates_conf(reboot_at: Option<&str>) -> Result<String> {
    if let Some(time) = reboot_at {
        validate_reboot_time(time)?;
    }
    let reboot = match reboot_at {
        Some(time) => format!(
            "Unattended-Upgrade::Automatic-Reboot \"true\";\n\
             Unattended-Upgrade::Automatic-Reboot-Time \"{time}\";\n"
        ),
        None => "Unattended-Upgrade::Automatic-Reboot \"false\";\n".to_string(),
    };
    // unattended-upgrades fills in ${distro_codename} itself. Origins of the
    // other distribution never match, so one file serves both.
    Ok(format!(
        r#"// Written by webhookr: security updates only. Changes here are overwritten;
// put your own in a file that sorts later, such as 99local.
APT::Periodic::Enable "1";
APT::Periodic::Update-Package-Lists "1";
APT::Periodic::Unattended-Upgrade "1";

#clear Unattended-Upgrade::Allowed-Origins;
#clear Unattended-Upgrade::Origins-Pattern;
Unattended-Upgrade::Origins-Pattern {{
    "origin=Debian,codename=${{distro_codename}}-security,label=Debian-Security";
    "origin=Ubuntu,archive=${{distro_codename}}-security";
    "origin=UbuntuESM,archive=${{distro_codename}}-infra-security";
    "origin=UbuntuESMApps,archive=${{distro_codename}}-apps-security";
}};

{reboot}"#
    ))
}

// ---- Packages ----

fn package_installed(name: &str) -> bool {
    probe("dpkg-query", &["-W", "-f", "${db:Status-Status}", name])
        .is_some_and(|status| status == "installed")
}

fn apt_update(log: Log) -> Result<()> {
    log("Refreshing package lists");
    apt(&["update"], log).context("could not refresh the package lists")
}

/// Run apt-get without questions, keeping configuration files the operator (or
/// the provider's image) changed, and waiting for other package managers.
fn apt(args: &[&str], log: Log) -> Result<()> {
    let lock_timeout = format!("DPkg::Lock::Timeout={}", APT_WAIT.as_secs());
    // Through env(1) because sudo drops variables set on this process.
    let mut full = vec![
        "DEBIAN_FRONTEND=noninteractive",
        // Restart services using a replaced library instead of asking which.
        "NEEDRESTART_MODE=a",
        // Some packages manage their configuration through ucf, not dpkg.
        "UCF_FORCE_CONFFOLD=1",
        // Matched against below, and spares Perl's warnings on a server whose
        // SSH session brought a locale that is not installed.
        "LC_ALL=C.UTF-8",
        "apt-get",
        "-q",
        "-y",
        "-o",
        "Dpkg::Use-Pty=0",
        "-o",
        "Dpkg::Options::=--force-confdef",
        "-o",
        "Dpkg::Options::=--force-confold",
        "-o",
        &lock_timeout,
    ];
    full.extend_from_slice(args);
    let label = format!("apt-get {}", args.join(" "));

    // A retry every few seconds would bury the log in the same two lines.
    let without_lock_errors = |line: &str| {
        if apt_problem(line) != Some(AptProblem::Locked) {
            log(line);
        }
    };
    let started = Instant::now();
    let mut announced = false;
    let mut repaired = false;
    loop {
        let Err(failure) = exec_privileged(&label, "env", &full, None, &without_lock_errors) else {
            return Ok(());
        };
        match apt_problem(&failure.tail) {
            // DPkg::Lock::Timeout does not cover the lock on the package lists.
            Some(AptProblem::Locked) if started.elapsed() < APT_WAIT => {
                if !announced {
                    log("Waiting for another package manager to finish");
                    announced = true;
                }
                std::thread::sleep(Duration::from_secs(5));
            }
            // Left behind when an earlier install was cut short, e.g. by a
            // reboot. Nothing can be installed until it is finished.
            Some(AptProblem::Interrupted) if !repaired => {
                log("Finishing an interrupted package installation");
                repaired = true;
                exec_privileged(
                    "dpkg --configure -a",
                    "env",
                    &[
                        "DEBIAN_FRONTEND=noninteractive",
                        "UCF_FORCE_CONFFOLD=1",
                        "LC_ALL=C.UTF-8",
                        "dpkg",
                        "--force-confdef",
                        "--force-confold",
                        "--configure",
                        "-a",
                    ],
                    None,
                    log,
                )?;
            }
            _ => return Err(failure.into()),
        }
    }
}

#[derive(Debug, PartialEq)]
enum AptProblem {
    Locked,
    Interrupted,
}

fn apt_problem(output: &str) -> Option<AptProblem> {
    // Only errors count: apt also mentions locks while waiting for one.
    let errors = || output.lines().filter(|line| line.starts_with("E: "));
    if errors().any(|line| line.contains("dpkg --configure -a")) {
        return Some(AptProblem::Interrupted);
    }
    errors()
        .any(|line| {
            line.contains("Could not get lock")
                || line.contains("Unable to lock")
                || line.contains("Unable to acquire the dpkg")
        })
        .then_some(AptProblem::Locked)
}

// ---- Docker ----

fn install_docker_engine(release: &OsRelease, log: Log) -> Result<()> {
    if ["containerd", "runc"].into_iter().any(package_installed) {
        bail!(
            "the distribution's containerd or runc is installed and conflicts with Docker. \
             If nothing on this server uses it, run `sudo apt-get remove containerd runc` \
             and try again"
        );
    }
    let conflicts: Vec<&str> = DOCKER_CONFLICTS
        .into_iter()
        .filter(|package| package_installed(package))
        .collect();
    if !conflicts.is_empty() {
        log(&format!(
            "Removing packages that conflict with Docker: {}",
            conflicts.join(", ")
        ));
        let mut args = vec!["remove"];
        args.extend(&conflicts);
        apt(&args, log).context("could not remove the conflicting packages")?;
    }

    add_docker_repository(release, log)?;
    log("Installing Docker Engine and the Compose plugin");
    // Anything else in the way is not ours to remove.
    let mut args = vec!["--no-remove", "install"];
    args.extend(DOCKER_PACKAGES);
    apt(&args, log).context("could not install Docker")?;
    Ok(())
}

/// Set up Docker's own apt repository, following
/// <https://docs.docker.com/engine/install/ubuntu/> and its Debian twin.
fn add_docker_repository(release: &OsRelease, log: Log) -> Result<()> {
    // A second entry with another keyring makes apt refuse to run at all.
    if docker_repository_configured() {
        log("Docker's package repository is already set up");
        return apt_update(log);
    }
    let codename = release
        .codename
        .as_deref()
        .context("this release has no codename, so Docker's repository cannot be chosen")?;
    let arch = probe("dpkg", &["--print-architecture"])
        .context("could not read the package architecture")?;
    let base = format!("https://download.docker.com/linux/{}", release.id);

    apt_update(log)?;
    apt(&["install", "ca-certificates", "curl"], log)
        .context("could not install what is needed to reach Docker's repository")?;

    log("Adding Docker's package repository");
    // Checked before writing: a source without packages would break every later
    // `apt-get update` on this server.
    run_privileged(
        "curl",
        &[
            "-fsSL",
            "--retry",
            "3",
            "-o",
            "/dev/null",
            &format!("{base}/dists/{codename}/Release"),
        ],
        None,
        log,
    )
    .with_context(|| {
        format!("could not find packages for {codename} in Docker's repository at {base}")
    })?;
    run_privileged(
        "install",
        &["-m", "0755", "-d", "/etc/apt/keyrings"],
        None,
        log,
    )?;
    run_privileged(
        "curl",
        &[
            "-fsSL",
            "--retry",
            "3",
            "-o",
            DOCKER_KEYRING,
            &format!("{base}/gpg"),
        ],
        None,
        log,
    )
    .context("could not download Docker's signing key")?;
    run_privileged("chmod", &["a+r", DOCKER_KEYRING], None, log)?;
    write_root_file(
        DOCKER_SOURCES,
        docker_sources(&base, codename, &arch).as_bytes(),
        0o644,
        log,
    )?;
    apt_update(log)
}

fn docker_sources(base: &str, codename: &str, arch: &str) -> String {
    format!(
        "Types: deb\n\
         URIs: {base}\n\
         Suites: {codename}\n\
         Components: stable\n\
         Architectures: {arch}\n\
         Signed-By: {DOCKER_KEYRING}\n"
    )
}

/// Whether any apt source already points at Docker's repository.
fn docker_repository_configured() -> bool {
    let listed = std::fs::read_dir("/etc/apt/sources.list.d")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext == "list" || ext == "sources")
        });
    std::iter::once(Path::new("/etc/apt/sources.list").to_path_buf())
        .chain(listed)
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .any(|text| mentions_docker_repository(&text))
}

fn mentions_docker_repository(sources: &str) -> bool {
    // deb822 files can be switched off as a whole.
    let disabled = sources
        .lines()
        .any(|line| line.to_ascii_lowercase().replace(' ', "") == "enabled:no");
    !disabled
        && sources.lines().any(|line| {
            !line.trim_start().starts_with('#') && line.contains("//download.docker.com/linux/")
        })
}

fn docker_service_exists() -> bool {
    systemd_running() && probe("systemctl", &["cat", "docker.service"]).is_some()
}

/// The server version when the daemon answers, optionally asking as root.
fn docker_version(as_root: bool) -> Option<String> {
    // Podman's stand-in accepts the same commands but is not what deploys need.
    probe("docker", &["--version"]).filter(|out| out.starts_with("Docker version"))?;
    docker_probe(as_root, &["version", "--format", "{{.Server.Version}}"])
        .filter(|version| !version.is_empty())
}

fn compose_works(as_root: bool) -> bool {
    docker_probe(as_root, &["compose", "version"]).is_some()
}

fn docker_probe(as_root: bool, args: &[&str]) -> Option<String> {
    probe("docker", args).or_else(|| {
        if !as_root || is_root() {
            return None;
        }
        let mut full = vec!["-n", "docker"];
        full.extend_from_slice(args);
        probe("sudo", &full)
    })
}

fn wait_for_docker() -> Option<String> {
    let started = Instant::now();
    loop {
        if let Some(version) = docker_version(true) {
            return Some(version);
        }
        if !systemd_running() || started.elapsed() > DOCKER_START_TIMEOUT {
            return None;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Let the account that runs deploys use Docker.
fn allow_service_user(log: Log) -> Result<()> {
    let Some(user) = service_user().filter(|user| user != "root") else {
        return Ok(());
    };
    if !Path::new(DOCKER_SOCKET).exists() && docker_version(false).is_some() {
        // Rootless, or a remote daemon: the group has no say in either.
        return Ok(());
    }
    if probe("getent", &["group", "docker"]).is_none() {
        log(&format!(
            "This Docker has no docker group; make sure {user} can use it before deploying"
        ));
        return Ok(());
    }
    let member = probe("id", &["-nG", &user])
        .is_some_and(|groups| groups.split_whitespace().any(|group| group == "docker"));
    if !member {
        run_privileged("usermod", &["-aG", "docker", &user], None, log)
            .with_context(|| format!("could not add {user} to the docker group"))?;
        log(&format!(
            "Added {user} to the docker group. Restart the webhookr daemon for it to apply."
        ));
    }
    // Groups are fixed when a process starts, so the rest of this very setup run
    // would still be refused. Owning the socket works at once and grants nothing
    // the group does not; the socket is recreated as root's at the next boot,
    // when the group has taken over.
    if current_user().as_deref() == Some(&user) && docker_version(false).is_none() {
        run_privileged("chown", &[&user, DOCKER_SOCKET], None, log)
            .context("could not open the Docker socket to this session")?;
    }
    Ok(())
}

/// The account the daemon runs as: whoever runs setup, or, when that is root,
/// the one named in the systemd unit.
fn service_user() -> Option<String> {
    if !is_root() {
        return current_user();
    }
    let unit = std::fs::read_to_string("/etc/systemd/system/webhookr.service").ok()?;
    unit_user(&unit)
}

/// Why settings saved by this process would not reach the installed daemon: it
/// runs as another account, or is told to look somewhere else. `None` when they
/// would, or when no service is installed. The message suggests running
/// `webhookr <command>` the right way.
pub fn settings_mismatch(command: &str) -> Option<String> {
    if !systemd_running() {
        return None;
    }
    let shown = probe(
        "systemctl",
        &["show", "webhookr", "-p", "LoadState,User,Environment"],
    )?;
    mismatch(&shown, &current_user()?, command, |name| {
        std::env::var(name).ok()
    })
}

/// [`settings_mismatch`], from the output of `systemctl show`.
fn mismatch(
    shown: &str,
    user: &str,
    command: &str,
    ours: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let property = |name: &str| {
        shown
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or_default()
            .trim()
    };
    if property("LoadState") != "loaded" {
        return None;
    }
    let owner = Some(property("User"))
        .filter(|user| !user.is_empty())
        .unwrap_or("root");
    let same_user = owner == user;

    // `env` arguments that turn our environment into the service's.
    let (mut unset, mut set) = (String::new(), String::new());
    let home = |sub: &str| dirs::home_dir().map(|home| home.join(sub));
    for (name, default) in [
        ("WEBHOOKR_CONFIG", None),
        ("WEBHOOKR_CONFIG_DIR", None),
        ("WEBHOOKR_STATE_DIR", None),
        ("XDG_CONFIG_HOME", home(".config")),
        ("XDG_DATA_HOME", home(".local/share")),
    ] {
        let theirs = property("Environment")
            .split_whitespace()
            .find_map(|pair| {
                let (key, value) = pair.trim_matches('"').split_once('=')?;
                (key == name).then(|| value.to_string())
            });
        // sudo starts the other account with a clean environment.
        let ours = ours(name).filter(|_| same_user);
        let effective = |value: &Option<String>| value.clone().map(PathBuf::from).or(default.clone());
        if effective(&theirs) != effective(&ours) {
            match theirs {
                Some(value) => set.push_str(&format!("{name}={value} ")),
                None => unset.push_str(&format!("-u {name} ")),
            }
        }
    }
    if same_user && unset.is_empty() && set.is_empty() {
        return None;
    }
    let sudo = if same_user {
        String::new()
    } else {
        format!("sudo -u {owner} -H ")
    };
    let env = if unset.is_empty() && set.is_empty() {
        ""
    } else {
        "env "
    };
    Some(format!(
        "the webhookr service runs as {owner} and would not see settings saved here. \
         Run instead: {sudo}{env}{unset}{set}webhookr {command}"
    ))
}

fn unit_user(unit: &str) -> Option<String> {
    unit.lines()
        .filter_map(|line| line.trim().strip_prefix("User="))
        .next_back()
        .map(|user| user.trim().to_string())
        .filter(|user| !user.is_empty())
}

// ---- Running commands ----

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn current_user() -> Option<String> {
    probe("id", &["-un"])
}

fn has_sudo() -> bool {
    probe("sudo", &["--version"]).is_some()
}

fn can_elevate() -> bool {
    if sudo_ready() {
        return true;
    }
    // sudo answers "password required" to everyone, allowed or not, so group
    // membership is the best answer available without asking for one.
    has_sudo()
        && probe("id", &["-nG"]).is_some_and(|groups| {
            groups
                .split_whitespace()
                .any(|group| matches!(group, "sudo" | "admin" | "wheel"))
        })
}

/// `PATH` with the system directories added. `su` without `-` leaves them out,
/// and dpkg refuses to work without them.
fn system_path() -> String {
    let mut path = std::env::var("PATH").unwrap_or_default();
    for dir in ["/usr/local/sbin", "/usr/sbin", "/sbin", "/usr/bin", "/bin"] {
        if !path.split(':').any(|entry| entry == dir) {
            if !path.is_empty() {
                path.push(':');
            }
            path.push_str(dir);
        }
    }
    path
}

/// Trimmed output of a read-only command, or `None` when it is missing, fails
/// or takes too long (a wedged Docker daemon accepts connections forever).
fn probe(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .env("PATH", system_path())
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Read on the side, so output larger than the pipe cannot stall the child.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait().ok()? {
            Some(status) => break status,
            None if started.elapsed() > PROBE_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    let out = reader.join().ok()?;
    status
        .success()
        .then(|| String::from_utf8_lossy(&out).trim().to_string())
}

/// A command that did not succeed, with the end of what it said.
#[derive(Debug)]
struct Failure {
    summary: String,
    tail: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary)?;
        if !self.tail.is_empty() {
            write!(f, ": {}", self.tail)?;
        }
        Ok(())
    }
}

impl std::error::Error for Failure {}

fn exec_privileged(
    label: &str,
    program: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    log: Log,
) -> Result<(), Failure> {
    if is_root() {
        return exec(label, program, args, stdin, log);
    }
    let refused = |summary: &str| Failure {
        summary: format!("`{label}` needs root, {summary}"),
        tail: String::new(),
    };
    if !has_sudo() {
        return Err(refused("and sudo is not installed; run this as root"));
    }
    let mut full = vec!["-n", "--", program];
    full.extend_from_slice(args);
    exec(label, "sudo", &full, stdin, log).map_err(|failure| {
        // Asked separately rather than read from the message, which sudo
        // translates.
        if sudo_ready() {
            failure
        } else {
            refused("and sudo wants a password; run `sudo -v` in this terminal, then try again")
        }
    })
}

fn exec(
    label: &str,
    program: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    log: Log,
) -> Result<(), Failure> {
    let failed = |summary: String| Failure {
        summary,
        tail: String::new(),
    };
    let mut child = Command::new(program)
        .args(args)
        .env("PATH", system_path())
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| failed(format!("could not run `{label}`: {error}")))?;

    let input = child.stdin.take().zip(stdin);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_tail = Mutex::new(VecDeque::new());
    let err_tail = Mutex::new(VecDeque::new());
    // All three at once: a child blocked on one full pipe never drains another.
    std::thread::scope(|scope| {
        if let Some((mut pipe, bytes)) = input {
            // An error means the child stopped reading; its exit status says why.
            scope.spawn(move || drop(pipe.write_all(bytes)));
        }
        if let Some(pipe) = stdout {
            scope.spawn(|| stream(pipe, &out_tail, log));
        }
        if let Some(pipe) = stderr {
            scope.spawn(|| stream(pipe, &err_tail, log));
        }
    });

    let status = child
        .wait()
        .map_err(|error| failed(format!("lost track of `{label}`: {error}")))?;
    if status.success() {
        return Ok(());
    }
    let tail = |lines: Mutex<VecDeque<String>>| {
        let lines = lines.into_inner().unwrap_or_else(|e| e.into_inner());
        Vec::from(lines).join("\n")
    };
    Err(Failure {
        summary: match status.code() {
            Some(code) => format!("`{label}` failed with exit code {code}"),
            None => format!("`{label}` was killed"),
        },
        tail: Some(tail(err_tail))
            .filter(|tail| !tail.is_empty())
            .unwrap_or_else(|| tail(out_tail)),
    })
}

/// Pass each line to `log` and remember the last few.
fn stream(pipe: impl Read, tail: &Mutex<VecDeque<String>>, log: Log) {
    let mut reader = BufReader::new(pipe);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        match reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = clean_line(&String::from_utf8_lossy(&raw));
        if line.is_empty() {
            continue;
        }
        let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
        // apt repeats itself every second while it waits for a lock.
        if tail.back() == Some(&line) {
            continue;
        }
        log(&line);
        if tail.len() == TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    }
}

/// Reduce terminal output to plain text: the final state of a progress line,
/// without the escape sequences that would garble the terminal wizard.
fn clean_line(raw: &str) -> String {
    let line = raw.trim_end();
    let line = line.rsplit('\r').next().unwrap_or(line);
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' if chars.peek() == Some(&'[') => {
                chars.next();
                // Parameters, then one final byte in this range.
                while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
            }
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_os_release() {
        let ubuntu = parse_os_release(
            "PRETTY_NAME=\"Ubuntu 24.04.5 LTS\"\nID=ubuntu\nID_LIKE=debian\n\
             VERSION_CODENAME=noble\nUBUNTU_CODENAME=noble\n",
        );
        assert_eq!(ubuntu.pretty_name.as_deref(), Some("Ubuntu 24.04.5 LTS"));
        assert_eq!(ubuntu.codename.as_deref(), Some("noble"));
        assert!(ubuntu.supported());

        let debian = parse_os_release(
            "PRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\nVERSION_CODENAME=bookworm\nID=debian",
        );
        assert_eq!(debian.codename.as_deref(), Some("bookworm"));
        assert!(debian.supported());

        // Close relatives have their own codenames and update origins.
        let mint = parse_os_release(
            "ID=linuxmint\nID_LIKE=\"ubuntu debian\"\nVERSION_CODENAME=wilma\nUBUNTU_CODENAME=noble",
        );
        assert_eq!(mint.codename.as_deref(), Some("noble"));
        assert!(!mint.supported());
        assert!(!parse_os_release("ID=fedora").supported());
        assert_eq!(parse_os_release("# nothing\n\n"), OsRelease::default());
    }

    #[test]
    fn unquotes_os_release_values() {
        assert_eq!(unquote("plain"), "plain");
        assert_eq!(unquote("'it is'"), "it is");
        assert_eq!(unquote(r#""a \"b\" \$c \\""#), r#"a "b" $c \"#);
        assert_eq!(unquote("\""), "\"");
    }

    #[test]
    fn reboot_time_is_a_strict_24_hour_time() {
        for good in ["00:00", "04:00", "19:59", "23:59"] {
            assert!(validate_reboot_time(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "4:00",
            "24:00",
            "23:60",
            "04-00",
            "04:00 ",
            "now",
            "99:00",
            "0٤:00",
            "04:00\"; x",
            "::::",
        ] {
            assert!(validate_reboot_time(bad).is_err(), "{bad}");
            // It ends up inside a root-owned configuration file.
            assert!(auto_updates_conf(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn auto_updates_take_security_origins_only() {
        let conf = auto_updates_conf(None).unwrap();
        let origins: Vec<&str> = conf
            .lines()
            .filter(|line| line.trim_start().starts_with("\"origin="))
            .collect();
        assert!(!origins.is_empty());
        for origin in &origins {
            assert!(origin.contains("security"), "{origin}");
        }
        // Without these the distribution's broader lists stay in force.
        assert!(conf.contains("#clear Unattended-Upgrade::Allowed-Origins;"));
        assert!(conf.contains("#clear Unattended-Upgrade::Origins-Pattern;"));
        assert!(conf.contains("\"origin=Ubuntu,archive=${distro_codename}-security\";"));
    }

    #[test]
    fn auto_updates_reboot_only_when_asked() {
        let never = auto_updates_conf(None).unwrap();
        assert!(never.contains("Automatic-Reboot \"false\";"));
        assert!(!never.contains("Automatic-Reboot-Time"));

        let nightly = auto_updates_conf(Some("04:30")).unwrap();
        assert!(nightly.contains("Automatic-Reboot \"true\";"));
        assert!(nightly.contains("Automatic-Reboot-Time \"04:30\";"));
    }

    #[test]
    fn detects_whether_automatic_updates_are_on() {
        let on = "APT::Periodic \"\";\nAPT::Periodic::Unattended-Upgrade \"1\";\n";
        assert!(periodic_upgrades_on(on));
        assert!(!periodic_upgrades_on(&format!(
            "{on}APT::Periodic::Enable \"0\";\n"
        )));
        assert!(!periodic_upgrades_on(
            "APT::Periodic::Unattended-Upgrade \"0\";"
        ));
        assert!(!periodic_upgrades_on(""));
    }

    #[test]
    fn renders_the_docker_repository() {
        assert_eq!(
            docker_sources(
                "https://download.docker.com/linux/debian",
                "bookworm",
                "arm64"
            ),
            "Types: deb\nURIs: https://download.docker.com/linux/debian\nSuites: bookworm\n\
             Components: stable\nArchitectures: arm64\nSigned-By: /etc/apt/keyrings/docker.asc\n"
        );
    }

    #[test]
    fn finds_an_existing_docker_repository() {
        let list = "deb [arch=amd64 signed-by=/usr/share/keyrings/docker.gpg] \
                    https://download.docker.com/linux/ubuntu noble stable";
        assert!(mentions_docker_repository(list));
        assert!(!mentions_docker_repository(&format!("# {list}")));
        assert!(!mentions_docker_repository(
            "deb http://deb.debian.org/debian bookworm main"
        ));
        let ours = docker_sources("https://download.docker.com/linux/ubuntu", "noble", "amd64");
        assert!(mentions_docker_repository(&ours));
        assert!(!mentions_docker_repository(&format!("Enabled: no\n{ours}")));
    }

    #[test]
    fn tells_a_busy_apt_from_a_broken_one() {
        assert_eq!(
            apt_problem(
                "E: Could not get lock /var/lib/apt/lists/lock. It is held by process 812 (apt-get)\n\
                 E: Unable to lock directory /var/lib/apt/lists/"
            ),
            Some(AptProblem::Locked)
        );
        assert_eq!(
            apt_problem(
                "E: dpkg was interrupted, you must manually run 'dpkg --configure -a' to correct the problem."
            ),
            Some(AptProblem::Interrupted)
        );
        // Progress while waiting is not a failure to retry.
        assert_eq!(
            apt_problem(
                "Waiting for cache lock: Could not get lock /var/lib/dpkg/lock-frontend\n\
                 E: Unable to locate package nope"
            ),
            None
        );
    }

    #[test]
    fn reads_the_service_account_from_the_unit() {
        assert_eq!(
            unit_user("[Service]\nUser=deploy\nExecStart=/x serve\n").as_deref(),
            Some("deploy")
        );
        assert_eq!(unit_user("[Service]\n# User=deploy\n"), None);
        assert_eq!(unit_user("User=\n"), None);
    }

    #[test]
    fn output_lines_are_plain_text() {
        assert_eq!(
            clean_line("Reading... 5%\rReading... Done\r\n"),
            "Reading... Done"
        );
        assert_eq!(clean_line("\u{1b}[1;31mred\u{1b}[0m\tend\u{7}"), "red end");
        assert_eq!(clean_line("  indented \n"), "  indented");
        assert_eq!(clean_line("\r\n"), "");
    }

    fn collect(program: &str, args: &[&str], stdin: Option<&[u8]>) -> (Vec<String>, String) {
        let lines = Mutex::new(Vec::new());
        let result = exec(program, program, args, stdin, &|line| {
            lines.lock().unwrap().push(line.to_string())
        });
        let error = result.err().map(|e| e.to_string()).unwrap_or_default();
        (lines.into_inner().unwrap(), error)
    }

    #[test]
    fn streams_output_and_feeds_stdin() {
        assert_eq!(
            collect("cat", &[], Some(b"one\ntwo")),
            (vec!["one".to_string(), "two".to_string()], String::new())
        );
        // More than a pipe holds, each way.
        let big = "x".repeat(79) + "\n";
        let big = big.repeat(10_000);
        let (lines, error) = collect("wc", &["-c"], Some(big.as_bytes()));
        assert_eq!((lines[0].trim(), error.as_str()), ("800000", ""));
        let (lines, error) = collect("seq", &["20000"], None);
        assert_eq!((lines.len(), error.as_str()), (20_000, ""));
        // A child that never reads its input is not an error by itself.
        assert_eq!(collect("true", &[], Some(big.as_bytes())).1, "");
    }

    #[test]
    fn a_line_repeated_in_a_row_is_reported_once() {
        let (lines, _) = collect("printf", &["wait\nwait\ngo\nwait\n"], None);
        assert_eq!(lines, ["wait", "go", "wait"]);
    }

    #[test]
    fn failures_quote_the_end_of_stderr() {
        let script = "i=0; while [ $i -lt 40 ]; do echo line$i >&2; i=$((i+1)); done; exit 3";
        let (_, error) = collect("sh", &["-c", script], None);
        assert!(error.contains("exit code 3"), "{error}");
        assert!(error.ends_with("line39"), "{error}");
        assert!(!error.contains("line1\n"), "{error}");

        let (_, error) = collect("webhookr-no-such-program", &[], None);
        assert!(error.contains("could not run"), "{error}");
    }

    #[test]
    fn a_failure_never_quotes_stdin() {
        let (_, error) = collect("sh", &["-c", "cat >/dev/null; exit 1"], Some(b"hunter2"));
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[test]
    fn probes_give_up_on_a_hung_command() {
        let started = Instant::now();
        assert_eq!(probe("sleep", &["60"]), None);
        assert!(started.elapsed() < PROBE_TIMEOUT * 3);
        assert_eq!(probe("echo", &["hi"]).as_deref(), Some("hi"));
        assert_eq!(probe("false", &[]), None);
    }

    #[test]
    fn settings_must_reach_the_account_the_service_runs_as() {
        let none = |_: &str| None;
        let unit = |user: &str, env: &str| {
            format!("LoadState=loaded\nUser={user}\nEnvironment={env}\n")
        };
        assert_eq!(mismatch(&unit("ops", ""), "ops", "init", none), None);
        assert_eq!(mismatch(&unit("", ""), "root", "init", none), None);
        assert_eq!(
            mismatch("LoadState=not-found\nUser=\n", "ops", "init", none),
            None
        );
        let other = mismatch(&unit("ops", ""), "root", "init", none).unwrap();
        assert!(other.ends_with("Run instead: sudo -u ops -H webhookr init"));

        let moved = unit("ops", "RUST_LOG=info WEBHOOKR_CONFIG_DIR=/srv/hooks");
        let text = mismatch(&moved, "ops", "init", none).unwrap();
        assert!(text.ends_with("Run instead: env WEBHOOKR_CONFIG_DIR=/srv/hooks webhookr init"));
        let same = |name: &str| (name == "WEBHOOKR_CONFIG_DIR").then(|| "/srv/hooks".to_string());
        assert_eq!(mismatch(&moved, "ops", "init", same), None);
        let text = mismatch(&unit("ops", ""), "ops", "init", same).unwrap();
        assert!(text.contains("env -u WEBHOOKR_CONFIG_DIR webhookr init"));

        // Spelling out the default directory changes nothing.
        let home = dirs::home_dir().unwrap().join(".config");
        let xdg = |name: &str| (name == "XDG_CONFIG_HOME").then(|| home.display().to_string());
        assert_eq!(mismatch(&unit("ops", ""), "ops", "init", xdg), None);
    }

    #[test]
    fn inspecting_is_harmless_anywhere() {
        let info = inspect();
        assert_eq!(info.arch, std::env::consts::ARCH);
        assert!(!info.os.is_empty());
        if cfg!(target_os = "macos") {
            assert!(!info.supported);
        }
    }
}
