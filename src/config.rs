//! Configuration model and persistence for webhookr.
//!
//! The whole app is driven by a single JSON file (`config.json`). Both the
//! daemon (`webhookr serve`) and the management UI (`webhookr`, `webhookr add`,
//! ...) read and write this file, so edits made in the TUI/CLI are picked up by
//! the daemon on the next webhook.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Serializes in-process config mutations. Held only across synchronous file
/// I/O, never across an `.await`.
static CONFIG_LOCK: Mutex<()> = Mutex::new(());

/// Hold off other webhookr processes while a file is read, changed and written
/// back: the daemon, the CLI and the TUI all edit the same files. Taken on a
/// file of its own, because the target is replaced by every write.
///
/// Best-effort. A filesystem without locks (some network mounts) must not make
/// the config read-only, and then this is no worse than having no lock.
pub(crate) fn lock_across_processes(target: &Path) -> Option<fs::File> {
    let mut name = target.file_name()?.to_os_string();
    name.push(".lock");
    let path = target.with_file_name(name);
    fs::create_dir_all(path.parent()?).ok()?;
    let file = open_lock(&path).ok()?;
    file.lock().ok()?;
    Some(file)
}

/// Open a lock file, private: whoever can open it can hold everyone else up.
pub(crate) fn open_lock(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::File::options();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Directory that holds the config file.
pub fn config_dir() -> PathBuf {
    if let Ok(p) = std::env::var("WEBHOOKR_CONFIG_DIR") {
        return PathBuf::from(p);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("webhookr")
}

/// Path to the JSON config file.
pub fn config_path() -> PathBuf {
    if let Ok(p) = std::env::var("WEBHOOKR_CONFIG") {
        return PathBuf::from(p);
    }
    config_dir().join("config.json")
}

/// Directory for runtime state (run history) and logs.
pub fn state_dir() -> PathBuf {
    if let Ok(p) = std::env::var("WEBHOOKR_STATE_DIR") {
        return PathBuf::from(p);
    }
    dirs::data_local_dir()
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("webhookr")
}

/// Directory where per-run logs are written.
pub fn log_dir() -> PathBuf {
    state_dir().join("logs")
}

/// Deployment presets: `(id, label, description)`. Single source of truth for
/// the CLI, the TUI radio list, and the web form.
pub const PRESETS: [(&str, &str, &str); 4] = [
    (
        "compose_build",
        "Compose build",
        "docker compose up -d --build --remove-orphans",
    ),
    (
        "compose_pull",
        "Compose pull",
        "pull images, then compose up in detached mode",
    ),
    (
        "compose_up",
        "Compose up",
        "start the selected Compose file without build or pull",
    ),
    (
        "custom",
        "Custom command",
        "run a shell command after the source is ready",
    ),
];

/// Port portion of a `host:port` listen address, defaulting to 9000.
pub fn listen_port(address: &str) -> u16 {
    address
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .unwrap_or(9000)
}

/// Turn a stored domain / hostname into a base URL without a trailing slash.
///
/// A bare host gets `https://`; an explicit `http://` or `https://` is kept as
/// written. Blank input yields `None`.
pub fn domain_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Some(trimmed.to_string())
    } else {
        Some(format!("https://{trimmed}"))
    }
}

/// Validate and normalize a user-entered public domain.
///
/// Blank means "no domain" (`Ok(None)`). A leading `https://` is dropped so
/// `https://hooks.example.com/` is stored as `hooks.example.com`; `http://` is
/// kept only when asked for explicitly. The host is lowercased.
pub fn validate_domain(raw: &str) -> Result<Option<String>> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("domain may not contain whitespace or control characters");
    }
    let (scheme, authority) = match trimmed.split_once("://") {
        Some((scheme, rest)) => {
            let scheme = scheme.to_ascii_lowercase();
            if scheme != "http" && scheme != "https" {
                bail!("domain scheme must be http:// or https://");
            }
            (Some(scheme), rest)
        }
        None => (None, trimmed),
    };
    // `http://` / `https:///` lose their slashes in the trim above and end up
    // as a lone `http:`; a trailing ':' is never a valid host.
    if authority.is_empty() || authority.ends_with(':') {
        bail!("domain host is required");
    }
    if authority.contains(['/', '?', '#']) {
        bail!("domain may not contain a path, query, or fragment");
    }
    if authority.starts_with('-') {
        bail!("domain may not start with '-'");
    }
    let host = authority.to_ascii_lowercase();
    Ok(Some(match scheme.as_deref() {
        Some("http") => format!("http://{host}"),
        _ => host,
    }))
}

/// Replace the port in a `host:port` address, or append one when absent.
pub fn replace_addr_port(addr: &str, port: u16) -> String {
    match addr.rsplit_once(':') {
        Some((host, _)) => format!("{host}:{port}"),
        None => format!("{addr}:{port}"),
    }
}

/// Parse a listen-address edit: either a bare port (applied to
/// `current_addr`'s host) or a full `host:port`.
pub fn parse_port_or_addr(input: &str, current_addr: &str) -> Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("enter a port or a host:port address");
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let port: u16 = trimmed
            .parse()
            .ok()
            .filter(|p| *p >= 1)
            .with_context(|| format!("invalid port {trimmed:?} (use 1-65535)"))?;
        return Ok(replace_addr_port(current_addr, port));
    }
    let Some((host, port)) = trimmed.rsplit_once(':') else {
        bail!("expected a port or host:port, got {trimmed:?}");
    };
    if host.is_empty() || host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("invalid host in {trimmed:?}");
    }
    match port.parse::<u16>() {
        Ok(p) if p >= 1 => {}
        _ => bail!("invalid port {port:?} (use 1-65535)"),
    }
    Ok(trimmed.to_string())
}

/// Public webhook URL for a project.
///
/// Prefers the top-level `domain` (`/hooks/{id}`). Otherwise the admin
/// hostname doubles as the webhook host, since the admin port serves
/// `/webhook/{id}` alongside the dashboard — that is the single-hostname setup.
pub fn webhook_url(config: &AppConfig, project_id: &str) -> String {
    if let Some(base) = config.domain.as_deref().and_then(domain_base_url) {
        return format!("{base}/hooks/{project_id}");
    }
    if let Some(base) = config.web.hostname.as_deref().and_then(domain_base_url) {
        return format!("{base}/webhook/{project_id}");
    }
    if config.web.enabled {
        format!("http://{}/webhook/{project_id}", config.web.listen_addr)
    } else {
        format!("http://{}/hooks/{project_id}", config.listen_addr)
    }
}

/// Public base URL of the admin UI, when there is one worth handing to a third
/// party.
///
/// Used for the `target_url` of a GitHub commit status, which GitHub renders as
/// the status's "Details" link. There is no fallback to a listen address: the
/// default is loopback, and a `http://127.0.0.1:9001/...` link is dead for
/// everyone who clicks it while also advertising internal topology to a third
/// party. No link is better. The admin hostname wins; the top-level `domain`
/// is the fallback (a single-hostname setup serves the admin UI there too).
pub fn admin_base_url(config: &AppConfig) -> Option<String> {
    if !config.web.enabled {
        return None;
    }
    config
        .web
        .hostname
        .as_deref()
        .and_then(domain_base_url)
        .or_else(|| config.domain.as_deref().and_then(domain_base_url))
}

/// The exact shell command a deployment will run, for display.
///
/// Built from the same fields the executor uses, so what the UI shows is what
/// actually runs.
pub fn deploy_command_preview(project: &ProjectConfig) -> String {
    if !project.uses_compose() {
        return project.command.clone();
    }

    let mut base = "docker compose".to_string();
    if !project.compose_project.trim().is_empty() {
        base.push_str(&format!(" -p {}", project.compose_project.trim()));
    }
    base.push_str(&format!(" -f {}", project.compose_file));
    if !project.env_file.trim().is_empty() {
        base.push_str(&format!(" --env-file {}", project.env_file.trim()));
    }
    for profile in &project.compose_profiles {
        base.push_str(&format!(" --profile {profile}"));
    }

    match project.deploy_preset.as_str() {
        "compose_pull" => format!("{base} pull\n{base} up -d --remove-orphans"),
        "compose_build" => format!("{base} up -d --build --remove-orphans"),
        _ => format!("{base} up -d --remove-orphans"),
    }
}

/// How a project's database is treated by pre-deploy backups and rollback
/// restores.
///
/// Detection is best-effort: the database's compose file — the one the
/// operator picked, defaulting to a compose preset's configured file — is
/// probed through `docker compose config`, and anything else (or a detection
/// the operator disagrees with) is spelled out by hand with `manual`. `off`
/// disables both halves — no dumps are taken and a rollback restores code
/// only.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DatabaseConfig {
    /// `auto` (detect from the compose file), `manual` (use `kind` +
    /// `service` below), or `off`.
    #[serde(default = "default_db_mode")]
    pub mode: String,
    /// Database engine for `manual` mode: `postgres`, `mysql`, or `mariadb`.
    /// Ignored in `auto`/`off` (detection fills it in at backup time).
    #[serde(default)]
    pub kind: String,
    /// Name of the compose service running the database, for `manual` mode.
    #[serde(default)]
    pub service: String,
    /// Compose file (relative to the project path) that defines the database
    /// service — for projects whose deploy command is a custom command
    /// wrapping Compose with files of its own. Empty: a compose preset probes
    /// its configured `compose_file`; a custom-command project has nothing to
    /// probe and detection answers none.
    #[serde(default)]
    pub compose_file: String,
    /// Whether forward deploys dump the database before touching git. This is
    /// what makes a rollback able to restore data, so a failed dump fails the
    /// deploy *before* any code change.
    #[serde(default = "default_db_backups")]
    pub backups: bool,
    /// How many dumps to keep per project; the oldest are pruned after each
    /// new one lands.
    #[serde(default = "default_db_keep")]
    pub keep: usize,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            mode: default_db_mode(),
            kind: String::new(),
            service: String::new(),
            compose_file: String::new(),
            backups: default_db_backups(),
            keep: default_db_keep(),
        }
    }
}

fn default_db_mode() -> String {
    "auto".to_string()
}

fn default_db_backups() -> bool {
    true
}

fn default_db_keep() -> usize {
    5
}

/// One webhook-triggered deploy target.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectConfig {
    /// URL slug; the endpoint is `POST /hooks/{id}`.
    pub id: String,
    /// Human-friendly display name.
    pub name: String,
    /// Absolute path to the git checkout on disk.
    pub path: String,
    /// Git branch to check out / pull before running the command.
    pub branch: String,
    /// Shell command to run after a successful pull.
    pub command: String,
    /// Secret used to authenticate incoming webhooks.
    pub secret: String,
    /// `github` (verify `X-Hub-Signature-256`) or `token` (verify `X-Webhookr-Key`).
    pub verify_mode: String,
    /// Git remote cloned when `path` does not exist. Empty keeps legacy local-checkout behavior.
    #[serde(default)]
    pub repository: String,
    /// Personal access token for private repositories.
    ///
    /// Passed to git through a credential helper reading an environment
    /// variable, so it never appears in the process list and is never written
    /// into the checkout's `.git/config`.
    #[serde(default)]
    pub git_token: String,
    /// Id of a [`GithubKey`] in [`AppConfig::github_keys`] whose token
    /// authenticates clone/pull and commit-status reporting for this project.
    /// Empty keeps the legacy per-project [`Self::git_token`] /
    /// [`Self::status_token`] behavior, so a config written before shared
    /// github keys existed works unchanged.
    #[serde(default)]
    pub github_key_id: String,
    /// Deployment preset: `custom`, `compose_build`, `compose_pull`, or `compose_up`.
    #[serde(default = "default_deploy_preset")]
    pub deploy_preset: String,
    /// Compose file relative to the project checkout.
    #[serde(default = "default_compose_file")]
    pub compose_file: String,
    /// Optional Compose profiles enabled during deployment.
    #[serde(default)]
    pub compose_profiles: Vec<String>,
    /// Report deploy outcomes to GitHub as a commit status, so the deployed
    /// commit shows the pending/success/failure indicator on the repo page.
    #[serde(default)]
    pub status_reports: bool,
    /// Token for the GitHub Statuses API. Needs write access to commit statuses
    /// (`repo:status` on a classic PAT, or "Commit statuses: write" on a
    /// fine-grained one). Empty falls back to [`Self::git_token`]: a token
    /// scoped only to *read* contents cannot write statuses, so the two are
    /// separable, but a single PAT covers the common case.
    #[serde(default)]
    pub status_token: String,
    /// The `context` label GitHub shows beside the status. Empty derives
    /// `webhookr/{id}`, so several projects reporting on one repository do not
    /// overwrite each other's status.
    #[serde(default)]
    pub status_context: String,
    /// Which GitHub delivery kinds trigger a deploy. Empty (the default) means
    /// every non-`ping` delivery deploys — the original behavior. Otherwise only
    /// the listed kinds do: `push` (a `push` event to the branch) and `merge` (a
    /// `pull_request` event closed and merged, which needs the `pull_request`
    /// event enabled in the repo's webhook settings).
    #[serde(default)]
    pub trigger_events: Vec<String>,
    /// PR source branches whose merges may start a run. Empty (the default)
    /// accepts any merge that lands on the configured branch; listing names
    /// narrows it to merges from those head branches — the "deploy only what
    /// merges in from `develop`" rule. A `refs/heads/` prefix is tolerated and
    /// stripped on comparison, so both spellings of a branch match.
    #[serde(default)]
    pub merge_sources: Vec<String>,
    /// Database handling for this project: pre-deploy backups and the restore
    /// half of a rollback. All-default (`auto`, detection at backup time)
    /// keeps every config written before rollbacks existed working unchanged.
    #[serde(default)]
    pub database: DatabaseConfig,
    /// Env file (relative to the project path) for the primary branch. Compose
    /// presets pass it as `--env-file`; custom commands get its `KEY=VALUE`
    /// pairs exported into their environment. Empty: none.
    #[serde(default)]
    pub env_file: String,
    /// Compose project name (`docker compose -p`) for the primary branch.
    /// Empty leaves Compose's own default (the top-level `name:` or the
    /// directory name), which is what every config written before branch
    /// targets existed was deployed under.
    #[serde(default)]
    pub compose_project: String,
    /// Extra branches deployed from the same checkout. A delivery for one of
    /// these branches checks it out, pulls it, and deploys with the target's
    /// own preset/command, compose file, env file and database — see
    /// [`Self::target`]. Empty: only [`Self::branch`] deploys.
    #[serde(default)]
    pub branches: Vec<BranchTarget>,
    /// Where this project imports deploy secrets from. Default (an all-empty
    /// source) means the project has no Infisical import; its secrets are
    /// whatever was set by hand. Every branch target shares this source and
    /// the secrets imported through it — [`BranchTarget`] carries no source
    /// of its own.
    #[serde(default)]
    pub infisical: InfisicalSource,
    /// Directory deploy commands run in. Empty: the project `path`. Relative
    /// values resolve against `path`.
    #[serde(default)]
    pub working_dir: String,
    /// Images in the self-hosted registry whose push deploys this project,
    /// as `repo` (any tag) or `repo:tag`. Such a deploy skips the git pull.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_triggers: Vec<String>,
}

/// An extra branch a project deploys from the same checkout, with its own
/// deploy settings. The project-wide settings (path, repository, secret,
/// credentials, trigger events, status reporting) are shared.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BranchTarget {
    /// Branch name, e.g. `sandbox`.
    pub branch: String,
    /// Deployment preset: `custom`, `compose_build`, `compose_pull`, or `compose_up`.
    #[serde(default = "default_deploy_preset")]
    pub deploy_preset: String,
    /// Shell command for the `custom` preset.
    #[serde(default)]
    pub command: String,
    /// Compose file relative to the project checkout.
    #[serde(default = "default_compose_file")]
    pub compose_file: String,
    #[serde(default)]
    pub compose_profiles: Vec<String>,
    /// Env file relative to the project checkout. Empty: none.
    #[serde(default)]
    pub env_file: String,
    /// Compose project name (`-p`). Empty derives `{project id}-{branch}` so
    /// this branch's stack never shares a Compose project — and therefore
    /// never gets `--remove-orphans`'d — with the primary branch's stack.
    #[serde(default)]
    pub compose_project: String,
    /// PR source branches whose merges into this branch may deploy it. Empty:
    /// any.
    #[serde(default)]
    pub merge_sources: Vec<String>,
    /// Database handling for this branch's stack (a sandbox usually has its
    /// own database, distinct from the primary branch's).
    #[serde(default)]
    pub database: DatabaseConfig,
    /// Directory this branch's deploy runs in. Empty: the project `path`.
    /// Relative values resolve against `path`.
    #[serde(default)]
    pub working_dir: String,
}

impl BranchTarget {
    pub fn new(branch: String) -> Self {
        Self {
            branch,
            deploy_preset: default_deploy_preset(),
            command: String::new(),
            compose_file: default_compose_file(),
            compose_profiles: Vec::new(),
            env_file: String::new(),
            compose_project: String::new(),
            merge_sources: Vec::new(),
            database: DatabaseConfig::default(),
            working_dir: String::new(),
        }
    }
}

/// A Compose-project-name-safe slug: lowercase alphanumerics, `-` and `_`,
/// starting with an alphanumeric.
fn compose_slug(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    while out.starts_with(['-', '_']) {
        out.remove(0);
    }
    out
}

impl ProjectConfig {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        name: String,
        path: String,
        branch: String,
        command: String,
        secret: String,
        verify_mode: String,
    ) -> Self {
        Self {
            id,
            name,
            path,
            branch,
            command,
            secret,
            verify_mode,
            repository: String::new(),
            git_token: String::new(),
            github_key_id: String::new(),
            deploy_preset: default_deploy_preset(),
            compose_file: default_compose_file(),
            compose_profiles: Vec::new(),
            status_reports: false,
            status_token: String::new(),
            status_context: String::new(),
            trigger_events: Vec::new(),
            merge_sources: Vec::new(),
            database: DatabaseConfig::default(),
            env_file: String::new(),
            compose_project: String::new(),
            branches: Vec::new(),
            infisical: InfisicalSource::default(),
            working_dir: String::new(),
            image_triggers: Vec::new(),
        }
    }

    /// Directory deploy commands (and database backups) run in: `working_dir`
    /// resolved against `path`, or `path` itself when unset.
    pub fn effective_working_dir(&self) -> PathBuf {
        let wd = self.working_dir.trim();
        if wd.is_empty() {
            PathBuf::from(&self.path)
        } else if Path::new(wd).is_absolute() {
            PathBuf::from(wd)
        } else {
            Path::new(&self.path).join(wd)
        }
    }

    /// Whether `branch` is this project's primary branch (the top-level
    /// [`Self::branch`]). `refs/heads/` is tolerated.
    pub fn is_primary_branch(&self, branch: &str) -> bool {
        crate::github::branch_name(branch) == self.branch.trim()
    }

    /// The effective config for deploying `branch`: the project itself for the
    /// primary branch, or the project with the matching [`BranchTarget`]'s
    /// settings laid over it. `None` when the project does not deploy
    /// `branch`. `refs/heads/` is tolerated.
    ///
    /// The result is a *run-time view*, never to be saved back to the config:
    /// its `branches` list is emptied so it cannot be mistaken for the stored
    /// project. Its `id` is unchanged — runs, the per-project lock, and the
    /// webhook URL stay keyed by the project.
    pub fn target(&self, branch: &str) -> Option<ProjectConfig> {
        let name = crate::github::branch_name(branch);
        if self.is_primary_branch(name) {
            let mut primary = self.clone();
            primary.branches.clear();
            return Some(primary);
        }
        let extra = self.branches.iter().find(|t| t.branch.trim() == name)?;
        let mut view = self.clone();
        view.branches.clear();
        view.branch = extra.branch.trim().to_string();
        view.deploy_preset = extra.deploy_preset.clone();
        view.command = extra.command.clone();
        view.compose_file = extra.compose_file.clone();
        view.compose_profiles = extra.compose_profiles.clone();
        view.env_file = extra.env_file.clone();
        view.compose_project = if extra.compose_project.trim().is_empty() {
            compose_slug(&format!("{}-{}", self.id, view.branch))
        } else {
            extra.compose_project.trim().to_string()
        };
        view.merge_sources = extra.merge_sources.clone();
        view.database = extra.database.clone();
        view.working_dir = extra.working_dir.clone();
        view.status_context = if self.status_context.trim().is_empty() {
            format!("webhookr/{}/{}", self.id, view.branch)
        } else {
            format!("{}/{}", self.status_context.trim(), view.branch)
        };
        Some(view)
    }

    /// The primary target followed by every extra branch target, as
    /// effective configs (see [`Self::target`]).
    pub fn targets(&self) -> Vec<ProjectConfig> {
        std::iter::once(self.branch.as_str())
            .chain(self.branches.iter().map(|t| t.branch.as_str()))
            .filter_map(|b| self.target(b))
            .collect()
    }

    /// Every branch this project deploys, primary first.
    pub fn branch_names(&self) -> Vec<String> {
        std::iter::once(self.branch.trim().to_string())
            .chain(self.branches.iter().map(|t| t.branch.trim().to_string()))
            .collect()
    }

    /// Basic sanity checks before a project can be used.
    pub fn validate(&self) -> Result<()> {
        if self.id.is_empty()
            || !self
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("project id must be a non-empty slug (a-z, 0-9, '-', '_')");
        }
        if self.name.is_empty() {
            bail!("project name is required");
        }
        if self.path.is_empty() {
            bail!("project path is required");
        }
        if !Path::new(&self.path).exists() && self.repository.trim().is_empty() {
            bail!("project path does not exist: {}", self.path);
        }
        if self.secret.is_empty() {
            bail!("project secret must not be empty");
        }
        // `branch` and `repository` are passed to git positionally, so a value
        // starting with '-' would be read as a flag (e.g. --upload-pack=...).
        //
        // An empty branch is deliberately *not* rejected here: it is broken for
        // anything that pulls, and git says so plainly, but a custom-command
        // project that only ever redeploys works fine without one. Failing it
        // in validate would break such a config on upgrade for no security gain.
        if self.branch.starts_with('-') {
            bail!("branch may not start with '-'");
        }
        if self.repository.starts_with('-') {
            bail!("repository URL may not start with '-'");
        }
        if self.verify_mode != "github" && self.verify_mode != "token" {
            bail!("verify_mode must be 'github' or 'token'");
        }
        match self.deploy_preset.as_str() {
            "custom" => {
                if self.command.trim().is_empty() {
                    bail!("custom deployment command is required");
                }
            }
            "compose_build" | "compose_pull" | "compose_up" => {
                validate_relative_file(&self.compose_file)?;
            }
            _ => bail!(
                "deploy_preset must be 'custom', 'compose_build', 'compose_pull', or 'compose_up'"
            ),
        }
        for profile in &self.compose_profiles {
            if profile.trim().is_empty() || profile.starts_with('-') {
                bail!("compose profiles must be non-empty names and may not start with '-'");
            }
        }
        // `trigger_events` narrows which GitHub deliveries deploy this project.
        // The allowed values are matched verbatim against the classified event
        // kind, so anything other than `push`/`merge` is a typo that would
        // silently match nothing.
        for event in &self.trigger_events {
            match event.trim() {
                "push" | "merge" => {}
                other => bail!("trigger_events may only contain 'push' or 'merge', got {other:?}"),
            }
        }
        // `merge_sources` names PR head branches, and like `branch` they can
        // reach git positionally in some flows, so a leading '-' is refused.
        // An entry that is blank once the `refs/heads/` dressing is stripped
        // is a stray comma or a typo, and would silently match nothing.
        for source in &self.merge_sources {
            let name = crate::github::branch_name(source);
            if name.is_empty() {
                bail!("merge_sources may not contain empty branch names");
            }
            if name.starts_with('-') {
                bail!("merge_sources branch names may not start with '-'");
            }
        }
        for trigger in &self.image_triggers {
            parse_image_trigger(trigger)?;
        }
        // The database block drives pre-deploy backups and rollback restores.
        // A typo in `mode` would silently pick an arbitrary reading, and
        // `service` reaches the docker compose command line, so it gets the
        // same leading-'-' refusal as `branch`.
        match self.database.mode.as_str() {
            "auto" | "manual" | "off" => {}
            other => bail!("database mode must be 'auto', 'manual', or 'off', got {other:?}"),
        }
        if self.database.mode == "manual" {
            // Manual is an override mode, not a re-typing mode: anything left
            // blank (kind, service) is detected from the database compose
            // file, so only values actually set are checked here. A non-empty
            // kind has to be a real engine — a typo would silently override
            // detection with nonsense.
            match self.database.kind.as_str() {
                "postgres" | "mysql" | "mariadb" | "" => {}
                other => {
                    bail!("database kind must be 'postgres', 'mysql', or 'mariadb', got {other:?}")
                }
            }
            if self.database.service.starts_with('-') {
                bail!("database service may not start with '-'");
            }
        }
        // The database's own compose file, when one is named: the same
        // containment the preset's compose file gets (relative, inside the
        // project), plus the leading-'-' refusal — it reaches the docker
        // command line positionally after `-f`.
        if !self.database.compose_file.is_empty() {
            validate_relative_file(&self.database.compose_file)?;
            if self.database.compose_file.starts_with('-') {
                bail!("database compose file may not start with '-'");
            }
        }
        if self.database.keep == 0 {
            bail!("database keep must be at least 1 (0 would prune every backup)");
        }
        // Sent verbatim to GitHub as a JSON string and shown as a label beside
        // the commit, so it has to be a short single line.
        //
        // Note what is deliberately *not* checked here: whether status
        // reporting has a usable repository and token. The executor validates
        // before every run, so a rule here would turn a misconfigured *report*
        // into a failed *deploy*. See [`Self::status_report_problem`].
        if !self.status_context.trim().is_empty() {
            if self.status_context.chars().any(char::is_control) {
                bail!("status context must be a single line");
            }
            if self.status_context.chars().count() > 100 {
                bail!("status context must be at most 100 characters");
            }
        }
        if self.working_dir.chars().any(char::is_control) {
            bail!("working directory may not contain control characters");
        }
        if !self.env_file.trim().is_empty() {
            validate_env_file(&self.env_file)?;
        }
        if !self.compose_project.trim().is_empty() {
            validate_compose_project(&self.compose_project)?;
        }
        // The Infisical source, when switched on, has to name a real import
        // target: a connection id alone imports nothing. The connection's own
        // existence is checked by [`AppConfig::infisical_problem`] — advisory,
        // like the status-report problem, so a project whose connection was
        // removed still deploys with its last imported values.
        if self.infisical.is_configured() {
            if self.infisical.project_id.trim().is_empty() {
                bail!("infisical project id is required when a source is configured");
            }
            if self.infisical.environment.trim().is_empty() {
                bail!("infisical environment is required when a source is configured");
            }
            if !self.infisical.secret_path.starts_with('/') {
                bail!("infisical secret path must start with '/'");
            }
        }
        // Extra branch targets: unique, distinct from the primary branch, and
        // each one valid as an effective config in its own right.
        if !self.branches.is_empty() && self.branch.trim().is_empty() {
            bail!("set the primary branch before adding extra branches");
        }
        let mut seen = std::collections::HashSet::new();
        for extra in &self.branches {
            let name = extra.branch.trim();
            if name.is_empty() {
                bail!("extra branches need a branch name");
            }
            if name.starts_with('-') {
                bail!("branch may not start with '-'");
            }
            if name == self.branch.trim() {
                bail!("branch '{name}' is already the project's primary branch");
            }
            if !seen.insert(name.to_string()) {
                bail!("branch '{name}' is listed more than once");
            }
            let view = self
                .target(name)
                .expect("an extra branch always resolves to a target");
            view.validate()
                .map_err(|error| anyhow::anyhow!("branch '{name}': {error:#}"))?;
            if !view.compose_project.is_empty()
                && view.compose_project == self.compose_project.trim()
            {
                bail!("branch '{name}' must use a different compose project name than the primary branch");
            }
        }
        Ok(())
    }

    pub fn uses_compose(&self) -> bool {
        self.deploy_preset.starts_with("compose_")
    }

    /// One-line label for the project's configured trigger events, for the CLI
    /// and the admin UI. Empty reads as "all events": the backward-compatible
    /// default where every non-`ping` delivery deploys.
    pub fn triggers_label(&self) -> String {
        if self.trigger_events.is_empty() {
            "all events".to_string()
        } else {
            self.trigger_events.join(", ")
        }
    }

    /// One-line label for the project's merge-source filter, for the CLI and
    /// the admin UI. Empty reads as "any source": any merge landing on the
    /// target branch starts a run.
    pub fn merge_sources_label(&self) -> String {
        if self.merge_sources.is_empty() {
            "any source".to_string()
        } else {
            self.merge_sources.join(", ")
        }
    }

    pub fn preset_label(&self) -> &'static str {
        match self.deploy_preset.as_str() {
            "compose_build" => "Compose build",
            "compose_pull" => "Compose pull",
            "compose_up" => "Compose up",
            _ => "Custom command",
        }
    }

    /// Token to use for the Statuses API: the dedicated one, else the
    /// repository access token, which is enough when one PAT covers both.
    #[allow(dead_code)]
    pub fn effective_status_token(&self) -> &str {
        let dedicated = self.status_token.trim();
        if dedicated.is_empty() {
            self.git_token.trim()
        } else {
            dedicated
        }
    }

    /// The `context` this project reports under. Per-project by default, so two
    /// webhookr projects deploying from one repository do not overwrite each
    /// other's indicator.
    pub fn effective_status_context(&self) -> String {
        let configured = self.status_context.trim();
        if configured.is_empty() {
            format!("webhookr/{}", self.id)
        } else {
            configured.to_string()
        }
    }

    /// Why commit status reporting will not work for this project, if it will
    /// not. `None` when it is off, or on and usable.
    ///
    /// Advisory only: surfaced in the admin UI when a project is saved, and
    /// logged once per run. Deliberately kept out of [`Self::validate`], which
    /// the executor calls before every deploy — a rule there would let a
    /// misconfigured status report block the deploy it was meant to report on.
    #[allow(dead_code)]
    pub fn status_report_problem(&self) -> Option<String> {
        if !self.status_reports {
            return None;
        }
        if self.repository.trim().is_empty() {
            return Some(
                "set a repository URL, so webhookr knows which repository to report to".to_string(),
            );
        }
        if crate::github::parse_repo(&self.repository).is_none() {
            return Some(format!(
                "{} is not a repository URL webhookr can report to",
                self.repository
            ));
        }
        if self.effective_status_token().is_empty() {
            return Some(
                "set an access token that can write commit statuses (the repository \
                 access token is used when this is left blank)"
                    .to_string(),
            );
        }
        None
    }
}

fn default_deploy_preset() -> String {
    "custom".to_string()
}

fn default_compose_file() -> String {
    "compose.yaml".to_string()
}

fn validate_relative_file(value: &str) -> Result<()> {
    let path = Path::new(value);
    if value.trim().is_empty() || path.is_absolute() {
        bail!("compose file must be a relative path inside the project");
    }
    if path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        bail!("compose file may not leave the project directory");
    }
    Ok(())
}

/// An env file path: relative, inside the project, not flag-shaped.
fn validate_env_file(value: &str) -> Result<()> {
    let path = Path::new(value.trim());
    if path.is_absolute()
        || value.trim().starts_with('-')
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        bail!("env file must be a relative path inside the project");
    }
    Ok(())
}

/// A Compose project name: what `docker compose -p` accepts.
fn validate_compose_project(value: &str) -> Result<()> {
    let value = value.trim();
    let ok = value
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !ok {
        bail!("compose project name must be lowercase letters, digits, '-' or '_', starting with a letter or digit");
    }
    Ok(())
}

/// Browser admin UI.
///
/// Disabled unless explicitly turned on: without `password_hash` the UI has no
/// login, so an upgrade or a stray config edit must never bring it up by
/// accident.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WebConfig {
    /// Master switch.
    #[serde(default)]
    pub enabled: bool,
    /// Bind address. Loopback by default so a local reverse proxy (Nginx,
    /// Caddy, Traefik, etc.) can reach it while keeping the port off the LAN
    /// and off the public interface.
    #[serde(default = "default_web_addr")]
    pub listen_addr: String,
    /// Optional public hostname routed to the admin port via a reverse proxy.
    #[serde(default)]
    pub hostname: Option<String>,
    /// Reject requests without a `Cf-Access-Jwt-Assertion` header. A presence
    /// check only — it does not validate the JWT — so it is defence in depth
    /// behind an authenticating proxy, never a substitute for one.
    #[serde(default)]
    pub require_access_header: bool,
    /// bcrypt hash of the admin password. Empty: no login, as before; the UI
    /// then must not be given a tunnel route.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password_hash: String,
}

fn default_web_addr() -> String {
    "127.0.0.1:9001".to_string()
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_addr: default_web_addr(),
            hostname: None,
            require_access_header: false,
            password_hash: String::new(),
        }
    }
}

impl WebConfig {
    /// Check the admin listener can coexist with the webhook listener.
    pub fn validate(&self, webhook_addr: &str) -> Result<()> {
        if self.listen_addr.trim().is_empty() {
            bail!("web listen address is required");
        }
        if self.listen_addr.rsplit_once(':').is_none() {
            bail!(
                "web listen address must be host:port, got {}",
                self.listen_addr
            );
        }
        if listen_port(&self.listen_addr) == listen_port(webhook_addr) {
            bail!(
                "web admin UI port {} collides with the webhook listener; pick another",
                listen_port(&self.listen_addr)
            );
        }
        Ok(())
    }
}

/// Telegram bot notifications about deploy runs. Global: one bot and one chat
/// for every project.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TelegramConfig {
    /// Master switch. Off unless explicitly turned on, so an upgrade or a
    /// stray config edit never starts posting to Telegram.
    #[serde(default)]
    pub enabled: bool,
    /// Bot token from @BotFather, e.g. `123456789:AAF…`. A secret: stored in
    /// `config.json` (owner-only) and never echoed back into the settings form.
    #[serde(default)]
    pub bot_token: String,
    /// Destination chat. Group and supergroup ids are negative
    /// (`-1001234567890`); channels may also be named `@channel`. Stored as
    /// written and parsed at send time, so a hand-edited config always loads.
    #[serde(default)]
    pub chat_id: String,
}

impl TelegramConfig {
    /// Why notifications cannot be sent, if they cannot. `None` when off, or
    /// on and usable.
    ///
    /// Advisory only, exactly like [`ProjectConfig::status_report_problem`]:
    /// surfaced in the settings UI and logged once per run, deliberately kept
    /// out of any validation the executor runs — a misconfigured notification
    /// may never block the deploy it was meant to report on.
    pub fn problem(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        if self.bot_token.trim().is_empty() {
            return Some("set a Telegram bot token (from @BotFather)".to_string());
        }
        if !self.bot_token.contains(':') {
            return Some(
                "that does not look like a bot token — expected something like 123456789:AAF…"
                    .to_string(),
            );
        }
        let chat = self.chat_id.trim();
        if chat.is_empty() {
            return Some(
                "set a Telegram chat id — group chats have negative ids, e.g. -1001234567890"
                    .to_string(),
            );
        }
        if chat.parse::<i64>().is_err() && !chat.starts_with('@') {
            return Some(format!(
                "{chat} is not a chat id webhookr can send to (a number, negative for groups, or @channelname)"
            ));
        }
        None
    }
}

fn default_github_host() -> String {
    "github.com".to_string()
}

/// A GitHub account credential stored once at the app level and referenced by
/// projects via [`ProjectConfig::github_key_id`], so a single PAT is not pasted
/// into every project. Multiple keys means multiple accounts, and the project
/// form's repo picker aggregates repos from all of them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GithubKey {
    /// Stable id referenced by [`ProjectConfig::github_key_id`].
    pub id: String,
    /// Human-friendly label: a name the user chose, or the account login
    /// auto-filled when the key is tested.
    #[serde(default)]
    pub label: String,
    /// Host as written for a remote, e.g. `github.com` (the default) or a
    /// GitHub Enterprise host. Empty is treated as `github.com`.
    #[serde(default = "default_github_host")]
    pub host: String,
    /// Personal access token. A secret: stored in `config.json` (owner-only) and
    /// never echoed back into the settings form (blank means "keep stored").
    #[serde(default)]
    pub token: String,
}

pub(crate) fn default_infisical_site() -> String {
    "https://app.infisical.com".to_string()
}

fn default_secret_path() -> String {
    "/".to_string()
}

/// An Infisical machine identity (Universal Auth) stored at app level.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InfisicalConnection {
    /// Stable slug referenced by [`InfisicalSource::connection_id`]:
    /// lowercase a-z, 0-9 and '-', 1..=64 characters, unique across
    /// connections.
    pub id: String,
    /// Human-friendly label. Optional.
    #[serde(default)]
    pub label: String,
    /// Root of the Infisical instance. `https://app.infisical.com` for the
    /// cloud; a self-hosted deployment names its own.
    #[serde(default = "default_infisical_site")]
    pub site_url: String,
    /// Universal Auth client id (not a secret).
    pub client_id: String,
    /// Universal Auth client secret. A secret: stored in `config.json`
    /// (owner-only) and never echoed back in any UI or CLI output.
    #[serde(default)]
    pub client_secret: String,
    /// Optional organization slug, sent as `organizationSlug` on login when
    /// non-empty (needed when the identity belongs to a sub-organization).
    #[serde(default)]
    pub organization_slug: String,
}

impl InfisicalConnection {
    /// Sanity checks before a connection can be used.
    pub fn validate(&self) -> Result<()> {
        // The rule is checked on `id` exactly as stored: a space is not in the
        // allowed charset, so surrounding whitespace fails here and never
        // ships a quietly-different key into the store.
        if self.id.is_empty()
            || self.id.len() > 64
            || !self
                .id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            bail!("connection id must be a slug of lowercase letters, digits and '-' (1-64 characters)");
        }
        if self.client_id.trim().is_empty() {
            bail!("client id is required");
        }
        let site = self.site_url.trim();
        if !site.starts_with("http://") && !site.starts_with("https://") {
            bail!("site URL must start with http:// or https://");
        }
        Ok(())
    }
}

/// Where a project imports its secrets from. Default = not configured.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InfisicalSource {
    /// Id of the [`InfisicalConnection`] to authenticate with. Empty: no
    /// Infisical source.
    #[serde(default)]
    pub connection_id: String,
    /// Infisical project id.
    #[serde(default)]
    pub project_id: String,
    /// Environment slug inside that project, e.g. `prod`.
    #[serde(default)]
    pub environment: String,
    /// Folder path the secrets are read from. `/` is the project root.
    #[serde(default = "default_secret_path")]
    pub secret_path: String,
    /// Read every nested folder under [`Self::secret_path`].
    #[serde(default)]
    pub recursive: bool,
    /// Import at the start of every deploy (and rollback), not just on demand.
    #[serde(default)]
    pub sync_on_deploy: bool,
}

impl Default for InfisicalSource {
    fn default() -> Self {
        Self {
            connection_id: String::new(),
            project_id: String::new(),
            environment: String::new(),
            // Written by hand rather than derived: the derived default would
            // set an empty path, which the API reads differently from "/".
            secret_path: default_secret_path(),
            recursive: false,
            sync_on_deploy: false,
        }
    }
}

impl InfisicalSource {
    /// Whether an import source is configured at all.
    pub fn is_configured(&self) -> bool {
        !self.connection_id.trim().is_empty()
    }
}

/// Top-level application configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Bind address for the HTTP server.
    pub listen_addr: String,
    /// Configured projects.
    pub projects: Vec<ProjectConfig>,
    /// Public domain that fronts the webhook listener (e.g. `hooks.example.com`).
    #[serde(default)]
    pub domain: Option<String>,
    /// Browser admin UI settings.
    #[serde(default)]
    pub web: WebConfig,
    /// Telegram deploy notifications.
    #[serde(default)]
    pub telegram: TelegramConfig,
    /// GitHub account credentials shared across projects. Each project
    /// references one by id via [`ProjectConfig::github_key_id`].
    #[serde(default)]
    pub github_keys: Vec<GithubKey>,
    /// Infisical machine identities shared across projects. Each project
    /// references one by id via [`ProjectConfig::infisical`].
    #[serde(default)]
    pub infisical_connections: Vec<InfisicalConnection>,
    /// The Cloudflare zone and tunnel this server is connected to. Named apart
    /// from the `cloudflare` key older versions wrote, which is ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloudflare_tunnel: Option<TunnelConfig>,
    /// Self-hosted image registry, when installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<RegistryConfig>,
}

/// The connected Cloudflare zone and tunnel. Tokens are in [`crate::vault`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TunnelConfig {
    pub account_id: String,
    pub zone_id: String,
    pub zone_name: String,
    pub tunnel_id: String,
    pub tunnel_name: String,
    /// Subdomains served through the tunnel.
    #[serde(default)]
    pub routes: Vec<Route>,
    /// DNS-only records pointing straight at this server.
    #[serde(default)]
    pub direct_records: Vec<DirectRecord>,
}

/// One subdomain served through the tunnel.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Route {
    /// e.g. `app.example.com`.
    pub hostname: String,
    /// Where cloudflared sends it, e.g. `http://localhost:3000`.
    pub service: String,
    /// Project this route belongs to, for display. Empty: none.
    #[serde(default)]
    pub project_id: String,
}

/// One DNS-only A record.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DirectRecord {
    pub hostname: String,
    /// Keep the record on the current public IP.
    #[serde(default)]
    pub dynamic: bool,
}

/// Split an image trigger, `repo` or `repo:tag`, into its parts. The grammar is
/// that of the registry API, so a trigger that could never match is an error
/// instead of a push that silently does nothing.
pub fn parse_image_trigger(raw: &str) -> Result<(&str, Option<&str>)> {
    let (repo, tag) = match raw.rsplit_once(':') {
        Some((repo, tag)) => (repo, Some(tag)),
        None => (raw, None),
    };
    // Runs of lowercase letters and digits, joined by `.`, `_`, `__` or dashes.
    let component = |part: &str| {
        let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
        part.starts_with(alnum)
            && part.ends_with(alnum)
            && part
                .split(alnum)
                .filter(|gap| !gap.is_empty())
                .all(|gap| matches!(gap, "." | "_" | "__") || gap.chars().all(|c| c == '-'))
    };
    if repo.len() > 255 || !repo.split('/').all(component) {
        bail!(
            "image trigger {raw:?} must be an image name such as 'team/app' or 'team/app:main', \
             in lowercase and without the registry address"
        );
    }
    if let Some(tag) = tag {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if tag.len() > 128
            || !tag.starts_with(word)
            || !tag.chars().all(|c| word(c) || c == '.' || c == '-')
        {
            bail!("image trigger {raw:?} has an invalid tag");
        }
    }
    Ok((repo, tag))
}

pub fn validate_registry_port(port: u16) -> Result<()> {
    // Docker reads these as "no port", and projects may need them for a proxy
    // of their own.
    if port == 80 || port == 443 {
        bail!("ports 80 and 443 stay free for your projects; choose another registry port");
    }
    // The registry does not run as root, and shares the host's network.
    if port < 1024 {
        bail!("the registry port must be 1024 or higher");
    }
    Ok(())
}

/// Contact address for the certificate account; empty means none.
pub fn validate_acme_email(email: &str) -> Result<()> {
    let valid = email.is_empty()
        || (!email.starts_with('-')
            && !email.chars().any(|c| c.is_whitespace() || c.is_control())
            && email
                .split_once('@')
                .is_some_and(|(user, host)| !user.is_empty() && host.contains('.')));
    if !valid {
        bail!("{email:?} is not a valid email address");
    }
    Ok(())
}

/// The installed Zot registry.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RegistryConfig {
    pub hostname: String,
    pub port: u16,
    #[serde(default)]
    pub acme_email: String,
    #[serde(default)]
    pub dynamic_dns: bool,
}

impl RegistryConfig {
    /// `host:port`, as used in image names.
    pub fn address(&self) -> String {
        format!("{}:{}", self.hostname, self.port)
    }

    /// Checks that need nothing but the values themselves.
    pub fn validate(&self) -> Result<()> {
        let label = |part: &str| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        };
        if self.hostname.len() > 253
            || self.hostname.split('.').count() < 2
            || !self.hostname.split('.').all(label)
        {
            bail!("{:?} is not a valid hostname", self.hostname);
        }
        validate_registry_port(self.port)?;
        validate_acme_email(&self.acme_email)?;
        Ok(())
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        let port = std::env::var("WEBHOOKR_PORT").unwrap_or_else(|_| "9000".to_string());
        Self {
            listen_addr: format!("0.0.0.0:{port}"),
            projects: Vec::new(),
            domain: None,
            web: WebConfig::default(),
            telegram: TelegramConfig::default(),
            github_keys: Vec::new(),
            infisical_connections: Vec::new(),
            cloudflare_tunnel: None,
            registry: None,
        }
    }
}

impl AppConfig {
    pub fn get(&self, id: &str) -> Option<&ProjectConfig> {
        self.projects.iter().find(|p| p.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut ProjectConfig> {
        self.projects.iter_mut().find(|p| p.id == id)
    }

    /// Insert or replace a project keyed by `id`.
    pub fn upsert(&mut self, p: ProjectConfig) {
        match self.projects.iter_mut().find(|x| x.id == p.id) {
            Some(existing) => *existing = p,
            None => self.projects.push(p),
        }
    }

    pub fn remove(&mut self, id: &str) -> Option<ProjectConfig> {
        match self.projects.iter().position(|x| x.id == id) {
            Some(i) => Some(self.projects.remove(i)),
            None => None,
        }
    }

    /// The github key a project links to, if any.
    pub fn github_key(&self, project: &ProjectConfig) -> Option<&GithubKey> {
        let id = project.github_key_id.trim();
        if id.is_empty() {
            return None;
        }
        self.github_keys.iter().find(|k| k.id == id)
    }

    /// Token for cloning/pulling a project's repository: the linked github key's
    /// token when one is set and non-empty, else the legacy per-project
    /// [`ProjectConfig::git_token`].
    pub fn git_token_for<'a>(&'a self, project: &'a ProjectConfig) -> &'a str {
        if let Some(key) = self.github_key(project) {
            let token = key.token.trim();
            if !token.is_empty() {
                return token;
            }
        }
        project.git_token.trim()
    }

    /// Token for the Statuses API: a dedicated legacy
    /// [`ProjectConfig::status_token`], then the linked github key, then the
    /// legacy [`ProjectConfig::git_token`].
    pub fn status_token_for<'a>(&'a self, project: &'a ProjectConfig) -> &'a str {
        let dedicated = project.status_token.trim();
        if !dedicated.is_empty() {
            return dedicated;
        }
        self.git_token_for(project)
    }

    /// App-level [`ProjectConfig::status_report_problem`]: the same advisory,
    /// but aware of shared github keys so a key-linked project is not wrongly
    /// reported as missing a token.
    pub fn status_report_problem(&self, project: &ProjectConfig) -> Option<String> {
        if !project.status_reports {
            return None;
        }
        if project.repository.trim().is_empty() {
            return Some(
                "set a repository URL, so webhookr knows which repository to report to".to_string(),
            );
        }
        if crate::github::parse_repo(&project.repository).is_none() {
            return Some(format!(
                "{} is not a repository URL webhookr can report to",
                project.repository
            ));
        }
        if self.status_token_for(project).is_empty() {
            return Some(
                "set a github key in Settings, or an access token, that can write commit statuses"
                    .to_string(),
            );
        }
        None
    }

    /// Insert or replace a github key keyed by `id`.
    pub fn upsert_key(&mut self, key: GithubKey) {
        match self.github_keys.iter_mut().find(|k| k.id == key.id) {
            Some(existing) => *existing = key,
            None => self.github_keys.push(key),
        }
    }

    pub fn remove_key(&mut self, id: &str) -> Option<GithubKey> {
        match self.github_keys.iter().position(|k| k.id == id) {
            Some(i) => Some(self.github_keys.remove(i)),
            None => None,
        }
    }

    /// The Infisical connection with this id, if one exists.
    pub fn infisical_connection(&self, id: &str) -> Option<&InfisicalConnection> {
        let id = id.trim();
        self.infisical_connections.iter().find(|c| c.id == id)
    }

    /// Insert or replace an Infisical connection keyed by `id`.
    pub fn upsert_infisical_connection(&mut self, connection: InfisicalConnection) {
        match self
            .infisical_connections
            .iter_mut()
            .find(|c| c.id == connection.id)
        {
            Some(existing) => *existing = connection,
            None => self.infisical_connections.push(connection),
        }
    }

    /// Remove an Infisical connection by id. Callers must refuse while
    /// [`Self::projects_using_infisical`] is non-empty, so no project is left
    /// pointing at a connection that no longer exists.
    pub fn remove_infisical_connection(&mut self, id: &str) -> Option<InfisicalConnection> {
        let id = id.trim();
        match self.infisical_connections.iter().position(|c| c.id == id) {
            Some(i) => Some(self.infisical_connections.remove(i)),
            None => None,
        }
    }

    /// Ids of the projects whose Infisical source names `id`.
    pub fn projects_using_infisical(&self, id: &str) -> Vec<String> {
        let id = id.trim();
        self.projects
            .iter()
            .filter(|p| p.infisical.connection_id.trim() == id)
            .map(|p| p.id.clone())
            .collect()
    }

    /// Why this project's Infisical source cannot import right now, if it
    /// cannot: the source is configured but names a connection that does not
    /// exist.
    ///
    /// Advisory only, like [`Self::status_report_problem`]: surfaced in the
    /// UI and by the CLI, deliberately kept out of [`ProjectConfig::validate`]
    /// so removing a connection can never block the deploys it fed — those
    /// keep running on their last imported values.
    pub fn infisical_problem(&self, project: &ProjectConfig) -> Option<String> {
        if !project.infisical.is_configured() {
            return None;
        }
        if self
            .infisical_connection(&project.infisical.connection_id)
            .is_some()
        {
            return None;
        }
        Some(format!(
            "the Infisical connection '{}' does not exist — pick another connection or clear the source",
            project.infisical.connection_id
        ))
    }
}

/// Load config from disk, returning defaults when the file doesn't exist yet.
pub fn load_config() -> Result<AppConfig> {
    let path = config_path();
    if !path.exists() {
        return Ok(AppConfig::default());
    }
    let text = fs::read_to_string(&path)
        .with_context(|| format!("failed to read config at {}", path.display()))?;
    let cfg: AppConfig = serde_json::from_str(&text)
        .with_context(|| format!("failed to parse config at {}", path.display()))?;
    Ok(cfg)
}

/// Write `text` to `path` atomically: fill a temp file in the same directory,
/// fsync it, then rename over the target. A concurrent reader therefore sees
/// either the old file or the new one, never a truncated one.
///
/// When `owner_only`, the mode is set on the temp file *before* the rename so
/// the contents are never briefly world-readable.
pub(crate) fn write_atomic(path: &Path, text: &str, owner_only: bool) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;

    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".to_string());
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));

    let write = |tmp: &Path| -> Result<()> {
        let mut file =
            fs::File::create(tmp).with_context(|| format!("failed to create {}", tmp.display()))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("failed to flush {}", tmp.display()))?;
        Ok(())
    };

    if let Err(error) = write(&tmp).and_then(|()| {
        if owner_only {
            set_owner_only(&tmp)?;
        }
        fs::rename(&tmp, path).with_context(|| format!("failed to replace {}", path.display()))
    }) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

/// Write a whole config. Only for tests, which start from one: anything else would
/// overwrite what another process saved meanwhile, so use [`update_config`].
#[cfg(test)]
pub fn save_config(cfg: &AppConfig) -> Result<()> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _file = lock_across_processes(&config_path());
    save_config_inner(cfg)
}

/// Persist config **without** taking [`CONFIG_LOCK`].
///
/// `std::sync::Mutex` is not reentrant, so every caller that already holds the
/// lock (i.e. [`update_config`]) must come through here instead of
/// [`save_config`], or it deadlocks immediately.
fn save_config_inner(cfg: &AppConfig) -> Result<()> {
    let text = serde_json::to_string_pretty(cfg)?;
    // Owner-only: this file stores every project's webhook secret in plaintext.
    write_atomic(&config_path(), &text, true)
}

/// Load, mutate and persist the config while holding [`CONFIG_LOCK`], so two
/// concurrent callers cannot interleave a read-modify-write and lose an edit.
///
/// If `f` returns `Err`, nothing is written — validation failures roll back for
/// free. `f` is synchronous by design: never hold this guard across an `.await`.
pub fn update_config<T>(f: impl FnOnce(&mut AppConfig) -> Result<T>) -> Result<T> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _file = lock_across_processes(&config_path());
    let mut cfg = load_config()?;
    let out = f(&mut cfg)?;
    save_config_inner(&cfg)?;
    Ok(out)
}

#[cfg(unix)]
fn set_owner_only(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to secure credentials at {}", path.display()))
}

#[cfg(not(unix))]
fn set_owner_only(_path: &Path) -> Result<()> {
    Ok(())
}

/// Ensure the state/log directories exist.
pub fn ensure_dirs() -> Result<()> {
    fs::create_dir_all(log_dir()).with_context(|| "failed to create log dir")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        deploy_command_preview, AppConfig, BranchTarget, DatabaseConfig, InfisicalSource,
        ProjectConfig,
    };
    use std::path::PathBuf;

    #[test]
    fn old_config_deserializes_with_deployment_defaults() {
        let json = r#"{
            "listen_addr": "0.0.0.0:9000",
            "projects": [{
                "id": "site",
                "name": "Site",
                "path": "/srv/site",
                "branch": "main",
                "command": "./deploy.sh",
                "secret": "secret",
                "verify_mode": "github"
            }]
        }"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        let project = &config.projects[0];
        assert_eq!(project.deploy_preset, "custom");
        assert_eq!(project.compose_file, "compose.yaml");
        assert!(project.repository.is_empty());
        // An upgrade must not start making outbound calls to github.com.
        assert!(!project.status_reports);
        assert!(project.status_token.is_empty());
        assert!(project.status_context.is_empty());
        assert!(config.domain.is_none());
        // A config written before the web UI existed must not switch it on.
        assert!(!config.web.enabled);
        assert_eq!(config.web.listen_addr, "127.0.0.1:9001");
        // Nor must an upgrade start posting to Telegram.
        assert!(!config.telegram.enabled);
        assert!(config.telegram.bot_token.is_empty());
        assert!(config.telegram.chat_id.is_empty());
    }

    #[test]
    fn telegram_notifications_parse_partially_and_default_off() {
        assert!(!AppConfig::default().telegram.enabled);
        assert_eq!(super::TelegramConfig::default(), Default::default());

        let partial: AppConfig = serde_json::from_str(
            r#"{"listen_addr":"0.0.0.0:9000","projects":[],"telegram":{"enabled":true,"chat_id":"-100123"}}"#,
        )
        .unwrap();
        assert!(partial.telegram.enabled);
        assert_eq!(partial.telegram.chat_id, "-100123");
        assert!(partial.telegram.bot_token.is_empty());
    }

    #[test]
    fn telegram_problems_are_advisory_never_blocking() {
        let telegram = |enabled, token: &str, chat: &str| super::TelegramConfig {
            enabled,
            bot_token: token.into(),
            chat_id: chat.into(),
        };

        // Off: nothing to complain about, however broken the fields are.
        assert_eq!(telegram(false, "", "").problem(), None);
        assert_eq!(telegram(false, "nonsense", "nonsense").problem(), None);

        // On: every unusable combination says why.
        assert!(telegram(true, "", "").problem().is_some());
        assert!(telegram(true, "no-colon-in-it", "").problem().is_some());
        assert!(telegram(true, "123:AAF…", "").problem().is_some());
        assert!(telegram(true, "123:AAF…", "abc").problem().is_some());

        // On and usable, both chat shapes.
        assert_eq!(telegram(true, "123:AAF…", "-1001234567890").problem(), None);
        assert_eq!(telegram(true, "123:AAF…", "@mychannel").problem(), None);
    }

    #[test]
    fn web_ui_is_off_by_default() {
        assert!(!AppConfig::default().web.enabled);
        assert!(!super::WebConfig::default().enabled);
        // A hand-edited partial block still loads, and still binds loopback.
        let partial: AppConfig = serde_json::from_str(
            r#"{"listen_addr":"0.0.0.0:9000","projects":[],"web":{"enabled":true}}"#,
        )
        .unwrap();
        assert!(partial.web.enabled);
        assert_eq!(partial.web.listen_addr, "127.0.0.1:9001");
    }

    #[test]
    fn web_port_may_not_collide_with_the_webhook_port() {
        let collides = super::WebConfig {
            listen_addr: "127.0.0.1:9000".into(),
            ..Default::default()
        };
        assert!(collides.validate("0.0.0.0:9000").is_err());
        assert!(super::WebConfig::default().validate("0.0.0.0:9000").is_ok());
    }

    #[test]
    fn trigger_events_accept_push_and_merge_and_reject_unknown() {
        let mut project = ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );

        // Empty is the default — every non-ping delivery deploys.
        assert!(project.validate().is_ok());

        project.trigger_events = vec!["push".into(), "merge".into()];
        assert!(project.validate().is_ok());

        project.trigger_events = vec!["push", "merge", " pull "]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(
            project.validate().is_err(),
            "a typo silently matches nothing"
        );
    }

    #[test]
    fn merge_sources_accept_branch_names_and_reject_junk() {
        let mut project = ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );

        // Empty is the default — any merge on the target branch triggers.
        assert!(project.validate().is_ok());

        // A refs/heads/ dressing is tolerated; so is surrounding whitespace.
        project.merge_sources = vec!["develop".into(), "refs/heads/staging".into()];
        assert!(project.validate().is_ok());

        // A name that is blank once dressed down is a stray comma, not a branch.
        project.merge_sources = vec!["refs/heads/".into()];
        assert!(project.validate().is_err());

        // Like `branch`, the name must not read as a git flag.
        project.merge_sources = vec!["--upload-pack=x".into()];
        assert!(project.validate().is_err());
    }

    fn with_sandbox() -> ProjectConfig {
        let mut p = ProjectConfig::new(
            "app".into(),
            "App".into(),
            "/tmp".into(),
            "develop".into(),
            "make deploy".into(),
            "secret".into(),
            "github".into(),
        );
        let mut sandbox = BranchTarget::new("sandbox".into());
        sandbox.deploy_preset = "compose_build".into();
        sandbox.compose_file = "docker-compose.sandbox.yml".into();
        sandbox.env_file = ".env.sandbox".into();
        p.branches.push(sandbox);
        p
    }

    #[test]
    fn branch_targets_resolve_to_effective_configs() {
        let p = with_sandbox();
        p.validate().unwrap();

        let primary = p.target("refs/heads/develop").unwrap();
        assert_eq!(primary.command, "make deploy");
        assert!(primary.compose_project.is_empty());
        assert!(primary.branches.is_empty());

        let sandbox = p.target("sandbox").unwrap();
        assert_eq!(sandbox.id, "app");
        assert_eq!(sandbox.branch, "sandbox");
        assert_eq!(sandbox.deploy_preset, "compose_build");
        assert_eq!(sandbox.env_file, ".env.sandbox");
        assert_eq!(sandbox.compose_project, "app-sandbox");
        assert_eq!(sandbox.effective_status_context(), "webhookr/app/sandbox");
        assert!(deploy_command_preview(&sandbox).contains(
            "docker compose -p app-sandbox -f docker-compose.sandbox.yml --env-file .env.sandbox"
        ));

        assert!(p.target("main").is_none());
        assert_eq!(p.branch_names(), vec!["develop", "sandbox"]);
        assert_eq!(p.targets().len(), 2);
    }

    #[test]
    fn branch_targets_are_validated() {
        let mut p = with_sandbox();
        p.branches.push(BranchTarget::new("sandbox".into()));
        assert!(p.validate().is_err(), "duplicate branch");

        let mut p = with_sandbox();
        p.branches.push(BranchTarget::new("develop".into()));
        assert!(p.validate().is_err(), "primary branch repeated");

        let mut p = with_sandbox();
        p.branches[0].branch = "--upload-pack=x".into();
        assert!(p.validate().is_err(), "flag-shaped branch");

        let mut p = with_sandbox();
        p.branches[0].env_file = "../secrets.env".into();
        assert!(p.validate().is_err(), "env file escapes the project");

        let mut p = with_sandbox();
        p.branches[0].deploy_preset = "custom".into();
        assert!(p.validate().is_err(), "custom target without a command");

        let mut p = with_sandbox();
        p.compose_project = "app-sandbox".into();
        assert!(p.validate().is_err(), "both stacks under one compose project");

        let mut p = with_sandbox();
        p.branches[0].compose_project = "Bad Name".into();
        assert!(p.validate().is_err(), "invalid compose project name");
    }

    #[test]
    fn configs_without_branch_targets_still_load() {
        let p: ProjectConfig = serde_json::from_str(
            r#"{"id":"site","name":"Site","path":"/tmp","branch":"main",
                "command":"true","secret":"s","verify_mode":"github"}"#,
        )
        .unwrap();
        assert!(p.branches.is_empty());
        assert!(p.env_file.is_empty());
        assert_eq!(p.targets().len(), 1);
    }

    #[test]
    fn configs_without_infisical_fields_still_load() {
        // A config written before Infisical existed must load unchanged and
        // import nothing.
        let config: AppConfig = serde_json::from_str(
            r#"{"listen_addr":"0.0.0.0:9000","projects":[{"id":"site","name":"Site",
                "path":"/tmp","branch":"main","command":"true","secret":"s",
                "verify_mode":"github"}]}"#,
        )
        .unwrap();
        assert!(config.infisical_connections.is_empty());
        let source = &config.projects[0].infisical;
        assert!(!source.is_configured());
        assert_eq!(source.secret_path, "/");
        assert!(!source.sync_on_deploy);
        assert_eq!(config.infisical_problem(&config.projects[0]), None);

        // A partially-written source block loads with the path default too.
        let partial: AppConfig = serde_json::from_str(
            r#"{"listen_addr":"0.0.0.0:9000","projects":[],
                "infisical_connections":[{"id":"ci","client_id":"cid"}]}"#,
        )
        .unwrap();
        assert_eq!(
            partial.infisical_connections[0].site_url,
            "https://app.infisical.com"
        );
        assert!(partial.infisical_connections[0].client_secret.is_empty());
    }

    #[test]
    fn infisical_source_and_connection_validate() {
        use super::{InfisicalConnection, InfisicalSource};

        let ok = InfisicalConnection {
            id: "prod-ci".into(),
            label: String::new(),
            site_url: "https://app.infisical.com".into(),
            client_id: "client".into(),
            client_secret: "secret".into(),
            organization_slug: String::new(),
        };
        ok.validate().unwrap();

        let mut bad = ok.clone();
        bad.id = "UPPER".into();
        assert!(bad.validate().is_err());

        let mut bad = ok.clone();
        bad.id = "a".repeat(65);
        assert!(bad.validate().is_err());

        let mut bad = ok.clone();
        bad.client_id = "  ".into();
        assert!(bad.validate().is_err());

        let mut bad = ok.clone();
        bad.site_url = "app.infisical.com".into();
        assert!(bad.validate().is_err());

        // http:// is legal (a self-hosted deployment on the LAN).
        let mut plain = ok.clone();
        plain.site_url = "http://infisical.lan".into();
        plain.validate().unwrap();

        // Not configured: nothing to validate, and no problem is reported.
        assert!(!InfisicalSource::default().is_configured());
    }

    #[test]
    fn infisical_connections_upsert_remove_and_report_usage() {
        use super::InfisicalConnection;

        let connection = |id: &str| InfisicalConnection {
            id: id.into(),
            label: String::new(),
            site_url: "https://app.infisical.com".into(),
            client_id: "cid".into(),
            client_secret: "secret".into(),
            organization_slug: String::new(),
        };

        let mut app = AppConfig::default();
        let project = ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );
        app.projects.push(project.clone());

        app.upsert_infisical_connection(connection("ci"));
        app.upsert_infisical_connection(connection("ci")); // upsert, not duplicate
        assert_eq!(app.infisical_connections.len(), 1);
        assert!(app.infisical_connection("ci").is_some());
        assert!(app.infisical_connection(" missing ").is_none());

        // A configured source with a missing connection is the one reported
        // problem; without a source there is none.
        assert_eq!(app.infisical_problem(&project), None);
        let configured = {
            let stored = app.get_mut("site").unwrap();
            stored.infisical.connection_id = "ci".into();
            stored.infisical.project_id = "ip".into();
            stored.infisical.environment = "prod".into();
            stored.clone()
        };
        assert_eq!(app.infisical_problem(&configured), None);
        assert_eq!(app.projects_using_infisical("ci"), vec!["site".to_string()]);
        let dangling = {
            let stored = app.get_mut("site").unwrap();
            stored.infisical.connection_id = "gone".into();
            stored.clone()
        };
        assert!(app.infisical_problem(&dangling).is_some());
        // Repointing the project moved it to the new connection id.
        assert!(app.projects_using_infisical("ci").is_empty());
        assert_eq!(
            app.projects_using_infisical("gone"),
            vec!["site".to_string()]
        );

        // Removal returns the connection; an unknown id answers none.
        assert_eq!(
            app.remove_infisical_connection("ci").map(|c| c.id),
            Some("ci".to_string())
        );
        assert!(app.remove_infisical_connection("ci").is_none());
    }

    #[test]
    fn clone_target_may_not_exist_yet() {
        let project = ProjectConfig {
            id: "site".into(),
            name: "Site".into(),
            path: "/tmp/webhookr-does-not-exist".into(),
            branch: "main".into(),
            command: String::new(),
            secret: "secret".into(),
            verify_mode: "github".into(),
            repository: "https://github.com/example/site.git".into(),
            git_token: String::new(),
            github_key_id: String::new(),
            deploy_preset: "compose_up".into(),
            compose_file: "deploy/compose.yaml".into(),
            compose_profiles: vec!["web".into()],
            status_reports: false,
            status_token: String::new(),
            status_context: String::new(),
            trigger_events: Vec::new(),
            merge_sources: Vec::new(),
            database: DatabaseConfig::default(),
            env_file: String::new(),
            compose_project: String::new(),
            branches: Vec::new(),
            infisical: InfisicalSource::default(),
            working_dir: String::new(),
            image_triggers: Vec::new(),
        };
        project.validate().unwrap();
    }

    #[test]
    fn git_arguments_cannot_be_read_as_flags() {
        let base = || {
            let mut p = ProjectConfig::new(
                "site".into(),
                "Site".into(),
                "/tmp".into(),
                "main".into(),
                "true".into(),
                "secret".into(),
                "github".into(),
            );
            p.repository = "https://example.com/site.git".into();
            p
        };

        let mut leading_dash_branch = base();
        leading_dash_branch.branch = "--upload-pack=touch /tmp/x".into();
        assert!(leading_dash_branch.validate().is_err());

        // An empty branch stays valid on purpose: rejecting it would break
        // existing custom-command projects that never pull.
        let mut empty_branch = base();
        empty_branch.branch = String::new();
        assert!(empty_branch.validate().is_ok());

        let mut leading_dash_repo = base();
        leading_dash_repo.repository = "--upload-pack=touch /tmp/x".into();
        assert!(leading_dash_repo.validate().is_err());

        assert!(base().validate().is_ok());
    }

    #[test]
    fn status_reporting_never_blocks_a_deploy() {
        let mut project = ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );
        project.status_reports = true;

        // Reporting is switched on but has nothing to report to. The executor
        // calls `validate` before every run, so this MUST still pass: a broken
        // report may never break the deploy.
        project.validate().unwrap();
        assert!(project.status_report_problem().is_some());

        project.repository = "/srv/local-mirror.git".into();
        project.validate().unwrap();
        assert!(
            project.status_report_problem().is_some(),
            "a filesystem remote has nowhere to report to"
        );

        project.repository = "https://github.com/me/site.git".into();
        project.validate().unwrap();
        assert!(project.status_report_problem().is_some(), "still no token");

        project.git_token = "ghp_repo".into();
        project.validate().unwrap();
        assert_eq!(project.status_report_problem(), None);

        // Switched off, nothing to complain about even with a broken remote.
        project.status_reports = false;
        project.repository = "nonsense".into();
        assert_eq!(project.status_report_problem(), None);
    }

    #[test]
    fn status_token_and_context_fall_back() {
        let mut project = ProjectConfig::new(
            "my-site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );
        // Per-project by default, so two projects on one repo do not collide.
        assert_eq!(project.effective_status_context(), "webhookr/my-site");
        assert_eq!(project.effective_status_token(), "");

        project.git_token = "ghp_clone".into();
        assert_eq!(
            project.effective_status_token(),
            "ghp_clone",
            "one PAT should cover both"
        );

        project.status_token = "ghp_statuses".into();
        assert_eq!(project.effective_status_token(), "ghp_statuses");

        project.status_context = "  deploy/production  ".into();
        assert_eq!(project.effective_status_context(), "deploy/production");
    }

    #[test]
    fn status_context_must_be_a_short_single_line() {
        let mut project = ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );
        project.status_context = "deploy\nproduction".into();
        assert!(project.validate().is_err());

        project.status_context = "x".repeat(101);
        assert!(project.validate().is_err());

        project.status_context = "deploy/production".into();
        project.validate().unwrap();
    }

    #[test]
    fn details_links_are_only_built_for_a_reachable_admin_ui() {
        let mut config = AppConfig::default();
        // Admin UI off: nothing to link to.
        assert_eq!(super::admin_base_url(&config), None);

        // On, but bound to loopback with no public hostname. A 127.0.0.1 link
        // would be dead for everyone who clicked it.
        config.web.enabled = true;
        assert_eq!(super::admin_base_url(&config), None);

        config.web.hostname = Some("deploy.example.com".into());
        assert_eq!(
            super::admin_base_url(&config).as_deref(),
            Some("https://deploy.example.com")
        );

        // The admin hostname wins over the webhook domain.
        config.domain = Some("hooks.example.com".into());
        assert_eq!(
            super::admin_base_url(&config).as_deref(),
            Some("https://deploy.example.com")
        );

        // Without an admin hostname the domain is the fallback.
        config.web.hostname = None;
        assert_eq!(
            super::admin_base_url(&config).as_deref(),
            Some("https://hooks.example.com")
        );

        // A blank hostname counts as unset; an explicit http:// is respected.
        config.web.hostname = Some("  ".into());
        config.domain = Some("http://lan.example.com".into());
        assert_eq!(
            super::admin_base_url(&config).as_deref(),
            Some("http://lan.example.com")
        );

        // Disabling the admin UI removes the link whatever the domain is.
        config.web.enabled = false;
        assert_eq!(super::admin_base_url(&config), None);
    }

    #[test]
    fn webhook_url_prefers_domain_then_admin_hostname_then_listen_addr() {
        let mut config = AppConfig {
            listen_addr: "0.0.0.0:9000".into(),
            ..AppConfig::default()
        };
        assert_eq!(
            super::webhook_url(&config, "site"),
            "http://0.0.0.0:9000/hooks/site"
        );

        config.web.enabled = true;
        assert_eq!(
            super::webhook_url(&config, "site"),
            format!("http://{}/webhook/site", config.web.listen_addr)
        );

        config.web.hostname = Some("deploy.example.com/".into());
        assert_eq!(
            super::webhook_url(&config, "site"),
            "https://deploy.example.com/webhook/site"
        );

        config.domain = Some("hooks.example.com".into());
        assert_eq!(
            super::webhook_url(&config, "site"),
            "https://hooks.example.com/hooks/site"
        );

        config.domain = Some("http://hooks.example.com/".into());
        assert_eq!(
            super::webhook_url(&config, "site"),
            "http://hooks.example.com/hooks/site"
        );

        // A blank domain is no domain.
        config.domain = Some("   ".into());
        assert_eq!(
            super::webhook_url(&config, "site"),
            "https://deploy.example.com/webhook/site"
        );
    }

    #[test]
    fn domain_base_url_adds_scheme_and_trims() {
        use super::domain_base_url;
        assert_eq!(domain_base_url(""), None);
        assert_eq!(domain_base_url("  / "), None);
        assert_eq!(
            domain_base_url(" hooks.example.com/ ").as_deref(),
            Some("https://hooks.example.com")
        );
        assert_eq!(
            domain_base_url("http://a.test").as_deref(),
            Some("http://a.test")
        );
        assert_eq!(
            domain_base_url("https://a.test//").as_deref(),
            Some("https://a.test")
        );
    }

    #[test]
    fn validate_domain_normalizes_and_rejects_bad_input() {
        use super::validate_domain;
        assert_eq!(validate_domain("   ").unwrap(), None);
        assert_eq!(validate_domain("/").unwrap(), None);
        assert_eq!(
            validate_domain("https://Hooks.Example.com/")
                .unwrap()
                .as_deref(),
            Some("hooks.example.com")
        );
        assert_eq!(
            validate_domain("  hooks.example.com:8443 ")
                .unwrap()
                .as_deref(),
            Some("hooks.example.com:8443")
        );
        assert_eq!(
            validate_domain("HTTP://LAN.example.com")
                .unwrap()
                .as_deref(),
            Some("http://lan.example.com")
        );

        for bad in [
            "ftp://example.com",
            "javascript://x",
            "http://",
            "https:///",
            "-example.com",
            "https://-example.com",
            "example.com/path",
            "https://example.com/path",
            "example.com?x=1",
            "example.com#frag",
            "exa mple.com",
            "example.com\n.evil",
            "exam\u{7}ple.com",
        ] {
            assert!(validate_domain(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn port_helpers_replace_or_accept_addresses() {
        use super::{parse_port_or_addr, replace_addr_port};
        assert_eq!(replace_addr_port("0.0.0.0:9000", 8080), "0.0.0.0:8080");
        assert_eq!(replace_addr_port("localhost", 8080), "localhost:8080");

        assert_eq!(
            parse_port_or_addr(" 9100 ", "127.0.0.1:9001").unwrap(),
            "127.0.0.1:9100"
        );
        assert_eq!(
            parse_port_or_addr("0.0.0.0:9200", "127.0.0.1:9001").unwrap(),
            "0.0.0.0:9200"
        );
        for bad in [
            "",
            "   ",
            "0",
            "65536",
            "99999999999",
            "host",
            "host:0",
            "host:abc",
            ":9000",
            "ho st:9000",
            "host:70000",
        ] {
            assert!(
                parse_port_or_addr(bad, "127.0.0.1:9001").is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn working_dir_resolves_validates_and_is_inherited_by_branch_targets() {
        let mut project = ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );
        assert!(project.working_dir.is_empty());
        assert_eq!(project.effective_working_dir(), PathBuf::from("/tmp"));

        project.working_dir = "  deploy/app ".into();
        assert_eq!(
            project.effective_working_dir(),
            PathBuf::from("/tmp/deploy/app")
        );
        project.working_dir = "/srv/elsewhere".into();
        assert_eq!(
            project.effective_working_dir(),
            PathBuf::from("/srv/elsewhere")
        );

        project.working_dir = "bad\ndir".into();
        assert!(project.validate().is_err());
        project.working_dir = "ok".into();
        project.validate().unwrap();

        // Branch targets carry their own working dir; the primary keeps the
        // project's.
        let mut extra = BranchTarget::new("sandbox".into());
        assert!(extra.working_dir.is_empty());
        extra.working_dir = "sandbox".into();
        extra.command = "true".into();
        project.branches.push(extra);
        assert_eq!(project.target("main").unwrap().working_dir, "ok");
        let sandbox = project.target("sandbox").unwrap();
        assert_eq!(sandbox.working_dir, "sandbox");
        assert_eq!(
            sandbox.effective_working_dir(),
            PathBuf::from("/tmp/sandbox")
        );
        project.validate().unwrap();

        project.branches[0].working_dir = "bad\tdir".into();
        assert!(project.validate().is_err());
    }

    #[test]
    fn old_config_has_no_domain_or_working_dir() {
        let json = r#"{
            "listen_addr": "0.0.0.0:9000",
            "projects": [{
                "id": "site", "name": "Site", "path": "/srv/site", "branch": "main",
                "command": "./deploy.sh", "secret": "s", "verify_mode": "github",
                "branches": [{ "branch": "sandbox" }]
            }]
        }"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.domain, None);
        assert!(config.projects[0].working_dir.is_empty());
        assert!(config.projects[0].branches[0].working_dir.is_empty());
        assert_eq!(
            config.projects[0].effective_working_dir(),
            PathBuf::from("/srv/site")
        );
    }

    #[test]
    fn image_triggers_follow_the_registry_grammar() {
        use super::parse_image_trigger;
        assert_eq!(parse_image_trigger("app").unwrap(), ("app", None));
        assert_eq!(
            parse_image_trigger("team/my-app.web:v1.2_rc-1").unwrap(),
            ("team/my-app.web", Some("v1.2_rc-1"))
        );
        parse_image_trigger("a--b/c__d").unwrap();
        for bad in [
            "",
            ":main",
            "app:",
            "App",
            "/app",
            "app/",
            "a..b",
            "a._b",
            "app:.x",
            "app:a b",
            "registry.example.com:5443/app",
            "registry.example.com:5443/app:main",
        ] {
            assert!(parse_image_trigger(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn registry_settings_are_validated() {
        let registry = |hostname: &str, port, email: &str| super::RegistryConfig {
            hostname: hostname.into(),
            port,
            acme_email: email.into(),
            dynamic_dns: false,
        };
        registry("r.example.com", 5443, "").validate().unwrap();
        registry("r.example.com", 5443, "ops@example.com")
            .validate()
            .unwrap();
        for bad in [
            registry("", 5443, ""),
            registry("localhost", 5443, ""),
            registry("-r.example.com", 5443, ""),
            registry("r.example.com/x", 5443, ""),
            registry("r.example.com", 443, ""),
            registry("r.example.com", 80, ""),
            registry("r.example.com", 0, ""),
            registry("r.example.com", 5443, "ops"),
            registry("r.example.com", 5443, "--server@example.com"),
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn compose_file_cannot_escape_checkout() {
        let mut project = ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            String::new(),
            "secret".into(),
            "github".into(),
        );
        project.deploy_preset = "compose_up".into();
        project.compose_file = "../compose.yaml".into();
        assert!(project.validate().is_err());
    }

    #[test]
    fn shared_github_key_supplies_tokens_with_legacy_fallback() {
        use super::{AppConfig, GithubKey};

        let mut app = AppConfig::default();
        let mut project = ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );
        project.repository = "https://github.com/me/site.git".into();
        project.status_reports = true;

        // No key linked: legacy per-project token is the source.
        project.git_token = "ghp_legacy".into();
        assert_eq!(app.git_token_for(&project), "ghp_legacy");
        assert_eq!(app.status_token_for(&project), "ghp_legacy");
        assert!(app.status_report_problem(&project).is_none());

        // A dedicated status token wins over the git token.
        project.status_token = "ghp_status".into();
        assert_eq!(app.status_token_for(&project), "ghp_status");
        assert_eq!(app.git_token_for(&project), "ghp_legacy");

        // Linking a key overrides the legacy git token, but a dedicated status
        // token still wins for statuses.
        app.github_keys.push(GithubKey {
            id: "key-1".into(),
            label: "personal".into(),
            host: "github.com".into(),
            token: "ghp_key".into(),
        });
        project.github_key_id = "key-1".into();
        assert_eq!(app.git_token_for(&project), "ghp_key");
        assert_eq!(app.status_token_for(&project), "ghp_status");

        // With no legacy token and no dedicated status token, the key covers both.
        project.git_token = String::new();
        project.status_token = String::new();
        assert_eq!(app.git_token_for(&project), "ghp_key");
        assert_eq!(app.status_token_for(&project), "ghp_key");
        assert!(app.status_report_problem(&project).is_none());

        // An empty key id (a public-repo project) falls back to the empty legacy
        // token — no credentials, which is correct for a public repo.
        project.github_key_id = String::new();
        assert_eq!(app.git_token_for(&project), "");
    }

    #[test]
    fn legacy_config_with_removed_cloudflare_block_still_loads() {
        let json = r#"{
            "listen_addr": "0.0.0.0:9000",
            "projects": [],
            "cloudflare": {
                "hostname": "old.example.com",
                "account_id": "acc",
                "zone_id": "zone",
                "tunnel_id": "tun",
                "tunnel_name": "webhookr"
            }
        }"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.listen_addr, "0.0.0.0:9000");
        assert!(config.domain.is_none());
    }
}
