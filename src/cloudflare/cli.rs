//! `webhookr cloudflare ...` and `webhookr route ...`.

use super::{certificate_warning, service, Zone, TOKEN_PERMISSIONS, TOKEN_URL};
use crate::config::{self, Route};
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use std::io::{self, IsTerminal, Read, Write};

#[derive(Subcommand)]
pub enum CloudflareAction {
    /// Connect this server to a Cloudflare domain through a tunnel
    ///
    /// Asks for an API token without showing it, or reads it from stdin. Run
    /// it again to change the token or repair the connection.
    Connect {
        /// Domain to use, when the token can see more than one
        #[arg(long)]
        zone: Option<String>,
    },
    /// Show the tunnel, routes, and dynamic DNS state
    Status,
    /// Remove the tunnel, its DNS records, and the stored token
    Disconnect {
        /// Skip the confirmation prompt
        #[arg(long, short)]
        yes: bool,
        /// Forget the connection here even when Cloudflare cannot be reached
        #[arg(long)]
        force: bool,
    },
    /// Update cloudflared, the program that runs the tunnel
    Update,
    /// Manage DNS-only records that point straight at this server
    Ddns {
        #[command(subcommand)]
        action: DdnsAction,
    },
}

#[derive(Subcommand)]
pub enum DdnsAction {
    /// List direct records
    List,
    /// Point a hostname at this server and follow its IP address
    Add {
        hostname: String,
        /// Set the address once instead of following it
        #[arg(long = "static")]
        fixed: bool,
        /// Replace a DNS record webhookr did not create
        #[arg(long)]
        force: bool,
    },
    /// Remove a direct record
    Remove { hostname: String },
}

#[derive(Subcommand)]
pub enum RouteAction {
    /// List subdomain routes
    List,
    /// Add a route, or change where an existing one leads
    Add {
        /// e.g. app.example.com
        hostname: String,
        /// Local port, or an address such as http://localhost:3000
        service: String,
        /// Project this route belongs to, for display
        #[arg(long)]
        project: Option<String>,
        /// Replace a DNS record or tunnel rule webhookr did not create
        #[arg(long)]
        force: bool,
    },
    /// Remove a route and its DNS record
    Remove { hostname: String },
}

/// Same look as `crate::cli`, whose helper is private to it.
fn paint(code: &str, text: &str) -> String {
    if io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn ok_tag() -> String {
    paint("32", "[ok]")
}

fn warn_tag() -> String {
    paint("33", "[>>]")
}

fn row(label: &str, value: &str) {
    println!("{} {value}", paint("2", &format!("{label:<16}")));
}

fn progress(line: &str) {
    println!("{} {line}", paint("2", "..."));
}

/// The module blocks on network I/O, which must stay off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .context("the operation crashed")?
}

pub async fn cli(action: CloudflareAction) -> Result<()> {
    blocking(move || match action {
        CloudflareAction::Connect { zone } => connect(zone),
        CloudflareAction::Status => status(),
        CloudflareAction::Disconnect { yes, force } => disconnect(yes, force),
        CloudflareAction::Update => {
            super::update_connector(&progress)?;
            println!("{} cloudflared is up to date", ok_tag());
            Ok(())
        }
        CloudflareAction::Ddns { action } => ddns(action),
    })
    .await
}

pub async fn route_cli(action: RouteAction) -> Result<()> {
    blocking(move || match action {
        RouteAction::List => route_list(),
        RouteAction::Add {
            hostname,
            service,
            project,
            force,
        } => route_add(hostname, service, project, force),
        RouteAction::Remove { hostname } => {
            super::remove_route(&hostname)?;
            println!("{} removed route {}", ok_tag(), paint("36", &hostname));
            Ok(())
        }
    })
    .await
}

fn connect(wanted: Option<String>) -> Result<()> {
    let interactive = io::stdin().is_terminal();
    let token = if interactive {
        println!("Create an API token at {}", paint("36", TOKEN_URL));
        println!("with these permissions:");
        for permission in TOKEN_PERMISSIONS {
            println!("  {permission}");
        }
        println!();
        prompt_hidden("API token")?
    } else {
        let mut text = String::new();
        io::stdin()
            .read_to_string(&mut text)
            .context("could not read the token from stdin")?;
        text.trim().to_string()
    };
    let zones = super::verify_token(&token)?;
    let zone = pick_zone(&zones, wanted.as_deref(), interactive)?;
    super::connect(&token, &zone, &progress)?;
    println!("{} connected to {}", ok_tag(), paint("1", &zone.name));
    println!(
        "{}",
        paint(
            "2",
            &format!(
                "tip: publish an app with 'webhookr route add app.{} 3000'",
                zone.name
            )
        )
    );
    Ok(())
}

fn pick_zone(zones: &[Zone], wanted: Option<&str>, interactive: bool) -> Result<Zone> {
    let names = || {
        zones
            .iter()
            .map(|z| z.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Some(wanted) = wanted {
        let wanted = wanted.trim().trim_end_matches('.');
        return zones
            .iter()
            .find(|z| z.name.eq_ignore_ascii_case(wanted))
            .cloned()
            .with_context(|| format!("the token cannot see {wanted}; it can see: {}", names()));
    }
    if let [only] = zones {
        return Ok(only.clone());
    }
    if !interactive {
        bail!(
            "the token can see several domains; pass one with --zone: {}",
            names()
        );
    }
    println!("{}", paint("1", "Domains:"));
    for (at, zone) in zones.iter().enumerate() {
        println!("  {}) {}", at + 1, zone.name);
    }
    let answer = ask("Domain number")?;
    answer
        .parse::<usize>()
        .ok()
        .and_then(|n| zones.get(n.checked_sub(1)?))
        .cloned()
        .with_context(|| format!("enter a number from 1 to {}", zones.len()))
}

fn ask(label: &str) -> Result<String> {
    print!("{label}: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// Read a line from the terminal without showing it.
fn prompt_hidden(label: &str) -> Result<String> {
    use crossterm::event::{read, Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};

    /// Restores the terminal however the prompt ends.
    struct Raw;
    impl Drop for Raw {
        fn drop(&mut self) {
            let _ = disable_raw_mode();
            println!();
        }
    }

    print!("{label} (hidden): ");
    io::stdout().flush()?;
    enable_raw_mode().context("could not hide the input; pipe the value to stdin instead")?;
    let _raw = Raw;
    let mut value = String::new();
    loop {
        let Event::Key(key) = read()? else { continue };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match key.code {
            KeyCode::Enter => return Ok(value.trim().to_string()),
            // Raw mode turns Ctrl-J (a pasted newline) into a key as well.
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok(value.trim().to_string())
            }
            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                bail!("cancelled")
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => value.clear(),
            KeyCode::Char(c) => value.push(c),
            KeyCode::Backspace => {
                value.pop();
            }
            KeyCode::Esc => bail!("cancelled"),
            _ => {}
        }
    }
}

fn status() -> Result<()> {
    let status = super::status();
    let cfg = config::load_config()?;
    let Some(tunnel) = &cfg.cloudflare_tunnel else {
        row("cloudflare:", &paint("2", "not connected"));
        if let Some(error) = status.last_error {
            println!("{} {error}", warn_tag());
        }
        println!(
            "{}",
            paint("2", "tip: connect with 'webhookr cloudflare connect'")
        );
        return Ok(());
    };
    row("domain:", &paint("1", &tunnel.zone_name));
    row("tunnel:", &tunnel.tunnel_name);
    row(
        "connector:",
        &if status.connector_running {
            paint("32", "connected")
        } else {
            paint("31", "not connected")
        },
    );
    row(
        "API token:",
        if status.token_stored {
            "stored, encrypted"
        } else {
            "missing"
        },
    );
    row("routes:", &tunnel.routes.len().to_string());
    if !tunnel.direct_records.is_empty() {
        row(
            "direct records:",
            &tunnel
                .direct_records
                .iter()
                .map(|r| r.hostname.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if let Some(ip) = &status.ddns_ip {
        row("dynamic DNS:", ip);
    }
    if !status.connector_running {
        println!(
            "{} the tunnel is down; see 'docker logs webhookr-cloudflared', or run 'webhookr cloudflare connect' again",
            warn_tag()
        );
    }
    if let Some(error) = &status.last_error {
        println!("{} {error}", warn_tag());
    }
    Ok(())
}

fn disconnect(yes: bool, force: bool) -> Result<()> {
    let cfg = config::load_config()?;
    let tunnel = cfg
        .cloudflare_tunnel
        .as_ref()
        .context("this server is not connected to Cloudflare")?;
    if !yes {
        let names: Vec<_> = tunnel
            .routes
            .iter()
            .map(|r| r.hostname.as_str())
            .chain(tunnel.direct_records.iter().map(|r| r.hostname.as_str()))
            .collect();
        if !names.is_empty() {
            println!("These hostnames will stop working: {}", names.join(", "));
        }
        let answer = ask(&format!("Disconnect from {}? [y/N]", tunnel.zone_name))?;
        if !matches!(answer.to_lowercase().as_str(), "y" | "yes") {
            println!("cancelled");
            return Ok(());
        }
    }
    super::disconnect(force, &progress)?;
    println!("{} disconnected from {}", ok_tag(), tunnel.zone_name);
    println!(
        "{}",
        paint(
            "2",
            &format!("the API token still works; delete it at {TOKEN_URL}")
        )
    );
    Ok(())
}

fn ddns(action: DdnsAction) -> Result<()> {
    match action {
        DdnsAction::List => {
            let cfg = config::load_config()?;
            let records = cfg
                .cloudflare_tunnel
                .map(|t| t.direct_records)
                .unwrap_or_default();
            if records.is_empty() {
                println!("no direct records configured");
                return Ok(());
            }
            println!("{}", paint("1", &format!("{:<40} ADDRESS", "HOSTNAME")));
            for record in records {
                println!(
                    "{} {}",
                    paint("36", &format!("{:<40}", record.hostname)),
                    if record.dynamic {
                        "follows this server"
                    } else {
                        "fixed"
                    }
                );
            }
        }
        DdnsAction::Add {
            hostname,
            fixed,
            force,
        } => {
            super::set_direct_record(&hostname, !fixed, force)?;
            println!(
                "{} {} points at this server",
                ok_tag(),
                paint("36", &hostname)
            );
            if !fixed {
                println!(
                    "{}",
                    paint("2", "'webhookr serve' keeps it on the current address")
                );
            }
        }
        DdnsAction::Remove { hostname } => {
            super::remove_direct_record(&hostname)?;
            println!("{} removed {}", ok_tag(), paint("36", &hostname));
        }
    }
    Ok(())
}

fn route_list() -> Result<()> {
    let cfg = config::load_config()?;
    let routes = cfg.cloudflare_tunnel.map(|t| t.routes).unwrap_or_default();
    if routes.is_empty() {
        println!("no routes configured");
        return Ok(());
    }
    println!(
        "{}",
        paint(
            "1",
            &format!("{:<40} {:<32} PROJECT", "HOSTNAME", "SERVICE")
        )
    );
    for route in routes {
        println!(
            "{} {:<32} {}",
            paint("36", &format!("{:<40}", route.hostname)),
            route.service,
            if route.project_id.is_empty() {
                "-"
            } else {
                &route.project_id
            }
        );
    }
    Ok(())
}

fn route_add(
    hostname: String,
    service: String,
    project: Option<String>,
    force: bool,
) -> Result<()> {
    let cfg = config::load_config()?;
    let hostname = super::normalize_hostname(&hostname)?;
    let service = service::service_from_arg(&service)?;
    let existing = cfg
        .cloudflare_tunnel
        .as_ref()
        .and_then(|t| t.routes.iter().find(|r| r.hostname == hostname));
    // Changing the port should not quietly detach the project.
    let project_id = match project {
        Some(id) if !id.is_empty() && cfg.get(&id).is_none() => bail!("unknown project id: {id}"),
        Some(id) => id,
        None => existing.map(|r| r.project_id.clone()).unwrap_or_default(),
    };
    super::add_route(
        Route {
            hostname: hostname.clone(),
            service: service.clone(),
            project_id,
        },
        force,
    )?;
    println!(
        "{} {} leads to {service}",
        ok_tag(),
        paint("36", &format!("https://{hostname}"))
    );
    let zone = cfg.cloudflare_tunnel.map(|t| t.zone_name);
    if let Some(warning) = zone.and_then(|zone| certificate_warning(&hostname, &zone)) {
        println!("{} {warning}", warn_tag());
    }
    Ok(())
}
