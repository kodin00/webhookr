//! Infisical import: pull a project's deploy secrets from Infisical.
//!
//! Authenticates as a machine identity (Universal Auth, see
//! [`crate::config::InfisicalConnection`]) and reads one environment of one
//! Infisical project, merging folder imports underneath. Everything here is
//! fallible by contract: a failed import never deletes the stored values, and
//! deploy runs continue on their last imported values when Infisical is
//! unreachable (see `crate::executor`).
//!
//! Secrets discipline: client secrets, access tokens and secret values never
//! appear in an error message or a log line. Errors quote only the status and
//! Infisical's own `message` field.

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::json;

use crate::config::{InfisicalConnection, InfisicalSource};
use crate::secrets::ImportInfo;

/// Longest snippet quoted back from an Infisical error body.
const MAX_ERROR_SNIPPET: usize = 200;

/// Shared HTTP client. `Option` because `build()` can fail on TLS
/// initialisation, and no deploy should panic over that.
static CLIENT: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("webhookr/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| eprintln!("webhookr: no HTTP client for Infisical: {error}"))
        .ok()
});

fn client() -> Result<&'static reqwest::Client> {
    CLIENT.as_ref().context("no HTTP client available")
}

/// The connection's API root, without a trailing slash.
fn base_url(conn: &InfisicalConnection) -> String {
    conn.site_url.trim().trim_end_matches('/').to_string()
}

fn snippet(text: &str) -> String {
    let mut out: String = text.chars().take(MAX_ERROR_SNIPPET).collect();
    if out.chars().count() < text.chars().count() {
        out.push('…');
    }
    out
}

/// Infisical's JSON `message` field from an error response, when there is
/// one. Everything else in the body is dropped: only the field Infisical
/// writes for humans is worth quoting.
async fn response_message(response: reqwest::Response) -> Option<String> {
    let text = response.text().await.ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("message")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(snippet)
}

async fn api_error(where_: &str, response: reqwest::Response) -> anyhow::Error {
    let status = response.status();
    let message = response_message(response).await;
    match message {
        Some(message) => anyhow::anyhow!("{where_} failed ({status}): {message}"),
        None => anyhow::anyhow!("{where_} failed ({status})"),
    }
}

/// Authenticate a machine identity and return its access token.
///
/// `organizationSlug` is sent only when configured, so identities outside a
/// sub-organization get the plain two-field request.
pub async fn login(conn: &InfisicalConnection) -> Result<String> {
    let client = client()?;
    let base = base_url(conn);
    let url = format!("{base}/api/v1/auth/universal-auth/login");
    let mut body = json!({
        "clientId": conn.client_id,
        "clientSecret": conn.client_secret,
    });
    let organization = conn.organization_slug.trim();
    if !organization.is_empty() {
        body["organizationSlug"] = json!(organization);
    }

    let response = client
        .post(&url)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("could not reach the Infisical login endpoint at {url}"))?;
    if !response.status().is_success() {
        return Err(api_error("Infisical login", response).await);
    }

    #[derive(Deserialize)]
    struct LoginResponse {
        #[serde(rename = "accessToken")]
        access_token: String,
    }
    let parsed: LoginResponse = response
        .json()
        .await
        .with_context(|| "the Infisical login response was not the expected JSON")?;
    if parsed.access_token.is_empty() {
        bail!("Infisical login returned no access token");
    }
    Ok(parsed.access_token)
}

// Used by `webhookr infisical test` and the settings page Test button,
// which land on top of this commit.
#[allow(dead_code)]
/// Check a connection by authenticating with it.
pub async fn test_connection(conn: &InfisicalConnection) -> Result<()> {
    login(conn).await.map(|_| ())
}

/// One secret as the Infisical API returns it.
#[derive(Debug, Deserialize)]
struct SecretItem {
    #[serde(rename = "secretKey")]
    key: String,
    #[serde(rename = "secretValue")]
    value: String,
    /// Set (true) when the caller may not see this value; such entries are
    /// ignored rather than imported as a placeholder.
    #[serde(rename = "secretValueHidden", default)]
    hidden: bool,
}

/// A folder import's secrets. `imports` itself is optional in the response.
#[derive(Debug, Deserialize, Default)]
struct SecretsResponse {
    #[serde(default)]
    secrets: Vec<SecretItem>,
    #[serde(default)]
    imports: Vec<ImportedSecrets>,
}

#[derive(Debug, Deserialize)]
struct ImportedSecrets {
    #[serde(default)]
    secrets: Vec<SecretItem>,
}

/// Read the secrets an import source points at, sorted by key.
///
/// Authenticates, then tries the v4 endpoint, which merges folder imports and
/// expands secret references server-side when asked. A 404 there is how
/// self-hosted versions without v4 answer, so the v3 raw endpoint is tried
/// once with the same query under its older spelling. Merge order — imports
/// first in array order, later imports overriding earlier, then direct
/// secrets overriding everything — matches what Infisical documents for the
/// resolved view.
pub async fn fetch_secrets(
    conn: &InfisicalConnection,
    source: &InfisicalSource,
) -> Result<Vec<(String, String)>> {
    let token = login(conn).await?;
    let client = client()?;
    let base = base_url(conn);

    let v4_url = format!("{base}/api/v4/secrets");
    let response = client
        .get(&v4_url)
        .bearer_auth(&token)
        .query(&[
            ("projectId", source.project_id.as_str()),
            ("environment", source.environment.as_str()),
            ("secretPath", source.secret_path.as_str()),
            ("recursive", if source.recursive { "true" } else { "false" }),
            ("expandSecretReferences", "true"),
            ("includeImports", "true"),
            ("viewSecretValue", "true"),
        ])
        .send()
        .await
        .with_context(|| format!("could not reach the Infisical secrets endpoint at {v4_url}"))?;

    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        // Older deployments serve v3 only.
        let v3_url = format!("{base}/api/v3/secrets/raw");
        let response = client
            .get(&v3_url)
            .bearer_auth(&token)
            .query(&[
                ("workspaceId", source.project_id.as_str()),
                ("environment", source.environment.as_str()),
                ("secretPath", source.secret_path.as_str()),
                ("recursive", if source.recursive { "true" } else { "false" }),
                ("expandSecretReferences", "true"),
                ("include_imports", "true"),
            ])
            .send()
            .await
            .with_context(|| {
                format!("could not reach the Infisical secrets endpoint at {v3_url}")
            })?;
        return secrets_from(response, &v3_url).await;
    }
    if !status.is_success() {
        return Err(api_error("Infisical secrets fetch", response).await);
    }
    let payload: SecretsResponse = response
        .json()
        .await
        .with_context(|| "the Infisical secrets response was not the expected JSON")?;
    Ok(merge_secrets(payload))
}

/// Parse (or reject) a secrets response.
async fn secrets_from(response: reqwest::Response, url: &str) -> Result<Vec<(String, String)>> {
    if !response.status().is_success() {
        return Err(api_error("Infisical secrets fetch", response).await);
    }
    let payload: SecretsResponse = response.json().await.with_context(|| {
        format!("the Infisical secrets response from {url} was not the expected JSON")
    })?;
    Ok(merge_secrets(payload))
}

/// Flatten a secrets response into `(key, value)` pairs sorted by key.
///
/// Hidden values are dropped, not imported as placeholders. Direct secrets
/// override imports, and a later import overrides an earlier one; a map does
/// both in one pass.
fn merge_secrets(payload: SecretsResponse) -> Vec<(String, String)> {
    let mut merged: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for import in payload.imports {
        for item in import.secrets {
            if item.hidden {
                continue;
            }
            merged.insert(item.key, item.value);
        }
    }
    for item in payload.secrets {
        if item.hidden {
            continue;
        }
        merged.insert(item.key, item.value);
    }
    merged.into_iter().collect()
}

/// Import a project's secrets from its configured Infisical source.
///
/// On a fetch failure the attempt is recorded as the project's `last_import`
/// with the error (the stored entries are left untouched, so the last good
/// values keep being injected), and the error is returned. On success the
/// merge rules are [`crate::secrets::apply_import`]'s.
pub async fn import_project(project_id: &str) -> Result<ImportInfo> {
    let now = crate::util::now_iso();
    let app = crate::config::load_config()?;
    let project = app
        .get(project_id)
        .with_context(|| format!("unknown project '{project_id}'"))?;
    let source = &project.infisical;
    if !source.is_configured() {
        bail!("project '{project_id}' has no Infisical source configured");
    }
    let connection = app
        .infisical_connection(&source.connection_id)
        .with_context(|| {
            format!(
                "the Infisical connection '{}' does not exist — configure it in Settings, \
                 or clear the project's Infisical source",
                source.connection_id
            )
        })?;

    let fetched = match fetch_secrets(connection, source).await {
        Ok(fetched) => fetched,
        Err(error) => {
            let message = format!("{error:#}");
            // Best-effort bookkeeping: recording the failure must not mask
            // the failure itself.
            let _ = crate::secrets::update(|store| {
                let secrets = store.projects.entry(project_id.to_string()).or_default();
                secrets.last_import = Some(ImportInfo {
                    at: now.clone(),
                    imported: 0,
                    removed: 0,
                    skipped: Vec::new(),
                    error: Some(message.clone()),
                });
                Ok(())
            });
            return Err(error);
        }
    };

    crate::secrets::update(|store| {
        let secrets = store.projects.entry(project_id.to_string()).or_default();
        Ok(crate::secrets::apply_import(secrets, fetched, &now))
    })
}

#[cfg(test)]
mod tests {
    use super::{fetch_secrets, import_project, login, merge_secrets, SecretsResponse};
    use crate::config::{InfisicalConnection, InfisicalSource};

    fn connection(site_url: &str) -> InfisicalConnection {
        InfisicalConnection {
            id: "ci".into(),
            label: String::new(),
            site_url: site_url.into(),
            client_id: "client-id".into(),
            client_secret: "client-secret".into(),
            organization_slug: String::new(),
        }
    }

    fn source() -> InfisicalSource {
        InfisicalSource {
            connection_id: "ci".into(),
            project_id: "infisical-project".into(),
            environment: "prod".into(),
            secret_path: "/".into(),
            recursive: false,
            sync_on_deploy: false,
        }
    }

    #[test]
    fn imports_merge_in_documented_order() {
        let payload: SecretsResponse = serde_json::from_str(
            r#"{
                "secrets": [
                    {"secretKey": "DIRECT", "secretValue": "direct"},
                    {"secretKey": "HIDDEN", "secretValue": "no", "secretValueHidden": true},
                    {"secretKey": "SHARED", "secretValue": "direct-wins"}
                ],
                "imports": [
                    {"secrets": [{"secretKey": "SHARED", "secretValue": "first-import"},
                                 {"secretKey": "FROM_IMPORT", "secretValue": "one"}]},
                    {"secrets": [{"secretKey": "SHARED", "secretValue": "second-import"},
                                 {"secretKey": "HIDDEN", "secretValue": "no", "secretValueHidden": true}]}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(
            merge_secrets(payload),
            vec![
                ("DIRECT".to_string(), "direct".to_string()),
                ("FROM_IMPORT".to_string(), "one".to_string()),
                // Direct secrets override both imports; later import wins over
                // the earlier one; hidden values are ignored entirely.
                ("SHARED".to_string(), "direct-wins".to_string()),
            ]
        );
    }

    /// Serve the three endpoints a fetch touches, recording each request.
    /// Bodies are raw JSON strings served with a JSON content type.
    async fn fake_infisical(
        login_status: axum::http::StatusCode,
        v4_status: axum::http::StatusCode,
        v4_body: &'static str,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use axum::{
            extract::State as AxumState,
            http::header::CONTENT_TYPE,
            response::{IntoResponse, Response},
            routing::get,
            Router,
        };
        use std::sync::{Arc, Mutex};

        let json_body = |status: axum::http::StatusCode, body: String| -> Response {
            (status, [(CONTENT_TYPE, "application/json")], body).into_response()
        };

        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route(
                "/api/v1/auth/universal-auth/login",
                axum::routing::post(
                    move |AxumState(seen): AxumState<Arc<Mutex<Vec<String>>>>,
                          body: String| async move {
                        seen.lock().unwrap().push(format!("POST login {body}"));
                        if login_status.is_success() {
                            json_body(
                                login_status,
                                r#"{"accessToken":"test-token"}"#.to_string(),
                            )
                        } else {
                            json_body(
                                login_status,
                                r#"{"message":"invalid client credentials"}"#.to_string(),
                            )
                        }
                    },
                ),
            )
            .route(
                "/api/v4/secrets",
                get(
                    move |AxumState(seen): AxumState<Arc<Mutex<Vec<String>>>>,
                          uri: axum::http::Uri,
                          headers: axum::http::HeaderMap| async move {
                        let query = uri.query().unwrap_or_default().to_string();
                        let bearer = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        seen.lock().unwrap().push(format!("GET v4 {query} {bearer}"));
                        if v4_status.is_success() {
                            json_body(v4_status, v4_body.to_string())
                        } else if v4_status == axum::http::StatusCode::NOT_FOUND {
                            json_body(v4_status, r#"{"message":"no v4 here"}"#.to_string())
                        } else {
                            json_body(
                                v4_status,
                                r#"{"message":"v4 exploded"}"#.to_string(),
                            )
                        }
                    },
                ),
            )
            .route(
                "/api/v3/secrets/raw",
                get(
                    move |AxumState(seen): AxumState<Arc<Mutex<Vec<String>>>>,
                          uri: axum::http::Uri| async move {
                        let query = uri.query().unwrap_or_default().to_string();
                        seen.lock().unwrap().push(format!("GET v3 {query}"));
                        json_body(
                            axum::http::StatusCode::OK,
                            r#"{"secrets":[{"secretKey":"V3_ONLY","secretValue":"v3"}]}"#
                                .to_string(),
                        )
                    },
                ),
            )
            .with_state(seen.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (base, seen, server)
    }

    #[tokio::test]
    async fn login_sends_the_credentials_and_reads_the_token() {
        let (base, seen, server) =
            fake_infisical(axum::http::StatusCode::OK, axum::http::StatusCode::OK, "{}").await;
        let token = login(&connection(&base)).await.unwrap();
        assert_eq!(token, "test-token");

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].contains(r#""clientId":"client-id""#),
            "{}",
            requests[0]
        );
        assert!(
            requests[0].contains(r#""clientSecret":"client-secret""#),
            "{}",
            requests[0]
        );
        // No organization configured: the field is absent, not empty.
        assert!(!requests[0].contains("organizationSlug"), "{}", requests[0]);

        server.abort();
    }

    #[tokio::test]
    async fn login_sends_the_organization_when_configured() {
        let (base, seen, server) =
            fake_infisical(axum::http::StatusCode::OK, axum::http::StatusCode::OK, "{}").await;
        let mut conn = connection(&base);
        conn.organization_slug = " acme ".into();
        login(&conn).await.unwrap();
        assert!(
            seen.lock().unwrap()[0].contains(r#""organizationSlug":"acme""#),
            "the slug is trimmed before sending: {:?}",
            seen.lock().unwrap()[0]
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_login_failure_quotes_infisicals_message_but_never_the_secret() {
        let (base, _seen, server) = fake_infisical(
            axum::http::StatusCode::UNAUTHORIZED,
            axum::http::StatusCode::OK,
            "{}",
        )
        .await;
        let error = login(&connection(&base)).await.expect_err("401 must fail");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("401"), "{rendered}");
        assert!(
            rendered.contains("invalid client credentials"),
            "the server's message is the whole point: {rendered}"
        );
        assert!(
            !rendered.contains("client-secret"),
            "the client secret must never leak: {rendered}"
        );
        assert!(
            !rendered.contains("test-token"),
            "the access token must never leak: {rendered}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn v4_answers_the_query_and_merges_the_response() {
        let (base, seen, server) = fake_infisical(
            axum::http::StatusCode::OK,
            axum::http::StatusCode::OK,
            r#"{"secrets":[{"secretKey":"DIRECT","secretValue":"v"}],
                "imports":[{"secrets":[{"secretKey":"FROM_IMPORT","secretValue":"i"}]}]}"#,
        )
        .await;
        let secrets = fetch_secrets(&connection(&base), &source()).await.unwrap();
        assert_eq!(
            secrets,
            vec![
                ("DIRECT".to_string(), "v".to_string()),
                ("FROM_IMPORT".to_string(), "i".to_string()),
            ]
        );

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 2, "one login, one fetch: {requests:?}");
        let query = &requests[1];
        for expected in [
            "projectId=infisical-project",
            "environment=prod",
            "secretPath=%2F",
            "recursive=false",
            "expandSecretReferences=true",
            "includeImports=true",
            "viewSecretValue=true",
        ] {
            assert!(query.contains(expected), "{expected} missing from {query}");
        }
        assert!(query.contains("Bearer test-token"), "{query}");

        server.abort();
    }

    #[tokio::test]
    async fn recursive_is_sent_as_the_requested_boolean() {
        let (base, seen, server) =
            fake_infisical(axum::http::StatusCode::OK, axum::http::StatusCode::OK, "{}").await;
        let mut query_source = source();
        query_source.recursive = true;
        query_source.secret_path = "/db".into();
        fetch_secrets(&connection(&base), &query_source)
            .await
            .unwrap();
        let query = &seen.lock().unwrap()[1];
        assert!(query.contains("recursive=true"), "{query}");
        assert!(query.contains("secretPath=%2Fdb"), "{query}");
        server.abort();
    }

    #[tokio::test]
    async fn a_404_from_v4_falls_back_to_v3_raw() {
        let (base, seen, server) = fake_infisical(
            axum::http::StatusCode::OK,
            axum::http::StatusCode::NOT_FOUND,
            "{}",
        )
        .await;
        let secrets = fetch_secrets(&connection(&base), &source()).await.unwrap();
        assert_eq!(secrets, vec![("V3_ONLY".to_string(), "v3".to_string())]);

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 3, "login, v4, v3: {requests:?}");
        let v3 = &requests[2];
        for expected in [
            "workspaceId=infisical-project",
            "environment=prod",
            "expandSecretReferences=true",
            "include_imports=true",
        ] {
            assert!(v3.contains(expected), "{expected} missing from {v3}");
        }

        server.abort();
    }

    #[tokio::test]
    async fn a_v4_server_error_is_not_masked_by_a_fallback() {
        let (base, seen, server) = fake_infisical(
            axum::http::StatusCode::OK,
            axum::http::StatusCode::FORBIDDEN,
            "{}",
        )
        .await;
        let error = fetch_secrets(&connection(&base), &source())
            .await
            .expect_err("403 must fail");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("403"), "{rendered}");
        assert!(rendered.contains("v4 exploded"), "{rendered}");
        assert_eq!(seen.lock().unwrap().len(), 2, "no v3 retry on a non-404");
        server.abort();
    }

    /// A project naming a missing connection fails with a clear error and
    /// touches no store entry. Redirects the config dir so the touched
    /// `config.json` is a temp one.
    #[tokio::test]
    // The std guard spans the test's awaits on purpose: it must cover the
    // whole WEBHOOKR_CONFIG_DIR set/unset window, and nothing on this thread
    // ever re-locks it, so the await points are safe.
    #[allow(clippy::await_holding_lock)]
    async fn import_without_a_configured_source_fails_cleanly() {
        let _config_dir = crate::util::CONFIG_DIR_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct UnsetConfigDir;
        impl Drop for UnsetConfigDir {
            fn drop(&mut self) {
                std::env::remove_var("WEBHOOKR_CONFIG_DIR");
                std::env::remove_var("WEBHOOKR_CONFIG");
            }
        }
        let root =
            std::env::temp_dir().join(format!("webhookr-infisical-{}", crate::util::new_run_id()));
        std::env::set_var("WEBHOOKR_CONFIG_DIR", &root);
        std::env::set_var("WEBHOOKR_CONFIG", root.join("config.json"));
        let _unset = UnsetConfigDir;

        let mut app = crate::config::AppConfig::default();
        let mut project = crate::config::ProjectConfig::new(
            "site".into(),
            "Site".into(),
            "/tmp".into(),
            "main".into(),
            "true".into(),
            "secret".into(),
            "github".into(),
        );
        project.infisical.connection_id = "missing".into();
        project.infisical.project_id = "ip".into();
        project.infisical.environment = "prod".into();
        app.projects.push(project);
        crate::config::save_config(&app).unwrap();

        let error = import_project("site").await.unwrap_err();
        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("does not exist"),
            "names the missing connection: {rendered}"
        );

        // No store entry was created by the failed lookup.
        assert!(crate::secrets::load().unwrap().project("site").is_none());

        std::fs::remove_dir_all(&root).unwrap();
    }
}
