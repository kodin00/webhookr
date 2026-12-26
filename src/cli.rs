//! Command-line interface for webhookr.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;

use crate::backup;
use crate::cache;
use crate::config::{self, ProjectConfig};
use crate::disk;
use crate::executor;
use crate::github;
use crate::infisical;
use crate::secrets::{self, ImportInfo, SecretSource};
use crate::server;
use crate::state;
use crate::tui;
use crate::update;
use crate::util;

/// Zero-dependency TTY/ANSI styling helper.
///
/// Emits ANSI escape sequences only when stdout is a terminal and `NO_COLOR`
/// is unset, keeping piped output and CI logs clean.
#[derive(Clone, Copy)]
struct Style {
    color: bool,
}

impl Style {
    fn stdout() -> Self {
        Self {
            color: io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    fn dim_pad(&self, text: &str, width: usize) -> String {
        self.dim(&format!("{text:<width$}"))
    }

    fn cyan(&self, text: &str) -> String {
        self.wrap("36", text)
    }

    fn cyan_pad(&self, text: &str, width: usize) -> String {
        self.cyan(&format!("{text:<width$}"))
    }

    fn green(&self, text: &str) -> String {
        self.wrap("32", text)
    }

    fn red(&self, text: &str) -> String {
        self.wrap("31", text)
    }

    fn yellow(&self, text: &str) -> String {
        self.wrap("33", text)
    }

    fn ok_tag(&self) -> String {
        self.green("[ok]")
    }

    fn err_tag(&self) -> String {
        self.red("[!!]")
    }

    fn warn_tag(&self) -> String {
        self.yellow("[>>]")
    }
}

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
    /// Manage the public domain used for webhook URLs
    Domain {
        #[command(subcommand)]
        action: Option<DomainAction>,
    },
    /// Show daemon + project status
    Status,
    /// List configured projects
    List,
    /// Show full configuration and recent runs for a project
    #[command(visible_alias = "info")]
    Show {
        /// Project id
        #[arg(value_name = "ID")]
        target: Option<String>,
        /// Project id (alternative to positional ID)
        #[arg(long = "id", value_name = "ID")]
        id: Option<String>,
    },
    /// Add a new project (auto-detects git repo, branch, and compose file)
    Add {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        command: Option<String>,
        #[arg(long, default_value = "github")]
        verify_mode: String,
        /// Git repository URL; auto-detected from checkout or cloned when path is absent
        #[arg(long)]
        repository: Option<String>,
        /// custom, compose_build, compose_pull, or compose_up
        #[arg(long)]
        preset: Option<String>,
        /// Compose file relative to the project path
        #[arg(long)]
        compose_file: Option<String>,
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
        /// Working directory for deploy commands (relative to project path, or absolute)
        #[arg(long = "workdir", visible_alias = "working-dir")]
        workdir: Option<String>,
        /// Shared GitHub key id (see `webhookr github-key list`)
        #[arg(long = "github-key")]
        github_key: Option<String>,
    },
    /// Edit an existing project
    Edit {
        /// Project id
        #[arg(value_name = "ID")]
        target: Option<String>,
        /// Project id (alternative to positional ID)
        #[arg(long = "id", value_name = "ID")]
        id: Option<String>,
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
        /// Working directory for deploy commands (empty string clears it)
        #[arg(long = "workdir", visible_alias = "working-dir")]
        workdir: Option<String>,
        /// Shared GitHub key id (empty string clears it)
        #[arg(long = "github-key")]
        github_key: Option<String>,
    },
    /// Manage extra branch targets deployed from one project's checkout
    Branch {
        #[command(subcommand)]
        action: BranchAction,
    },
    /// Remove a project
    Remove {
        /// Project id
        #[arg(value_name = "ID")]
        target: Option<String>,
        /// Project id (alternative to positional ID)
        #[arg(long = "id", value_name = "ID")]
        id: Option<String>,
        #[arg(long)]
        yes: bool,
    },
    /// Show or rotate a project's webhook secret / deploy key
    #[command(visible_alias = "secret", visible_alias = "deploy-key")]
    Key {
        /// Project id (interactive picker when omitted on a TTY)
        #[arg(value_name = "ID")]
        target: Option<String>,
        /// Project id (alternative to positional ID)
        #[arg(long = "id", value_name = "ID")]
        id: Option<String>,
        #[arg(long)]
        rotate: bool,
    },
    /// Manage shared GitHub access tokens
    #[command(visible_alias = "gh-key")]
    GithubKey {
        #[command(subcommand)]
        action: GithubKeyAction,
    },
    /// Manage a project's deploy secrets
    Secrets {
        #[command(subcommand)]
        action: SecretsAction,
    },
    /// Manage Infisical connections (machine identities)
    Infisical {
        #[command(subcommand)]
        action: InfisicalAction,
    },
    /// Tail the latest run log for a project
    Logs {
        /// Project id
        #[arg(value_name = "ID")]
        target: Option<String>,
        /// Project id (alternative to positional ID)
        #[arg(long = "id", value_name = "ID")]
        id: Option<String>,
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
    /// Pull the latest source, then run the project's deployment
    Run {
        /// Project id
        #[arg(value_name = "ID")]
        target: Option<String>,
        /// Project id (alternative to positional ID)
        #[arg(long = "id", value_name = "ID")]
        id: Option<String>,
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
    /// Free VPS disk space by clearing Docker build cache, unused Docker resources, and old run logs
    #[command(visible_alias = "prune", visible_alias = "clean")]
    ClearCache {
        /// Also remove all unused Docker images, not just dangling ones
        #[arg(long, short = 'a')]
        all: bool,
        /// Only prune Docker build cache
        #[arg(long, conflicts_with_all = ["docker_only", "logs_only"])]
        build_cache_only: bool,
        /// Only prune Docker caches and unused resources (skip webhookr run logs)
        #[arg(long, conflicts_with_all = ["build_cache_only", "logs_only"])]
        docker_only: bool,
        /// Only prune old and orphaned webhookr run logs (skip Docker)
        #[arg(long, conflicts_with_all = ["build_cache_only", "docker_only", "all"])]
        logs_only: bool,
        /// Inspect current disk and cache usage without deleting anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Set up this server: OS updates, Docker, Cloudflare Tunnel, image registry
    Init(crate::setup::InitArgs),
    /// Manage the Cloudflare Tunnel connection and dynamic DNS
    Cloudflare {
        #[command(subcommand)]
        action: crate::cloudflare::CloudflareAction,
    },
    /// Manage which subdomain reaches which app through the tunnel
    Route {
        #[command(subcommand)]
        action: crate::cloudflare::RouteAction,
    },
    /// Manage the self-hosted Zot image registry
    Registry {
        #[command(subcommand)]
        action: crate::registry::RegistryAction,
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
}

#[derive(Subcommand)]
pub enum DomainAction {
    /// Show the configured public domain and webhook URLs
    Show,
    /// Set the public domain (e.g. hooks.example.com)
    Set {
        /// Domain or base URL (scheme optional; defaults to https://)
        domain: String,
    },
    /// Clear the configured public domain
    Clear,
}

#[derive(Subcommand)]
pub enum GithubKeyAction {
    /// List configured GitHub keys (never prints tokens)
    List,
    /// Add or update a GitHub key; omit --token to read it from stdin
    Add {
        /// Key id slug (derived from label or GitHub login if omitted)
        #[arg(long)]
        id: Option<String>,
        /// Human-friendly label (defaults to GitHub login or id)
        #[arg(long)]
        label: Option<String>,
        /// GitHub host (default: github.com)
        #[arg(long)]
        host: Option<String>,
        /// Personal access token; when absent read from stdin
        #[arg(long)]
        token: Option<String>,
    },
    /// Remove a GitHub key (refused while a project still uses it)
    Remove {
        /// Key id
        #[arg(value_name = "ID")]
        target: Option<String>,
        /// Key id (alternative to positional ID)
        #[arg(long = "id", value_name = "ID")]
        id: Option<String>,
    },
    /// Check a GitHub key by calling GET /user
    Test {
        /// Key id
        #[arg(value_name = "ID")]
        target: Option<String>,
        /// Key id (alternative to positional ID)
        #[arg(long = "id", value_name = "ID")]
        id: Option<String>,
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
        /// Working directory relative to project path (or absolute)
        #[arg(long = "workdir", visible_alias = "working-dir")]
        workdir: Option<String>,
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
        /// preset, command, compose_file, profiles, env_file, compose_project, merge_sources, or workdir
        key: String,
        /// New value (comma-separated for profiles / merge_sources; empty clears)
        value: String,
    },
}

#[derive(Subcommand)]
pub enum WebAction {
    /// Turn the admin UI on (persisted to config.json)
    Enable {
        /// Bind address (default: existing config or 127.0.0.1:9001). Set a password (`webhookr web password`) before exposing it.
        #[arg(long)]
        addr: Option<String>,
        /// Override the listen port (1-65535)
        #[arg(long)]
        port: Option<u16>,
        /// Public hostname for the admin UI
        #[arg(long)]
        hostname: Option<String>,
    },
    /// Change the admin UI listen port or host:port
    Port {
        /// Port number (e.g. 9005) or host:port (e.g. 0.0.0.0:9005)
        port: String,
    },
    /// Set the admin UI password (asked for, or read from stdin when piped)
    Password {
        /// Remove the password instead, going back to no login
        #[arg(long)]
        clear: bool,
    },
    /// Turn the admin UI off
    Disable,
    /// Show admin UI status and URLs
    Status,
}

#[derive(Subcommand)]
pub enum SecretsAction {
    /// List a project's secret names, sources and updated times (never values)
    List {
        /// Project id
        #[arg(long)]
        id: String,
    },
    /// Set one secret; omit VALUE to read it from stdin
    Set {
        /// Project id
        #[arg(long)]
        id: String,
        /// Secret name (an environment variable name)
        key: String,
        /// New value; when absent the whole of stdin is read
        value: Option<String>,
    },
    /// Print one secret value in full (the only command that ever does)
    Get {
        /// Project id
        #[arg(long)]
        id: String,
        /// Secret name
        key: String,
    },
    /// Remove one secret
    Unset {
        /// Project id
        #[arg(long)]
        id: String,
        /// Secret name
        key: String,
    },
    /// Import the project's secrets from its Infisical source now
    Import {
        /// Project id
        #[arg(long)]
        id: String,
    },
    /// Set or clear the project's Infisical import source
    Source {
        /// Project id
        #[arg(long)]
        id: String,
        /// Infisical connection id (see `webhookr infisical list`)
        #[arg(long)]
        connection: Option<String>,
        /// Infisical project id
        #[arg(long)]
        project_id: Option<String>,
        /// Infisical environment slug, e.g. prod
        #[arg(long)]
        environment: Option<String>,
        /// Folder inside the Infisical project (default /)
        #[arg(long)]
        path: Option<String>,
        /// Read nested folders too: true or false
        #[arg(long)]
        recursive: Option<String>,
        /// Import at the start of every deploy: true or false
        #[arg(long)]
        sync_on_deploy: Option<String>,
        /// Clear the source entirely
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Subcommand)]
pub enum InfisicalAction {
    /// List connections and the projects using them (never the client secret)
    List,
    /// Add or update a connection; omit --client-secret to read it from stdin
    Add {
        /// Connection slug: lowercase letters, digits and '-'
        #[arg(long)]
        id: String,
        /// Universal Auth client id
        #[arg(long)]
        client_id: String,
        /// Universal Auth client secret; when absent the whole of stdin is read
        #[arg(long)]
        client_secret: Option<String>,
        /// Infisical root URL (default: https://app.infisical.com)
        #[arg(long)]
        site_url: Option<String>,
        /// Organization slug, for identities inside a sub-organization
        #[arg(long)]
        organization: Option<String>,
        /// Human-friendly label
        #[arg(long)]
        label: Option<String>,
    },
    /// Remove a connection (refused while a project still uses it)
    Remove {
        /// Connection id
        #[arg(long)]
        id: String,
    },
    /// Check a connection by authenticating with it
    Test {
        /// Connection id
        #[arg(long)]
        id: String,
    },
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
        Commands::Domain { action } => cmd_domain(action.unwrap_or(DomainAction::Show)),
        Commands::Status => cmd_status(),
        Commands::List => cmd_list(),
        Commands::Show { target, id } => cmd_show(target, id),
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
            workdir,
            github_key,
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
            workdir,
            github_key,
        ),
        Commands::Edit {
            target,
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
            workdir,
            github_key,
        } => cmd_edit(
            target,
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
            workdir,
            github_key,
        ),
        Commands::Branch { action } => cmd_branch(action),
        Commands::Remove { target, id, yes } => cmd_remove(target, id, yes),
        Commands::Key { target, id, rotate } => cmd_key(target, id, rotate),
        Commands::GithubKey { action } => cmd_github_key(action).await,
        Commands::Secrets { action } => cmd_secrets(action).await,
        Commands::Infisical { action } => cmd_infisical(action).await,
        Commands::Logs { target, id, lines } => cmd_logs(target, id, lines),
        Commands::Run {
            target,
            id,
            no_pull,
            branch,
        } => cmd_run(target, id, no_pull, branch).await,
        Commands::Rollback {
            id,
            to,
            no_db,
            yes,
            branch,
        } => cmd_rollback(id, to, no_db, yes, branch).await,
        Commands::Backup { id, branch } => cmd_backup(id, branch).await,
        Commands::ClearCache {
            all,
            build_cache_only,
            docker_only,
            logs_only,
            dry_run,
        } => cmd_clear_cache(all, build_cache_only, docker_only, logs_only, dry_run).await,
        Commands::Init(args) => crate::setup::cli(args).await,
        Commands::Cloudflare { action } => crate::cloudflare::cli(action).await,
        Commands::Route { action } => crate::cloudflare::route_cli(action).await,
        Commands::Registry { action } => crate::registry::cli(action).await,
        Commands::Update { check } => cmd_update(check).await,
        Commands::Version { offline } => cmd_version(offline).await,
    }
}

/// Resolve a project/resource id from either a positional argument or `--id`.
fn resolve_id(positional: Option<String>, flag: Option<String>) -> Result<String> {
    let pos = positional
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let flg = flag.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    match (pos, flg) {
        (Some(p), Some(f)) if p == f => Ok(p),
        (Some(p), Some(f)) => {
            bail!("project id specified twice: positional '{p}' and --id '{f}'")
        }
        (Some(p), None) => Ok(p),
        (None, Some(f)) => Ok(f),
        (None, None) => bail!("project id is required; pass <id> or --id <id>"),
    }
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

/// Prompt for a value with a default shown in brackets; blank input keeps the default.
fn prompt_default(label: &str, default: &str) -> Result<String> {
    if default.is_empty() {
        return prompt(label);
    }
    print!("{label} [{default}]: ");
    io::stdout().flush()?;
    let input = read_line()?;
    if input.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(input)
    }
}

/// Current working directory, canonicalized when possible.
fn canonical_cwd() -> Result<String> {
    let cwd = std::env::current_dir().context("could not determine current directory")?;
    let resolved = std::fs::canonicalize(&cwd).unwrap_or(cwd);
    Ok(resolved.to_string_lossy().into_owned())
}

/// Expand `.` to the canonicalized current working directory.
fn expand_dot_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed == "." {
        canonical_cwd()
    } else {
        Ok(trimmed.to_string())
    }
}

/// Check whether a local TCP listener appears to be accepting connections for `addr`.
fn is_listening(addr: &str) -> bool {
    let port = config::listen_port(addr);
    let host = addr
        .rsplit_once(':')
        .map(|(h, _)| h.trim())
        .filter(|h| !h.is_empty() && *h != "0.0.0.0" && *h != "::" && *h != "[::]")
        .unwrap_or("127.0.0.1");
    let probe = format!("{host}:{port}");
    if let Ok(mut addrs) = std::net::ToSocketAddrs::to_socket_addrs(&probe) {
        if let Some(sock) = addrs.next() {
            return std::net::TcpStream::connect_timeout(
                &sock,
                std::time::Duration::from_millis(200),
            )
            .is_ok();
        }
    }
    std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
}

/// Format milliseconds into a concise human-readable duration.
fn format_duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

fn format_status(status: &str, style: &Style) -> String {
    match status {
        "success" => style.green(status),
        "failed" => style.red(status),
        "running" | "interrupted" | "cancelled" => style.yellow(status),
        _ => style.dim(status),
    }
}

fn format_status_pad(status: &str, width: usize, style: &Style) -> String {
    let padded = format!("{status:<width$}");
    match status {
        "success" => style.green(&padded),
        "failed" => style.red(&padded),
        "running" | "interrupted" | "cancelled" => style.yellow(&padded),
        _ => style.dim(&padded),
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

fn print_project(p: &ProjectConfig, style: &Style) {
    let label = |name: &str| format!("  {} ", style.dim_pad(name, 16));
    println!("{}{}", label("id:"), style.cyan(&p.id));
    println!("{}{}", label("name:"), p.name);
    println!("{}{}", label("path:"), p.path);
    if !p.working_dir.trim().is_empty() {
        println!(
            "{}{} {}",
            label("workdir:"),
            p.working_dir.trim(),
            style.dim(&format!("({})", p.effective_working_dir().display()))
        );
    }
    println!("{}{}", label("branch:"), p.branch);
    let preview = config::deploy_command_preview(p);
    for (idx, line) in preview.lines().enumerate() {
        if idx == 0 {
            println!("{}{}", label("command:"), line);
        } else {
            println!("  {:<16}{}", "", line);
        }
    }
    println!("{}{}", label("verify_mode:"), p.verify_mode);
    println!("{}{}", label("repository:"), display_or_dash(&p.repository));
    if !p.github_key_id.trim().is_empty() {
        println!("{}{}", label("github_key:"), p.github_key_id);
    }
    println!("{}{}", label("deployment:"), p.preset_label());
    println!("{}{}", label("triggers:"), p.triggers_label());
    println!("{}{}", label("merges from:"), p.merge_sources_label());
    // Read-only: commit status reporting is configured in the web admin UI,
    // like the access token it shares, but a CLI-only operator should still be
    // able to see whether it is on.
    println!(
        "{}{}",
        label("commit status:"),
        if p.status_reports {
            p.effective_status_context()
        } else {
            "-".to_string()
        }
    );
    if p.uses_compose() {
        println!("{}{}", label("compose:"), p.compose_file);
        println!(
            "{}{}",
            label("profiles:"),
            if p.compose_profiles.is_empty() {
                "-".to_string()
            } else {
                p.compose_profiles.join(",")
            }
        );
    }
    if !p.env_file.trim().is_empty() {
        println!("{}{}", label("env_file:"), p.env_file);
    }
    if !p.compose_project.trim().is_empty() {
        println!("{}{}", label("compose_project:"), p.compose_project);
    }
    // Only when relevant: a project without an Infisical source or without
    // stored secrets keeps the shorter display.
    if p.infisical.is_configured() {
        println!(
            "{}{}",
            label("infisical:"),
            infisical_source_summary(&p.infisical)
        );
    }
    let secret_count = secrets::env_for_project(&p.id).len();
    if secret_count > 0 {
        println!("{}{secret_count}", label("secrets:"));
    }
    if !p.branches.is_empty() {
        println!("{}", style.dim("  extra branches:"));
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
    if !t.working_dir.trim().is_empty() {
        parts.push(format!("workdir={}", t.working_dir.trim()));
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
        "workdir" | "working_dir" | "working-dir" => t.working_dir = value.trim().to_string(),
        other => bail!(
            "unknown branch key '{other}'; use preset, command, compose_file, profiles, \
             env_file, compose_project, merge_sources, or workdir"
        ),
    }
    Ok(())
}

fn cmd_branch(action: BranchAction) -> Result<()> {
    let style = Style::stdout();
    if let BranchAction::List { project } = &action {
        let cfg = config::load_config()?;
        let p = cfg
            .get(project)
            .context(format!("unknown project id: {project}"))?;
        println!(
            "{} {}",
            target_summary(&p.target(&p.branch).unwrap_or_else(|| p.clone())),
            style.dim("(primary)")
        );
        for t in p.targets().iter().skip(1) {
            println!("{}", target_summary(t));
        }
        return Ok(());
    }
    let done = config::update_config(|cfg| change_branch(cfg, action))?;
    println!("{} {done}", style.ok_tag());
    Ok(())
}

/// Apply a change to a project's branches; returns what to tell the user.
fn change_branch(cfg: &mut config::AppConfig, action: BranchAction) -> Result<String> {
    match action {
        BranchAction::List { .. } => bail!("listing branches changes nothing"),
        BranchAction::Add {
            project,
            branch,
            preset,
            command,
            compose_file,
            env_file,
            compose_project,
            profiles,
            workdir,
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
            if let Some(v) = workdir {
                t.working_dir = v.trim().to_string();
            }
            t.compose_profiles = profiles;
            p.branches.push(t);
            p.validate()?;
            Ok(format!("added branch '{branch}' to {project}"))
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
            Ok(format!("removed branch '{branch}' from {project}"))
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
            Ok(format!("updated '{branch}' of {project}: {key}"))
        }
    }
}

fn display_or_dash(value: &str) -> &str {
    if value.trim().is_empty() {
        "-"
    } else {
        value
    }
}

fn cmd_status() -> Result<()> {
    let style = Style::stdout();
    let cfg = config::load_config()?;
    let hook_port = config::listen_port(&cfg.listen_addr);
    let hook_running = is_listening(&cfg.listen_addr);
    let web_port = config::listen_port(&cfg.web.listen_addr);
    let web_running = cfg.web.enabled && is_listening(&cfg.web.listen_addr);

    println!("{}", style.bold("webhookr status"));
    println!(
        "  {} {} ({})",
        style.dim_pad("webhooks:", 16),
        cfg.listen_addr,
        if hook_running {
            style.green(&format!("running on port {hook_port}"))
        } else {
            style.yellow("not running")
        }
    );
    if cfg.web.enabled {
        println!(
            "  {} http://{} ({})",
            style.dim_pad("web admin UI:", 16),
            cfg.web.listen_addr,
            if web_running {
                style.green(&format!("running on port {web_port}"))
            } else {
                style.yellow("not running")
            }
        );
    } else {
        println!(
            "  {} {} {}",
            style.dim_pad("web admin UI:", 16),
            style.dim("disabled"),
            style.dim(&format!("(port {web_port} when enabled)"))
        );
    }
    match cfg.domain.as_deref().and_then(config::domain_base_url) {
        Some(base) => println!(
            "  {} {}",
            style.dim_pad("public domain:", 16),
            style.cyan(&base)
        ),
        None => println!(
            "  {} {}",
            style.dim_pad("public domain:", 16),
            style.dim("not configured — run 'webhookr domain set <domain>'")
        ),
    }
    for fs_space in disk::monitored_filesystems() {
        let free_str = disk::human_bytes(fs_space.available_bytes);
        let total_str = disk::human_bytes(fs_space.total_bytes);
        let formatted = if fs_space.available_bytes < disk::MIN_FREE_BYTES {
            style.red(&format!("{free_str} free of {total_str} (disk full!)"))
        } else if fs_space.available_bytes < disk::WARN_FREE_BYTES {
            style.yellow(&format!("{free_str} free of {total_str} (low)"))
        } else {
            format!("{free_str} free of {total_str}")
        };
        println!(
            "  {} {} {}",
            style.dim_pad("disk space:", 16),
            formatted,
            style.dim(&format!("({})", fs_space.path.display()))
        );
    }

    if cfg.projects.is_empty() {
        println!();
        println!(
            "{}",
            style.dim("no projects configured — run 'webhookr add' to create one")
        );
        return Ok(());
    }

    for p in &cfg.projects {
        let last = state::latest_run(&p.id)
            .map(|r| format_status(&r.status, &style))
            .unwrap_or_else(|| style.dim("no runs"));
        let preview = config::deploy_command_preview(p)
            .lines()
            .collect::<Vec<_>>()
            .join(" && ");
        println!();
        println!("  {} ({})", style.bold(&p.name), style.cyan(&p.id));
        println!(
            "    {} {}",
            style.dim_pad("webhook:", 13),
            style.cyan(&webhook_url(&cfg, &p.id))
        );
        println!("    {} {}", style.dim_pad("branch:", 13), p.branch);
        if !p.working_dir.trim().is_empty() {
            println!(
                "    {} {}",
                style.dim_pad("workdir:", 13),
                p.working_dir.trim()
            );
        }
        println!("    {} {}", style.dim_pad("command:", 13), preview);
        println!("    {} {last}", style.dim_pad("last run:", 13));
        println!(
            "    {}",
            style.dim(&format!(
                "tip: run 'webhookr key {}' for webhook secret",
                p.id
            ))
        );
    }
    Ok(())
}

fn cmd_list() -> Result<()> {
    let style = Style::stdout();
    let cfg = config::load_config()?;
    if cfg.projects.is_empty() {
        println!("no projects configured");
        return Ok(());
    }
    println!(
        "{}",
        style.bold(&format!(
            "{:<20} {:<20} {:<12} {:<16} {:<8} LAST RUN",
            "ID", "NAME", "BRANCH", "DEPLOYMENT", "VERIFY"
        ))
    );
    for p in &cfg.projects {
        let last = state::latest_run(&p.id)
            .map(|r| format_status(&r.status, &style))
            .unwrap_or_else(|| style.dim("-"));
        let id_col = style.cyan(&format!("{:<20}", p.id));
        println!(
            "{} {:<20} {:<12} {:<16} {:<8} {}",
            id_col,
            p.name,
            p.branch,
            p.preset_label(),
            p.verify_mode,
            last
        );
    }
    if io::stdout().is_terminal() {
        println!();
        println!(
            "{}",
            style.dim("tips: webhookr show <id> | webhookr key <id> | webhookr run <id>")
        );
    }
    Ok(())
}

fn cmd_show(target: Option<String>, id: Option<String>) -> Result<()> {
    let style = Style::stdout();
    let id = resolve_id(target, id)?;
    let cfg = config::load_config()?;
    let p = cfg.get(&id).context(format!("unknown project id: {id}"))?;

    println!("{} ({})", style.bold(&p.name), style.cyan(&p.id));
    println!(
        "  {} {}",
        style.dim_pad("webhook:", 16),
        style.cyan(&webhook_url(&cfg, &p.id))
    );
    print_project(p, &style);

    let runs: Vec<state::RunRecord> = state::load_runs()
        .into_iter()
        .filter(|r| r.project_id == p.id)
        .take(5)
        .collect();
    println!();
    println!("{}", style.bold("recent runs:"));
    if runs.is_empty() {
        println!("  {}", style.dim("(no runs yet)"));
    } else {
        for r in &runs {
            let branch = r
                .branch
                .as_deref()
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .unwrap_or(p.branch.as_str());
            let commit = r
                .commit
                .as_deref()
                .map(short_sha)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "-".to_string());
            println!(
                "  {} {}  branch {:<12} commit {:<8} {}  {}",
                format_status_pad(&r.status, 10, &style),
                style.cyan(&short_sha(&r.id)),
                branch,
                commit,
                format_duration(r.duration_ms),
                style.dim(&r.started_at),
            );
        }
    }

    println!();
    println!(
        "{}",
        style.dim(&format!(
            "tip: run 'webhookr key {}' to reveal the webhook secret / deploy key",
            p.id
        ))
    );
    Ok(())
}

/// Parse an interactive preset choice (`1`-`4` or preset id); blank selects `default`.
fn parse_preset_choice(input: &str, default_preset: &str) -> Result<String> {
    match input.trim().to_ascii_lowercase().as_str() {
        "" => Ok(default_preset.to_string()),
        "1" | "compose_build" | "compose-build" => Ok("compose_build".to_string()),
        "2" | "compose_pull" | "compose-pull" => Ok("compose_pull".to_string()),
        "3" | "compose_up" | "compose-up" => Ok("compose_up".to_string()),
        "4" | "custom" => Ok("custom".to_string()),
        other => bail!(
            "unknown preset '{other}'; pick 1-4 or compose_build, compose_pull, compose_up, custom"
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_add(
    name: Option<String>,
    id: Option<String>,
    path: Option<String>,
    branch: Option<String>,
    command: Option<String>,
    verify_mode: String,
    repository: Option<String>,
    preset: Option<String>,
    compose_file: Option<String>,
    compose_profiles: Vec<String>,
    trigger_events: Vec<String>,
    merge_sources: Vec<String>,
    env_file: String,
    compose_project: String,
    workdir: Option<String>,
    github_key: Option<String>,
) -> Result<()> {
    let style = Style::stdout();
    let interactive = io::stdin().is_terminal();
    let needs_command = preset.as_deref().is_none_or(|p| p == "custom")
        && command.as_deref().is_none_or(|c| c.trim().is_empty());
    let guided = interactive
        && (path.as_deref().is_none_or(|p| p.trim().is_empty())
            || name.as_deref().is_none_or(|n| n.trim().is_empty())
            || needs_command);

    // 1. Resolve path first so we can auto-detect git repo, branch, and compose file.
    let path = match path {
        Some(p) if !p.trim().is_empty() => expand_dot_path(&p)?,
        _ if interactive => {
            let cwd = canonical_cwd()?;
            let entered = prompt_default("path", &cwd)?;
            if entered.trim().is_empty() || entered.trim() == "." {
                cwd
            } else {
                expand_dot_path(&entered)?
            }
        }
        _ => bail!("--path is required when stdin is not a terminal"),
    };

    let detected = util::detect_git_folder(Path::new(&path));
    if repository.is_none() {
        if let Some(ref repo) = detected.repository {
            println!("{} detected source: {}", style.ok_tag(), style.cyan(repo));
        }
    }
    if compose_file.is_none() {
        if let Some(ref cf) = detected.compose_file {
            println!(
                "{} detected compose file: {}",
                style.ok_tag(),
                style.cyan(cf)
            );
        }
    }

    // 2. Resolve name (defaulting to folder basename).
    let folder_name = Path::new(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let name = match name {
        Some(n) if !n.trim().is_empty() => n.trim().to_string(),
        _ if interactive => {
            let entered = prompt_default("name", &folder_name)?;
            if entered.trim().is_empty() {
                bail!("project name is required");
            }
            entered.trim().to_string()
        }
        _ if !folder_name.is_empty() => folder_name,
        _ => bail!("--name is required when stdin is not a terminal"),
    };

    // 3. Resolve id (defaulting to slugified name).
    let derived_id = slugify(&name);
    let id = match id {
        Some(i) if !i.trim().is_empty() => i.trim().to_string(),
        _ if guided => {
            let entered = prompt_default("id", &derived_id)?;
            if entered.trim().is_empty() {
                derived_id
            } else {
                entered.trim().to_string()
            }
        }
        _ => derived_id,
    };

    // 4. Resolve repository and branch from detected git metadata when omitted.
    let repository = repository
        .map(|r| r.trim().to_string())
        .or(detected.repository)
        .unwrap_or_default();

    let default_branch = detected.branch.unwrap_or_else(|| "main".to_string());
    let branch = match branch {
        Some(b) if !b.trim().is_empty() => b.trim().to_string(),
        _ if guided => prompt_default("branch", &default_branch)?,
        _ => default_branch,
    };

    // 5. Working dir (guided flow only when omitted).
    let working_dir = match workdir {
        Some(w) => w.trim().to_string(),
        None if guided => prompt("working dir (relative subdir or path, blank = project root)")?
            .trim()
            .to_string(),
        None => String::new(),
    };

    // 6. Compose file & preset.
    let compose_file = compose_file
        .map(|f| f.trim().to_string())
        .filter(|f| !f.is_empty())
        .or_else(|| detected.compose_file.clone())
        .unwrap_or_else(|| "compose.yaml".to_string());

    let preset = match preset
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        Some(p) => p,
        None if command.as_deref().is_some_and(|c| !c.trim().is_empty()) => "custom".to_string(),
        None if guided => {
            let default_preset = if detected.compose_file.is_some() {
                "compose_build"
            } else {
                "custom"
            };
            println!(
                "  {}",
                style.dim("1) compose_build  2) compose_pull  3) compose_up  4) custom")
            );
            let choice = prompt_default("preset", default_preset)?;
            parse_preset_choice(&choice, default_preset)?
        }
        None => "custom".to_string(),
    };

    let command = if preset == "custom" {
        match command {
            Some(c) if !c.trim().is_empty() => c,
            _ if interactive => {
                let entered = prompt("command")?;
                if entered.trim().is_empty() {
                    bail!("custom deployment command is required");
                }
                entered
            }
            _ => bail!("--command is required for the custom preset"),
        }
    } else {
        command.unwrap_or_default()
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
    project.working_dir = working_dir;
    if let Some(key_id) = github_key {
        project.github_key_id = key_id.trim().to_string();
    }
    project.validate()?;

    let cfg = config::update_config(|cfg| {
        cfg.upsert(project.clone());
        Ok(cfg.clone())
    })?;
    if !project.github_key_id.is_empty() && cfg.github_key(&project).is_none() {
        println!(
            "{} github key '{}' is not configured yet (see 'webhookr github-key list')",
            style.warn_tag(),
            project.github_key_id
        );
    }

    let hook_url = webhook_url(&cfg, &project.id);
    println!();
    println!(
        "{} created project {} ({})",
        style.ok_tag(),
        style.bold(&project.name),
        style.cyan(&project.id)
    );
    print_project(&project, &style);
    println!();
    println!(
        "  {} {}",
        style.dim_pad("webhook URL:", 16),
        style.cyan(&hook_url)
    );
    println!(
        "  {} {}",
        style.dim_pad("deploy key:", 16),
        style.bold(&project.secret)
    );
    println!(
        "{}",
        style.dim(&format!(
            "tip: run 'webhookr key {}' anytime to show or rotate this key",
            project.id
        ))
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_edit(
    target: Option<String>,
    id: Option<String>,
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
    workdir: Option<String>,
    github_key: Option<String>,
) -> Result<()> {
    let style = Style::stdout();
    let id = resolve_id(target, id)?;
    let project = config::update_config(|cfg| {
        let p = cfg
            .get_mut(&id)
            .context(format!("unknown project id: {id}"))?;
        if let Some(v) = name {
            p.name = v;
        }
        if let Some(v) = path {
            p.path = expand_dot_path(&v)?;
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
        if let Some(v) = workdir {
            p.working_dir = v.trim().to_string();
        }
        if let Some(v) = github_key {
            p.github_key_id = v.trim().to_string();
        }
        p.validate()?;
        Ok(p.clone())
    })?;

    println!(
        "{} updated project {}:",
        style.ok_tag(),
        style.cyan(&project.id)
    );
    print_project(&project, &style);
    Ok(())
}

fn cmd_remove(target: Option<String>, id: Option<String>, yes: bool) -> Result<()> {
    let style = Style::stdout();
    let id = resolve_id(target, id)?;
    let p = config::load_config()?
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

    // Applied to a fresh copy: the prompt above may have been open for a while.
    config::update_config(|cfg| {
        cfg.remove(&id);
        Ok(())
    })?;
    // The stored deploy secrets go with the project. Best-effort: the config
    // is already saved, so a failed cleanup is a warning, not a failed
    // removal.
    if let Err(error) = crate::secrets::update(|store| {
        store.remove_project(&id);
        Ok(())
    }) {
        eprintln!("webhookr: could not remove stored secrets for {id}: {error:#}");
    }
    println!(
        "{} removed project: {} ({})",
        style.ok_tag(),
        p.name,
        style.cyan(&p.id)
    );
    Ok(())
}

/// Interactive picker when `webhookr key` is called with no id on a TTY.
fn pick_project_for_key(cfg: &config::AppConfig, style: &Style) -> Result<String> {
    if cfg.projects.is_empty() {
        bail!("no projects configured; run 'webhookr add' first");
    }
    if cfg.projects.len() == 1 {
        return Ok(cfg.projects[0].id.clone());
    }
    println!("{}", style.bold("select a project:"));
    for (idx, p) in cfg.projects.iter().enumerate() {
        println!("  {}) {} ({})", idx + 1, style.cyan(&p.id), p.name);
    }
    let choice = prompt(&format!("project [1-{}]", cfg.projects.len()))?;
    let trimmed = choice.trim();
    if let Ok(num) = trimmed.parse::<usize>() {
        if let Some(p) = num.checked_sub(1).and_then(|i| cfg.projects.get(i)) {
            return Ok(p.id.clone());
        }
    }
    if let Some(p) = cfg.get(trimmed) {
        return Ok(p.id.clone());
    }
    bail!("invalid selection '{trimmed}'");
}

fn cmd_key(target: Option<String>, id: Option<String>, rotate: bool) -> Result<()> {
    let style = Style::stdout();
    let has_pos = target.as_deref().is_some_and(|s| !s.trim().is_empty());
    let has_flag = id.as_deref().is_some_and(|s| !s.trim().is_empty());
    let resolved_id = if !has_pos && !has_flag && io::stdin().is_terminal() {
        let cfg = config::load_config()?;
        pick_project_for_key(&cfg, &style)?
    } else {
        resolve_id(target, id)?
    };

    let unknown = || format!("unknown project id: {resolved_id}");
    let cfg = if rotate {
        config::update_config(|cfg| {
            cfg.get_mut(&resolved_id).with_context(unknown)?.secret = util::generate_secret();
            Ok(cfg.clone())
        })?
    } else {
        config::load_config()?
    };

    let p = cfg.get(&resolved_id).with_context(unknown)?;
    let url = webhook_url(&cfg, &p.id);
    if rotate {
        println!(
            "{} rotated deploy key for {} ({})",
            style.ok_tag(),
            style.bold(&p.name),
            style.cyan(&p.id)
        );
    } else {
        println!("{} ({})", style.bold(&p.name), style.cyan(&p.id));
    }
    println!(
        "  {} {}",
        style.dim_pad("webhook URL:", 14),
        style.cyan(&url)
    );
    println!(
        "  {} {}",
        style.dim_pad("deploy key:", 14),
        style.bold(&p.secret)
    );
    println!("  {} {}", style.dim_pad("verify mode:", 14), p.verify_mode);
    println!();
    if p.verify_mode == "github" {
        println!(
            "{}",
            style.dim("GitHub -> Settings -> Webhooks -> Add webhook:")
        );
        println!(
            "  {} {}",
            style.dim_pad("Payload URL:", 14),
            style.cyan(&url)
        );
        println!("  {} application/json", style.dim_pad("Content type:", 14));
        println!(
            "  {} {}",
            style.dim_pad("Secret:", 14),
            style.bold(&p.secret)
        );
    } else {
        println!("{}", style.dim("trigger via curl:"));
        println!("  curl -X POST -H \"X-Webhookr-Key: {}\" {}", p.secret, url);
    }
    if cfg.domain.is_none() && cfg.web.hostname.is_none() {
        println!();
        println!(
            "{}",
            style.dim(
                "tip: set your domain with 'webhookr domain set <your-domain>' so webhook URLs use it"
            )
        );
    }
    Ok(())
}

fn cmd_logs(target: Option<String>, id: Option<String>, lines: usize) -> Result<()> {
    let style = Style::stdout();
    let id = resolve_id(target, id)?;
    let run = state::latest_run(&id);
    let Some(run) = run else {
        println!("no runs yet");
        return Ok(());
    };

    let mut header = vec![
        format!("run {}", style.cyan(&short_sha(&run.id))),
        format_status(&run.status, &style),
    ];
    if let Some(ref b) = run.branch {
        if !b.trim().is_empty() {
            header.push(format!("branch {}", b.trim()));
        }
    }
    if let Some(ref c) = run.commit {
        let short = short_sha(c);
        if !short.is_empty() {
            header.push(format!("commit {short}"));
        }
    }
    header.push(format_duration(run.duration_ms));
    println!("{}", header.join(&style.dim(" · ")));
    println!("{}", style.dim("---"));

    let log = state::read_run_log(&run.id);
    let all_lines: Vec<&str> = log.lines().collect();
    let start = all_lines.len().saturating_sub(lines);
    for line in &all_lines[start..] {
        println!("{line}");
    }
    Ok(())
}

async fn cmd_run(
    target: Option<String>,
    id: Option<String>,
    no_pull: bool,
    branch: Option<String>,
) -> Result<()> {
    let id = resolve_id(target, id)?;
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
    let style = Style::stdout();
    if record.status == "success" {
        println!("{} success: {}", style.ok_tag(), record.message);
    } else {
        println!("{} failed: {}", style.err_tag(), record.message);
    }
    println!(
        "{} {}",
        style.dim("log:"),
        state::run_log_path(&record.id).display()
    );
}

fn cmd_domain(action: DomainAction) -> Result<()> {
    let style = Style::stdout();
    match action {
        DomainAction::Show => {
            let cfg = config::load_config()?;
            match cfg.domain.as_deref() {
                Some(domain) => {
                    println!("{} {}", style.dim("domain:"), style.bold(domain));
                    if let Some(base) = config::domain_base_url(domain) {
                        println!("{} {}", style.dim("base URL:"), style.cyan(&base));
                    }
                }
                None => {
                    println!("{} {}", style.dim("domain:"), style.dim("(not configured)"));
                    println!(
                        "{}",
                        style.dim("tip: set one with 'webhookr domain set <your-domain>'")
                    );
                }
            }
            if let Some(hostname) = cfg
                .web
                .hostname
                .as_deref()
                .and_then(config::domain_base_url)
            {
                println!("{} {}", style.dim("admin UI:"), style.cyan(&hostname));
            }
            if !cfg.projects.is_empty() {
                println!();
                println!("{}", style.bold("webhook URLs:"));
                for p in &cfg.projects {
                    println!(
                        "  {} {}",
                        style.cyan_pad(&p.id, 20),
                        style.cyan(&webhook_url(&cfg, &p.id))
                    );
                }
            }
        }
        DomainAction::Set { domain } => {
            let normalized = config::validate_domain(&domain)?;
            let cfg = config::update_config(|cfg| {
                cfg.domain = normalized.clone();
                Ok(cfg.clone())
            })?;
            match normalized {
                Some(ref d) => {
                    println!("{} domain set to {}", style.ok_tag(), style.bold(d));
                    if let Some(base) = config::domain_base_url(d) {
                        println!("  {} {}", style.dim_pad("base URL:", 12), style.cyan(&base));
                    }
                    if !cfg.projects.is_empty() {
                        println!();
                        println!("{}", style.bold("updated webhook URLs:"));
                        for p in &cfg.projects {
                            println!(
                                "  {} {}",
                                style.cyan_pad(&p.id, 20),
                                style.cyan(&webhook_url(&cfg, &p.id))
                            );
                        }
                    }
                }
                None => {
                    println!("{} public domain cleared", style.ok_tag());
                }
            }
        }
        DomainAction::Clear => {
            config::update_config(|cfg| {
                cfg.domain = None;
                Ok(())
            })?;
            println!("{} public domain cleared", style.ok_tag());
        }
    }
    Ok(())
}

fn cmd_web(action: WebAction) -> Result<()> {
    let style = Style::stdout();
    match action {
        WebAction::Enable {
            addr,
            port,
            hostname,
        } => {
            if port == Some(0) {
                bail!("invalid port 0 (use 1-65535)");
            }
            let validated_hostname = match &hostname {
                Some(h) => Some(config::validate_domain(h)?),
                None => None,
            };
            let (listen_addr, effective_hostname, has_password) = config::update_config(|cfg| {
                let mut target = addr.unwrap_or_else(|| {
                    if cfg.web.listen_addr.trim().is_empty() {
                        "127.0.0.1:9001".to_string()
                    } else {
                        cfg.web.listen_addr.clone()
                    }
                });
                if let Some(p) = port {
                    target = config::replace_addr_port(&target, p);
                }
                cfg.web.enabled = true;
                cfg.web.listen_addr = target.clone();
                if let Some(next_host) = &validated_hostname {
                    cfg.web.hostname = next_host.clone();
                }
                cfg.web.validate(&cfg.listen_addr)?;
                Ok((
                    target,
                    cfg.web.hostname.clone(),
                    !cfg.web.password_hash.is_empty(),
                ))
            })?;

            println!(
                "{} web admin UI enabled on {}",
                style.ok_tag(),
                style.cyan(&format!("http://{listen_addr}"))
            );
            if let Some(base) = effective_hostname
                .as_deref()
                .and_then(config::domain_base_url)
            {
                println!(
                    "  {} {}",
                    style.dim_pad("public URL:", 16),
                    style.cyan(&base)
                );
            }
            println!();
            if !has_password {
                println!(
                    "{} The admin UI has NO login yet. Anyone who can reach it can set a",
                    style.warn_tag()
                );
                println!("   project's deploy command and run it as this user. Set a password with");
                println!("   'webhookr web password' before exposing it.");
                println!();
            }
            println!("{}", style.dim("restart 'webhookr serve' to start the UI"));
        }
        WebAction::Port { port } => {
            let (next_addr, enabled) = config::update_config(|cfg| {
                let next = config::parse_port_or_addr(&port, &cfg.web.listen_addr)?;
                cfg.web.listen_addr = next.clone();
                cfg.web.validate(&cfg.listen_addr)?;
                Ok((next, cfg.web.enabled))
            })?;
            println!(
                "{} web admin UI address set to {}",
                style.ok_tag(),
                style.cyan(&format!("http://{next_addr}"))
            );
            if !enabled {
                println!(
                    "{}",
                    style.dim("note: web admin UI is currently disabled (run 'webhookr web enable' to turn it on)")
                );
            }
            println!(
                "{}",
                style.dim("restart 'webhookr serve' to apply the new port")
            );
        }
        WebAction::Password { clear: true } => {
            crate::web::auth::clear_password(None)?;
            println!(
                "{} admin UI password removed; the UI has no login now",
                style.ok_tag()
            );
        }
        WebAction::Password { clear: false } => {
            let password = if io::stdin().is_terminal() {
                let password = prompt_hidden("new password: ")?;
                if prompt_hidden("repeat it: ")? != password {
                    bail!("the passwords do not match");
                }
                password
            } else {
                read_stdin_value()?
            };
            crate::web::auth::set_password(&password, None)?;
            println!(
                "{} admin UI password set; everyone signed in has to sign in again",
                style.ok_tag()
            );
            if let Some(problem) = crate::host::settings_mismatch("web password") {
                println!("{} {problem}", style.warn_tag());
            }
        }
        WebAction::Disable => {
            config::update_config(|cfg| {
                cfg.web.enabled = false;
                Ok(())
            })?;
            println!(
                "{} web admin UI disabled; restart 'webhookr serve' to stop it",
                style.ok_tag()
            );
        }
        WebAction::Status => {
            let cfg = config::load_config()?;
            let web_port = config::listen_port(&cfg.web.listen_addr);
            let running = cfg.web.enabled && is_listening(&cfg.web.listen_addr);
            if cfg.web.enabled {
                println!(
                    "{} {} on {} (port {web_port}, {})",
                    style.dim_pad("web admin UI:", 16),
                    style.green("enabled"),
                    style.cyan(&format!("http://{}", cfg.web.listen_addr)),
                    if running {
                        style.green("running")
                    } else {
                        style.yellow("not running")
                    }
                );
            } else {
                println!(
                    "{} {} (configured: {}, port {web_port})",
                    style.dim_pad("web admin UI:", 16),
                    style.dim("disabled"),
                    cfg.web.listen_addr
                );
            }
            match cfg.domain.as_deref().and_then(config::domain_base_url) {
                Some(base) => println!(
                    "{} {}",
                    style.dim_pad("public domain:", 16),
                    style.cyan(&base)
                ),
                None => println!(
                    "{} {}",
                    style.dim_pad("public domain:", 16),
                    style.dim("(none)")
                ),
            }
            match cfg
                .web
                .hostname
                .as_deref()
                .and_then(config::domain_base_url)
            {
                Some(base) => {
                    println!(
                        "{} {}",
                        style.dim_pad("admin hostname:", 16),
                        style.cyan(&base)
                    )
                }
                None => println!(
                    "{} {}",
                    style.dim_pad("admin hostname:", 16),
                    style.dim("(none)")
                ),
            }
            println!(
                "{} {}",
                style.dim_pad("login:", 16),
                if cfg.web.password_hash.is_empty() {
                    style.yellow("none (set one with 'webhookr web password')")
                } else {
                    style.green("password")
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

// ---- deploy secrets (webhookr secrets ...) ----

/// Dispatch the `secrets` subcommands.
async fn cmd_secrets(action: SecretsAction) -> Result<()> {
    match action {
        SecretsAction::List { id } => cmd_secrets_list(id),
        SecretsAction::Set { id, key, value } => cmd_secrets_set(id, key, value),
        SecretsAction::Get { id, key } => cmd_secrets_get(id, key),
        SecretsAction::Unset { id, key } => cmd_secrets_unset(id, key),
        SecretsAction::Import { id } => cmd_secrets_import(id).await,
        SecretsAction::Source {
            id,
            connection,
            project_id,
            environment,
            path,
            recursive,
            sync_on_deploy,
            clear,
        } => cmd_secrets_source(
            id,
            connection,
            project_id,
            environment,
            path,
            recursive,
            sync_on_deploy,
            clear,
        ),
    }
}

/// Refuse secret operations against a project id that is not configured, so a
/// typo cannot quietly create store entries nothing will ever inject.
fn require_project(id: &str) -> Result<()> {
    if config::load_config()?.get(id).is_none() {
        bail!("unknown project id: {id}");
    }
    Ok(())
}

/// Read the whole of stdin and strip one trailing newline — the piped form of
/// `secrets set` and `infisical add --client-secret`.
fn read_stdin_value() -> Result<String> {
    let mut buf = String::new();
    io::stdin()
        .read_to_string(&mut buf)
        .context("could not read the value from stdin")?;
    Ok(strip_one_trailing_newline(&buf))
}

/// Ask for a value on the terminal without showing it.
pub(crate) fn prompt_hidden(label: &str) -> Result<String> {
    use crossterm::{
        event::{read, Event, KeyCode, KeyEventKind, KeyModifiers},
        terminal,
    };

    // Restores the terminal on every way out, including an error or a panic.
    struct Raw;
    impl Drop for Raw {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
            eprintln!();
        }
    }

    // stderr, so the prompt still shows when stdout is redirected.
    eprint!("{label}");
    io::stderr().flush()?;
    terminal::enable_raw_mode().context("could not hide the input")?;
    let _raw = Raw;
    let mut value = String::new();
    loop {
        let Event::Key(key) = read()? else { continue };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => return Ok(value),
            KeyCode::Char('c' | 'd') if control => bail!("cancelled"),
            KeyCode::Char('u') if control => value.clear(),
            KeyCode::Char(_) if control => {}
            KeyCode::Char(c) => value.push(c),
            KeyCode::Backspace => {
                value.pop();
            }
            _ => {}
        }
    }
}

/// Drop exactly one terminator: `\r\n` when that is the ending, else a bare
/// `\n`. Anything else (extra blank lines, surrounding whitespace) is kept as
/// part of the value.
fn strip_one_trailing_newline(value: &str) -> String {
    if let Some(stripped) = value.strip_suffix("\r\n") {
        return stripped.to_string();
    }
    if let Some(stripped) = value.strip_suffix('\n') {
        return stripped.to_string();
    }
    value.to_string()
}

/// Parse a `<bool>` flag value written out as true or false.
fn parse_bool_flag(flag: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => bail!("{flag} takes true or false, not \"{other}\""),
    }
}

/// One-line summary of a project's Infisical import source; `none` when no
/// source is configured.
fn infisical_source_summary(source: &config::InfisicalSource) -> String {
    if !source.is_configured() {
        return "none".to_string();
    }
    format!(
        "connection {} project {} environment {} path {} recursive {} sync_on_deploy {}",
        source.connection_id,
        source.project_id,
        source.environment,
        source.secret_path,
        source.recursive,
        source.sync_on_deploy,
    )
}

/// Label for the SOURCE column; the same spelling the store file uses.
fn secret_source_label(source: SecretSource) -> &'static str {
    match source {
        SecretSource::Manual => "manual",
        SecretSource::Infisical => "infisical",
    }
}

fn cmd_secrets_list(id: String) -> Result<()> {
    let cfg = config::load_config()?;
    let project = cfg.get(&id).context(format!("unknown project id: {id}"))?;
    let store = secrets::load()?;
    let stored = store.project(&id);

    println!("{:<30} {:<10} UPDATED", "KEY", "SOURCE");
    match stored {
        Some(stored) if !stored.entries.is_empty() => {
            for (key, entry) in &stored.entries {
                println!(
                    "{:<30} {:<10} {}",
                    key,
                    secret_source_label(entry.source),
                    entry.updated_at
                );
            }
        }
        _ => println!("(no secrets stored)"),
    }
    println!();
    println!("source: {}", infisical_source_summary(&project.infisical));
    if let Some(import) = stored.and_then(|stored| stored.last_import.as_ref()) {
        println!();
        print_last_import(import);
    }
    Ok(())
}

/// The stored summary of the last import attempt: when it ran, what it did,
/// why keys were skipped, and the fetch error when it never got that far.
fn print_last_import(import: &ImportInfo) {
    println!("last import:");
    println!("  at:       {}", import.at);
    println!("  imported: {}", import.imported);
    println!("  removed:  {}", import.removed);
    if !import.skipped.is_empty() {
        println!("  skipped:  {}", import.skipped.len());
        for reason in &import.skipped {
            println!("    {reason}");
        }
    }
    if let Some(error) = &import.error {
        println!("  error:    {error}");
    }
}

fn cmd_secrets_set(id: String, key: String, value: Option<String>) -> Result<()> {
    require_project(&id)?;
    let value = match value {
        Some(value) => value,
        None => read_stdin_value()?,
    };
    secrets::update(|store| store.set(&id, &key, &value, SecretSource::Manual))?;
    println!("set {key}");
    Ok(())
}

fn cmd_secrets_get(id: String, key: String) -> Result<()> {
    require_project(&id)?;
    let store = secrets::load()?;
    let entry = store
        .project(&id)
        .and_then(|stored| stored.entries.get(&key))
        .with_context(|| format!("no secret '{key}' for {id}"))?;
    println!("{}", entry.value);
    Ok(())
}

fn cmd_secrets_unset(id: String, key: String) -> Result<()> {
    require_project(&id)?;
    let removed = secrets::update(|store| Ok(store.unset(&id, &key)))?;
    if removed {
        println!("unset {key}");
    } else {
        println!("no secret '{key}' for {id}");
    }
    Ok(())
}

/// Run the Infisical import now and report what it did — counts and the
/// skipped list only; values are never printed.
async fn cmd_secrets_import(id: String) -> Result<()> {
    let info = infisical::import_project(&id).await?;
    println!("imported {}, removed {}", info.imported, info.removed);
    if !info.skipped.is_empty() {
        println!("skipped {}:", info.skipped.len());
        for reason in &info.skipped {
            println!("  {reason}");
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_secrets_source(
    id: String,
    connection: Option<String>,
    project_id: Option<String>,
    environment: Option<String>,
    path: Option<String>,
    recursive: Option<String>,
    sync_on_deploy: Option<String>,
    clear: bool,
) -> Result<()> {
    config::update_config(|cfg| {
        let p = cfg
            .get_mut(&id)
            .context(format!("unknown project id: {id}"))?;
        apply_source_flags(
            &mut p.infisical,
            connection,
            project_id,
            environment,
            path,
            recursive,
            sync_on_deploy,
            clear,
        )?;
        p.validate()
    })?;

    let cfg = config::load_config()?;
    let p = cfg.get(&id).expect("project exists");
    println!(
        "source for {id}: {}",
        infisical_source_summary(&p.infisical)
    );
    Ok(())
}

/// Apply `secrets source` flags onto a project's current source: flags given
/// win, the rest carry over, and `--clear` resets to the unconfigured
/// default. Pure so it can be unit tested; validation of the whole project
/// happens in the caller.
#[allow(clippy::too_many_arguments)]
fn apply_source_flags(
    source: &mut config::InfisicalSource,
    connection: Option<String>,
    project_id: Option<String>,
    environment: Option<String>,
    path: Option<String>,
    recursive: Option<String>,
    sync_on_deploy: Option<String>,
    clear: bool,
) -> Result<()> {
    if clear {
        *source = config::InfisicalSource::default();
        return Ok(());
    }
    if let Some(v) = connection {
        source.connection_id = v.trim().to_string();
    }
    if let Some(v) = project_id {
        source.project_id = v.trim().to_string();
    }
    if let Some(v) = environment {
        source.environment = v.trim().to_string();
    }
    if let Some(v) = path {
        source.secret_path = v.trim().to_string();
    }
    if let Some(v) = recursive {
        source.recursive = parse_bool_flag("--recursive", &v)?;
    }
    if let Some(v) = sync_on_deploy {
        source.sync_on_deploy = parse_bool_flag("--sync-on-deploy", &v)?;
    }
    Ok(())
}

// ---- Infisical connections (webhookr infisical ...) ----

/// Dispatch the `infisical` subcommands.
async fn cmd_infisical(action: InfisicalAction) -> Result<()> {
    match action {
        InfisicalAction::List => cmd_infisical_list(),
        InfisicalAction::Add {
            id,
            client_id,
            client_secret,
            site_url,
            organization,
            label,
        } => cmd_infisical_add(id, client_id, client_secret, site_url, organization, label),
        InfisicalAction::Remove { id } => cmd_infisical_remove(id),
        InfisicalAction::Test { id } => cmd_infisical_test(id).await,
    }
}

/// Connections with the projects pointing at them. The client secret is
/// never part of this output.
fn cmd_infisical_list() -> Result<()> {
    let cfg = config::load_config()?;
    if cfg.infisical_connections.is_empty() {
        println!("no Infisical connections configured");
        return Ok(());
    }
    println!(
        "{:<16} {:<20} {:<34} {:<24} USED BY",
        "ID", "LABEL", "SITE", "CLIENT ID"
    );
    for connection in &cfg.infisical_connections {
        let users = cfg.projects_using_infisical(&connection.id).join(", ");
        println!(
            "{:<16} {:<20} {:<34} {:<24} {}",
            connection.id,
            display_or_dash(&connection.label),
            connection.site_url,
            connection.client_id,
            display_or_dash(&users)
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_infisical_add(
    id: String,
    client_id: String,
    client_secret: Option<String>,
    site_url: Option<String>,
    organization: Option<String>,
    label: Option<String>,
) -> Result<()> {
    // Piped in (`echo '<secret>' | webhookr infisical add ...`) or typed
    // against an explicit EOF; a command line would be visible to `ps`.
    let client_secret = match client_secret {
        Some(secret) => secret,
        None => read_stdin_value()?,
    };
    let connection = config::InfisicalConnection {
        id,
        label: label.unwrap_or_default(),
        site_url: site_url.unwrap_or_else(|| "https://app.infisical.com".to_string()),
        client_id,
        client_secret,
        organization_slug: organization.unwrap_or_default(),
    };
    connection.validate()?;

    config::update_config(|cfg| {
        cfg.upsert_infisical_connection(connection.clone());
        Ok(())
    })?;
    println!(
        "stored connection: {} ({})",
        connection.id, connection.site_url
    );
    Ok(())
}

fn cmd_infisical_remove(id: String) -> Result<()> {
    config::update_config(|cfg| {
        let users = cfg.projects_using_infisical(&id);
        if !users.is_empty() {
            bail!(
                "connection '{}' is still used by: {}; point those projects at another connection \
                 or clear their source first",
                id,
                users.join(", ")
            );
        }
        if cfg.remove_infisical_connection(&id).is_none() {
            bail!("unknown Infisical connection: {id}");
        }
        Ok(())
    })?;
    println!("removed connection: {id}");
    Ok(())
}

/// Check a connection by authenticating with it: prints `ok` on success and
/// fails with the (secret-free) error otherwise.
async fn cmd_infisical_test(id: String) -> Result<()> {
    let connection = {
        let cfg = config::load_config()?;
        cfg.infisical_connection(&id)
            .with_context(|| format!("unknown Infisical connection: {id}"))?
            .clone()
    };
    infisical::test_connection(&connection).await?;
    println!("ok");
    Ok(())
}

// ---- Shared GitHub keys (webhookr github-key ...) ----

async fn cmd_github_key(action: GithubKeyAction) -> Result<()> {
    match action {
        GithubKeyAction::List => cmd_github_key_list(),
        GithubKeyAction::Add {
            id,
            label,
            host,
            token,
        } => cmd_github_key_add(id, label, host, token).await,
        GithubKeyAction::Remove { target, id } => cmd_github_key_remove(target, id),
        GithubKeyAction::Test { target, id } => cmd_github_key_test(target, id).await,
    }
}

fn projects_using_github_key(cfg: &config::AppConfig, key_id: &str) -> Vec<String> {
    cfg.projects
        .iter()
        .filter(|p| p.github_key_id.trim() == key_id)
        .map(|p| p.id.clone())
        .collect()
}

fn cmd_github_key_list() -> Result<()> {
    let style = Style::stdout();
    let cfg = config::load_config()?;
    if cfg.github_keys.is_empty() {
        println!("no GitHub keys configured");
        return Ok(());
    }
    println!(
        "{}",
        style.bold(&format!(
            "{:<18} {:<20} {:<24} USED BY",
            "ID", "LABEL", "HOST"
        ))
    );
    for key in &cfg.github_keys {
        let users = projects_using_github_key(&cfg, &key.id).join(", ");
        let id_col = style.cyan(&format!("{:<18}", key.id));
        println!(
            "{} {:<20} {:<24} {}",
            id_col,
            display_or_dash(&key.label),
            display_or_dash(&key.host),
            display_or_dash(&users)
        );
    }
    Ok(())
}

fn unique_github_key_id(base: &str, existing: &[config::GithubKey]) -> String {
    let clean = slugify(base);
    let stem = if clean.is_empty() {
        "github".to_string()
    } else {
        clean
    };
    if !existing.iter().any(|k| k.id == stem) {
        return stem;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{stem}-{n}");
        if !existing.iter().any(|k| k.id == candidate) {
            return candidate;
        }
        n += 1;
    }
}

async fn cmd_github_key_add(
    id: Option<String>,
    label: Option<String>,
    host: Option<String>,
    token: Option<String>,
) -> Result<()> {
    let style = Style::stdout();
    let host = host
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "github.com".to_string());

    let raw_token = match token {
        Some(t) => t,
        None if io::stdin().is_terminal() => prompt("token")?,
        None => read_stdin_value()?,
    };
    let token = raw_token.trim().to_string();
    if token.is_empty() {
        bail!("GitHub token is required");
    }

    let explicit_label = label
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty());
    let explicit_id = id.map(|i| i.trim().to_string()).filter(|i| !i.is_empty());

    let probed_login = if explicit_label.is_none() {
        github::whoami(&token, &host).await.ok()
    } else {
        None
    };

    let derived_label = explicit_label
        .or(probed_login)
        .or_else(|| explicit_id.clone())
        .unwrap_or_else(|| "github".to_string());

    let saved = config::update_config(|cfg| {
        let resolved_id = match &explicit_id {
            Some(i) => {
                if !i
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    bail!("github key id must contain only a-z, 0-9, '-', '_'");
                }
                i.clone()
            }
            None => unique_github_key_id(&derived_label, &cfg.github_keys),
        };
        let key = config::GithubKey {
            id: resolved_id,
            label: derived_label.clone(),
            host: host.clone(),
            token: token.clone(),
        };
        cfg.upsert_key(key.clone());
        Ok(key)
    })?;

    println!(
        "{} stored GitHub key {} (label: {}, host: {})",
        style.ok_tag(),
        style.cyan(&saved.id),
        saved.label,
        saved.host
    );
    Ok(())
}

fn cmd_github_key_remove(target: Option<String>, id: Option<String>) -> Result<()> {
    let style = Style::stdout();
    let id = resolve_id(target, id)?;
    config::update_config(|cfg| {
        let users = projects_using_github_key(cfg, &id);
        if !users.is_empty() {
            bail!(
                "github key '{}' is still used by: {}; unlink those projects first (`webhookr edit <id> --github-key \"\"`)",
                id,
                users.join(", ")
            );
        }
        if cfg.remove_key(&id).is_none() {
            bail!("unknown github key: {id}");
        }
        Ok(())
    })?;
    println!("{} removed github key: {}", style.ok_tag(), style.cyan(&id));
    Ok(())
}

async fn cmd_github_key_test(target: Option<String>, id: Option<String>) -> Result<()> {
    let style = Style::stdout();
    let id = resolve_id(target, id)?;
    let key = {
        let cfg = config::load_config()?;
        cfg.github_keys
            .iter()
            .find(|k| k.id == id)
            .with_context(|| format!("unknown github key: {id}"))?
            .clone()
    };
    let host = if key.host.trim().is_empty() {
        "github.com"
    } else {
        key.host.trim()
    };
    let login = github::whoami(&key.token, host).await?;
    println!(
        "{} authenticated as {} on {}",
        style.ok_tag(),
        style.bold(&login),
        host
    );
    Ok(())
}

fn build_clear_options(
    all: bool,
    build_cache_only: bool,
    docker_only: bool,
    logs_only: bool,
) -> cache::ClearOptions {
    if build_cache_only {
        cache::ClearOptions::build_cache_only()
    } else if docker_only {
        cache::ClearOptions::docker_only(all)
    } else if logs_only {
        cache::ClearOptions::logs_only()
    } else if all {
        cache::ClearOptions::aggressive()
    } else {
        cache::ClearOptions::default()
    }
}

async fn cmd_clear_cache(
    all: bool,
    build_cache_only: bool,
    docker_only: bool,
    logs_only: bool,
    dry_run: bool,
) -> Result<()> {
    let style = Style::stdout();
    let opts = build_clear_options(all, build_cache_only, docker_only, logs_only);

    if dry_run {
        let snap = cache::inspect().await;
        println!("{}", style.bold("webhookr disk & cache usage (dry run)"));
        for fs_space in &snap.filesystems {
            println!(
                "  {} {} free of {} {}",
                style.dim_pad("filesystem:", 16),
                disk::human_bytes(fs_space.available_bytes),
                disk::human_bytes(fs_space.total_bytes),
                style.dim(&format!("({})", fs_space.path.display()))
            );
        }

        println!();
        println!("{}", style.bold("Docker usage"));
        if snap.docker_available {
            if snap.docker_rows.is_empty() {
                println!("  {}", style.dim("no Docker usage data reported"));
            } else {
                println!(
                    "  {} {} {} {}",
                    style.dim_pad("TYPE", 16),
                    style.dim_pad("COUNT", 12),
                    style.dim_pad("SIZE", 12),
                    style.dim("RECLAIMABLE")
                );
                for row in &snap.docker_rows {
                    let count = format!("{}/{} active", row.active, row.total_count);
                    let note = if row.kind.eq_ignore_ascii_case("Local Volumes") {
                        format!("{} {}", row.reclaimable, style.dim("(never pruned)"))
                    } else {
                        row.reclaimable.clone()
                    };
                    println!(
                        "  {:<16} {:<12} {:<12} {}",
                        row.kind, count, row.size, note
                    );
                }
            }
        } else {
            let reason = snap
                .docker_error
                .as_deref()
                .unwrap_or("docker unavailable");
            println!("  {} {reason}", style.warn_tag());
        }

        println!();
        println!("{}", style.bold("Webhookr run logs"));
        println!(
            "  {} {} file(s), {} total ({} reclaimable across {} old/orphaned file(s))",
            style.dim_pad("run logs:", 16),
            snap.run_logs.total_files,
            disk::human_bytes(snap.run_logs.total_bytes),
            disk::human_bytes(snap.run_logs.reclaimable_bytes),
            snap.run_logs.reclaimable_files
        );

        println!();
        println!(
            "  {} ~{} estimated reclaimable (excluding Docker volumes)",
            style.dim_pad("estimate:", 16),
            style.cyan(&disk::human_bytes(snap.estimated_reclaimable_bytes()))
        );
        println!(
            "  {}",
            style.dim(
                "dry run: nothing was deleted. Running containers and Docker volumes are never removed."
            )
        );
        return Ok(());
    }

    println!("{}", style.bold("clearing caches..."));
    let report = cache::clear(&opts).await?;
    for step in &report.steps {
        let tag = match step.status {
            cache::StepStatus::Cleaned => style.ok_tag(),
            cache::StepStatus::Skipped => style.dim("[--]"),
            cache::StepStatus::Failed => style.err_tag(),
        };
        println!("  {tag} {:<26} {}", step.label, step.detail);
    }

    println!();
    if report.has_failures() {
        println!("{} {}", style.warn_tag(), report.summary());
        bail!("one or more cache cleanup steps failed");
    }
    println!("{} {}", style.ok_tag(), report.summary());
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
        apply_branch_key(&mut t, "workdir", "apps/web").unwrap();
        assert_eq!(t.deploy_preset, "compose_up");
        assert_eq!(t.compose_file, "docker-compose.sandbox.yml");
        assert_eq!(t.env_file, ".env.sandbox");
        assert_eq!(t.compose_profiles, vec!["a", "b"]);
        assert_eq!(t.merge_sources, vec!["feat/x"]);
        assert_eq!(t.working_dir, "apps/web");
        apply_branch_key(&mut t, "working_dir", "services/api").unwrap();
        assert_eq!(t.working_dir, "services/api");
        apply_branch_key(&mut t, "working-dir", "").unwrap();
        assert!(t.working_dir.is_empty());
        apply_branch_key(&mut t, "profiles", "").unwrap();
        assert!(t.compose_profiles.is_empty());
        assert!(apply_branch_key(&mut t, "nope", "x").is_err());
    }

    #[test]
    fn target_summary_includes_workdir_when_set() {
        let mut p = ProjectConfig::new(
            "app".into(),
            "App".into(),
            "/tmp/app".into(),
            "main".into(),
            "true".into(),
            "s".into(),
            "github".into(),
        );
        assert!(!target_summary(&p).contains("workdir="));
        p.working_dir = "sub/dir".into();
        assert!(target_summary(&p).contains("workdir=sub/dir"));
    }

    #[test]
    fn resolve_id_handles_positional_and_flag() {
        assert_eq!(resolve_id(Some("app".into()), None).unwrap(), "app");
        assert_eq!(resolve_id(None, Some("app".into())).unwrap(), "app");
        assert_eq!(
            resolve_id(Some(" app ".into()), Some("app".into())).unwrap(),
            "app"
        );
        assert!(resolve_id(Some("a".into()), Some("b".into())).is_err());
        assert!(resolve_id(None, None).is_err());
        assert!(resolve_id(Some("   ".into()), None).is_err());
        assert!(resolve_id(None, Some("".into())).is_err());
    }

    #[test]
    fn style_plain_and_color_formatting() {
        let plain = Style { color: false };
        assert_eq!(plain.ok_tag(), "[ok]");
        assert_eq!(plain.err_tag(), "[!!]");
        assert_eq!(plain.warn_tag(), "[>>]");
        assert_eq!(plain.bold("hi"), "hi");
        assert_eq!(plain.cyan("url"), "url");
        assert_eq!(plain.dim("hint"), "hint");

        let rich = Style { color: true };
        assert!(rich.bold("hi").contains("\x1b[1mhi\x1b[0m"));
        assert!(rich.cyan("url").contains("\x1b[36murl\x1b[0m"));
        assert!(rich.ok_tag().contains("\x1b[32m[ok]\x1b[0m"));
        assert!(rich.err_tag().contains("\x1b[31m[!!]\x1b[0m"));
        assert!(rich.warn_tag().contains("\x1b[33m[>>]\x1b[0m"));
    }

    #[test]
    fn preset_choice_parses_numbers_and_names() {
        assert_eq!(
            parse_preset_choice("", "compose_build").unwrap(),
            "compose_build"
        );
        assert_eq!(parse_preset_choice("1", "custom").unwrap(), "compose_build");
        assert_eq!(parse_preset_choice("2", "custom").unwrap(), "compose_pull");
        assert_eq!(parse_preset_choice("3", "custom").unwrap(), "compose_up");
        assert_eq!(parse_preset_choice("4", "compose_build").unwrap(), "custom");
        assert_eq!(
            parse_preset_choice("compose_pull", "custom").unwrap(),
            "compose_pull"
        );
        assert!(parse_preset_choice("9", "custom").is_err());
    }

    #[test]
    fn unique_github_key_id_avoids_collisions() {
        let keys = vec![
            config::GithubKey {
                id: "octocat".into(),
                label: "octocat".into(),
                host: "github.com".into(),
                token: "t1".into(),
            },
            config::GithubKey {
                id: "octocat-2".into(),
                label: "octocat".into(),
                host: "github.com".into(),
                token: "t2".into(),
            },
        ];
        assert_eq!(unique_github_key_id("octocat", &keys), "octocat-3");
        assert_eq!(unique_github_key_id("Work Account", &keys), "work-account");
        assert_eq!(unique_github_key_id("!!!", &[]), "github");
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

    /// Parse args into the top-level command, panicking on a clap error.
    fn parse(args: &[&str]) -> Commands {
        let cli = Cli::try_parse_from(args.iter().copied())
            .unwrap_or_else(|error| panic!("parsing {args:?} failed: {error}"));
        let Some(command) = cli.command else {
            panic!("expected a subcommand in {args:?}")
        };
        command
    }

    fn secrets_action(args: &[&str]) -> SecretsAction {
        let Commands::Secrets { action } = parse(args) else {
            panic!("expected a secrets subcommand in {args:?}")
        };
        action
    }

    fn infisical_action(args: &[&str]) -> InfisicalAction {
        let Commands::Infisical { action } = parse(args) else {
            panic!("expected an infisical subcommand in {args:?}")
        };
        action
    }

    #[test]
    fn clap_parses_the_secrets_subcommands() {
        let SecretsAction::List { id } =
            secrets_action(&["webhookr", "secrets", "list", "--id", "app"])
        else {
            panic!("expected list")
        };
        assert_eq!(id, "app");

        let SecretsAction::Set { key, value, .. } = secrets_action(&[
            "webhookr",
            "secrets",
            "set",
            "--id",
            "app",
            "SMTP_KEY",
            "smtp-password",
        ]) else {
            panic!("expected set")
        };
        assert_eq!(key, "SMTP_KEY");
        assert_eq!(value.as_deref(), Some("smtp-password"));

        let SecretsAction::Set { value, .. } =
            secrets_action(&["webhookr", "secrets", "set", "--id", "app", "SMTP_KEY"])
        else {
            panic!("expected set")
        };
        assert_eq!(value, None, "no VALUE reads the value from stdin");

        let SecretsAction::Get { key, .. } =
            secrets_action(&["webhookr", "secrets", "get", "--id", "app", "SMTP_KEY"])
        else {
            panic!("expected get")
        };
        assert_eq!(key, "SMTP_KEY");

        let SecretsAction::Unset { key, .. } =
            secrets_action(&["webhookr", "secrets", "unset", "--id", "app", "SMTP_KEY"])
        else {
            panic!("expected unset")
        };
        assert_eq!(key, "SMTP_KEY");

        let SecretsAction::Import { id } =
            secrets_action(&["webhookr", "secrets", "import", "--id", "app"])
        else {
            panic!("expected import")
        };
        assert_eq!(id, "app");

        let SecretsAction::Source {
            id,
            connection,
            project_id,
            environment,
            path,
            recursive,
            sync_on_deploy,
            clear,
        } = secrets_action(&[
            "webhookr",
            "secrets",
            "source",
            "--id",
            "app",
            "--connection",
            "cloud",
            "--project-id",
            "ip",
            "--environment",
            "prod",
            "--path",
            "/db",
            "--recursive",
            "true",
            "--sync-on-deploy",
            "false",
        ])
        else {
            panic!("expected source")
        };
        assert_eq!(id, "app");
        assert_eq!(connection.as_deref(), Some("cloud"));
        assert_eq!(project_id.as_deref(), Some("ip"));
        assert_eq!(environment.as_deref(), Some("prod"));
        assert_eq!(path.as_deref(), Some("/db"));
        assert_eq!(recursive.as_deref(), Some("true"));
        assert_eq!(sync_on_deploy.as_deref(), Some("false"));
        assert!(!clear);

        let SecretsAction::Source { clear, .. } =
            secrets_action(&["webhookr", "secrets", "source", "--id", "app", "--clear"])
        else {
            panic!("expected source")
        };
        assert!(clear);
    }

    #[test]
    fn clap_parses_the_infisical_subcommands() {
        let InfisicalAction::List = infisical_action(&["webhookr", "infisical", "list"]) else {
            panic!("expected list")
        };

        let InfisicalAction::Add {
            id,
            client_id,
            client_secret,
            site_url,
            organization,
            label,
        } = infisical_action(&[
            "webhookr",
            "infisical",
            "add",
            "--id",
            "cloud",
            "--client-id",
            "cid",
            "--client-secret",
            "cs",
            "--site-url",
            "https://eu.infisical.com",
            "--organization",
            "acme",
            "--label",
            "Cloud",
        ])
        else {
            panic!("expected add")
        };
        assert_eq!(id, "cloud");
        assert_eq!(client_id, "cid");
        assert_eq!(client_secret.as_deref(), Some("cs"));
        assert_eq!(site_url.as_deref(), Some("https://eu.infisical.com"));
        assert_eq!(organization.as_deref(), Some("acme"));
        assert_eq!(label.as_deref(), Some("Cloud"));

        // Omitting --client-secret means "read it from stdin", and the site
        // URL falls back to the documented default.
        let InfisicalAction::Add {
            client_secret,
            site_url,
            ..
        } = infisical_action(&[
            "webhookr",
            "infisical",
            "add",
            "--id",
            "cloud",
            "--client-id",
            "cid",
        ])
        else {
            panic!("expected add")
        };
        assert_eq!(client_secret, None);
        assert_eq!(site_url.as_deref(), None);

        let InfisicalAction::Remove { id } =
            infisical_action(&["webhookr", "infisical", "remove", "--id", "cloud"])
        else {
            panic!("expected remove")
        };
        assert_eq!(id, "cloud");

        let InfisicalAction::Test { id } =
            infisical_action(&["webhookr", "infisical", "test", "--id", "cloud"])
        else {
            panic!("expected test")
        };
        assert_eq!(id, "cloud");
    }

    #[test]
    fn stdin_value_strips_exactly_one_trailing_newline() {
        assert_eq!(strip_one_trailing_newline("secret\n"), "secret");
        assert_eq!(strip_one_trailing_newline("secret\r\n"), "secret");
        assert_eq!(strip_one_trailing_newline("secret"), "secret");
        // Exactly one: further newlines are part of the value.
        assert_eq!(strip_one_trailing_newline("secret\n\n"), "secret\n");
        assert_eq!(strip_one_trailing_newline("secret\r\n\r\n"), "secret\r\n");
        // A bare \r is not a terminator.
        assert_eq!(strip_one_trailing_newline("secret\r"), "secret\r");
        // Interior newlines survive.
        assert_eq!(strip_one_trailing_newline("a\nb\n"), "a\nb");
        assert_eq!(strip_one_trailing_newline(""), "");
        assert_eq!(strip_one_trailing_newline("\n"), "");
        assert_eq!(strip_one_trailing_newline("\r\n"), "");
    }

    #[test]
    fn source_flags_update_only_the_given_fields() {
        let mut source = config::InfisicalSource::default();
        apply_source_flags(
            &mut source,
            Some("cloud".into()),
            Some("ip".into()),
            Some("prod".into()),
            Some("/db".into()),
            Some("true".into()),
            Some("false".into()),
            false,
        )
        .unwrap();
        assert_eq!(source.connection_id, "cloud");
        assert_eq!(source.project_id, "ip");
        assert_eq!(source.environment, "prod");
        assert_eq!(source.secret_path, "/db");
        assert!(source.recursive);
        assert!(!source.sync_on_deploy);

        // Unset flags carry the stored values over.
        apply_source_flags(
            &mut source,
            None,
            None,
            None,
            Some("/".into()),
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(source.connection_id, "cloud");
        assert_eq!(source.secret_path, "/");

        // --clear resets to the unconfigured default.
        apply_source_flags(&mut source, None, None, None, None, None, None, true).unwrap();
        assert_eq!(source, config::InfisicalSource::default());

        // A <bool> value is checked, not just truthy.
        assert!(apply_source_flags(
            &mut source,
            None,
            None,
            None,
            None,
            Some("yes".into()),
            None,
            false,
        )
        .is_err());
    }

    #[test]
    fn source_with_a_connection_but_no_environment_is_rejected() {
        let mut p = ProjectConfig::new(
            "app".into(),
            "App".into(),
            "/tmp/app".into(),
            "main".into(),
            "true".into(),
            "s".into(),
            "github".into(),
        );
        // validate() skips the checkout-exists check while a repository is
        // named, so this stays a pure test.
        p.repository = "https://github.com/example/app".into();
        apply_source_flags(
            &mut p.infisical,
            Some("cloud".into()),
            Some("ip".into()),
            None,
            None,
            None,
            None,
            false,
        )
        .unwrap();
        assert!(p.infisical.is_configured());
        let err = p.validate().unwrap_err().to_string();
        assert!(err.contains("environment"), "{err}");
    }

    #[test]
    fn clap_accepts_positional_and_flag_id_for_project_commands() {
        // key + aliases (secret, deploy-key)
        for cmd_name in ["key", "secret", "deploy-key"] {
            let Commands::Key { target, id, rotate } = parse(&["webhookr", cmd_name, "app"]) else {
                panic!("expected key for {cmd_name}");
            };
            assert_eq!(resolve_id(target, id).unwrap(), "app");
            assert!(!rotate);

            let Commands::Key { target, id, rotate } =
                parse(&["webhookr", cmd_name, "--id", "app", "--rotate"])
            else {
                panic!("expected key with --id for {cmd_name}");
            };
            assert_eq!(resolve_id(target, id).unwrap(), "app");
            assert!(rotate);
        }

        // key with no id (for TTY picker)
        let Commands::Key { target, id, .. } = parse(&["webhookr", "key"]) else {
            panic!("expected key");
        };
        assert_eq!(target, None);
        assert_eq!(id, None);

        // show + alias info
        for cmd_name in ["show", "info"] {
            let Commands::Show { target, id } = parse(&["webhookr", cmd_name, "app"]) else {
                panic!("expected show for {cmd_name}");
            };
            assert_eq!(resolve_id(target, id).unwrap(), "app");

            let Commands::Show { target, id } = parse(&["webhookr", cmd_name, "--id", "app"])
            else {
                panic!("expected show with --id for {cmd_name}");
            };
            assert_eq!(resolve_id(target, id).unwrap(), "app");
        }

        // run
        let Commands::Run {
            target,
            id,
            no_pull,
            branch,
        } = parse(&["webhookr", "run", "app", "--no-pull", "--branch", "staging"])
        else {
            panic!("expected run");
        };
        assert_eq!(resolve_id(target, id).unwrap(), "app");
        assert!(no_pull);
        assert_eq!(branch.as_deref(), Some("staging"));

        let Commands::Run { target, id, .. } = parse(&["webhookr", "run", "--id", "app"]) else {
            panic!("expected run with --id");
        };
        assert_eq!(resolve_id(target, id).unwrap(), "app");

        // logs
        let Commands::Logs { target, id, lines } =
            parse(&["webhookr", "logs", "app", "--lines", "100"])
        else {
            panic!("expected logs");
        };
        assert_eq!(resolve_id(target, id).unwrap(), "app");
        assert_eq!(lines, 100);

        let Commands::Logs { target, id, .. } = parse(&["webhookr", "logs", "--id", "app"]) else {
            panic!("expected logs with --id");
        };
        assert_eq!(resolve_id(target, id).unwrap(), "app");

        // edit
        let Commands::Edit {
            target,
            id,
            workdir,
            github_key,
            ..
        } = parse(&[
            "webhookr",
            "edit",
            "app",
            "--workdir",
            "packages/web",
            "--github-key",
            "personal",
        ])
        else {
            panic!("expected edit");
        };
        assert_eq!(resolve_id(target, id).unwrap(), "app");
        assert_eq!(workdir.as_deref(), Some("packages/web"));
        assert_eq!(github_key.as_deref(), Some("personal"));

        let Commands::Edit {
            target,
            id,
            workdir,
            ..
        } = parse(&["webhookr", "edit", "--id", "app", "--working-dir", ""])
        else {
            panic!("expected edit with --id");
        };
        assert_eq!(resolve_id(target, id).unwrap(), "app");
        assert_eq!(workdir.as_deref(), Some(""));

        // remove
        let Commands::Remove { target, id, yes } = parse(&["webhookr", "remove", "app", "--yes"])
        else {
            panic!("expected remove");
        };
        assert_eq!(resolve_id(target, id).unwrap(), "app");
        assert!(yes);

        let Commands::Remove { target, id, .. } = parse(&["webhookr", "remove", "--id", "app"])
        else {
            panic!("expected remove with --id");
        };
        assert_eq!(resolve_id(target, id).unwrap(), "app");
    }

    #[test]
    fn clap_parses_domain_subcommands() {
        let Commands::Domain { action } = parse(&["webhookr", "domain"]) else {
            panic!("expected domain");
        };
        assert!(action.is_none());

        let Commands::Domain {
            action: Some(DomainAction::Show),
        } = parse(&["webhookr", "domain", "show"])
        else {
            panic!("expected domain show");
        };

        let Commands::Domain {
            action: Some(DomainAction::Set { domain }),
        } = parse(&["webhookr", "domain", "set", "hooks.example.com"])
        else {
            panic!("expected domain set");
        };
        assert_eq!(domain, "hooks.example.com");

        let Commands::Domain {
            action: Some(DomainAction::Clear),
        } = parse(&["webhookr", "domain", "clear"])
        else {
            panic!("expected domain clear");
        };
    }

    #[test]
    fn clap_parses_web_enable_port_and_web_port() {
        let Commands::Web {
            action:
                WebAction::Enable {
                    addr,
                    port,
                    hostname,
                },
        } = parse(&[
            "webhookr",
            "web",
            "enable",
            "--port",
            "9005",
            "--hostname",
            "deploy.example.com",
        ])
        else {
            panic!("expected web enable");
        };
        assert_eq!(addr, None);
        assert_eq!(port, Some(9005));
        assert_eq!(hostname.as_deref(), Some("deploy.example.com"));

        let Commands::Web {
            action: WebAction::Port { port },
        } = parse(&["webhookr", "web", "port", "9005"])
        else {
            panic!("expected web port");
        };
        assert_eq!(port, "9005");

        let Commands::Web {
            action: WebAction::Port { port },
        } = parse(&["webhookr", "web", "port", "0.0.0.0:9005"])
        else {
            panic!("expected web port with host");
        };
        assert_eq!(port, "0.0.0.0:9005");
    }

    #[test]
    fn web_password_takes_no_value_on_the_command_line() {
        for (args, expected) in [
            (vec!["webhookr", "web", "password"], false),
            (vec!["webhookr", "web", "password", "--clear"], true),
        ] {
            let Commands::Web {
                action: WebAction::Password { clear },
            } = parse(&args)
            else {
                panic!("expected web password");
            };
            assert_eq!(clear, expected);
        }
        assert!(Cli::try_parse_from(["webhookr", "web", "password", "hunter2"]).is_err());
    }

    #[test]
    fn clap_parses_add_and_branch_workdir() {
        let Commands::Add {
            name,
            path,
            workdir,
            github_key,
            branch,
            repository,
            preset,
            compose_file,
            ..
        } = parse(&[
            "webhookr",
            "add",
            "--name",
            "Web",
            "--path",
            "/srv/web",
            "--workdir",
            "apps/web",
            "--github-key",
            "work",
        ])
        else {
            panic!("expected add");
        };
        assert_eq!(name.as_deref(), Some("Web"));
        assert_eq!(path.as_deref(), Some("/srv/web"));
        assert_eq!(workdir.as_deref(), Some("apps/web"));
        assert_eq!(github_key.as_deref(), Some("work"));
        assert_eq!(branch, None);
        assert_eq!(repository, None);
        assert_eq!(preset, None);
        assert_eq!(compose_file, None);

        let Commands::Branch {
            action:
                BranchAction::Add {
                    project,
                    branch,
                    workdir,
                    ..
                },
        } = parse(&[
            "webhookr",
            "branch",
            "add",
            "app",
            "sandbox",
            "--workdir",
            "infra",
        ])
        else {
            panic!("expected branch add");
        };
        assert_eq!(project, "app");
        assert_eq!(branch, "sandbox");
        assert_eq!(workdir.as_deref(), Some("infra"));

        let Commands::Branch {
            action:
                BranchAction::Set {
                    project,
                    branch,
                    key,
                    value,
                },
        } = parse(&[
            "webhookr", "branch", "set", "app", "sandbox", "workdir", "sub",
        ])
        else {
            panic!("expected branch set");
        };
        assert_eq!(project, "app");
        assert_eq!(branch, "sandbox");
        assert_eq!(key, "workdir");
        assert_eq!(value, "sub");
    }

    #[test]
    fn clap_parses_github_key_subcommands_and_alias() {
        let Commands::GithubKey {
            action: GithubKeyAction::List,
        } = parse(&["webhookr", "github-key", "list"])
        else {
            panic!("expected github-key list");
        };

        let Commands::GithubKey {
            action:
                GithubKeyAction::Add {
                    id,
                    label,
                    host,
                    token,
                },
        } = parse(&[
            "webhookr",
            "gh-key",
            "add",
            "--id",
            "work",
            "--label",
            "Work",
            "--host",
            "ghe.example.com",
            "--token",
            "ghp_123",
        ])
        else {
            panic!("expected gh-key add");
        };
        assert_eq!(id.as_deref(), Some("work"));
        assert_eq!(label.as_deref(), Some("Work"));
        assert_eq!(host.as_deref(), Some("ghe.example.com"));
        assert_eq!(token.as_deref(), Some("ghp_123"));

        let Commands::GithubKey {
            action: GithubKeyAction::Remove { target, id },
        } = parse(&["webhookr", "github-key", "remove", "work"])
        else {
            panic!("expected github-key remove");
        };
        assert_eq!(resolve_id(target, id).unwrap(), "work");

        let Commands::GithubKey {
            action: GithubKeyAction::Test { target, id },
        } = parse(&["webhookr", "gh-key", "test", "--id", "work"])
        else {
            panic!("expected gh-key test");
        };
        assert_eq!(resolve_id(target, id).unwrap(), "work");

        // cloudflare subcommand has been removed
        assert!(Cli::try_parse_from(["webhookr", "cloudflare", "--api-token", "t"]).is_err());
    }

    #[test]
    fn clap_parses_clear_cache_flags_and_aliases() {
        for name in ["clear-cache", "prune", "clean"] {
            let Commands::ClearCache {
                all,
                build_cache_only,
                docker_only,
                logs_only,
                dry_run,
            } = parse(&["webhookr", name])
            else {
                panic!("expected clear-cache for {name}");
            };
            assert!(!all);
            assert!(!build_cache_only);
            assert!(!docker_only);
            assert!(!logs_only);
            assert!(!dry_run);
        }

        let Commands::ClearCache { all, dry_run, .. } =
            parse(&["webhookr", "clear-cache", "--all", "--dry-run"])
        else {
            panic!("expected clear-cache --all --dry-run");
        };
        assert!(all);
        assert!(dry_run);
        assert_eq!(
            build_clear_options(true, false, false, false),
            cache::ClearOptions::aggressive()
        );
        assert_eq!(
            build_clear_options(false, true, false, false),
            cache::ClearOptions::build_cache_only()
        );
        assert_eq!(
            build_clear_options(true, false, true, false),
            cache::ClearOptions::docker_only(true)
        );
        assert_eq!(
            build_clear_options(false, false, false, true),
            cache::ClearOptions::logs_only()
        );

        // Mutually exclusive scope flags are rejected by clap.
        assert!(
            Cli::try_parse_from(["webhookr", "clear-cache", "--docker-only", "--logs-only"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["webhookr", "clear-cache", "--logs-only", "--all"]).is_err()
        );
    }
}
