//! Command-line interface for webhookr.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::io::{self, IsTerminal, Write};

use crate::backup;
use crate::cloudflare;
use crate::config::{self, ProjectConfig};
use crate::executor;
use crate::server;
use crate::state;
use crate::tui;
use crate::update;
use crate::util;

#[derive(Parser)]
#[command(
    name = "webhookr",
    // Carries the release commit, so "which build is this?" has an answer
    // without opening the UI. A rolling `latest` tag cannot answer it.
    version = update::version_string(),
    about = "Self-hosted webhook runner",
    long_about = None
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Run the webhook daemon in the foreground (use systemd to daemonize)
    Serve {
        /// Override the listen port
        #[arg(long, short)]
        port: Option<u16>,
        /// Start the web admin UI for this run only (not persisted)
        #[arg(long)]
        web: bool,
        /// Do not start the web admin UI, even if it is enabled in config
        #[arg(long, conflicts_with = "web")]
        no_web: bool,
        /// Override the admin UI port for this run only
        #[arg(long)]
        web_port: Option<u16>,
    },
    /// Manage the web admin UI
    Web {
        #[command(subcommand)]
        action: WebAction,
    },
    /// Show daemon + project status
    Status,
    /// List configured projects
    List,
    /// Add a new project (prompts for anything not provided)
    Add {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long, default_value = "main")]
        branch: String,
        #[arg(long)]
        command: Option<String>,
        #[arg(long, default_value = "github")]
        verify_mode: String,
        /// Git repository URL; cloned automatically when path is absent
        #[arg(long, default_value = "")]
        repository: String,
        /// custom, compose_build, compose_pull, or compose_up
        #[arg(long, default_value = "custom")]
        preset: String,
        /// Compose file relative to the project path
        #[arg(long, default_value = "compose.yaml")]
        compose_file: String,
        /// Compose profile; repeat for multiple profiles
        #[arg(long = "compose-profile")]
        compose_profiles: Vec<String>,
        /// When to deploy: `push` and/or `merge`; repeat for multiple. Empty
        /// (the default) deploys on every delivery.
        #[arg(long = "trigger-event")]
        trigger_events: Vec<String>,
        /// PR source branch whose merge may trigger a deploy; repeat for
        /// multiple. Empty (the default) accepts any merge.
        #[arg(long = "merge-source")]
        merge_sources: Vec<String>,
        /// Env file relative to the project path (primary branch)
        #[arg(long, default_value = "")]
        env_file: String,
        /// Compose project name (`docker compose -p`) for the primary branch
        #[arg(long, default_value = "")]
        compose_project: String,
    },
    /// Edit an existing project
    Edit {
        #[arg(long)]
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        verify_mode: Option<String>,
        #[arg(long)]
        repository: Option<String>,
        #[arg(long)]
        preset: Option<String>,
        #[arg(long)]
        compose_file: Option<String>,
        #[arg(long = "compose-profile")]
        compose_profiles: Vec<String>,
        /// When to deploy: `push` and/or `merge`; repeat for multiple. Absent
        /// leaves the stored triggers unchanged.
        #[arg(long = "trigger-event")]
        trigger_events: Vec<String>,
        /// PR source branch whose merge may trigger a deploy; repeat for
        /// multiple. Absent leaves the stored sources unchanged.
        #[arg(long = "merge-source")]
        merge_sources: Vec<String>,
        /// Env file relative to the project path (empty string clears it)
        #[arg(long)]
        env_file: Option<String>,
        /// Compose project name for the primary branch (empty string clears it)
        #[arg(long)]
        compose_project: Option<String>,
    },
    /// Manage extra branch targets deployed from one project's checkout
    Branch {
        #[command(subcommand)]
        action: BranchAction,
    },
    /// Remove a project
    Remove {
        #[arg(long)]
        id: String,
        #[arg(long)]
        yes: bool,
    },
    /// Show or rotate a project's webhook secret
    Key {
        #[arg(long)]
        id: String,
        #[arg(long)]
        rotate: bool,
    },
    /// Tail the latest run log for a project
    Logs {
        #[arg(long)]
        id: String,
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
    /// Pull the latest source, then run the project's deployment
    Run {
        #[arg(long)]
        id: String,
        /// Skip the Git update and deploy the checkout as-is
        #[arg(long)]
        no_pull: bool,
        /// Branch target to deploy (default: the project's primary branch)
        #[arg(long)]
        branch: Option<String>,
    },
    /// Roll the project back to a previously successful run
    Rollback {
        /// Project id
        id: String,
        /// Run id or commit sha (a unique prefix works) to roll back to.
        /// Absent picks the previous good deploy: the newest successful run
        /// that is not the checkout's current HEAD.
        #[arg(long)]
        to: Option<String>,
        /// Roll back code only; never restore the database
        #[arg(long)]
        no_db: bool,
        /// Answer the restore prompt in advance; required to restore the
        /// database when stdin is not a terminal
        #[arg(long)]
        yes: bool,
        /// Branch target to roll back (default: the primary branch, unless
        /// `--to` names a run, which brings its own branch)
        #[arg(long)]
        branch: Option<String>,
    },
    /// Dump the project's database now, outside any deploy run
    Backup {
        /// Project id
        id: String,
        /// Branch target whose database to dump (default: primary branch)
        #[arg(long)]
        branch: Option<String>,
    },
    /// Replace this binary with the latest published build
    Update {
        /// Report what would change without downloading anything
        #[arg(long)]
        check: bool,
    },
    /// Show the running build and check for a newer published one
    Version {
        /// Skip the check against the published release
        #[arg(long)]
        offline: bool,
    },
    /// Provision a Cloudflare Tunnel and public hostname
    Cloudflare {
        /// Scoped API token (or set CLOUDFLARE_API_TOKEN)
        #[arg(long, env = "CLOUDFLARE_API_TOKEN", hide_env_values = true)]
        api_token: String,
        /// Public hostname for the webhook listener, e.g. hooks.example.com.
        /// Omit it to serve everything from --admin-hostname instead.
        #[arg(long)]
        hostname: Option<String>,
        /// Public hostname for the web admin UI. On its own it also serves
        /// webhooks at /webhook/<id>.
        #[arg(long)]
        admin_hostname: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum BranchAction {
    /// List a project's branches (primary first) with their effective settings
    List {
        /// Project id
        project: String,
    },
    /// Add an extra branch target
    Add {
        /// Project id
        project: String,
        /// Branch name, e.g. sandbox
        branch: String,
        /// custom, compose_build, compose_pull, or compose_up
        #[arg(long)]
        preset: Option<String>,
        /// Shell command for the custom preset
        #[arg(long)]
        command: Option<String>,
        /// Compose file relative to the project path
        #[arg(long)]
        compose_file: Option<String>,
        /// Env file relative to the project path
        #[arg(long)]
        env_file: Option<String>,
        /// Compose project name (default: <project id>-<branch>)
        #[arg(long)]
        compose_project: Option<String>,
        /// Comma-separated compose profiles
        #[arg(long, value_delimiter = ',')]
        profiles: Vec<String>,
    },
    /// Remove an extra branch target
    Remove {
        /// Project id
        project: String,
        /// Branch name
        branch: String,
    },
    /// Set one field of an extra branch target
    Set {
        /// Project id
        project: String,
        /// Branch name
        branch: String,
        /// preset, command, compose_file, profiles, env_file, compose_project, or merge_sources
        key: String,
        /// New value (comma-separated for profiles / merge_sources; empty clears)
        value: String,
    },
}

#[derive(Subcommand)]
pub enum WebAction {
    /// Turn the admin UI on (persisted to config.json)
    Enable {
        /// Bind address. Loopback still works through a Cloudflare Tunnel.
        #[arg(long, default_value = "127.0.0.1:9001")]
        addr: String,
        /// Public hostname to route to the admin UI through the tunnel
        #[arg(long)]
        hostname: Option<String>,
    },
    /// Turn the admin UI off
    Disable,
    /// Show admin UI status and URLs
    Status,
}

/// Parse args and dispatch to the appropriate module.
pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => tui::run(),
        Some(Commands::Serve {
            port,
            web,
            no_web,
            web_port,
        }) => {
            server::serve(
                port,
                server::WebOverride {
                    enable: web,
                    disable: no_web,
                    port: web_port,
                },
            )
            .await
        }
        Some(cmd) => handle(cmd).await,
    }
}

/// Dispatch a non-`serve` subcommand.
async fn handle(cmd: Commands) -> Result<()> {
    match cmd {
        Commands::Serve { .. } => unreachable!("serve is handled in run()"),
        Commands::Web { action } => cmd_web(action),
        Commands::Status => cmd_status(),
        Commands::List => cmd_list(),
        Commands::Add {
            name,
            id,
            path,
            branch,
            command,
            verify_mode,
            repository,
            preset,
            compose_file,
            compose_profiles,
            trigger_events,
            merge_sources,
            env_file,
            compose_project,
        } => cmd_add(
            name,
            id,
            path,
            branch,
            command,
            verify_mode,
            repository,
            preset,
            compose_file,
            compose_profiles,
            trigger_events,
            merge_sources,
            env_file,
            compose_project,
        ),
        Commands::Edit {
            id,
            name,
            path,
            branch,
            command,
            verify_mode,
            repository,
            preset,
            compose_file,
            compose_profiles,
            trigger_events,
            merge_sources,
            env_file,
            compose_project,
        } => cmd_edit(
            id,
            name,
            path,
            branch,
            command,
            verify_mode,
            repository,
            preset,
            compose_file,
            compose_profiles,
            trigger_events,
            merge_sources,
            env_file,
            compose_project,
        ),
        Commands::Branch { action } => cmd_branch(action),
        Commands::Remove { id, yes } => cmd_remove(id, yes),
        Commands::Key { id, rotate } => cmd_key(id, rotate),
        Commands::Logs { id, lines } => cmd_logs(id, lines),
        Commands::Run {
            id,
            no_pull,
            branch,
        } => cmd_run(id, no_pull, branch).await,
        Commands::Rollback {
            id,
            to,
            no_db,
            yes,
            branch,
        } => cmd_rollback(id, to, no_db, yes, branch).await,
        Commands::Backup { id, branch } => cmd_backup(id, branch).await,
        Commands::Update { check } => cmd_update(check).await,
        Commands::Version { offline } => cmd_version(offline).await,
        Commands::Cloudflare {
            api_token,
            hostname,
            admin_hostname,
        } => cmd_cloudflare(api_token, hostname, admin_hostname),
    }
}

/// Parse the port out of a `host:port` listen address, defaulting to 9000.
fn parse_port(addr: &str) -> u16 {
    addr.rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .unwrap_or(9000)
}

/// Read a trimmed line from stdin.
fn read_line() -> Result<String> {
    let mut buf = String::new();
    io::stdin().read_line(&mut buf)?;
    Ok(buf.trim().to_string())
}

/// Prompt for a value, printing `label: ` first.
fn prompt(label: &str) -> Result<String> {
    print!("{label}: ");
    io::stdout().flush()?;
    read_line()
}

/// Resolve a required field from a flag, prompting when it's missing/empty.
fn required(value: Option<String>, label: &str) -> Result<String> {
    match value {
        Some(v) if !v.trim().is_empty() => Ok(v),
        _ => prompt(label),
    }
}

/// Derive a URL slug from a name: lowercase, spaces to `-`, strip everything
/// that isn't alphanumeric, `-`, or `_`.
pub(crate) fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else if c == ' ' {
            out.push('-');
        }
    }
    out
}

fn print_project(p: &ProjectConfig) {
    println!("  id:          {}", p.id);
    println!("  name:        {}", p.name);
    println!("  path:        {}", p.path);
    println!("  branch:      {}", p.branch);
    println!("  command:     {}", p.command);
    println!("  verify_mode: {}", p.verify_mode);
    println!("  repository:  {}", display_or_dash(&p.repository));
    println!("  deployment:  {}", p.preset_label());
    println!("  triggers:    {}", p.triggers_label());
    println!("  merges from: {}", p.merge_sources_label());
    // Read-only: commit status reporting is configured in the web admin UI,
    // like the access token it shares, but a CLI-only operator should still be
    // able to see whether it is on.
    println!(
        "  commit status: {}",
        if p.status_reports {
            p.effective_status_context()
        } else {
            "-".to_string()
        }
    );
    if p.uses_compose() {
        println!("  compose:     {}", p.compose_file);
        println!(
            "  profiles:    {}",
            if p.compose_profiles.is_empty() {
                "-".to_string()
            } else {
                p.compose_profiles.join(",")
            }
        );
    }
    if !p.env_file.trim().is_empty() {
        println!("  env_file:    {}", p.env_file);
    }
    if !p.compose_project.trim().is_empty() {
        println!("  compose_project: {}", p.compose_project);
    }
    if !p.branches.is_empty() {
        println!("  extra branches:");
        for t in p.targets().iter().skip(1) {
            println!("    {}", target_summary(t));
        }
    }
}

/// One-line summary of an effective branch target.
fn target_summary(t: &ProjectConfig) -> String {
    let mut parts = vec![format!("{:<14}", t.branch), t.preset_label().to_string()];
    if t.uses_compose() {
        parts.push(format!("compose={}", t.compose_file));
    }
    if !t.env_file.trim().is_empty() {
        parts.push(format!("env={}", t.env_file));
    }
    parts.push(format!(
        "project={}",
        if t.compose_project.trim().is_empty() {
            "-"
        } else {
            &t.compose_project
        }
    ));
    parts.join("  ")
}

/// Resolve the effective config for `branch` (None: primary), or a clear error
/// listing the project's branches.
fn resolve_target(p: &ProjectConfig, branch: Option<&str>) -> Result<ProjectConfig> {
    let wanted = branch
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| p.branch.trim());
    p.target(wanted).with_context(|| {
        format!(
            "{} does not deploy branch '{wanted}'; its branches are: {}",
            p.id,
            p.branch_names().join(", ")
        )
    })
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Apply one `branch set` key to a target. Pure so it can be unit tested;
/// validation of the whole project happens in the caller.
fn apply_branch_key(t: &mut config::BranchTarget, key: &str, value: &str) -> Result<()> {
    match key {
        "preset" | "deploy_preset" => t.deploy_preset = value.trim().to_string(),
        "command" => t.command = value.to_string(),
        "compose_file" | "compose-file" => t.compose_file = value.trim().to_string(),
        "profiles" | "compose_profiles" | "compose-profiles" => {
            t.compose_profiles = split_list(value)
        }
        "env_file" | "env-file" => t.env_file = value.trim().to_string(),
        "compose_project" | "compose-project" => t.compose_project = value.trim().to_string(),
        "merge_sources" | "merge-sources" => t.merge_sources = split_list(value),
        other => bail!(
            "unknown branch key '{other}'; use preset, command, compose_file, profiles, \
             env_file, compose_project, or merge_sources"
        ),
    }
    Ok(())
}

fn cmd_branch(action: BranchAction) -> Result<()> {
    let mut cfg = config::load_config()?;
    match action {
        BranchAction::List { project } => {
            let p = cfg
                .get(&project)
                .context(format!("unknown project id: {project}"))?;
            println!(
                "{} (primary)",
                target_summary(&p.target(&p.branch).unwrap_or_else(|| p.clone()))
            );
            for t in p.targets().iter().skip(1) {
                println!("{}", target_summary(t));
            }
            return Ok(());
        }
        BranchAction::Add {
            project,
            branch,
            preset,
            command,
            compose_file,
            env_file,
            compose_project,
            profiles,
        } => {
            let p = cfg
                .get_mut(&project)
                .context(format!("unknown project id: {project}"))?;
            let mut t = config::BranchTarget::new(branch.trim().to_string());
            if let Some(v) = preset {
                t.deploy_preset = v;
            }
            if let Some(v) = command {
                t.command = v;
            }
            if let Some(v) = compose_file {
                t.compose_file = v;
            }
            if let Some(v) = env_file {
                t.env_file = v;
            }
            if let Some(v) = compose_project {
                t.compose_project = v;
            }
            t.compose_profiles = profiles;
            p.branches.push(t);
            p.validate()?;
            println!("added branch to {project}");
        }
        BranchAction::Remove { project, branch } => {
            let p = cfg
                .get_mut(&project)
                .context(format!("unknown project id: {project}"))?;
            let before = p.branches.len();
            p.branches.retain(|t| t.branch.trim() != branch.trim());
            if p.branches.len() == before {
                bail!(
                    "{project} has no extra branch '{branch}' (the primary branch is changed \
                     with `webhookr edit`); extra branches: {}",
                    p.branches
                        .iter()
                        .map(|t| t.branch.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            p.validate()?;
            println!("removed branch '{branch}' from {project}");
        }
        BranchAction::Set {
            project,
            branch,
            key,
            value,
        } => {
            let p = cfg
                .get_mut(&project)
                .context(format!("unknown project id: {project}"))?;
            let t = p
                .branches
                .iter_mut()
                .find(|t| t.branch.trim() == branch.trim())
                .with_context(|| format!("{project} has no extra branch '{branch}'"))?;
            apply_branch_key(t, &key, &value)?;
            p.validate()?;
            println!("updated '{branch}' of {project}: {key}");
        }
    }
    config::save_config(&cfg)?;
    Ok(())
}

fn display_or_dash(value: &str) -> &str {
    if value.trim().is_empty() {
        "-"
    } else {
        value
    }
}

fn cmd_status() -> Result<()> {
    let cfg = config::load_config()?;
    let port = parse_port(&cfg.listen_addr);
    println!("listen address: {}", cfg.listen_addr);
    match &cfg.cloudflare {
        Some(tunnel) => println!("public URL: https://{}", tunnel.hostname),
        None => println!("public URL: not configured"),
    }
    let running = std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
    if running {
        println!("daemon: running (port {port})");
    } else {
        println!("daemon: not running");
    }

    if cfg.projects.is_empty() {
        println!("no projects configured");
        return Ok(());
    }

    for p in &cfg.projects {
        let last = state::latest_run(&p.id)
            .map(|r| r.status)
            .unwrap_or_else(|| "no runs".to_string());
        println!();
        println!("  {} ({})", p.name, p.id);
        println!("    webhook:     {}", webhook_url(&cfg, &p.id));
        println!("    branch:      {}", p.branch);
        println!("    command:     {}", p.command);
        println!("    verify_mode: {}", p.verify_mode);
        println!("    last run:    {last}");
    }
    Ok(())
}

fn cmd_list() -> Result<()> {
    let cfg = config::load_config()?;
    if cfg.projects.is_empty() {
        println!("no projects configured");
        return Ok(());
    }
    println!(
        "{:<20} {:<20} {:<12} {:<18} {:<10} LAST RUN",
        "ID", "NAME", "BRANCH", "DEPLOYMENT", "VERIFY"
    );
    for p in &cfg.projects {
        let last = state::latest_run(&p.id)
            .map(|r| r.status)
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{:<20} {:<20} {:<12} {:<18} {:<10} {}",
            p.id,
            p.name,
            p.branch,
            p.preset_label(),
            p.verify_mode,
            last
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_add(
    name: Option<String>,
    id: Option<String>,
    path: Option<String>,
    branch: String,
    command: Option<String>,
    verify_mode: String,
    repository: String,
    preset: String,
    compose_file: String,
    compose_profiles: Vec<String>,
    trigger_events: Vec<String>,
    merge_sources: Vec<String>,
    env_file: String,
    compose_project: String,
) -> Result<()> {
    let name = required(name, "name")?;
    let path = required(path, "path")?;
    let command = if preset == "custom" {
        required(command, "command")?
    } else {
        command.unwrap_or_default()
    };
    let id = match id {
        Some(i) if !i.trim().is_empty() => i,
        _ => {
            let raw = prompt("id (blank to derive from name)")?;
            if raw.trim().is_empty() {
                slugify(&name)
            } else {
                raw
            }
        }
    };

    let secret = util::generate_secret();
    let mut project = ProjectConfig::new(id, name, path, branch, command, secret, verify_mode);
    project.repository = repository;
    project.deploy_preset = preset;
    project.compose_file = compose_file;
    project.compose_profiles = compose_profiles;
    project.trigger_events = trigger_events;
    project.merge_sources = merge_sources;
    project.env_file = env_file;
    project.compose_project = compose_project;
    project.validate()?;

    let mut cfg = config::load_config()?;
    let listen_addr = cfg.listen_addr.clone();
    cfg.upsert(project.clone());
    config::save_config(&cfg)?;

    println!("created project:");
    print_project(&project);
    println!("  secret:      {}", project.secret);
    let public_url = match cfg.cloudflare.as_ref() {
        Some(tunnel) => format!("https://{}/hooks/{}", tunnel.hostname, project.id),
        None => format!("http://{listen_addr}/hooks/{}", project.id),
    };
    println!("  webhook:     {public_url}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_edit(
    id: String,
    name: Option<String>,
    path: Option<String>,
    branch: Option<String>,
    command: Option<String>,
    verify_mode: Option<String>,
    repository: Option<String>,
    preset: Option<String>,
    compose_file: Option<String>,
    compose_profiles: Vec<String>,
    trigger_events: Vec<String>,
    merge_sources: Vec<String>,
    env_file: Option<String>,
    compose_project: Option<String>,
) -> Result<()> {
    let mut cfg = config::load_config()?;
    {
        let p = cfg
            .get_mut(&id)
            .context(format!("unknown project id: {id}"))?;
        if let Some(v) = name {
            p.name = v;
        }
        if let Some(v) = path {
            p.path = v;
        }
        if let Some(v) = branch {
            p.branch = v;
        }
        if let Some(v) = command {
            p.command = v;
        }
        if let Some(v) = verify_mode {
            p.verify_mode = v;
        }
        if let Some(v) = repository {
            p.repository = v;
        }
        if let Some(v) = preset {
            p.deploy_preset = v;
        }
        if let Some(v) = compose_file {
            p.compose_file = v;
        }
        if !compose_profiles.is_empty() {
            p.compose_profiles = compose_profiles;
        }
        if !trigger_events.is_empty() {
            p.trigger_events = trigger_events;
        }
        if !merge_sources.is_empty() {
            p.merge_sources = merge_sources;
        }
        if let Some(v) = env_file {
            p.env_file = v;
        }
        if let Some(v) = compose_project {
            p.compose_project = v;
        }
        p.validate()?;
    }
    config::save_config(&cfg)?;

    println!("updated project:");
    print_project(cfg.get(&id).expect("project exists"));
    Ok(())
}

fn cmd_remove(id: String, yes: bool) -> Result<()> {
    let mut cfg = config::load_config()?;
    let p = cfg
        .remove(&id)
        .context(format!("unknown project id: {id}"))?;

    if !yes {
        print!("Remove {}? [y/N]: ", p.name);
        io::stdout().flush()?;
        let answer = read_line()?.to_lowercase();
        if answer != "y" && answer != "yes" {
            println!("cancelled");
            return Ok(());
        }
    }

    config::save_config(&cfg)?;
    // The stored deploy secrets go with the project. Best-effort: the config
    // is already saved, so a failed cleanup is a warning, not a failed
    // removal.
    if let Err(error) = crate::secrets::update(|store| {
        store.remove_project(&id);
        Ok(())
    }) {
        eprintln!("webhookr: could not remove stored secrets for {id}: {error:#}");
    }
    println!("removed project: {} ({})", p.name, p.id);
    Ok(())
}

fn cmd_key(id: String, rotate: bool) -> Result<()> {
    let mut cfg = config::load_config()?;
    {
        let p = cfg
            .get_mut(&id)
            .context(format!("unknown project id: {id}"))?;
        if rotate {
            p.secret = util::generate_secret();
        }
    }
    if rotate {
        config::save_config(&cfg)?;
    }

    let p = cfg.get(&id).expect("project exists");
    println!("secret:  {}", p.secret);
    println!("webhook: {}", webhook_url(&cfg, &p.id));
    Ok(())
}

fn cmd_logs(id: String, lines: usize) -> Result<()> {
    let run = state::latest_run(&id);
    let Some(run) = run else {
        println!("no runs yet");
        return Ok(());
    };

    let log = state::read_run_log(&run.id);
    let all_lines: Vec<&str> = log.lines().collect();
    let start = all_lines.len().saturating_sub(lines);
    for line in &all_lines[start..] {
        println!("{line}");
    }
    Ok(())
}

async fn cmd_run(id: String, no_pull: bool, branch: Option<String>) -> Result<()> {
    let cfg = config::load_config()?;
    let p = cfg.get(&id).context(format!("unknown project id: {id}"))?;
    let p = &resolve_target(p, branch.as_deref())?;
    let record = if no_pull {
        executor::deploy_project(p).await?
    } else {
        executor::run_project(p).await?
    };

    print_run_result(record);
    Ok(())
}

/// Roll a project back to a previously successful run.
///
/// The target always comes from recorded history, never live git state: a
/// rollback replays a deploy webhookr already knows succeeded. `--to` is
/// matched against run ids, then commit-sha prefixes, of this project's
/// successful runs; without it the previous good deploy is chosen — the
/// newest success whose commit is not the checkout's HEAD. Restoring the
/// database is the one destructive step, so it gets the plan printed below,
/// a y/N prompt on a TTY (skippable with `--yes`), and a refusal up front
/// when the dump it would load does not exist: the executor would fail at
/// that step only after already rewriting the checkout.
async fn cmd_rollback(
    id: String,
    to: Option<String>,
    no_db: bool,
    yes: bool,
    branch: Option<String>,
) -> Result<()> {
    let cfg = config::load_config()?;
    let project = cfg.get(&id).context(format!("unknown project id: {id}"))?;
    let p = project;
    // Branch scope for the candidate list: an explicit `--branch`, else the
    // primary branch when no `--to` is given (HEAD comparison only makes sense
    // within one branch). `--to <run>` without `--branch` takes the run's own.
    let scope: Option<String> = match (&branch, &to) {
        (Some(b), _) => Some(resolve_target(project, Some(b))?.branch),
        (None, None) => Some(project.branch.trim().to_string()),
        (None, Some(_)) => None,
    };

    // Only successful runs with a recorded commit can be replayed. The vec
    // keeps `load_runs`'s newest-first order, so "first match" is "newest".
    let candidates: Vec<state::RunRecord> = state::load_runs()
        .into_iter()
        .filter(|r| r.project_id == p.id && r.status == "success" && r.commit.is_some())
        .filter(|r| {
            scope.as_deref().is_none_or(|s| {
                r.branch
                    .as_deref()
                    .map(str::trim)
                    .filter(|b| !b.is_empty())
                    .unwrap_or_else(|| p.branch.trim())
                    == s
            })
        })
        .collect();

    let want = to.as_deref().map(|t| t.trim()).filter(|t| !t.is_empty());
    let target = match want {
        // Run ids are unique, so an exact id match settles it. Anything else
        // is read as a commit sha prefix — operator input against their own
        // history, so a short prefix is accepted rather than second-guessed;
        // matching zero or several runs bails rather than guesses.
        Some(want) => {
            if let Some(run) = candidates.iter().find(|r| r.id == want) {
                run.clone()
            } else {
                let matched: Vec<&state::RunRecord> = candidates
                    .iter()
                    .filter(|r| r.commit.as_deref().is_some_and(|c| c.starts_with(want)))
                    .collect();
                match matched.as_slice() {
                    [only] => (*only).clone(),
                    [] => bail!(
                        "no successful run of {id} matches {want:?} as a run id or commit sha \
                         prefix; only successful runs with a recorded commit can be rolled back to"
                    ),
                    many => bail!(
                        "--to {want:?} is ambiguous; it matches {} successful runs: {}",
                        many.len(),
                        many.iter()
                            .map(|r| {
                                format!(
                                    "{} ({})",
                                    r.id,
                                    r.commit.as_deref().map(short_sha).unwrap_or_default()
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                }
            }
        }
        // No target given: the previous good deploy. Comparing against HEAD is
        // the whole point — "rolling back" to what is already checked out
        // would just redeploy it. When HEAD cannot be read (no checkout yet,
        // or git unusable) that filter is skipped and the newest recorded
        // success is used.
        None => {
            let head = head_commit(&p.path);
            match candidates
                .iter()
                .find(|r| head.as_deref() != r.commit.as_deref())
            {
                Some(run) => run.clone(),
                None if candidates.is_empty() => bail!(
                    "no successful runs with a recorded commit for {id}; nothing to roll back to"
                ),
                None => bail!(
                    "the latest successful run of {id} is already checked out (HEAD {}); \
                     pass --to <run-id|sha> to roll back to an earlier one",
                    head.unwrap_or_default()
                ),
            }
        }
    };

    // The data half: only when the operator hasn't refused it, the project
    // takes pre-deploy backups, and a database is actually detectable.
    // Anything less is a code-only rollback.
    // The effective config is the one for the branch the target run deployed.
    let eff = executor::target_for_run(project, &target)?;
    let p = &eff;
    let db = if !no_db && p.database.backups {
        backup::database_for(p).await
    } else {
        None
    };
    let restore_db = db.is_some();

    println!("rollback {} to:", p.id);
    println!("  {:<12} {}", "run:", target.id);
    println!(
        "  {:<12} {}",
        "commit:",
        target.commit.as_deref().unwrap_or("-")
    );
    println!(
        "  {:<12} {}",
        "author:",
        target.author.as_deref().unwrap_or("-")
    );
    println!("  {:<12} {}", "started:", target.started_at);
    println!("  {:<12} {}", "message:", target.message);
    match &db {
        Some(db) => {
            println!(
                "  {:<12} {} (compose service `{}`)",
                "database:",
                db.kind.as_str(),
                db.service
            );
            // The restore replays the dump taken immediately before the target
            // run deployed — the data state "before the bad deploy". Without
            // one there is nothing to load, so refuse and name the way out.
            match backup::backup_before_run(&p.id, &target.id) {
                Some(dump) => println!(
                    "  {:<12} pre-deploy dump from {}",
                    "restore:", dump.created_at
                ),
                None => bail!(
                    "no pre-deploy dump exists for run {} — the restore would have nothing to \
                     load (the run predates backups, or the dump was pruned). Re-run with \
                     --no-db to roll back code only",
                    target.id
                ),
            }
        }
        // Backups are on but no database was found: say so, so that "code
        // only" reads as a decision rather than an oversight.
        None if p.database.backups && !no_db => {
            println!("  {:<12} none detected — code only", "database:");
        }
        None => {
            println!("  {:<12} code only", "database:");
        }
    }

    // Restoring overwrites everything the database has accumulated since the
    // target run, so it is the one half of a rollback that gets a prompt;
    // code-only rollbacks deploy pinned source and proceed unprompted, like
    // `run`. A non-TTY caller (a script, the TUI's child process) cannot
    // answer a prompt, so it must say `--yes` out loud instead.
    if restore_db && !yes {
        if io::stdin().is_terminal() {
            print!(
                "Restoring overwrites everything in the database since that run. Proceed? [y/N]: "
            );
            io::stdout().flush()?;
            let answer = read_line()?.to_lowercase();
            if answer != "y" && answer != "yes" {
                println!("cancelled");
                return Ok(());
            }
        } else {
            bail!("--yes is required to restore the database non-interactively");
        }
    }

    let record = executor::rollback_project(p, &target, restore_db).await?;
    print_run_result(record);
    Ok(())
}

/// Dump a project's database on demand — the same dump a pre-deploy backup
/// takes, but outside any run. Useful before hand-edited schema changes, or
/// to seed history for a project whose deploys predate backups existing.
async fn cmd_backup(id: String, branch: Option<String>) -> Result<()> {
    let cfg = config::load_config()?;
    let p = cfg.get(&id).context(format!("unknown project id: {id}"))?;
    let p = &resolve_target(p, branch.as_deref())?;
    let backup = executor::manual_backup(p).await?;
    println!("backed up: {}", backup.file);
    println!("size:      {} bytes", backup.size);
    Ok(())
}

/// The commit currently checked out in `path`, or `None` when there is no
/// usable checkout (missing directory, not a repository, git unusable).
///
/// Reads local refs only — never handed the project's clone token — and a
/// failure simply means the caller falls back to the newest recorded success
/// instead of HEAD comparison.
fn head_commit(path: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(path)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

/// First 8 characters of a sha: enough to tell ambiguous `--to` matches apart
/// without pouring full 40-char shas into one line.
fn short_sha(sha: &str) -> String {
    sha.chars().take(8).collect()
}

async fn cmd_update(check: bool) -> Result<()> {
    let current = update::Build::current();
    if check {
        let latest = update::latest().await?;
        println!("running:   {}", current.label());
        println!("published: {}", latest.label());
        println!(
            "{}",
            if latest == current {
                "up to date"
            } else {
                "an update is available"
            }
        );
        return Ok(());
    }

    match update::install().await? {
        update::Outcome::UpToDate(build) => {
            println!("already running the published build: {}", build.label());
        }
        update::Outcome::Replaced { from, to, path } => {
            println!("replaced {}", path.display());
            println!("  was: {}", from.label());
            println!("  now: {}", to.label());
            // This process is the CLI, not the daemon. Restarting the service
            // needs privileges this may not have, and is the operator's call.
            println!("restart the daemon to run it: sudo systemctl restart webhookr");
        }
    }
    Ok(())
}

fn print_run_result(record: state::RunRecord) {
    if record.status == "success" {
        println!("[ok] success: {}", record.message);
    } else {
        println!("[!!] failed: {}", record.message);
    }
    println!("log: {}", state::run_log_path(&record.id).display());
}

fn cmd_web(action: WebAction) -> Result<()> {
    match action {
        WebAction::Enable { addr, hostname } => {
            config::update_config(|cfg| {
                cfg.web.enabled = true;
                cfg.web.listen_addr = addr.clone();
                if let Some(hostname) = &hostname {
                    cfg.web.hostname = Some(hostname.clone());
                }
                cfg.web.validate(&cfg.listen_addr)
            })?;

            println!("web admin UI enabled on http://{addr}");
            if let Some(hostname) = &hostname {
                println!("public hostname: https://{hostname}");
                println!("run 'webhookr cloudflare --hostname <webhook-host> --admin-hostname {hostname}' to route it");
            }
            println!();
            println!("!! The admin UI has NO authentication. Anyone who can reach it can set a");
            println!("   project's deploy command and run it as this user. Put Cloudflare Access");
            println!("   (or equivalent) in front of it before exposing it.");
            println!();
            println!("restart 'webhookr serve' to start the UI");
        }
        WebAction::Disable => {
            config::update_config(|cfg| {
                cfg.web.enabled = false;
                Ok(())
            })?;
            println!("web admin UI disabled; restart 'webhookr serve' to stop it");
        }
        WebAction::Status => {
            let cfg = config::load_config()?;
            if cfg.web.enabled {
                println!("web admin UI: enabled on http://{}", cfg.web.listen_addr);
            } else {
                println!("web admin UI: disabled");
            }
            match cfg
                .cloudflare
                .as_ref()
                .and_then(|tunnel| tunnel.admin_hostname.as_deref())
                .or(cfg.web.hostname.as_deref())
            {
                Some(hostname) => println!("public hostname: https://{hostname}"),
                None => println!("public hostname: (none)"),
            }
            println!(
                "access header required: {}",
                if cfg.web.require_access_header {
                    "yes"
                } else {
                    "no"
                }
            );
        }
    }
    Ok(())
}

async fn cmd_version(offline: bool) -> Result<()> {
    let current = update::Build::current();
    println!("running:   {}", current.label());
    if offline {
        return Ok(());
    }
    match update::latest().await {
        Ok(latest) if latest == current => println!("published: {} (up to date)", latest.label()),
        Ok(latest) => {
            println!("published: {}", latest.label());
            println!("an update is available; run 'webhookr update'");
        }
        // Being unable to reach GitHub is not a failure of this command: the
        // running build is still reported, which is the part that matters.
        Err(error) => println!("published: could not check ({error:#})"),
    }
    Ok(())
}

fn cmd_cloudflare(
    api_token: String,
    hostname: Option<String>,
    admin_hostname: Option<String>,
) -> Result<()> {
    let mut cfg = config::load_config()?;
    // Fall back to the hostname already recorded for the admin UI, so a plain
    // re-run does not silently drop the admin ingress rule.
    let admin = admin_hostname.or_else(|| cfg.web.hostname.clone());
    let provisioned =
        cloudflare::provision(&api_token, hostname.as_deref(), admin.as_deref(), &cfg)?;
    let public_hostname = provisioned.config.hostname.clone();
    let admin_public = provisioned.config.admin_hostname.clone();
    cfg.web.hostname = admin_public.clone();
    cloudflare::save(provisioned, &mut cfg)?;

    if !public_hostname.is_empty() {
        println!("Cloudflare Tunnel configured: https://{public_hostname}");
    }
    if let Some(admin_public) = &admin_public {
        println!("admin UI: https://{admin_public}");
        println!("!! add a Cloudflare Access policy on that hostname — the UI has no login");
    }
    println!("restart 'webhookr serve' to start the connector");
    Ok(())
}

use crate::config::webhook_url;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_keys_apply() {
        let mut t = config::BranchTarget::new("sandbox".into());
        apply_branch_key(&mut t, "preset", "compose_up").unwrap();
        apply_branch_key(&mut t, "compose_file", "docker-compose.sandbox.yml").unwrap();
        apply_branch_key(&mut t, "env-file", ".env.sandbox").unwrap();
        apply_branch_key(&mut t, "profiles", "a, b,,").unwrap();
        apply_branch_key(&mut t, "merge_sources", "feat/x").unwrap();
        assert_eq!(t.deploy_preset, "compose_up");
        assert_eq!(t.compose_file, "docker-compose.sandbox.yml");
        assert_eq!(t.env_file, ".env.sandbox");
        assert_eq!(t.compose_profiles, vec!["a", "b"]);
        assert_eq!(t.merge_sources, vec!["feat/x"]);
        apply_branch_key(&mut t, "profiles", "").unwrap();
        assert!(t.compose_profiles.is_empty());
        assert!(apply_branch_key(&mut t, "nope", "x").is_err());
    }

    #[test]
    fn resolve_target_lists_branches_on_unknown() {
        let mut p = ProjectConfig::new(
            "app".into(),
            "App".into(),
            "/tmp/app".into(),
            "develop".into(),
            "true".into(),
            "s".into(),
            "github".into(),
        );
        p.branches.push(config::BranchTarget::new("sandbox".into()));
        assert_eq!(resolve_target(&p, None).unwrap().branch, "develop");
        assert_eq!(
            resolve_target(&p, Some("sandbox")).unwrap().branch,
            "sandbox"
        );
        let err = resolve_target(&p, Some("nope")).unwrap_err().to_string();
        assert!(err.contains("develop, sandbox"), "{err}");
    }
}
