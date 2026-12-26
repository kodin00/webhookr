//! How to deploy a project from CI: a GitHub Actions workflow, the equivalent
//! request by hand, and which pushed images deploy it on their own.
//!
//! There are two ways for a build to end in a deploy, and a workflow must use
//! exactly one. Either it calls the project's endpoint, or the registry reports
//! the pushed image and `image_triggers` matches it. With both, every push
//! would deploy twice, so the generated file leaves the call out whenever a
//! trigger already covers the image it pushes.

use anyhow::{bail, Result};
use axum::{
    extract::{Path, Query},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    Form,
};
use maud::{html, Markup};
use serde::Deserialize;

use super::projects::load_project;
use crate::config::{self, AppConfig, ProjectConfig, RegistryConfig};
use crate::web::views;
use crate::web::WebError;

// Current major of each action the workflow uses. Checked against the
// published tags on 2026-12-26.
const CHECKOUT: &str = "actions/checkout@v7";
const SETUP_QEMU: &str = "docker/setup-qemu-action@v4";
const SETUP_BUILDX: &str = "docker/setup-buildx-action@v4";
const LOGIN: &str = "docker/login-action@v4";
const BUILD_PUSH: &str = "docker/build-push-action@v7";

/// One branch of a project, and everything its workflow depends on.
struct Workflow<'a> {
    project: &'a ProjectConfig,
    /// Empty when the project follows no particular branch.
    branch: &'a str,
    primary: bool,
    url: String,
    registry: Option<&'a RegistryConfig>,
    /// Docker platform of this server. GitHub's runners are amd64, and an
    /// image built for the wrong one only fails once it is deployed.
    platform: &'static str,
}

impl<'a> Workflow<'a> {
    fn new(cfg: &'a AppConfig, project: &'a ProjectConfig, branch: &'a str) -> Self {
        Self {
            project,
            branch,
            primary: branch.is_empty() || project.is_primary_branch(branch),
            url: config::webhook_url(cfg, &project.id),
            registry: cfg.registry.as_ref(),
            platform: match std::env::consts::ARCH {
                "aarch64" => "linux/arm64",
                _ => "linux/amd64",
            },
        }
    }

    /// Repository and tag to push. A configured trigger names them; otherwise
    /// they come from the project and branch.
    fn image(&self) -> (String, String) {
        let trigger = self.project.image_triggers.first().map(|t| split_tag(t));
        let repo = match trigger {
            Some((repo, _)) => repo.to_string(),
            None => image_part(&self.project.id, "app"),
        };
        let tag = if self.primary {
            trigger
                .and_then(|(_, tag)| tag)
                .unwrap_or("latest")
                .to_string()
        } else {
            image_part(self.branch, "branch")
        };
        (repo, tag)
    }

    /// The trigger that deploys this project when the workflow's image arrives.
    fn matching_trigger(&self) -> Option<&str> {
        self.registry?;
        let (repo, tag) = self.image();
        self.project
            .image_triggers
            .iter()
            .map(String::as_str)
            .find(|trigger| match split_tag(trigger) {
                (name, None) => name == repo,
                (name, Some(wanted)) => name == repo && wanted == tag,
            })
    }

    /// Whether the push itself deploys. Only the primary branch: a push event
    /// names an image, not a branch, so the others still need the call.
    fn deploys_on_push(&self) -> bool {
        self.primary && self.matching_trigger().is_some()
    }

    fn file_name(&self) -> String {
        if self.primary {
            ".github/workflows/deploy.yml".to_string()
        } else {
            format!(
                ".github/workflows/deploy-{}.yml",
                image_part(self.branch, "branch")
            )
        }
    }

    /// Names of the repository secrets the workflow reads.
    fn secrets(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.registry.is_some() {
            names.extend(["REGISTRY_USERNAME", "REGISTRY_PASSWORD"]);
        }
        if !self.deploys_on_push() {
            names.push("WEBHOOKR_SECRET");
        }
        names
    }

    fn yaml(&self) -> String {
        let mut out = format!(
            "name: {}\n\non:\n  push:\n",
            quote(&format!("Deploy {}", self.project.name))
        );
        if !self.branch.is_empty() {
            out.push_str(&format!(
                "    branches:\n      - {}\n",
                quote(&branch_filter(self.branch))
            ));
        }
        out.push_str("\npermissions:\n  contents: read\n\n");
        out.push_str("# A newer push replaces a build that is still going.\nconcurrency:\n");
        out.push_str(&format!(
            "  group: {}\n  cancel-in-progress: true\n",
            quote(&format!("deploy-{}-{}", self.project.id, self.branch)),
        ));
        out.push_str("\njobs:\n  deploy:\n    runs-on: ubuntu-latest\n    steps:\n");
        out.push_str(&format!(
            "      - name: Check out\n        uses: {CHECKOUT}\n"
        ));

        let (repo, tag) = self.image();
        if let Some(registry) = self.registry {
            let address = registry.address();
            self.push_builder_setup(&mut out);
            out.push_str(&format!(
                "\n      - name: Sign in to the registry\n        uses: {LOGIN}\n        with:\n          \
                 registry: {}\n          username: ${{{{ secrets.REGISTRY_USERNAME }}}}\n          \
                 password: ${{{{ secrets.REGISTRY_PASSWORD }}}}\n",
                quote(&address)
            ));
            out.push_str(&format!(
                "\n      - name: Build and push\n        uses: {BUILD_PUSH}\n        with:\n          \
                 context: .\n          platforms: {}\n          push: true\n          tags: |\n            \
                 {address}/{repo}:{tag}\n            {address}/{repo}:${{{{ github.sha }}}}\n",
                self.platform
            ));
            if self.deploys_on_push() {
                out.push_str(
                    "\n      # No deploy step: webhookr deploys when this image arrives.\n",
                );
            }
        } else if self.project.uses_compose() {
            // Nowhere to push to, so this only proves the image builds before
            // the server is asked to build it.
            self.push_builder_setup(&mut out);
            out.push_str(&format!(
                "\n      - name: Check that the image builds\n        uses: {BUILD_PUSH}\n        with:\n          \
                 context: .\n          platforms: {}\n          push: false\n",
                self.platform
            ));
        } else {
            out.push_str("\n      # Build or test here. A step that fails stops the deploy.\n");
        }

        if !self.deploys_on_push() {
            out.push_str(&format!(
                "\n      - name: Deploy\n        env:\n          WEBHOOKR_URL: {}\n          \
                 WEBHOOKR_SECRET: ${{{{ secrets.WEBHOOKR_SECRET }}}}\n        run: |\n",
                quote(&self.url)
            ));
            for line in self.ci_script().lines() {
                out.push_str("          ");
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }

    fn push_builder_setup(&self, out: &mut String) {
        if self.platform != "linux/amd64" {
            out.push_str(&format!(
                "\n      # This server is not amd64, so the image is built for its architecture.\n      \
                 - name: Set up QEMU\n        uses: {SETUP_QEMU}\n"
            ));
        }
        out.push_str(&format!(
            "\n      - name: Set up Docker Buildx\n        uses: {SETUP_BUILDX}\n"
        ));
    }

    /// The deploy step. Naming the branch and commit in the body, the way
    /// GitHub's own deliveries do, is what lets the daemon pick the right
    /// branch and report a commit status.
    ///
    /// The daemon answers 200 with `"started":false` when it decides not to
    /// deploy, so the step checks for the opposite rather than for a 2xx.
    fn ci_script(&self) -> String {
        format!(
            "body=$(printf '{{\"ref\":\"%s\",\"after\":\"%s\"}}' \"$GITHUB_REF\" \"$GITHUB_SHA\")\n\
             {}\n\
             echo \"$response\"\n\
             [[ $response == *'\"started\":true'* ]]\n",
            self.request("response=$(", ")")
        )
    }

    /// The same request from a terminal.
    fn shell_example(&self) -> String {
        let body = if self.branch.is_empty() {
            "{}".to_string()
        } else {
            serde_json::json!({ "ref": format!("refs/heads/{}", self.branch) }).to_string()
        };
        format!(
            "# Paste the secret and press Enter; it is not shown.\n\
             read -rs WEBHOOKR_SECRET && export WEBHOOKR_SECRET\n\
             WEBHOOKR_URL={}\n\
             body={}\n\
             {}\n",
            shell_quote(&self.url),
            shell_quote(&body),
            self.request("", "")
        )
    }

    /// `curl` with whatever proves the sender for this `verify_mode`. The
    /// secret stays out of the command line, where other users could see it.
    fn request(&self, open: &str, close: &str) -> String {
        let send = "--silent --show-error --max-time 30 \\\n  \
                    --header 'Content-Type: application/json' --data \"$body\" \"$WEBHOOKR_URL\"";
        if self.project.verify_mode == "token" {
            format!(
                "{open}printf 'X-Webhookr-Key: %s' \"$WEBHOOKR_SECRET\" | curl --header @- {send}{close}"
            )
        } else {
            format!(
                "signature=$(printf '%s' \"$body\" | python3 -c 'import hashlib, hmac, os, sys; \
                 print(hmac.new(os.environ[\"WEBHOOKR_SECRET\"].encode(), sys.stdin.buffer.read(), \
                 hashlib.sha256).hexdigest())')\n\
                 {open}curl --header \"X-Hub-Signature-256: sha256=$signature\" {send}{close}"
            )
        }
    }
}

/// A YAML scalar that means exactly `text`. JSON strings are valid YAML.
fn quote(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

/// A branch name as a filter that matches only itself. Git forbids `*`, `?`
/// and `[` in names, which leaves `+` and a leading `!`.
fn branch_filter(branch: &str) -> String {
    let escaped = branch.replace('+', "\\+");
    match escaped.strip_prefix('!') {
        Some(rest) => format!("\\!{rest}"),
        None => escaped,
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// `repo:tag` into its halves. The registry address is never part of it.
fn split_tag(trigger: &str) -> (&str, Option<&str>) {
    match trigger.split_once(':') {
        Some((repo, tag)) => (repo, Some(tag)),
        None => (trigger, None),
    }
}

/// `text` as an image name or tag: lowercase, with every run of other
/// characters turned into one dash.
fn image_part(text: &str, fallback: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let parts: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return fallback.to_string();
    }
    let mut out = parts.join("-");
    out.truncate(100);
    out.trim_end_matches('-').to_string()
}

// ----- page --------------------------------------------------------------

#[derive(Default, Deserialize)]
pub struct WorkflowQuery {
    pub branch: Option<String>,
    pub saved: Option<String>,
}

pub async fn index(
    Path(id): Path<String>,
    Query(query): Query<WorkflowQuery>,
) -> Result<Markup, WebError> {
    let (cfg, project) = load_project(&id)?;
    let notice = query.saved.map(|_| {
        if project.image_triggers.is_empty() {
            "Saved. Pushed images no longer deploy this project; the workflow below calls the endpoint."
        } else {
            "Saved. Update the workflow file in your repository to the one below."
        }
    });
    page(&cfg, &project, query.branch.as_deref(), notice, None)
}

fn page(
    cfg: &AppConfig,
    project: &ProjectConfig,
    branch: Option<&str>,
    notice: Option<&str>,
    error: Option<(&str, &str)>,
) -> Result<Markup, WebError> {
    let branch = match branch.map(str::trim).filter(|b| !b.is_empty()) {
        None => project.branch.trim(),
        Some(asked) => project
            .branches
            .iter()
            .map(|b| b.branch.trim())
            .chain([project.branch.trim()])
            .find(|b| *b == asked)
            .ok_or_else(|| WebError::not_found("branch"))?,
    };
    let workflow = Workflow::new(cfg, project, branch);
    let yaml = workflow.yaml();
    let base = format!("/projects/{}", project.id);
    let public = cfg.domain.is_some() || cfg.web.hostname.is_some();

    let body = html! {
        section class="page-head" {
            div {
                h1 { "Workflow" }
                p class="meta" { a href=(base) { "Back to " (project.name) } }
            }
        }
        @if let Some(notice) = notice { (views::alert("ok", notice)) }
        @if let Some((message, _)) = error { (views::alert("error", message)) }
        @if !project.branches.is_empty() {
            nav class="tabs" aria-label="Branches" {
                @for name in project.branch_names() {
                    @let query: String = form_urlencoded::byte_serialize(name.as_bytes()).collect();
                    a href={ (base) "/workflow?branch=" (query) } class="mono"
                      aria-current=[(name == branch).then_some("page")] { (name) }
                }
            }
        }
        @if !public && !workflow.deploys_on_push() {
            p class="alert alert-warn" {
                "GitHub cannot reach this server yet: the address below only works from the \
                 server itself. Run "
                code class="mono" { "webhookr init" }
                " to publish one, or set a public domain in "
                a href="/settings" { "Settings" } "."
            }
        }

        section class="card" {
            h2 { "1. Add these secrets in GitHub" }
            p class="hint" {
                "In the repository: Settings → Secrets and variables → Actions → New repository secret."
                @if let Some(repo) = crate::github::parse_repo(&project.repository).filter(|r| r.host == "github.com") {
                    " "
                    a href={ "https://github.com/" (repo.owner) "/" (repo.repo) "/settings/secrets/actions" }
                      target="_blank" rel="noreferrer" { "Open it" }
                }
            }
            @for name in workflow.secrets() {
                div class="field" {
                    span class="field-label copy-row" {
                        code class="mono" { (name) }
                    }
                    span class="field-value" { (secret_help(project, name)) }
                }
            }
        }

        section class="card" {
            div class="card-head" {
                h2 { "2. Add the workflow file" }
                (views::copy_button(&yaml))
            }
            p class="hint" {
                "Save it as " code class="mono" { (workflow.file_name()) } "."
                @if workflow.registry.is_some() || project.uses_compose() {
                    " It expects a Dockerfile at the top of the repository; change "
                    code class="mono" { "context" } " if yours is somewhere else."
                }
            }
            pre class="log code" tabindex="0" { (yaml) }
            @if project.verify_mode == "github" || !project.trigger_events.is_empty() {
                p class="hint" {
                    "If GitHub also sends this project its push webhook, remove that webhook. \
                     Otherwise each push deploys twice, the first time before the image is built."
                }
            }
        }

        (compose_card(&workflow))
        (triggers_card(cfg, project, &workflow, error.map(|(_, typed)| typed)))

        section class="card" {
            h2 { "Call it yourself" }
            div class="field" {
                span class="field-label" { "Endpoint" }
                span class="field-value copy-row" {
                    code class="mono" { (workflow.url) }
                    (views::copy_button(&workflow.url))
                }
            }
            div class="card-head" {
                span class="hint" { "Works from any CI system or terminal." }
                (views::copy_button(&workflow.shell_example()))
            }
            pre class="log code" tabindex="0" { (workflow.shell_example()) }
        }
    };
    Ok(views::page(
        views::Nav::Project(&project.id),
        &format!("{} workflow", project.name),
        body,
    ))
}

fn secret_help(project: &ProjectConfig, name: &str) -> Markup {
    match name {
        "REGISTRY_USERNAME" => html! { "The push username shown when the registry was installed." },
        "REGISTRY_PASSWORD" => html! {
            "The push password shown with it. Lost it? "
            a href="/registry" { "Make a new one" } "."
        },
        _ => html! {
            span class="copy-row" {
                span id="secret" class="mono" { "••••••••••••" }
                button type="button" class="button small"
                    hx-get={ "/f/projects/" (project.id) "/secret" }
                    hx-target="#secret" hx-swap="outerHTML" { "Reveal" }
            }
        },
    }
}

/// What the server has to run for the pushed image to be the one deployed.
fn compose_card(workflow: &Workflow<'_>) -> Markup {
    let Some(registry) = workflow.registry else {
        return html! {};
    };
    let (repo, tag) = workflow.image();
    let image = format!("{}/{repo}:{tag}", registry.address());
    html! {
        section class="card" {
            h2 { "3. Run the pushed image" }
            p class="hint" { "In the Compose file on the server, use this image for the service:" }
            div class="copy-row" {
                code class="mono" { "image: " (image) }
                (views::copy_button(&format!("image: {image}")))
            }
            @if workflow.project.uses_compose() && workflow.project.deploy_preset != "compose_pull" {
                p class="hint warn" {
                    "This project is set to “" (workflow.project.preset_label()) "”, which does not \
                     fetch new images. "
                    a href={ "/projects/" (workflow.project.id) "/edit" } { "Change it to “Compose pull”" }
                    "."
                }
            }
        }
    }
}

fn triggers_card(
    cfg: &AppConfig,
    project: &ProjectConfig,
    workflow: &Workflow<'_>,
    typed: Option<&str>,
) -> Markup {
    let stored = project.image_triggers.join("\n");
    html! {
        section class="card" {
            h2 { "Deploy when an image is pushed" }
            @if cfg.registry.is_none() {
                p class="hint" {
                    "With webhookr's own image registry, a pushed image can deploy this project \
                     by itself. "
                    a href="/registry" { "How to install it" } "."
                }
                @if !stored.is_empty() {
                    p class="hint warn" {
                        "These images are set but do nothing while no registry is installed: "
                        span class="mono" { (project.image_triggers.join(", ")) }
                    }
                }
            } @else {
                form method="post" action={ "/projects/" (project.id) "/workflow" } class="form" {
                    label {
                        span { "Images" span class="optional" { "optional" } }
                        textarea name="images" rows="3" autocapitalize="none" spellcheck="false"
                                 placeholder={ (image_part(&project.id, "app")) ":latest" } {
                            (typed.unwrap_or(&stored))
                        }
                        span class="hint" {
                            "One per line. " code class="mono" { "name:tag" } " deploys for that tag, "
                            code class="mono" { "name" } " for any tag. Leave it empty to have the \
                             workflow call the endpoint instead."
                        }
                    }
                    @if project.repository.trim().is_empty() {} @else {
                        p class="hint" {
                            "Such a deploy does not pull the repository, so a changed Compose file \
                             needs “Pull & deploy” once."
                        }
                    }
                    div class="form-actions" {
                        button type="submit" class="button primary" { "Save images" }
                    }
                }
                @if let Some(trigger) = workflow.matching_trigger().filter(|_| !workflow.primary) {
                    p class="hint warn" {
                        "The image this branch pushes also matches "
                        code class="mono" { (trigger) } ", which deploys "
                        span class="mono" { (project.branch) }
                        ". Add a tag to it, such as "
                        code class="mono" { (split_tag(trigger).0) ":latest" } "."
                    }
                }
            }
        }
    }
}

// ----- image triggers ----------------------------------------------------

#[derive(Deserialize)]
pub struct TriggersForm {
    #[serde(default)]
    pub images: String,
}

/// The images typed into the form, as `repo` or `repo:tag`. The registry's own
/// address in front is dropped, since that is how image names are copied.
fn parse_triggers(input: &str, registry: Option<&RegistryConfig>) -> Result<Vec<String>> {
    let address = registry.map(|r| format!("{}/", r.address()));
    let mut out: Vec<String> = Vec::new();
    for item in input
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|item| !item.is_empty())
    {
        let name = address
            .as_deref()
            .and_then(|address| item.strip_prefix(address))
            .unwrap_or(item);
        let (repo, tag) = split_tag(name);
        let valid_repo = !repo.is_empty()
            && repo.split('/').all(|part| {
                part.split(['.', '_', '-']).all(|word| {
                    word.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                }) && part.starts_with(|c: char| c.is_ascii_alphanumeric())
                    && part.ends_with(|c: char| c.is_ascii_alphanumeric())
            });
        let valid_tag = tag.is_none_or(|tag| {
            (1..=128).contains(&tag.len())
                && !tag.starts_with(['.', '-'])
                && tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        });
        if !valid_repo || !valid_tag {
            bail!(
                "'{item}' is not an image in this registry; write it like my-app or my-app:latest"
            );
        }
        if !out.iter().any(|seen| seen == name) {
            out.push(name.to_string());
        }
    }
    Ok(out)
}

pub async fn save(
    Path(id): Path<String>,
    Form(form): Form<TriggersForm>,
) -> Result<Response, WebError> {
    let (cfg, project) = load_project(&id)?;
    let outcome = parse_triggers(&form.images, cfg.registry.as_ref()).and_then(|triggers| {
        config::update_config(|cfg| {
            let Some(project) = cfg.get_mut(&id) else {
                bail!("unknown project '{id}'");
            };
            project.image_triggers = triggers;
            project.validate()
        })
    });
    match outcome {
        Ok(()) => Ok(Redirect::to(&format!("/projects/{id}/workflow?saved=1")).into_response()),
        Err(error) => {
            let message = format!("{error:#}");
            let page = page(&cfg, &project, None, None, Some((&message, &form.images)))?;
            Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BranchTarget;

    fn registry() -> RegistryConfig {
        RegistryConfig {
            hostname: "registry.example.com".into(),
            port: 5443,
            ..Default::default()
        }
    }

    fn project(verify_mode: &str) -> ProjectConfig {
        ProjectConfig::new(
            "my_app".into(),
            "My \"app\"".into(),
            "/srv/app".into(),
            "main".into(),
            "true".into(),
            "s3cret-value".into(),
            verify_mode.into(),
        )
    }

    fn workflow<'a>(
        project: &'a ProjectConfig,
        branch: &'a str,
        registry: Option<&'a RegistryConfig>,
    ) -> Workflow<'a> {
        Workflow {
            project,
            branch,
            primary: project.is_primary_branch(branch),
            url: "https://hooks.example.com/hooks/my_app".into(),
            registry,
            platform: "linux/amd64",
        }
    }

    #[test]
    fn a_workflow_deploys_exactly_once() {
        let registry = registry();
        let mut project = project("token");

        // No trigger: the workflow has to make the call.
        let yaml = workflow(&project, "main", Some(&registry)).yaml();
        assert!(
            yaml.contains("registry.example.com:5443/my-app:latest"),
            "{yaml}"
        );
        assert!(yaml.contains("WEBHOOKR_URL"), "{yaml}");

        // Any tag, or the tag it pushes: the push deploys, so no call.
        for trigger in ["my-app", "my-app:latest", "my-app:prod"] {
            project.image_triggers = vec![trigger.into()];
            let w = workflow(&project, "main", Some(&registry));
            assert!(!w.yaml().contains("WEBHOOKR"), "{trigger}: {}", w.yaml());
            assert_eq!(w.secrets(), ["REGISTRY_USERNAME", "REGISTRY_PASSWORD"]);
        }
        let yaml = workflow(&project, "main", Some(&registry)).yaml();
        assert!(
            yaml.contains("/my-app:prod\n"),
            "the trigger's tag is pushed: {yaml}"
        );

        // Triggers do nothing without a registry.
        let w = workflow(&project, "main", None);
        assert!(w.yaml().contains("WEBHOOKR_URL"));
        assert_eq!(w.secrets(), ["WEBHOOKR_SECRET"]);
    }

    #[test]
    fn an_extra_branch_pushes_its_own_tag_and_makes_the_call() {
        let registry = registry();
        let mut project = project("token");
        project
            .branches
            .push(BranchTarget::new("feature/x+y".into()));
        project.image_triggers = vec!["my-app:latest".into()];
        let w = workflow(&project, "feature/x+y", Some(&registry));
        let yaml = w.yaml();
        assert!(yaml.contains("/my-app:feature-x-y\n"), "{yaml}");
        assert!(yaml.contains(r#"- "feature/x\\+y""#), "{yaml}");
        assert!(yaml.contains("WEBHOOKR_URL"), "{yaml}");
        assert_eq!(w.file_name(), ".github/workflows/deploy-feature-x-y.yml");
        assert!(w.matching_trigger().is_none());

        // An any-tag trigger would deploy the primary as well: warned about.
        project.image_triggers = vec!["my-app".into()];
        let w = workflow(&project, "feature/x+y", Some(&registry));
        assert_eq!(w.matching_trigger(), Some("my-app"));
        assert!(!w.deploys_on_push());
    }

    #[test]
    fn nothing_generated_contains_the_secret() {
        let registry = registry();
        for mode in ["token", "github"] {
            let project = project(mode);
            let w = workflow(&project, "main", Some(&registry));
            assert!(!w.yaml().contains("s3cret-value"));
            assert!(!w.shell_example().contains("s3cret-value"));
        }
    }

    #[test]
    fn an_arm_server_gets_arm_images() {
        let registry = registry();
        let project = project("token");
        let mut w = workflow(&project, "main", Some(&registry));
        assert!(!w.yaml().contains("qemu"));
        w.platform = "linux/arm64";
        assert!(w.yaml().contains("setup-qemu-action"));
        assert!(w.yaml().contains("platforms: linux/arm64"));
    }

    #[test]
    fn image_triggers_are_normalised_and_checked() {
        let registry = registry();
        let parse = |input: &str| parse_triggers(input, Some(&registry));
        assert_eq!(
            parse("registry.example.com:5443/my-app:latest\nteam/web, my-app:latest").unwrap(),
            ["my-app:latest", "team/web"]
        );
        assert!(parse(" \n ").unwrap().is_empty());
        for bad in [
            "My-App",
            "app:",
            ":latest",
            "ghcr.io:443/me/app",
            "app@sha256:abc",
            "-app",
            "a//b",
            "app:-x",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    /// Set `WEBHOOKR_DUMP_WORKFLOWS` to a directory to write every variant out
    /// for `actionlint`, which is not something the test run can assume.
    #[test]
    fn dump_workflows_for_linting() {
        let Some(dir) = std::env::var_os("WEBHOOKR_DUMP_WORKFLOWS") else {
            return;
        };
        let registry = registry();
        for mode in ["token", "github"] {
            for (kind, with_registry, trigger, platform) in [
                ("registry", true, "", "linux/amd64"),
                ("arm", true, "", "linux/arm64"),
                ("trigger", true, "my-app", "linux/amd64"),
                ("plain", false, "", "linux/amd64"),
                ("compose", false, "", "linux/arm64"),
            ] {
                let mut project = project(mode);
                if !trigger.is_empty() {
                    project.image_triggers = vec![trigger.into()];
                }
                if kind == "compose" {
                    project.deploy_preset = "compose_build".into();
                }
                let mut w = workflow(&project, "main", with_registry.then_some(&registry));
                w.platform = platform;
                let path = std::path::Path::new(&dir).join(format!("{mode}-{kind}.yml"));
                std::fs::write(path, w.yaml()).unwrap();
            }
        }
    }

    /// Run the generated scripts against the real webhook route: both ways of
    /// proving the sender, a wrong secret, and a branch nobody deploys.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn the_generated_calls_are_accepted_by_the_daemon() {
        let _env = crate::web::testing::Env::new("workflow");
        let mut app = AppConfig::default();
        let path = config::state_dir();
        std::fs::create_dir_all(&path).unwrap();
        for mode in ["token", "github"] {
            let mut p = project(mode);
            p.id = mode.into();
            p.path = path.join(mode).display().to_string();
            std::fs::create_dir_all(&p.path).unwrap();
            app.projects.push(p);
        }
        config::save_config(&app).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, crate::server::webhook_router::<()>())
                .await
                .unwrap()
        });

        let run = |script: String, url: String, secret: &'static str, git_ref: &'static str| async move {
            let output = tokio::process::Command::new("bash")
                .args(["-e", "-c", &script])
                .env("WEBHOOKR_URL", url)
                .env("WEBHOOKR_SECRET", secret)
                .env("GITHUB_REF", git_ref)
                .env("GITHUB_SHA", "0123456789012345678901234567890123456789")
                .output()
                .await
                .unwrap();
            (
                output.status.success(),
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                ),
            )
        };

        for project in &app.projects {
            let url = format!("http://{addr}/hooks/{}", project.id);
            let mut w = workflow(project, "main", None);
            w.url = url.clone();

            let (ok, out) = run(
                w.ci_script(),
                url.clone(),
                "s3cret-value",
                "refs/heads/main",
            )
            .await;
            assert!(ok, "{}: {out}", project.id);

            let (ok, out) = run(w.ci_script(), url.clone(), "wrong", "refs/heads/main").await;
            assert!(!ok && out.contains("invalid signature"), "{out}");

            let (ok, out) = run(
                w.ci_script(),
                url.clone(),
                "s3cret-value",
                "refs/heads/other",
            )
            .await;
            assert!(!ok, "a delivery that deploys nothing fails the step: {out}");

            // The terminal example, minus the line that asks for the secret.
            let example: String = w
                .shell_example()
                .lines()
                .filter(|line| !line.starts_with("read "))
                .collect::<Vec<_>>()
                .join("\n");
            let (_, out) = run(example, url, "s3cret-value", "").await;
            assert!(out.contains("\"started\":true"), "{}: {out}", project.id);
        }

        // The accepted deliveries started runs, which write to the state
        // directory; let them end before it goes away.
        for _ in 0..200 {
            let runs = crate::state::load_runs();
            if !runs.is_empty() && runs.iter().all(|r| r.status != "running") {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if crate::state::load_runs()
                    .iter()
                    .all(|r| r.status != "running")
                {
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
}
