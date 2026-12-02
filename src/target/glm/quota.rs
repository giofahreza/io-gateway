use serde::Serialize;
use serde_json::{json, Value};
use std::time::Duration;

const REQUEST_TIMEOUT_SECS: u64 = 20;

#[derive(Clone, Debug)]
pub struct QuotaCacheEntry {
    pub fetched_at: std::time::Instant,
    pub summary: QuotaSummary,
    pub error: Option<String>,
}

#[derive(Default, Clone, Debug, Serialize)]
pub struct QuotaSummary {
    pub label: String,
    pub file_name: String,
    pub account_type: String,
    pub status_msg: String,
    pub available_models: Vec<ModelInfo>,
    /// Coding Plan usage windows. Empty for pay-as-you-go accounts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<QuotaLimit>,
    /// Balance entries reported by Z.AI for `api_usage` keys (pay-as-you-go).
    /// Empty for `subscription` keys.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub balances: Vec<BalanceEntry>,
    /// Free-form note from the balance fetch (e.g. the precise reason the
    /// endpoint returned no usable data). Useful for the dashboard card.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance_note: Option<String>,
    pub raw: Value,
}

#[derive(Default, Clone, Debug, Serialize)]
pub struct QuotaLimit {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_text: Option<String>,
}

#[derive(Default, Clone, Debug, Serialize)]
pub struct BalanceEntry {
    pub currency: String,
    pub total_balance: String,
    pub granted_balance: String,
    pub topped_up_balance: String,
}

#[derive(Default, Clone, Debug, Serialize)]
pub struct ModelInfo {
    pub model_id: String,
    pub display_name: String,
    pub owned_by: String,
}

pub async fn get_quota_summaries(state: &crate::AppState) -> Vec<Value> {
    let accounts = state.glm_accounts.lock().unwrap().clone();
    let now = std::time::Instant::now();
    let mut results = Vec::with_capacity(accounts.len());

    for account in &accounts {
        let key = cache_key(account);
        let cached = {
            let cache = state.glm_quota_cache.lock().unwrap();
            cache.get(&key).cloned()
        };

        let entry = if let Some(cached) = cached {
            if crate::quota_cache_entry_is_fresh(now, cached.fetched_at, &cached.summary) {
                cached
            } else {
                let fetched = fetch_account_quota(&state.client, account).await;
                let mut cache = state.glm_quota_cache.lock().unwrap();
                cache.insert(key.clone(), fetched.clone());
                fetched
            }
        } else {
            let fetched = fetch_account_quota(&state.client, account).await;
            let mut cache = state.glm_quota_cache.lock().unwrap();
            cache.insert(key.clone(), fetched.clone());
            fetched
        };

        if let Some(err) = entry.error {
            // A model-catalog failure must not hide a successful balance or
            // Coding Plan quota fetch. Keep all usable account data visible
            // and let the dashboard place this diagnostic under Attention
            // needed.
            let mut payload = summary_json(&entry.summary);
            if let serde_json::Value::Object(map) = &mut payload {
                map.insert("error".to_string(), serde_json::Value::String(err));
            }
            results.push(payload);
        } else {
            results.push(summary_json(&entry.summary));
        }
    }

    results
}

fn summary_json(summary: &QuotaSummary) -> Value {
    let mut payload = json!({
        "label": summary.label,
        "file_name": summary.file_name,
        "account_type": summary.account_type,
        "status_msg": summary.status_msg,
        "available_models": summary.available_models,
        "balances": summary.balances,
        "limits": summary.limits,
        "raw": summary.raw,
    });
    if let Some(note) = summary.balance_note.as_ref() {
        if let serde_json::Value::Object(map) = &mut payload {
            map.insert(
                "balance_note".to_string(),
                serde_json::Value::String(note.clone()),
            );
        }
    }
    payload
}

fn cache_key(account: &super::accounts::GlmAccount) -> String {
    account
        .file_name
        .clone()
        .unwrap_or_else(|| account.label.clone())
}

async fn fetch_account_quota(
    client: &reqwest::Client,
    account: &super::accounts::GlmAccount,
) -> QuotaCacheEntry {
    let is_api_usage = !account.is_subscription();
    let models_result = fetch_models(client, account).await;
    let (models, raw, error) = match models_result {
        Ok((models, raw)) => (models, raw, None),
        Err(err) => (Vec::new(), Value::Null, Some(err)),
    };

    let official_host = official_api_host(&account.openai_base_url());
    let mut balances = Vec::new();
    let mut limits = Vec::new();
    let mut balance_note = None;
    let status_msg;
    let mut diagnostic = None;
    let mut raw = raw;

    if is_api_usage {
        if official_host == Some("api.z.ai") {
            match fetch_balance(client, account).await {
                Ok(BalanceResult::Found(entries)) => {
                    balances = entries;
                    status_msg = BALANCE_NOTE_LIVE.to_string();
                }
                Ok(BalanceResult::NotAvailable {
                    user_note,
                    diagnostic: why,
                }) => {
                    balance_note = Some(user_note.to_string());
                    status_msg = user_note.to_string();
                    diagnostic = Some(why);
                }
                Err(why) => {
                    balance_note = Some(BALANCE_NOTE_NO_PUBLIC_ENDPOINT.to_string());
                    status_msg = BALANCE_NOTE_NO_PUBLIC_ENDPOINT.to_string();
                    diagnostic = Some(why);
                }
            }
        } else if official_host.is_some() {
            balance_note = Some(BALANCE_NOTE_LEGACY_BALANCE_UNAVAILABLE.to_string());
            status_msg = BALANCE_NOTE_LEGACY_BALANCE_UNAVAILABLE.to_string();
        } else {
            balance_note = Some(BALANCE_NOTE_CUSTOM_ENDPOINT.to_string());
            status_msg = BALANCE_NOTE_CUSTOM_ENDPOINT.to_string();
        }
    } else if let Some(host) = official_host {
        match fetch_coding_plan_quota(client, account, host).await {
            Ok(PlanQuotaResult::Found {
                plan,
                entries,
                raw: plan_raw,
            }) => {
                limits = entries;
                status_msg = plan
                    .map(|level| format!("{level} Coding Plan usage from Z.AI"))
                    .unwrap_or_else(|| "Coding Plan usage from Z.AI".to_string());
                raw = attach_raw(raw, "coding_plan_quota", plan_raw);
            }
            Ok(PlanQuotaResult::NotAvailable {
                note,
                diagnostic: why,
            }) => {
                status_msg = note;
                diagnostic = Some(why);
            }
            Err(why) => {
                status_msg = BALANCE_NOTE_PLAN_QUOTA_UNAVAILABLE.to_string();
                diagnostic = Some(why);
            }
        }
    } else {
        status_msg = BALANCE_NOTE_CUSTOM_ENDPOINT.to_string();
    }

    let summary = QuotaSummary {
        label: account.label.clone(),
        file_name: account.file_name.clone().unwrap_or_default(),
        account_type: account.normalized_account_type(),
        status_msg: status_msg.clone(),
        available_models: models,
        limits,
        balances,
        balance_note,
        raw: enrich_raw_with_balance_diagnostic(raw, account, diagnostic.as_deref()),
    };

    QuotaCacheEntry {
        fetched_at: std::time::Instant::now(),
        summary,
        error,
    }
}

async fn fetch_models(
    client: &reqwest::Client,
    account: &super::accounts::GlmAccount,
) -> Result<(Vec<ModelInfo>, Value), String> {
    let base = account.openai_base_url();
    let url = models_url(&base);
    let resp = client
        .get(&url)
        .header(
            "Authorization",
            format!("Bearer {}", account.api_key.trim()),
        )
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|e| format!("GLM models request to {} failed: {}", url, e))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("GLM models body read failed: {}", e))?;
    if !status.is_success() {
        return Err(format!(
            "GLM models at {} returned {}: {}",
            url,
            status,
            truncate(&text, 240)
        ));
    }
    let raw: Value =
        serde_json::from_str(&text).map_err(|e| format!("GLM models JSON parse failed: {}", e))?;
    Ok((extract_models(&raw), raw))
}

fn models_url(base_url: &str) -> String {
    let base = super::api::normalize_base_url(Some(base_url));
    if base.ends_with("/models") {
        return base;
    }
    if let Some(stripped) = base.strip_suffix("/chat/completions") {
        return format!("{}/models", stripped.trim_end_matches('/'));
    }
    format!("{}/models", base)
}

/// Outcome of attempting to fetch a Z.AI PAYG balance.
pub enum BalanceResult {
    Found(Vec<BalanceEntry>),
    /// The static str is user-facing copy; the diagnostic stays in the
    /// admin-only raw payload for troubleshooting.
    NotAvailable {
        user_note: &'static str,
        diagnostic: String,
    },
}

/// User-facing copy for the dashboard when balance is available.
const BALANCE_NOTE_LIVE: &str = "Live balance from Z.AI billing endpoint";

const BALANCE_NOTE_NO_PUBLIC_ENDPOINT: &str =
    "Z.AI did not report an available balance for this API key. Check the account's Z.AI billing page.";
const BALANCE_NOTE_LEGACY_BALANCE_UNAVAILABLE: &str =
    "Live PAYG balance is currently available only for api.z.ai accounts.";
const BALANCE_NOTE_CUSTOM_ENDPOINT: &str =
    "Z.AI balance and Coding Plan quota are not queried for custom API hosts.";
const BALANCE_NOTE_PLAN_QUOTA_UNAVAILABLE: &str =
    "Z.AI did not report Coding Plan quota for this account.";
const BALANCE_NOTE_PLAN_NOT_FOUND: &str =
    "No active GLM Coding Plan quota was reported for this account.";

const RESET_PACKAGE_PATH: &str = "/api/biz/customer-package-reset/list?targetType=PERSONAL";
const PAYG_BALANCE_PATH: &str = "/api/platform-charge-zai/business/accountBalance";
const CODING_PLAN_QUOTA_PATH: &str = "/api/monitor/usage/quota/limit";

#[derive(Debug)]
enum PlanQuotaResult {
    Found {
        plan: Option<String>,
        entries: Vec<QuotaLimit>,
        raw: Value,
    },
    NotAvailable {
        note: String,
        diagnostic: String,
    },
}

pub async fn fetch_balance(
    client: &reqwest::Client,
    account: &super::accounts::GlmAccount,
) -> Result<BalanceResult, String> {
    // Keep this second check even though the summary fetcher also checks the
    // host. Credentials must never be forwarded to a user-configured endpoint.
    if official_api_host(&account.openai_base_url()) != Some("api.z.ai") {
        return Ok(BalanceResult::NotAvailable {
            user_note: BALANCE_NOTE_CUSTOM_ENDPOINT,
            diagnostic: "PAYG balance probe skipped for a non api.z.ai host".to_string(),
        });
    }

    let origin = "https://api.z.ai";
    let package_url = format!("{origin}{RESET_PACKAGE_PATH}");
    let package = match vendor_get_json(client, &package_url, &account.api_key).await {
        Ok(value) => value,
        Err(err) => {
            return Ok(BalanceResult::NotAvailable {
                user_note: BALANCE_NOTE_NO_PUBLIC_ENDPOINT,
                diagnostic: err,
            });
        }
    };
    if let Some(message) = upstream_error(&package) {
        return Ok(BalanceResult::NotAvailable {
            user_note: BALANCE_NOTE_NO_PUBLIC_ENDPOINT,
            diagnostic: format!("customer package lookup failed: {message}"),
        });
    }
    let Some(customer_id) = find_customer_id(&package) else {
        return Ok(BalanceResult::NotAvailable {
            user_note: BALANCE_NOTE_NO_PUBLIC_ENDPOINT,
            diagnostic: "customer package lookup did not include customerId".to_string(),
        });
    };

    let balance_url = format!("{origin}{PAYG_BALANCE_PATH}");
    let balance = match vendor_post_json(
        client,
        &balance_url,
        &account.api_key,
        json!({"customerId": customer_id}),
    )
    .await
    {
        Ok(value) => value,
        Err(err) => {
            return Ok(BalanceResult::NotAvailable {
                user_note: BALANCE_NOTE_NO_PUBLIC_ENDPOINT,
                diagnostic: err,
            });
        }
    };
    if let Some(message) = upstream_error(&balance) {
        return Ok(BalanceResult::NotAvailable {
            user_note: BALANCE_NOTE_NO_PUBLIC_ENDPOINT,
            diagnostic: format!("billing balance lookup failed: {message}"),
        });
    }
    let mut entries = parse_balance_response(&balance);
    for entry in &mut entries {
        if entry.currency.is_empty() {
            entry.currency = "USD".to_string();
        }
    }
    if entries.is_empty() {
        return Ok(BalanceResult::NotAvailable {
            user_note: BALANCE_NOTE_NO_PUBLIC_ENDPOINT,
            diagnostic: "billing endpoint returned no recognized balance fields".to_string(),
        });
    }
    Ok(BalanceResult::Found(entries))
}

async fn fetch_coding_plan_quota(
    client: &reqwest::Client,
    account: &super::accounts::GlmAccount,
    host: &str,
) -> Result<PlanQuotaResult, String> {
    if !matches!(host, "api.z.ai" | "open.bigmodel.cn") {
        return Err("Coding Plan probe skipped for a non-allowlisted host".to_string());
    }
    let url = format!("https://{host}{CODING_PLAN_QUOTA_PATH}");
    let value = vendor_get_json(client, &url, &account.api_key).await?;
    if let Some(message) = upstream_error(&value) {
        if coding_plan_not_found(&message) {
            return Ok(PlanQuotaResult::NotAvailable {
                note: BALANCE_NOTE_PLAN_NOT_FOUND.to_string(),
                diagnostic: message,
            });
        }
        return Ok(PlanQuotaResult::NotAvailable {
            note: BALANCE_NOTE_PLAN_QUOTA_UNAVAILABLE.to_string(),
            diagnostic: message,
        });
    }
    let Some(data) = value.get("data").and_then(Value::as_object) else {
        return Ok(PlanQuotaResult::NotAvailable {
            note: BALANCE_NOTE_PLAN_QUOTA_UNAVAILABLE.to_string(),
            diagnostic: "Coding Plan quota response did not contain a data object".to_string(),
        });
    };
    let limits = data
        .get("limits")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(parse_plan_limit)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if limits.is_empty() {
        return Ok(PlanQuotaResult::NotAvailable {
            note: BALANCE_NOTE_PLAN_QUOTA_UNAVAILABLE.to_string(),
            diagnostic: "Coding Plan quota response did not contain recognized limits".to_string(),
        });
    }
    Ok(PlanQuotaResult::Found {
        plan: data
            .get("level")
            .and_then(Value::as_str)
            .map(str::to_string),
        entries: limits,
        raw: value,
    })
}

async fn vendor_get_json(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
) -> Result<Value, String> {
    let response = client
        .get(url)
        .header("Authorization", format!("Bearer {}", api_key.trim()))
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|_| format!("request to {url} failed"))?;
    parse_vendor_response(response, url).await
}

async fn vendor_post_json(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    payload: Value,
) -> Result<Value, String> {
    let response = client
        .post(url)
        .header("Authorization", format!("Bearer {}", api_key.trim()))
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .json(&payload)
        .send()
        .await
        .map_err(|_| format!("request to {url} failed"))?;
    parse_vendor_response(response, url).await
}

async fn parse_vendor_response(response: reqwest::Response, url: &str) -> Result<Value, String> {
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|_| format!("response body read failed from {url}"))?;
    if !status.is_success() {
        return Err(format!("{url} returned HTTP {status}"));
    }
    serde_json::from_str(&text).map_err(|_| format!("{url} returned invalid JSON"))
}

fn upstream_error(value: &Value) -> Option<String> {
    if value.get("success").and_then(Value::as_bool) == Some(false) {
        return value
            .get("msg")
            .or_else(|| value.get("message"))
            .and_then(Value::as_str)
            .map(|message| truncate(message, 160))
            .or_else(|| Some("upstream reported an unsuccessful response".to_string()));
    }
    None
}

fn coding_plan_not_found(message: &str) -> bool {
    let normalized = message.to_ascii_lowercase();
    let identifies_plan = normalized.contains("coding plan");
    identifies_plan
        && (normalized.contains("not exist")
            || normalized.contains("not found")
            || normalized.contains("no active")
            || message.contains("当前用户不存在"))
}

fn official_api_host(base_url: &str) -> Option<&'static str> {
    let parsed = reqwest::Url::parse(base_url).ok()?;
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some_and(|port| port != 443)
    {
        return None;
    }
    match parsed.host_str()?.to_ascii_lowercase().as_str() {
        "api.z.ai" => Some("api.z.ai"),
        "open.bigmodel.cn" => Some("open.bigmodel.cn"),
        _ => None,
    }
}

fn find_customer_id(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(id) = map.get("customerId").and_then(scalar_string) {
                return Some(id);
            }
            map.values().find_map(find_customer_id)
        }
        Value::Array(items) => items.iter().find_map(find_customer_id),
        _ => None,
    }
}

fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) if !value.trim().is_empty() => Some(value.trim().to_string()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn parse_plan_limit(value: &Value) -> Option<QuotaLimit> {
    let unit = value.get("unit").and_then(Value::as_u64);
    let raw_type = value.get("type").and_then(Value::as_str).unwrap_or("quota");
    let label = match unit {
        Some(3) => "5-hour token quota".to_string(),
        Some(5) => "Monthly tool-call quota".to_string(),
        Some(unit) => format!("{raw_type} (unit {unit})"),
        None => raw_type.replace('_', " ").to_ascii_lowercase(),
    };
    let used_percent = value.get("percentage").and_then(Value::as_f64);
    let used_count = value.get("currentValue").and_then(scalar_string);
    let limit_count = value.get("usage").and_then(scalar_string);
    let remaining_count = value.get("remaining").and_then(scalar_string);
    let reset_ms = value.get("nextResetTime").and_then(Value::as_i64);
    let reset_at = reset_ms.and_then(|ms| {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms).map(|time| time.to_rfc3339())
    });
    let reset_label = reset_ms.and_then(|ms| {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
            .map(|time| format!("resets {} UTC", time.format("%Y-%m-%d %H:%M")))
    });
    Some(QuotaLimit {
        label,
        used_percent,
        remaining_percent: used_percent.map(|percent| (100.0 - percent).clamp(0.0, 100.0)),
        reset_at,
        reset_label,
        used_text: used_count,
        limit_text: limit_count,
        remaining_text: remaining_count,
    })
}

fn attach_raw(raw: Value, key: &str, value: Value) -> Value {
    let mut payload = match raw {
        Value::Object(map) => Value::Object(map),
        other => {
            let mut map = serde_json::Map::new();
            map.insert("models".to_string(), other);
            Value::Object(map)
        }
    };
    if let Value::Object(map) = &mut payload {
        map.insert(key.to_string(), value);
    }
    payload
}

/// Decorate the raw payload with the operator-only balance diagnostic so
/// the dashboard JSON still records which probe path failed without
/// leaking the URL onto the user-facing card.
fn enrich_raw_with_balance_diagnostic(
    raw: Value,
    account: &super::accounts::GlmAccount,
    diagnostic: Option<&str>,
) -> Value {
    let Some(diagnostic) = diagnostic else {
        return raw;
    };
    let mut payload = match raw {
        Value::Object(map) => Value::Object(map),
        other => {
            let mut map = serde_json::Map::new();
            map.insert("value".to_string(), other);
            Value::Object(map)
        }
    };
    if let Value::Object(map) = &mut payload {
        map.insert(
            "balance_diagnostic".to_string(),
            Value::String(diagnostic.to_string()),
        );
        map.insert(
            "balance_account_type".to_string(),
            Value::String(account.normalized_account_type()),
        );
    }
    payload
}

fn parse_balance_response(value: &Value) -> Vec<BalanceEntry> {
    // OpenAI-style: balance_infos array of {currency,total_balance,granted_balance,topped_up_balance}
    // Z.AI-style: {"data":{"balance":"…","currency":"…",...}} or a top-level fields map.
    if let Some(arr) = value.get("balance_infos").and_then(|v| v.as_array()) {
        let mut out = Vec::new();
        for item in arr {
            let total_balance = first_string(
                item,
                &["total_balance", "totalBalance", "balance", "available"],
            );
            if total_balance.is_empty() {
                continue;
            }
            out.push(BalanceEntry {
                currency: string_field(item, "currency"),
                total_balance,
                granted_balance: string_field(item, "granted_balance"),
                topped_up_balance: string_field(item, "topped_up_balance"),
            });
        }
        return out;
    }
    if let Some(data) = value.get("data") {
        let nested = parse_balance_response(data);
        if !nested.is_empty() {
            return nested;
        }
    }
    // Single-balance map response
    if value.get("total_balance").is_some()
        || value.get("totalBalance").is_some()
        || value.get("balance").is_some()
    {
        let total_balance = first_string(
            value,
            &["total_balance", "totalBalance", "balance", "available"],
        );
        if total_balance.is_empty() {
            return Vec::new();
        }
        return vec![BalanceEntry {
            currency: string_field(value, "currency"),
            total_balance,
            granted_balance: first_string(value, &["granted_balance", "granted", "free"]),
            topped_up_balance: first_string(value, &["topped_up_balance", "topped_up", "paid"]),
        }];
    }
    Vec::new()
}

fn first_string(value: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(found) = value.get(*key).and_then(scalar_string) {
            return found;
        }
    }
    String::new()
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn truncate(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn extract_models(value: &Value) -> Vec<ModelInfo> {
    let models = value
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| value.get("models").and_then(|v| v.as_array()))
        .or_else(|| value.as_array());

    models
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let model_id = model
                .get("id")
                .or_else(|| model.get("model"))
                .and_then(|v| v.as_str())?;
            Some(ModelInfo {
                model_id: model_id.to_string(),
                display_name: model
                    .get("display_name")
                    .or_else(|| model.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(model_id)
                    .to_string(),
                owned_by: model
                    .get("owned_by")
                    .and_then(|v| v.as_str())
                    .unwrap_or("glm")
                    .to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_models_reads_openai_list() {
        let models = extract_models(&json!({
            "object": "list",
            "data": [
                { "id": "glm-5.2", "owned_by": "zai" },
                { "id": "glm-4.6" }
            ]
        }));

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model_id, "glm-5.2");
        assert_eq!(models[1].display_name, "glm-4.6");
    }

    #[test]
    fn models_url_uses_coding_plan_base() {
        assert_eq!(
            models_url("https://api.z.ai/api/coding/paas/v4"),
            "https://api.z.ai/api/coding/paas/v4/models"
        );
        assert_eq!(
            models_url("https://api.z.ai/api/coding/paas/v4/chat/completions"),
            "https://api.z.ai/api/coding/paas/v4/models"
        );
    }

    #[test]
    fn parse_balance_response_handles_openai_style_array() {
        let raw = json!({
            "is_available": true,
            "balance_infos": [
                {
                    "currency": "CNY",
                    "total_balance": "12.34",
                    "granted_balance": "5.00",
                    "topped_up_balance": "7.34"
                },
                {
                    "currency": "USD",
                    "total_balance": "0",
                    "granted_balance": "0",
                    "topped_up_balance": "0"
                }
            ]
        });
        let entries = parse_balance_response(&raw);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].currency, "CNY");
        assert_eq!(entries[0].total_balance, "12.34");
        assert_eq!(entries[0].granted_balance, "5.00");
        assert_eq!(entries[1].currency, "USD");
    }

    #[test]
    fn parse_balance_response_handles_flat_top_level_balance() {
        let raw = json!({
            "balance": "8.50",
            "currency": "USD",
            "granted": "1.00",
            "topped_up": "7.50"
        });
        let entries = parse_balance_response(&raw);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].currency, "USD");
        assert_eq!(entries[0].total_balance, "8.50");
        assert_eq!(entries[0].granted_balance, "1.00");
        assert_eq!(entries[0].topped_up_balance, "7.50");
    }

    #[test]
    fn parse_balance_response_handles_data_wrapper() {
        let raw = json!({
            "code": 200,
            "data": {
                "balance_infos": [
                    {
                        "currency": "CNY",
                        "total_balance": "100.00",
                        "granted_balance": "0.00",
                        "topped_up_balance": "100.00"
                    }
                ]
            }
        });
        let entries = parse_balance_response(&raw);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].total_balance, "100.00");
    }

    #[test]
    fn parse_balance_response_handles_nested_single_balance() {
        let raw = json!({
            "success": true,
            "data": {"balance": 8.5, "currency": "USD"}
        });
        let entries = parse_balance_response(&raw);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].total_balance, "8.5");
        assert_eq!(entries[0].currency, "USD");
    }

    #[test]
    fn parse_balance_response_handles_live_zai_billing_payload() {
        let raw = json!({
            "code": 200,
            "success": true,
            "data": {
                "totalBalance": 69.90718829,
                "accountList": [{"type": 10, "balance": 69.90718829, "frozenBalance": 0}]
            }
        });
        let entries = parse_balance_response(&raw);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].total_balance, "69.90718829");
        // The API reports an aggregate. Never sum accountList too, or the
        // displayed amount would be double-counted.
        assert!(entries[0].granted_balance.is_empty());
        assert!(entries[0].topped_up_balance.is_empty());
    }

    #[test]
    fn parses_coding_plan_quota_windows_and_counts() {
        let raw = json!({
            "code": 200,
            "success": true,
            "data": {
                "level": "PRO",
                "limits": [
                    {"unit": 3, "type": "TOKENS_LIMIT", "percentage": 47, "nextResetTime": 1760000000000_i64},
                    {"unit": 5, "type": "TIME_LIMIT", "percentage": 38, "currentValue": 38, "usage": 100, "remaining": 62, "nextResetTime": 1761000000000_i64}
                ]
            }
        });
        let data = raw["data"].as_object().unwrap();
        let limits = data["limits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(parse_plan_limit)
            .collect::<Vec<_>>();
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].label, "5-hour token quota");
        assert_eq!(limits[0].used_percent, Some(47.0));
        assert!(limits[0].reset_at.is_some());
        assert_eq!(limits[1].label, "Monthly tool-call quota");
        assert_eq!(limits[1].used_text.as_deref(), Some("38"));
        assert_eq!(limits[1].limit_text.as_deref(), Some("100"));
        assert_eq!(limits[1].remaining_text.as_deref(), Some("62"));
    }

    #[test]
    fn coding_plan_missing_response_handles_zai_chinese_message() {
        assert!(coding_plan_not_found("当前用户不存在coding plan"));
        assert!(coding_plan_not_found("Coding Plan not found"));
        assert!(!coding_plan_not_found("request timed out"));
        assert!(!coding_plan_not_found(
            "Coding Plan quota service unavailable"
        ));
    }

    #[test]
    fn customer_id_extraction_preserves_large_integer_precision() {
        let response = json!({"data": {"customerId": 82331755979833874_u64}});
        assert_eq!(
            find_customer_id(&response).as_deref(),
            Some("82331755979833874")
        );
    }

    #[test]
    fn parse_balance_response_returns_empty_when_nothing_usable() {
        assert!(parse_balance_response(&json!({"success": false})).is_empty());
        assert!(parse_balance_response(&json!({"balance_infos": []})).is_empty());
        assert!(parse_balance_response(&json!({"data": {"totalBalance": null}})).is_empty());
    }

    #[test]
    fn vendor_quota_host_is_exactly_allowlisted() {
        assert_eq!(
            official_api_host("https://api.z.ai/api/paas/v4"),
            Some("api.z.ai")
        );
        assert_eq!(
            official_api_host("https://open.bigmodel.cn/api/coding/paas/v4"),
            Some("open.bigmodel.cn")
        );
        assert_eq!(official_api_host("https://api.z.ai.evil.example/v1"), None);
        assert_eq!(official_api_host("http://api.z.ai/api/paas/v4"), None);
        assert_eq!(
            official_api_host("https://integrate.api.nvidia.com/v1"),
            None
        );
        assert_eq!(official_api_host("not-a-url"), None);
    }

    #[test]
    fn user_note_does_not_leak_probe_url() {
        // The user-facing copy must never mention an upstream URL or
        // endpoint name. Operators get the probe diagnostic via the
        // `balance_diagnostic` field in the raw payload instead.
        for note in [
            BALANCE_NOTE_LIVE,
            BALANCE_NOTE_NO_PUBLIC_ENDPOINT,
            BALANCE_NOTE_CUSTOM_ENDPOINT,
            BALANCE_NOTE_PLAN_NOT_FOUND,
            BALANCE_NOTE_PLAN_QUOTA_UNAVAILABLE,
        ] {
            assert!(
                !note.contains("http") && !note.contains("/api"),
                "user note leaked an upstream URL: {note:?}"
            );
        }
    }

    #[test]
    fn enrich_raw_attaches_balance_diagnostic_and_account_type() {
        use serde_json::json;
        let account = super::super::accounts::GlmAccount {
            account_id: "id".to_string(),
            label: "lbl".to_string(),
            account_type: "api_usage".to_string(),
            api_key: "k".to_string(),
            base_url: None,
            anthropic_base_url: None,
            file_name: None,
            enabled: true,
        };
        let raw = json!({"data": []});
        let out = enrich_raw_with_balance_diagnostic(
            raw,
            &account,
            Some("https://api.z.ai/api/platform-charge-zai/business/accountBalance returned 401"),
        );
        assert_eq!(
            out["balance_diagnostic"],
            "https://api.z.ai/api/platform-charge-zai/business/accountBalance returned 401"
        );
        assert_eq!(out["balance_account_type"], "api_usage");
        assert!(out["data"].is_array());

        let out2 = enrich_raw_with_balance_diagnostic(json!({"k":"v"}), &account, None);
        assert!(out2.get("balance_diagnostic").is_none());
    }

    #[test]
    fn balance_result_variants_are_distinguishable() {
        // The GLM admin login uses balance_status to drive the modal UX;
        // make sure the variants are spelled stably so the front-end contract
        // stays predictable.
        use super::BalanceResult;
        let found = BalanceResult::Found(Vec::new());
        let missing: BalanceResult = BalanceResult::NotAvailable {
            user_note: "x",
            diagnostic: "y".to_string(),
        };
        match found {
            BalanceResult::Found(_) => {}
            _ => panic!("expected Found variant"),
        }
        match missing {
            BalanceResult::NotAvailable {
                user_note,
                diagnostic,
            } => {
                assert_eq!(user_note, "x");
                assert_eq!(diagnostic, "y");
            }
            _ => panic!("expected NotAvailable variant"),
        }
    }
}
