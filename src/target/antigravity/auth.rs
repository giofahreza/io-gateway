use base64::Engine;
use chrono::{Duration as ChronoDuration, Utc};
use rand::{distr::Alphanumeric, Rng};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::time::Duration;
use url::Url;

use super::super::oauth::{provider_config, OAuthProvider};
use super::accounts::AntigravityAccount;

const GOOGLE_USER_INFO_URL: &str = "https://www.googleapis.com/oauth2/v1/userinfo";
// Match the static Antigravity Hub identity used by 9Router. Cloud Code checks
// this client fingerprint independently of the server's actual OS/architecture.
const ANTIGRAVITY_USER_AGENT: &str = "antigravity/hub/2.33.0 darwin/arm64";
const ANTIGRAVITY_PROJECT_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com";

pub const ANTIGRAVITY_ENDPOINTS: &[&str] = &["https://daily-cloudcode-pa.googleapis.com"];

#[derive(Clone)]
pub struct PendingOAuth {
    pub code_verifier: String,
    pub created_at: std::time::Instant,
}

#[derive(Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: i64,
}

pub fn build_auth_url() -> Result<(String, String, String), String> {
    let provider = provider_config(None, OAuthProvider::Antigravity);
    let google_client_id =
        required_config(&provider.client_id, "oauth.providers.antigravity.client_id")?;
    let redirect_uri = required_config(
        &provider.redirect_uri,
        "oauth.providers.antigravity.redirect_uri",
    )?;
    let authorize_url = required_config(
        &provider.authorize_url,
        "oauth.providers.antigravity.authorize_url",
    )?;
    let code_verifier: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(64)
        .map(char::from)
        .collect();
    let mut hasher = Sha256::new();
    hasher.update(code_verifier.as_bytes());
    let digest = hasher.finalize();
    let code_challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
    let state_token: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(32)
        .map(char::from)
        .collect();

    let mut url = Url::parse(&authorize_url).map_err(|e| e.to_string())?;
    url.query_pairs_mut()
        .append_pair("client_id", &google_client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", &provider.scopes.join(" "))
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("code_challenge", &code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state_token);

    Ok((url.to_string(), state_token, code_verifier))
}

pub fn parse_oauth_callback(redirect_url: &str) -> Result<(String, String), String> {
    let url = Url::parse(redirect_url).map_err(|_| "invalid redirect_url".to_string())?;
    let code = url
        .query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.to_string())
        .unwrap_or_default();
    let state = url
        .query_pairs()
        .find(|(key, _)| key == "state")
        .map(|(_, value)| value.to_string())
        .unwrap_or_default();
    let error = url
        .query_pairs()
        .find(|(key, _)| key == "error")
        .map(|(_, value)| value.to_string())
        .unwrap_or_default();

    if !error.is_empty() {
        return Err(format!("oauth error: {}", error));
    }
    if code.is_empty() || state.is_empty() {
        return Err("missing code or state in redirect_url".to_string());
    }
    Ok((code, state))
}

pub async fn exchange_code_for_tokens(
    client: &reqwest::Client,
    code: &str,
    code_verifier: &str,
) -> Result<TokenResponse, String> {
    let provider = provider_config(None, OAuthProvider::Antigravity);
    let google_client_id =
        required_config(&provider.client_id, "oauth.providers.antigravity.client_id")?;
    let google_client_secret = required_config(
        &provider.client_secret,
        "oauth.providers.antigravity.client_secret",
    )?;
    let redirect_uri = required_config(
        &provider.redirect_uri,
        "oauth.providers.antigravity.redirect_uri",
    )?;
    let token_url = required_config(&provider.token_url, "oauth.providers.antigravity.token_url")?;
    let params = [
        ("client_id", google_client_id.as_str()),
        ("client_secret", google_client_secret.as_str()),
        ("code", code),
        ("code_verifier", code_verifier),
        ("grant_type", "authorization_code"),
        ("redirect_uri", redirect_uri.as_str()),
    ];

    let resp = client
        .post(token_url)
        .form(&params)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("token exchange failed: {}", body));
    }

    resp.json::<TokenResponse>()
        .await
        .map_err(|e| e.to_string())
}

pub async fn refresh_access_token(
    client: &reqwest::Client,
    refresh_token: &str,
) -> Result<TokenResponse, String> {
    let provider = provider_config(None, OAuthProvider::Antigravity);
    let google_client_id =
        required_config(&provider.client_id, "oauth.providers.antigravity.client_id")?;
    let google_client_secret = required_config(
        &provider.client_secret,
        "oauth.providers.antigravity.client_secret",
    )?;
    let token_url = required_config(&provider.token_url, "oauth.providers.antigravity.token_url")?;
    let params = [
        ("client_id", google_client_id.as_str()),
        ("client_secret", google_client_secret.as_str()),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];

    let resp = client
        .post(token_url)
        .form(&params)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("token refresh failed: {}", body));
    }

    resp.json::<TokenResponse>()
        .await
        .map_err(|e| e.to_string())
}

pub async fn get_user_email(
    client: &reqwest::Client,
    access_token: &str,
) -> Result<String, String> {
    let resp = client
        .get(GOOGLE_USER_INFO_URL)
        .bearer_auth(access_token)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("failed to get user info: {}", body));
    }
    let value: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    value
        .get("email")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "user info missing email".to_string())
}

pub async fn discover_project_id(
    client: &reqwest::Client,
    access_token: &str,
) -> Result<String, String> {
    discover_project_id_from(client, access_token, ANTIGRAVITY_PROJECT_ENDPOINT).await
}

async fn discover_project_id_from(
    client: &reqwest::Client,
    access_token: &str,
    endpoint: &str,
) -> Result<String, String> {
    let onboard_url = format!("{}/v1internal:onboardUser", endpoint);
    let mut tier_id = "legacy-tier".to_string();
    let mut load_error = String::new();

    match load_code_assist_from(client, access_token, endpoint).await {
        Ok(value) => {
            if let Some(project_id) = project_id_from_load_response(&value) {
                return Ok(project_id);
            }
            tier_id = default_tier_id(&value).unwrap_or(tier_id);
        }
        Err(err) => load_error = err,
    }

    let onboard_body = serde_json::json!({
        "tier_id": tier_id,
        "metadata": antigravity_metadata(),
    });
    let mut onboard_error = "onboardUser did not return a project".to_string();
    for attempt in 0..5 {
        let response = project_request(client, &onboard_url, access_token)
            .json(&onboard_body)
            .timeout(Duration::from_secs(30))
            .send()
            .await;
        match response {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<serde_json::Value>().await {
                    Ok(value) if value.get("done").and_then(|v| v.as_bool()) == Some(true) => {
                        return project_id_from_onboard_response(&value).ok_or_else(|| {
                            "onboardUser completed without returning a Cloud Code project ID"
                                .to_string()
                        });
                    }
                    Ok(_) => {
                        onboard_error = "onboardUser operation is still in progress".to_string();
                    }
                    Err(err) => {
                        onboard_error = format!("could not parse onboardUser response: {err}")
                    }
                }
            }
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                onboard_error = format!("onboardUser returned {status}: {body}");
            }
            Err(err) => onboard_error = format!("onboardUser request failed: {err}"),
        }
        if attempt < 4 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    Err(format!(
        "could not resolve a Cloud Code project (loadCodeAssist: {}; onboardUser: {})",
        if load_error.is_empty() {
            "no project was assigned".to_string()
        } else {
            load_error
        },
        onboard_error
    ))
}

pub(crate) async fn load_code_assist(
    client: &reqwest::Client,
    access_token: &str,
) -> Result<serde_json::Value, String> {
    load_code_assist_from(client, access_token, ANTIGRAVITY_PROJECT_ENDPOINT).await
}

async fn load_code_assist_from(
    client: &reqwest::Client,
    access_token: &str,
    endpoint: &str,
) -> Result<serde_json::Value, String> {
    let url = format!("{}/v1internal:loadCodeAssist", endpoint);
    let resp = project_request(client, &url, access_token)
        .json(&serde_json::json!({ "metadata": antigravity_metadata() }))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|err| format!("loadCodeAssist request failed: {err}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("loadCodeAssist returned {status}: {body}"));
    }
    resp.json::<serde_json::Value>()
        .await
        .map_err(|err| format!("could not parse loadCodeAssist response: {err}"))
}

fn project_request(
    client: &reqwest::Client,
    url: &str,
    access_token: &str,
) -> reqwest::RequestBuilder {
    client
        .post(url)
        .bearer_auth(access_token)
        .header("User-Agent", antigravity_user_agent())
}

fn project_id_from_load_response(value: &serde_json::Value) -> Option<String> {
    project_id_from_value(value.get("cloudaicompanionProject")?)
}

fn project_id_from_onboard_response(value: &serde_json::Value) -> Option<String> {
    project_id_from_value(value.pointer("/response/cloudaicompanionProject")?)
}

fn project_id_from_value(value: &serde_json::Value) -> Option<String> {
    let project_id = value
        .as_str()
        .or_else(|| value.get("id").and_then(|id| id.as_str()))?
        .trim();
    (!project_id.is_empty()).then(|| project_id.to_string())
}

fn default_tier_id(value: &serde_json::Value) -> Option<String> {
    value
        .get("allowedTiers")?
        .as_array()?
        .iter()
        .find(|tier| tier.get("isDefault").and_then(|v| v.as_bool()) == Some(true))?
        .get("id")?
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn antigravity_metadata() -> serde_json::Value {
    let platform = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "x86_64") => 1,
        ("macos", "aarch64") => 2,
        ("linux", "x86_64") => 3,
        ("linux", "aarch64") => 4,
        ("windows", "x86_64") => 5,
        _ => 0,
    };
    serde_json::json!({
        "ideType": 9,
        "platform": platform,
        "pluginType": 2
    })
}

pub fn save_auth(
    state: &crate::AppState,
    email: &str,
    token_resp: &TokenResponse,
    project_id: String,
) -> Result<String, String> {
    if project_id.trim().is_empty() {
        return Err("a Cloud Code project ID is required for Antigravity".to_string());
    }
    let refresh_token = token_resp
        .refresh_token
        .clone()
        .unwrap_or_default()
        .trim()
        .to_string();
    if refresh_token.is_empty() {
        return Err("google oauth did not return a refresh token; retry consent flow".to_string());
    }

    let expires_at = Utc::now() + ChronoDuration::seconds(token_resp.expires_in.max(0));
    let file_name = format!("antigravity-{}.json", sanitize_label(email));
    let auth_dir = state
        .cfg
        .auth_dir
        .clone()
        .unwrap_or_else(|| "/root/dev/yow/io-gateway/auths".to_string());
    let path = std::path::Path::new(&auth_dir).join(file_name);
    std::fs::create_dir_all(&auth_dir).map_err(|e| e.to_string())?;
    let out = serde_json::json!({
        "type": "antigravity",
        "email": email,
        "label": email,
        "refresh_token": refresh_token,
        "access_token": token_resp.access_token,
        "access_token_expires_at": expires_at.to_rfc3339(),
        "project_id": project_id.trim(),
        "last_refresh": Utc::now().to_rfc3339()
    });
    atomic_write_json(&path, &out)?;
    super::accounts::reload_state(state);
    Ok(path.to_string_lossy().to_string())
}

pub async fn ensure_access_token(
    state: &crate::AppState,
    account: &AntigravityAccount,
) -> Result<String, String> {
    let account_key = account
        .file_name
        .as_deref()
        .unwrap_or(account.label.as_str());
    let refresh_lock = crate::account_refresh_lock(state, "antigravity", account_key);
    let _guard = refresh_lock.lock().await;
    let current = state
        .agw_accounts
        .lock()
        .unwrap()
        .iter()
        .find(|candidate| candidate.file_name.as_deref() == account.file_name.as_deref())
        .cloned()
        .unwrap_or_else(|| account.clone());

    if let Some(access_token) = current.access_token.as_ref() {
        let still_valid = current
            .access_token_expires_at
            .as_deref()
            .and_then(parse_rfc3339)
            .map(|expires_at| expires_at > Utc::now() + ChronoDuration::seconds(60))
            .unwrap_or(false);
        if still_valid {
            return Ok(access_token.clone());
        }
    }

    let refreshed = refresh_access_token(&state.client, &current.refresh_token).await?;
    persist_refreshed_account(state, &current, &refreshed)?;
    Ok(refreshed.access_token)
}

pub async fn ensure_project_id(
    state: &crate::AppState,
    account: &AntigravityAccount,
    access_token: &str,
) -> Result<String, String> {
    ensure_project_id_from(state, account, access_token, ANTIGRAVITY_PROJECT_ENDPOINT).await
}

async fn ensure_project_id_from(
    state: &crate::AppState,
    account: &AntigravityAccount,
    access_token: &str,
    endpoint: &str,
) -> Result<String, String> {
    let account_key = account
        .file_name
        .as_deref()
        .unwrap_or(account.label.as_str());
    let refresh_lock = crate::account_refresh_lock(state, "antigravity", account_key);
    let _guard = refresh_lock.lock().await;
    let current = state
        .agw_accounts
        .lock()
        .unwrap()
        .iter()
        .find(|candidate| account_matches(candidate, account))
        .cloned()
        .unwrap_or_else(|| account.clone());

    if let Some(project_id) = current
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|project_id| !project_id.is_empty())
    {
        return Ok(project_id.to_string());
    }

    let project_id = discover_project_id_from(&state.client, access_token, endpoint).await?;
    persist_project_id(state, &current, &project_id)?;
    Ok(project_id)
}

fn account_matches(candidate: &AntigravityAccount, account: &AntigravityAccount) -> bool {
    if let Some(file_name) = account.file_name.as_deref() {
        candidate.file_name.as_deref() == Some(file_name)
    } else {
        candidate.email == account.email
    }
}

fn persist_project_id(
    state: &crate::AppState,
    account: &AntigravityAccount,
    project_id: &str,
) -> Result<(), String> {
    let project_id = project_id.trim();
    if project_id.is_empty() {
        return Err("Antigravity project discovery returned an empty project ID".to_string());
    }

    if let Some(file_name) = account.file_name.as_deref() {
        let auth_dir = state
            .cfg
            .auth_dir
            .clone()
            .unwrap_or_else(|| "/root/dev/yow/io-gateway/auths".to_string());
        let path = std::path::Path::new(&auth_dir).join(file_name);
        let data = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let mut value: serde_json::Value =
            serde_json::from_str(&data).map_err(|e| e.to_string())?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| "Antigravity account file is not a JSON object".to_string())?;
        if object.get("type").and_then(|v| v.as_str()) != Some("antigravity") {
            return Err("Antigravity account file has an unexpected provider type".to_string());
        }
        object.insert(
            "project_id".to_string(),
            serde_json::Value::String(project_id.to_string()),
        );
        atomic_write_json_value(&path, &value)?;
    }

    let mut accounts = state.agw_accounts.lock().unwrap();
    if let Some(current) = accounts
        .iter_mut()
        .find(|candidate| account_matches(candidate, account))
    {
        current.project_id = Some(project_id.to_string());
    }
    Ok(())
}

fn persist_refreshed_account(
    state: &crate::AppState,
    account: &AntigravityAccount,
    token_resp: &TokenResponse,
) -> Result<(), String> {
    let Some(file_name) = account.file_name.as_ref() else {
        return Ok(());
    };

    let auth_dir = state
        .cfg
        .auth_dir
        .clone()
        .unwrap_or_else(|| "/root/dev/yow/io-gateway/auths".to_string());
    let path = std::path::Path::new(&auth_dir).join(file_name);
    let data = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut value: serde_json::Value = serde_json::from_str(&data).map_err(|e| e.to_string())?;
    let expires_at =
        (Utc::now() + ChronoDuration::seconds(token_resp.expires_in.max(0))).to_rfc3339();

    if let serde_json::Value::Object(map) = &mut value {
        map.insert(
            "access_token".to_string(),
            serde_json::Value::String(token_resp.access_token.clone()),
        );
        map.insert(
            "access_token_expires_at".to_string(),
            serde_json::Value::String(expires_at.clone()),
        );
        map.insert(
            "last_refresh".to_string(),
            serde_json::Value::String(Utc::now().to_rfc3339()),
        );
        if let Some(refresh_token) = token_resp.refresh_token.as_ref() {
            map.insert(
                "refresh_token".to_string(),
                serde_json::Value::String(refresh_token.clone()),
            );
        }
    }

    atomic_write_json_value(&path, &value)?;

    let mut accounts = state.agw_accounts.lock().unwrap();
    if let Some(current) = accounts
        .iter_mut()
        .find(|current| current.file_name.as_deref() == Some(file_name.as_str()))
    {
        current.access_token = Some(token_resp.access_token.clone());
        current.access_token_expires_at = Some(expires_at);
        if let Some(refresh_token) = token_resp.refresh_token.as_ref() {
            current.refresh_token = refresh_token.clone();
        }
    }

    Ok(())
}

fn atomic_write_json(path: &std::path::Path, value: &serde_json::Value) -> Result<(), String> {
    super::super::atomic_write_json(path, value)
}

fn atomic_write_json_value(
    path: &std::path::Path,
    value: &serde_json::Value,
) -> Result<(), String> {
    super::super::atomic_write_json(path, value)
}

pub fn antigravity_user_agent() -> String {
    ANTIGRAVITY_USER_AGENT.to_string()
}

fn parse_rfc3339(value: &str) -> Option<chrono::DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn sanitize_label(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn required_config(value: &Option<String>, field_name: &str) -> Result<String, String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string())
        .ok_or_else(|| format!("{} is required for Antigravity OAuth", field_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Router};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use uuid::Uuid;

    #[tokio::test]
    async fn project_discovery_uses_antigravity_metadata_and_polls_onboarding() {
        let captured = Arc::new(Mutex::new(Vec::<(
            String,
            axum::http::HeaderMap,
            serde_json::Value,
        )>::new()));
        let captured_requests = captured.clone();
        let onboard_calls = Arc::new(AtomicUsize::new(0));
        let onboard_call_count = onboard_calls.clone();
        let router = Router::new().route(
            "/:endpoint",
            post(
                move |axum::extract::Path(endpoint): axum::extract::Path<String>,
                      headers: axum::http::HeaderMap,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let captured = captured_requests.clone();
                    let calls = onboard_call_count.clone();
                    async move {
                        if endpoint == "v1internal:loadCodeAssist" {
                            captured
                                .lock()
                                .unwrap()
                                .push(("load".to_string(), headers, body));
                            axum::Json(serde_json::json!({
                                "allowedTiers": [{"id":"free-tier","isDefault":true}]
                            }))
                        } else {
                            captured
                                .lock()
                                .unwrap()
                                .push(("onboard".to_string(), headers, body));
                            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                                axum::Json(
                                    serde_json::json!({"done":false,"name":"operations/test"}),
                                )
                            } else {
                                axum::Json(serde_json::json!({
                                    "done":true,
                                    "response":{"cloudaicompanionProject":{"id":"real-project"}}
                                }))
                            }
                        }
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let project_id =
            discover_project_id_from(&reqwest::Client::new(), "mock-access-token", &endpoint)
                .await
                .unwrap();

        assert_eq!(project_id, "real-project");
        assert_eq!(onboard_calls.load(Ordering::SeqCst), 2);
        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 3);
        assert_eq!(captured[0].0, "load");
        assert_eq!(captured[0].2["metadata"], antigravity_metadata());
        assert_eq!(captured[1].2["tier_id"], "free-tier");
        assert_eq!(captured[1].2["metadata"], antigravity_metadata());
        for (_, headers, _) in captured.iter() {
            assert_eq!(
                headers
                    .get("user-agent")
                    .and_then(|value| value.to_str().ok()),
                Some(antigravity_user_agent().as_str())
            );
            assert_eq!(
                headers
                    .get("content-type")
                    .and_then(|value| value.to_str().ok()),
                Some("application/json")
            );
            assert!(headers.get("client-metadata").is_none());
            assert!(headers.get("x-goog-api-client").is_none());
        }
        drop(captured);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn existing_accounts_without_project_are_repaired_and_persisted_once() {
        let directory =
            std::env::temp_dir().join(format!("io-gateway-antigravity-project-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let file_name = "antigravity-test-example.test.json";
        std::fs::write(
            directory.join(file_name),
            serde_json::json!({
                "type":"antigravity",
                "email":"test@example.test",
                "label":"test@example.test",
                "refresh_token":"mock-refresh-token",
                "project_id":null
            })
            .to_string(),
        )
        .unwrap();

        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let router = Router::new().route(
            "/v1internal:loadCodeAssist",
            post(move || {
                let requests = request_count.clone();
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "cloudaicompanionProject":{"id":"repaired-project"}
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let state =
            crate::test_app_state_with_auth_dir(Some(directory.to_string_lossy().to_string()));
        let account = AntigravityAccount {
            email: "test@example.test".to_string(),
            label: "test@example.test".to_string(),
            refresh_token: "mock-refresh-token".to_string(),
            file_name: Some(file_name.to_string()),
            enabled: true,
            ..Default::default()
        };
        state.agw_accounts.lock().unwrap().push(account.clone());

        let first = ensure_project_id_from(&state, &account, "mock-access-token", &endpoint)
            .await
            .unwrap();
        let second = ensure_project_id_from(&state, &account, "mock-access-token", &endpoint)
            .await
            .unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.join(file_name)).unwrap()).unwrap();

        assert_eq!(first, "repaired-project");
        assert_eq!(second, "repaired-project");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        assert_eq!(saved["project_id"], "repaired-project");
        assert_eq!(
            state.agw_accounts.lock().unwrap()[0].project_id.as_deref(),
            Some("repaired-project")
        );

        server.abort();
        let _ = server.await;
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn antigravity_metadata_uses_known_enum_values() {
        let metadata = antigravity_metadata();
        assert_eq!(metadata["ideType"], 9);
        assert_eq!(metadata["pluginType"], 2);
        assert!(metadata["platform"]
            .as_i64()
            .is_some_and(|platform| (1..=5).contains(&platform)));
        assert_eq!(
            ANTIGRAVITY_ENDPOINTS,
            &["https://daily-cloudcode-pa.googleapis.com"]
        );
        assert_eq!(
            antigravity_user_agent(),
            "antigravity/hub/2.33.0 darwin/arm64"
        );
    }
}
