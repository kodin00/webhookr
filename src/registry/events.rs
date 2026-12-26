//! Push events from Zot, and the deploys they start.
//!
//! One push of a multi-platform image, or of the two images of one project,
//! arrives as several events. They are collected until it is quiet for a
//! moment and become one run. A push that arrives while the project deploys is
//! remembered and deployed after it, once, however many there were.

use crate::config::{self, AppConfig, ProjectConfig};
use crate::executor::{self, Trigger};
use crate::{util, vault};

use axum::{
    body::Bytes,
    http::{header, HeaderMap, StatusCode},
};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

const IMAGE_UPDATED: &str = "zotregistry.image.updated";

/// `POST /registry/events`: a push event from Zot. Deploys every project whose
/// `image_triggers` match.
///
/// This route is on the public listener. Without the right token the answer is
/// always the same, whether or not a registry is installed, and nothing is
/// logged.
pub async fn events(headers: HeaderMap, body: Bytes) -> StatusCode {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED;
    }
    // Everything past here is from Zot. It does not retry, so an error status
    // would only add noise to its log.
    let Some(push) = parse(&headers, &body) else {
        return StatusCode::NO_CONTENT;
    };
    let cfg = match config::load_config() {
        Ok(cfg) => cfg,
        Err(error) => {
            eprintln!("webhookr: registry push {push} not handled: {error:#}");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    };
    let projects = matching(&cfg, &push);
    if projects.is_empty() {
        return StatusCode::NO_CONTENT;
    }
    for id in projects {
        eprintln!("webhookr: registry push {push} deploys {id}");
        DEPLOYS.push(id, push.to_string(), deploy);
    }
    StatusCode::ACCEPTED
}

fn authorized(headers: &HeaderMap) -> bool {
    // Requests without a bearer token are dropped before any file is read.
    let Some(given) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    match vault::get(vault::REGISTRY_EVENT_TOKEN) {
        Ok(Some(token)) => {
            !token.is_empty() && util::constant_time_eq(given.as_bytes(), token.as_bytes())
        }
        _ => false,
    }
}

/// An image tag that now points at something new.
#[derive(Debug, Clone, PartialEq)]
struct Push {
    repo: String,
    tag: String,
}

impl std::fmt::Display for Push {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.repo, self.tag)
    }
}

/// Read a CloudEvent, in either HTTP form: attributes in `ce-*` headers with
/// the data as body (what Zot sends), or all of it in one JSON object.
fn parse(headers: &HeaderMap, body: &[u8]) -> Option<Push> {
    let json: Value = serde_json::from_slice(body).ok()?;
    let (kind, data) = match headers.get("ce-type") {
        Some(kind) => (kind.to_str().ok()?, &json),
        None => (json.get("type")?.as_str()?, json.get("data")?),
    };
    if kind != IMAGE_UPDATED {
        return None;
    }
    let repo = data.get("name")?.as_str()?;
    let tag = data.get("reference")?.as_str()?;
    // The parts of a multi-platform image are pushed by digest, before the tag
    // that makes them usable. Signatures and attestations are tagged
    // `sha256-<digest>...` and are not images to run.
    if tag.contains(':') || tag.starts_with("sha256-") {
        return None;
    }
    // Same grammar as the triggers, which also keeps odd characters out of the
    // log and the run label.
    config::parse_image_trigger(&format!("{repo}:{tag}")).ok()?;
    Some(Push {
        repo: repo.to_string(),
        tag: tag.to_string(),
    })
}

fn matches(trigger: &str, push: &Push) -> bool {
    match config::parse_image_trigger(trigger) {
        Ok((repo, tag)) => repo == push.repo && tag.is_none_or(|t| t == push.tag),
        Err(_) => false,
    }
}

fn matching(cfg: &AppConfig, push: &Push) -> Vec<String> {
    cfg.projects
        .iter()
        .filter(|p| p.image_triggers.iter().any(|t| matches(t, push)))
        .map(|p| p.id.clone())
        .collect()
}

/// What to run for a push: the primary branch's settings, without a git pull.
fn deploy_view(project: &ProjectConfig) -> ProjectConfig {
    let mut view = project
        .target(&project.branch)
        .unwrap_or_else(|| project.clone());
    // Compose does not look for a newer image under a tag it already has, so
    // plain `up` would report success and keep the old one running.
    if view.deploy_preset == "compose_up" {
        view.deploy_preset = "compose_pull".to_string();
    }
    view
}

/// How one attempt to deploy ended.
#[derive(Debug, PartialEq)]
enum Attempt {
    /// Ran (well or not), or cannot run at all.
    Finished,
    /// The project was busy with another run.
    Busy,
}

async fn deploy(id: String, label: String) -> Attempt {
    // Read now, not when the push arrived: the project may have changed.
    let project = config::load_config()
        .ok()
        .and_then(|cfg| cfg.get(&id).cloned());
    let Some(project) = project else {
        return Attempt::Finished;
    };
    let trigger = Trigger {
        payload: None,
        source: Some(format!("registry push ({label})")),
    };
    // Its own task, so a panic in a deploy cannot take the queue with it.
    let run = tokio::spawn(async move {
        executor::deploy_project_with(&deploy_view(&project), trigger).await
    });
    match run.await {
        Ok(Ok(_)) => Attempt::Finished,
        Ok(Err(error)) if is_busy(&error) => Attempt::Busy,
        Ok(Err(error)) => {
            eprintln!("webhookr: run for {id} failed to start: {error:#}");
            Attempt::Finished
        }
        Err(error) => {
            eprintln!("webhookr: run for {id} stopped: {error}");
            Attempt::Finished
        }
    }
}

/// The executor refuses a second run of a project with a plain message; a test
/// below keeps the two in step.
fn is_busy(error: &anyhow::Error) -> bool {
    error.to_string().ends_with("is already in progress")
}

static DEPLOYS: LazyLock<Queue> = LazyLock::new(|| Queue {
    pending: Mutex::new(HashMap::new()),
    timing: Timing {
        quiet: Duration::from_secs(5),
        longest: Duration::from_secs(30),
        retry: Duration::from_secs(5),
        give_up: Duration::from_secs(6 * 3600),
    },
});

#[derive(Clone, Copy)]
struct Timing {
    /// Deploy once no event came for this long ...
    quiet: Duration,
    /// ... but do not wait longer than this in all.
    longest: Duration,
    /// Between attempts while another run is going.
    retry: Duration,
    /// A run that hangs must not keep a waiter forever.
    give_up: Duration,
}

/// Per project: the newest push not yet deployed. An entry exists exactly
/// while a worker for that project does.
struct Queue {
    pending: Mutex<HashMap<String, Option<String>>>,
    timing: Timing,
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Option<String>>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push<F>(&'static self, id: String, label: String, run: fn(String, String) -> F)
    where
        F: Future<Output = Attempt> + Send + 'static,
    {
        if self.lock().insert(id.clone(), Some(label)).is_none() {
            tokio::spawn(self.work(id, run));
        }
    }

    async fn work<F>(&'static self, id: String, run: fn(String, String) -> F)
    where
        F: Future<Output = Attempt> + Send + 'static,
    {
        loop {
            let mut label = {
                let mut pending = self.lock();
                match pending.get_mut(&id).and_then(Option::take) {
                    Some(label) => label,
                    // Decided under the lock: a push arriving now either was
                    // seen here or finds no entry and starts a new worker.
                    None => {
                        pending.remove(&id);
                        return;
                    }
                }
            };
            let mut waited = Duration::ZERO;
            while waited < self.timing.longest {
                tokio::time::sleep(self.timing.quiet).await;
                waited += self.timing.quiet;
                match self.newer(&id) {
                    Some(newer) => label = newer,
                    None => break,
                }
            }
            let mut waited = Duration::ZERO;
            while run(id.clone(), label.clone()).await == Attempt::Busy {
                if waited.is_zero() {
                    eprintln!("webhookr: {id} is deploying; {label} is next");
                }
                if waited >= self.timing.give_up {
                    eprintln!("webhookr: {id} stayed busy; {label} was not deployed");
                    break;
                }
                tokio::time::sleep(self.timing.retry).await;
                waited += self.timing.retry;
                // The run about to start covers these pushes too.
                if let Some(newer) = self.newer(&id) {
                    label = newer;
                }
            }
        }
    }

    /// Take over a push that arrived in the meantime.
    fn newer(&self, id: &str) -> Option<String> {
        self.lock().get_mut(id).and_then(Option::take)
    }
}

/// Wait until nothing is queued for a project, so a run does not outlive the
/// test's temporary directories.
#[cfg(test)]
pub(super) async fn idle(id: &str) -> anyhow::Result<()> {
    for _ in 0..600 {
        if !DEPLOYS.lock().contains_key(id) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("{id} is still queued")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    fn binary(kind: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("ce-type", kind.parse().unwrap());
        headers
    }

    fn push(repo: &str, tag: &str) -> Push {
        Push {
            repo: repo.into(),
            tag: tag.into(),
        }
    }

    #[test]
    fn both_cloudevent_forms_are_read() {
        let data = r#"{"name":"team/app","reference":"main","digest":"sha256:00"}"#;
        assert_eq!(
            parse(&binary(IMAGE_UPDATED), data.as_bytes()),
            Some(push("team/app", "main"))
        );
        let whole = format!(r#"{{"type":"{IMAGE_UPDATED}","data":{data}}}"#);
        assert_eq!(
            parse(&HeaderMap::new(), whole.as_bytes()),
            Some(push("team/app", "main"))
        );
    }

    #[test]
    fn only_tagged_images_count_as_pushes() {
        let event = |reference: &str| format!(r#"{{"name":"app","reference":"{reference}"}}"#);
        let digest = format!("sha256:{}", "0".repeat(64));
        for reference in [digest.as_str(), "sha256-abc.sig", "bad tag", ""] {
            assert_eq!(
                parse(&binary(IMAGE_UPDATED), event(reference).as_bytes()),
                None
            );
        }
        for kind in [
            "zotregistry.image.deleted",
            "zotregistry.repository.created",
        ] {
            assert_eq!(parse(&binary(kind), event("main").as_bytes()), None);
        }
        assert_eq!(parse(&binary(IMAGE_UPDATED), b"not json"), None);
    }

    #[test]
    fn triggers_match_a_repository_or_one_tag() {
        let pushed = push("team/app", "main");
        assert!(matches("team/app", &pushed));
        assert!(matches("team/app:main", &pushed));
        assert!(!matches("team/app:dev", &pushed));
        assert!(!matches("team/app-worker", &pushed));
        assert!(!matches("app", &pushed));
    }

    #[test]
    fn starting_compose_also_pulls_after_a_push() {
        let mut project = ProjectConfig::new(
            "app".into(),
            "App".into(),
            "/srv/app".into(),
            String::new(),
            String::new(),
            "s".into(),
            "token".into(),
        );
        project.deploy_preset = "compose_up".into();
        assert_eq!(deploy_view(&project).deploy_preset, "compose_pull");
        project.deploy_preset = "compose_build".into();
        assert_eq!(deploy_view(&project).deploy_preset, "compose_build");
    }

    fn queue(retry: u64, give_up: u64) -> &'static Queue {
        Box::leak(Box::new(Queue {
            pending: Mutex::new(HashMap::new()),
            timing: Timing {
                quiet: Duration::from_millis(20),
                longest: Duration::from_millis(100),
                retry: Duration::from_millis(retry),
                give_up: Duration::from_millis(give_up),
            },
        }))
    }

    async fn until(condition: impl Fn() -> bool) {
        for _ in 0..1000 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out");
    }

    #[tokio::test]
    async fn a_burst_becomes_one_run_with_the_newest_tag() {
        static RUNS: Mutex<Vec<String>> = Mutex::new(Vec::new());
        async fn run(_: String, label: String) -> Attempt {
            RUNS.lock().unwrap().push(label);
            Attempt::Finished
        }
        let queue = queue(10, 1000);
        for label in ["a:1", "a:2", "a:3"] {
            queue.push("p".into(), label.into(), run);
        }
        until(|| queue.lock().is_empty()).await;
        assert_eq!(*RUNS.lock().unwrap(), ["a:3"]);
        // The queue is usable again afterwards.
        queue.push("p".into(), "a:4".into(), run);
        until(|| queue.lock().is_empty()).await;
        assert_eq!(*RUNS.lock().unwrap(), ["a:3", "a:4"]);
    }

    #[tokio::test]
    async fn pushes_during_a_run_become_one_follow_up() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        static FINISH: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
        async fn run(_: String, _: String) -> Attempt {
            RUNS.fetch_add(1, SeqCst);
            FINISH.acquire().await.unwrap().forget();
            Attempt::Finished
        }
        let queue = queue(10, 1000);
        queue.push("p".into(), "a:1".into(), run);
        until(|| RUNS.load(SeqCst) == 1).await;
        queue.push("p".into(), "a:2".into(), run);
        queue.push("p".into(), "a:3".into(), run);
        FINISH.add_permits(5);
        until(|| queue.lock().is_empty()).await;
        assert_eq!(RUNS.load(SeqCst), 2);
    }

    #[tokio::test]
    async fn a_busy_project_is_retried_and_eventually_given_up() {
        static TRIES: AtomicUsize = AtomicUsize::new(0);
        async fn third_time(_: String, _: String) -> Attempt {
            match TRIES.fetch_add(1, SeqCst) {
                0 | 1 => Attempt::Busy,
                _ => Attempt::Finished,
            }
        }
        async fn never(_: String, _: String) -> Attempt {
            Attempt::Busy
        }
        let queue = queue(10, 50);
        queue.push("p".into(), "a:1".into(), third_time);
        queue.push("q".into(), "a:1".into(), never);
        until(|| queue.lock().is_empty()).await;
        assert_eq!(TRIES.load(SeqCst), 3);
    }

    /// Without the token nothing may differ, and the token must be the one Zot
    /// was given. Then the whole way: an image-only project (no git), and the
    /// executor's refusal being recognized as "busy".
    // The guards keep other tests off the directories for the whole test.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn an_authenticated_push_deploys_a_project_without_git() {
        let _config = util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _state = util::STATE_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("webhookr-events-{}", util::new_run_id()));
        let app = root.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::env::set_var("WEBHOOKR_CONFIG_DIR", root.join("config"));
        std::env::set_var("WEBHOOKR_STATE_DIR", root.join("state"));

        let bearer = |token: &str| {
            let mut headers = binary(IMAGE_UPDATED);
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
            headers
        };
        let body = Bytes::from_static(br#"{"name":"team/app","reference":"main"}"#);
        // Not installed: a guess gets the same answer as later.
        assert_eq!(
            events(bearer("guess"), body.clone()).await,
            StatusCode::UNAUTHORIZED
        );
        vault::set(vault::REGISTRY_EVENT_TOKEN, "right").unwrap();
        for headers in [HeaderMap::new(), bearer("guess"), bearer("")] {
            assert_eq!(
                events(headers, body.clone()).await,
                StatusCode::UNAUTHORIZED
            );
        }
        // Nothing asks for this image yet.
        assert_eq!(
            events(bearer("right"), body.clone()).await,
            StatusCode::NO_CONTENT
        );

        let mut project = ProjectConfig::new(
            "events-app".into(),
            "App".into(),
            app.to_string_lossy().into_owned(),
            String::new(),
            "echo run >> runs; while [ ! -f go ]; do sleep 0.05; done".into(),
            "s".into(),
            "token".into(),
        );
        project.image_triggers = vec!["team/app:main".into()];
        config::update_config(|cfg| {
            cfg.upsert(project.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            events(bearer("right"), body.clone()).await,
            StatusCode::ACCEPTED
        );
        let runs = || {
            std::fs::read_to_string(app.join("runs"))
                .unwrap_or_default()
                .lines()
                .count()
        };
        until(|| runs() == 1).await;
        // The run is going: a second one is refused, and that is "busy".
        assert_eq!(
            deploy("events-app".into(), "team/app:main".into()).await,
            Attempt::Busy
        );
        std::fs::write(app.join("go"), "").unwrap();
        idle("events-app").await.unwrap();
        assert_eq!(runs(), 1);
        let last = crate::state::latest_run("events-app").unwrap();
        assert_eq!(last.status, "success");
        assert_eq!(
            last.triggered_by.as_deref(),
            Some("registry push (team/app:main)")
        );

        std::env::remove_var("WEBHOOKR_CONFIG_DIR");
        std::env::remove_var("WEBHOOKR_STATE_DIR");
        std::fs::remove_dir_all(root).unwrap();
    }
}
