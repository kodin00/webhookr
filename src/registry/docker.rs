//! Running the `docker` command, also right after Docker was installed.

use super::install::System;
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// How this process reaches the Docker daemon.
pub enum Docker<'a> {
    Direct,
    /// Setup has just added this user to the `docker` group, which a running
    /// process does not notice. Going through root starts a fresh login for
    /// the same user, so `docker login` still lands in their own home.
    AsUser {
        system: &'a dyn System,
        user: String,
        home: String,
    },
}

impl<'a> Docker<'a> {
    /// Find a way that works, or say what is wrong with Docker.
    pub fn connect(system: &'a dyn System) -> Result<Self> {
        let error = match Self::Direct.run(&["version", "--format", "{{.Server.Version}}"], None) {
            Ok(_) => return Ok(Self::Direct),
            Err(error) => error,
        };
        if !format!("{error:#}").contains("permission denied") {
            return Err(error.context("Docker is not usable"));
        }
        let user = id_name()?;
        let home = dirs::home_dir()
            .context("this user has no home directory")?
            .to_string_lossy()
            .into_owned();
        let docker = Self::AsUser { system, user, home };
        docker
            .run(&["version", "--format", "{{.Server.Version}}"], None)
            .context("Docker refuses this user; add them to the docker group and log in again")?;
        Ok(docker)
    }

    /// Run `docker <args>` and return its stdout. The error carries the end of
    /// stderr; callers must keep secrets out of `args` and use `stdin`.
    pub fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<String> {
        match self {
            Self::Direct => run_direct(args, stdin),
            Self::AsUser { system, user, home } => {
                let home = format!("HOME={home}");
                let mut full = vec!["-u", user, "--", "env", &home, "docker"];
                full.extend(args);
                let lines = Mutex::new(String::new());
                system.privileged("runuser", &full, stdin, &|line| {
                    let mut lines = lines.lock().unwrap_or_else(|e| e.into_inner());
                    lines.push_str(line);
                    lines.push('\n');
                })?;
                Ok(lines.into_inner().unwrap_or_else(|e| e.into_inner()))
            }
        }
    }
}

fn run_direct(args: &[&str], stdin: Option<&[u8]>) -> Result<String> {
    let mut command = Command::new("docker");
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("the docker command was not found; install Docker first (webhookr init)")
        }
        Err(e) => return Err(e).context("failed to run docker"),
    };
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A child that exits early closes the pipe; its own error says why.
        let _ = pipe.write_all(input);
    }
    let output = child.wait_with_output().context("failed to run docker")?;
    if !output.status.success() {
        let what = args.first().copied().unwrap_or_default();
        bail!(
            "docker {what} failed: {}",
            tail(&String::from_utf8_lossy(&output.stderr), 6)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The last `count` non-empty lines on one line, for error messages.
pub fn tail(text: &str, count: usize) -> String {
    let text = crate::util::strip_ansi(text);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines[lines.len().saturating_sub(count)..].join("; ")
}

fn id_name() -> Result<String> {
    let output = Command::new("id")
        .arg("-un")
        .stdin(Stdio::null())
        .output()
        .context("failed to look up the current user")?;
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if name.is_empty() {
        bail!("failed to look up the current user");
    }
    Ok(name)
}
