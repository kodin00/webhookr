//! The `cloudflared` container that holds the tunnel open.
//!
//! Docker keeps it running (`--restart unless-stopped`), not the webhookr
//! daemon, so updating or restarting webhookr does not drop traffic.
//!
//! **Image tag.** `cloudflare/cloudflared:latest`, pulled whenever the tunnel
//! is connected or `webhookr cloudflare update` runs, and never changed in
//! between. Cloudflare supports only releases from the last year, so a version
//! pinned into this binary would go stale with it.
//!
//! **Tunnel token.** Copied into the stopped container as a file only
//! cloudflared's user can read, then passed by path (`--token-file`). It is
//! never in an argument, the environment, `docker inspect`, or a plaintext
//! file in webhookr's own directories.

use crate::host::Log;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const IMAGE: &str = "cloudflare/cloudflared:latest";
const CONTAINER: &str = "webhookr-cloudflared";

/// cloudflared's metrics and health listener. Set explicitly because the
/// container default is every interface, which with host networking would be
/// the public one.
pub const METRICS_PORT: u16 = 29993;

/// The home directory and user baked into the cloudflared image.
const TOKEN_DIR: &str = "/home/nonroot";
const TOKEN_FILE: &str = "tunnel-token";
const IMAGE_USER: u64 = 65532;

/// Label holding a digest of what the container was created with.
const FINGERPRINT: &str = "webhookr.fingerprint";

const READY_TIMEOUT: Duration = Duration::from_secs(45);

/// Seam between the tunnel logic and Docker.
pub trait Connector: Send + Sync {
    /// Run the connector with this token, replacing one that differs, and wait
    /// until it has reached Cloudflare.
    fn start(&self, token: &str, log: Log) -> Result<()>;
    fn remove(&self, log: Log) -> Result<()>;
    /// Connected to Cloudflare right now. Quick; stays on this machine.
    fn connected(&self) -> bool;
}

pub struct DockerConnector {
    container: String,
    metrics_port: u16,
    ready_timeout: Duration,
}

impl Default for DockerConnector {
    fn default() -> Self {
        Self {
            container: CONTAINER.into(),
            metrics_port: METRICS_PORT,
            ready_timeout: READY_TIMEOUT,
        }
    }
}

impl DockerConnector {
    /// Everything after the image name. Free of secrets.
    fn command(&self) -> Vec<String> {
        vec![
            "tunnel".into(),
            "--no-autoupdate".into(),
            "--metrics".into(),
            format!("127.0.0.1:{}", self.metrics_port),
            "run".into(),
            "--token-file".into(),
            format!("{TOKEN_DIR}/{TOKEN_FILE}"),
        ]
    }

    fn fingerprint(&self, token: &str) -> String {
        let mut hash = Sha256::new();
        hash.update(self.command().join("\0"));
        hash.update([0]);
        hash.update(token);
        hex::encode(&hash.finalize()[..16])
    }

    fn create(&self, docker: Docker, token: &str, fingerprint: &str) -> Result<()> {
        // Docker's own output here is only ids.
        let log: Log = &|_| {};
        let label = format!("{FINGERPRINT}={fingerprint}");
        let command = self.command();
        let mut args = vec![
            "create",
            "--name",
            &self.container,
            // So `http://localhost:PORT` means this server.
            "--network",
            "host",
            "--restart",
            "unless-stopped",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            // Rotates by default, unlike json-file.
            "--log-driver",
            "local",
            "--label",
            &label,
            IMAGE,
        ];
        args.extend(command.iter().map(String::as_str));
        docker.run(&args, None, log)?;

        let started = docker
            .run(
                &["cp", "-", &format!("{}:{TOKEN_DIR}", self.container)],
                Some(&token_archive(token)),
                log,
            )
            .and_then(|()| docker.run(&["start", &self.container], None, log));
        if started.is_err() {
            // Without its token it would only restart forever.
            let _ = docker.run(&["rm", "--force", &self.container], None, log);
        }
        started
    }

    fn wait_until_connected(&self, log: Log) -> Result<()> {
        log("Waiting for the tunnel to connect");
        let deadline = Instant::now() + self.ready_timeout;
        while Instant::now() < deadline {
            if self.connected() {
                log("The tunnel is connected");
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        bail!(
            "the tunnel connector is running but has not reached Cloudflare after {} seconds. Allow outbound traffic on port 7844 (TCP and UDP), and see `docker logs {}`",
            self.ready_timeout.as_secs(),
            self.container
        )
    }
}

impl Connector for DockerConnector {
    fn start(&self, token: &str, log: Log) -> Result<()> {
        let docker = Docker::detect()?;
        log("Downloading the cloudflared image");
        if let Err(error) = docker.run(&["pull", "--quiet", IMAGE], None, log) {
            // A registry outage must not stop a tunnel that could run fine.
            if docker
                .run(&["image", "inspect", "--format", "ok", IMAGE], None, log)
                .is_err()
            {
                return Err(error.context("could not download the cloudflared image"));
            }
            log("Could not check for a newer cloudflared image; using the one already here");
        }

        let fingerprint = self.fingerprint(token);
        let image = docker.read(&["image", "inspect", "--format", "{{.Id}}", IMAGE]);
        let current = docker.read(&[
            "container",
            "inspect",
            "--format",
            &format!("{{{{.State.Running}}}} {{{{.Image}}}} {{{{index .Config.Labels \"{FINGERPRINT}\"}}}}"),
            &self.container,
        ]);
        // Leave a matching connector alone: re-running setup should not
        // interrupt the sites it serves.
        if image.is_some_and(|image| current == Some(format!("true {image} {fingerprint}"))) {
            log("The tunnel connector is already running");
            return self.wait_until_connected(log);
        }

        log("Starting the tunnel connector");
        let _ = docker.run(&["rm", "--force", &self.container], None, &|_| {});
        // cloudflared would exit over this, in a restart loop nobody sees.
        if TcpListener::bind((Ipv4Addr::LOCALHOST, self.metrics_port)).is_err() {
            bail!(
                "port {} on this server is in use, and the tunnel connector needs it",
                self.metrics_port
            );
        }
        self.create(docker, token, &fingerprint)
            .context("could not start the tunnel connector")?;
        self.wait_until_connected(log)
    }

    fn remove(&self, log: Log) -> Result<()> {
        let docker = Docker::detect()?;
        // `rm --force` fails for a missing container on some versions.
        if docker
            .run(
                &[
                    "container",
                    "inspect",
                    "--format",
                    "{{.Id}}",
                    &self.container,
                ],
                None,
                &|_| {},
            )
            .is_err()
        {
            return Ok(());
        }
        log("Stopping the tunnel connector");
        docker
            .run(&["rm", "--force", &self.container], None, log)
            .context("could not remove the tunnel connector")
    }

    fn connected(&self) -> bool {
        ready(self.metrics_port).unwrap_or(false)
    }
}

/// Ask cloudflared's `/ready`, which answers 200 only while it has a
/// connection to Cloudflare. Hand-written rather than through reqwest, whose
/// blocking client panics on an async thread, where callers may well be.
fn ready(port: u16) -> std::io::Result<bool> {
    const TIMEOUT: Duration = Duration::from_millis(300);
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.write_all(b"GET /ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut status = [0u8; 12];
    stream.read_exact(&mut status)?;
    Ok(status.starts_with(b"HTTP/1.") && status.ends_with(b" 200"))
}

/// How docker can be run: directly, or as root because this user was only just
/// given access (group membership needs a new login) or has none.
#[derive(Clone, Copy)]
enum Docker {
    Direct,
    Elevated,
}

impl Docker {
    fn detect() -> Result<Self> {
        let output = Command::new("docker")
            .args(["version", "--format", "{{.Server.Version}}"])
            .stdin(Stdio::null())
            .output();
        match output {
            Ok(out) if out.status.success() => Ok(Self::Direct),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                if stderr.to_ascii_lowercase().contains("permission denied") {
                    return Ok(Self::Elevated);
                }
                bail!("Docker is not answering: {}", last_line(&stderr))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                bail!("Docker is not installed; the tunnel connector runs in it. `webhookr init` can install it")
            }
            Err(e) => Err(e).context("could not run docker"),
        }
    }

    fn run(self, args: &[&str], stdin: Option<&[u8]>, log: Log) -> Result<()> {
        match self {
            Self::Elevated => crate::host::run_privileged("docker", args, stdin, log),
            Self::Direct => {
                let output = output(args, stdin).context("could not run docker")?;
                if !output.status.success() {
                    bail!(
                        "docker {} failed: {}",
                        args[0],
                        last_line(&String::from_utf8_lossy(&output.stderr))
                    );
                }
                Ok(())
            }
        }
    }

    /// Trimmed stdout of a successful command. Always `None` when elevated:
    /// [`crate::host::run_privileged`] does not return output.
    fn read(self, args: &[&str]) -> Option<String> {
        if matches!(self, Self::Elevated) {
            return None;
        }
        let output = output(args, None).ok().filter(|o| o.status.success())?;
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

fn output(args: &[&str], stdin: Option<&[u8]>) -> std::io::Result<Output> {
    let mut child = Command::new("docker")
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A write error means docker gave up early; its stderr says why.
        let _ = pipe.write_all(bytes);
    }
    child.wait_with_output()
}

fn last_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("no details given")
        .to_string()
}

/// A tar archive holding just the token, owned by cloudflared's user and
/// readable by nobody else. `docker cp -` keeps the ownership and mode.
fn token_archive(token: &str) -> Vec<u8> {
    let mut header = [0u8; 512];
    let mut field = |at: usize, value: &str| {
        header[at..at + value.len()].copy_from_slice(value.as_bytes());
    };
    field(0, TOKEN_FILE);
    field(100, "0000400");
    field(108, &format!("{IMAGE_USER:07o}"));
    field(116, &format!("{IMAGE_USER:07o}"));
    field(124, &format!("{:011o}", token.len()));
    field(136, &format!("{:011o}", 0));
    field(148, "        "); // checksum counts as spaces while summing
    field(156, "0"); // regular file
    field(257, "ustar\u{0}00");
    let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());

    let mut archive = header.to_vec();
    archive.extend(token.as_bytes());
    archive.resize(archive.len().next_multiple_of(512) + 1024, 0);
    archive
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};

    #[test]
    fn readiness_follows_the_status_code() {
        for (answer, expected) in [("200 OK", true), ("503 Service Unavailable", false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 512];
                let _ = stream.read(&mut request).unwrap();
                write!(stream, "HTTP/1.1 {answer}\r\nContent-Length: 0\r\n\r\n").unwrap();
            });
            assert_eq!(ready(port).unwrap(), expected);
            server.join().unwrap();
        }
    }

    #[test]
    fn the_token_is_in_no_argument_or_label() {
        let connector = DockerConnector::default();
        let token = "eyJ-secret";
        assert!(!connector.command().join(" ").contains(token));
        assert!(!connector.fingerprint(token).contains(token));
        assert_ne!(
            connector.fingerprint(token),
            connector.fingerprint("eyJ-other")
        );
    }

    /// Against real Docker with a made-up token, which Cloudflare turns away:
    /// `cargo test connector_container -- --ignored`.
    #[test]
    #[ignore = "needs Docker and network access"]
    fn connector_container_gets_the_token_as_a_private_file() {
        let connector = DockerConnector {
            container: "whr-cf-test".into(),
            metrics_port: 29983,
            ready_timeout: Duration::from_secs(3),
        };
        let secret = STANDARD.encode([0u8; 32]);
        let token = STANDARD.encode(format!(
            r#"{{"a":"{}","t":"00000000-0000-4000-8000-000000000000","s":"{secret}"}}"#,
            "0".repeat(32)
        ));
        let error = connector.start(&token, &|line| println!("{line}"));
        let read = |args: &[&str]| {
            let out = output(args, None).unwrap();
            String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr)
        };
        let inspect = read(&["inspect", "whr-cf-test"]);
        let logs = read(&["logs", "whr-cf-test"]);
        let listing = Command::new("sh")
            .args([
                "-c",
                "docker cp whr-cf-test:/home/nonroot/tunnel-token - | tar tvf -",
            ])
            .output()
            .unwrap();
        let again = connector.start(&token, &|line| println!("{line}"));
        let inspect_again = read(&["inspect", "--format", "{{.Id}}", "whr-cf-test"]);
        connector.remove(&|line| println!("{line}")).unwrap();
        connector.remove(&|line| println!("{line}")).unwrap();

        assert!(error.unwrap_err().to_string().contains("has not reached"));
        assert!(again.is_err());
        assert!(!inspect.contains(&token) && !inspect.contains(&secret));
        assert!(
            inspect.contains(inspect_again.trim()),
            "an unchanged connector was recreated"
        );
        let listing = String::from_utf8_lossy(&listing.stdout).to_string();
        assert!(
            listing.starts_with("-r--------") && listing.contains("65532"),
            "{listing}"
        );
        // Got as far as presenting the token, so it could read and parse it.
        assert!(logs.contains("Register tunnel error"), "{logs}");
        assert!(!logs.contains(&token) && !logs.contains(&secret));
    }
}
