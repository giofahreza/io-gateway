use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    #[default]
    Custom,
    QwenTokenPlan,
    QwenPayg,
    QwenModelStudio,
}

impl Service {
    pub fn is_qwen_cloud(self) -> bool {
        matches!(self, Self::QwenTokenPlan | Self::QwenPayg)
    }

    pub fn detect(base_url: Option<&str>, anthropic_base_url: Option<&str>) -> Self {
        for value in [base_url, anthropic_base_url].into_iter().flatten() {
            let Some(host) = url::Url::parse(value)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
            else {
                continue;
            };
            if host == "token-plan.maas.qwencloudapi.com" {
                return Self::QwenTokenPlan;
            }
            if host == "maas.qwencloudapi.com" || host.ends_with(".maas.qwencloudapi.com") {
                return Self::QwenPayg;
            }
        }
        Self::Custom
    }

    pub fn display_provider(self) -> &'static str {
        match self {
            Self::QwenTokenPlan | Self::QwenPayg => "qwen",
            Self::Custom | Self::QwenModelStudio => "compatible",
        }
    }

    pub fn default_urls(self) -> (Option<String>, Option<String>) {
        let host = match self {
            Self::Custom | Self::QwenModelStudio => return (None, None),
            Self::QwenTokenPlan => "token-plan",
            Self::QwenPayg => "ap-southeast-1",
        };
        (
            Some(format!(
                "https://{host}.maas.qwencloudapi.com/compatible-mode/v1"
            )),
            Some(format!(
                "https://{host}.maas.qwencloudapi.com/apps/anthropic"
            )),
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Custom => "Compatible API",
            Self::QwenTokenPlan => "Qwen Cloud Token Plan",
            Self::QwenPayg => "Qwen Cloud Pay-as-you-go",
            Self::QwenModelStudio => "Qwen Model Studio",
        }
    }

    pub fn model_studio_base_url(value: &str) -> Result<String, &'static str> {
        let url =
            url::Url::parse(value).map_err(|_| "Enter a valid Qwen Model Studio workspace URL")?;
        let host = url
            .host_str()
            .ok_or("Enter a valid Qwen Model Studio workspace URL")?;
        let local_http = url.scheme() == "http"
            && (host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback()));
        let workspace_host = {
            let labels: Vec<_> = host.split('.').collect();
            labels.len() == 5
                && !labels[0].is_empty()
                && !labels[1].is_empty()
                && labels[2..]
                    .iter()
                    .zip(["maas", "aliyuncs", "com"])
                    .all(|(actual, expected)| actual.eq_ignore_ascii_case(expected))
        };
        let official_workspace =
            url.scheme() == "https" && workspace_host && url.port_or_known_default() == Some(443);
        if (!official_workspace && !local_http)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !matches!(url.path(), "" | "/")
        {
            return Err("Qwen Model Studio URL must be a documented workspace origin using HTTPS");
        }
        Ok(value.trim_end_matches('/').to_string())
    }

    pub fn token_plan_media_base_url(value: &str) -> Result<String, &'static str> {
        let url = url::Url::parse(value).map_err(|_| "Enter a valid Qwen Token Plan API URL")?;
        let official_host = url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("token-plan.maas.qwencloudapi.com"));
        let official_url =
            url.scheme() == "https" && official_host && url.port_or_known_default() == Some(443);
        if !official_url
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !matches!(url.path(), "/compatible-mode/v1" | "/compatible-mode/v1/")
        {
            return Err("Qwen Token Plan media requires its compatible-mode API URL");
        }
        Ok(url.origin().ascii_serialization())
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatibleAccount {
    #[serde(default)]
    pub service: Service,
    #[serde(default, skip_serializing)]
    pub console_cookie: Option<String>,
    #[serde(default, skip_serializing)]
    pub cloud_auth: Option<super::cloud_auth::Credentials>,
    pub account_id: String,
    pub label: String,
    // Credentials are only written explicitly by admin::save; never serialize them to clients.
    #[serde(skip_serializing)]
    pub api_key: String,
    pub base_url: Option<String>,
    pub anthropic_base_url: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(skip)]
    pub file_name: Option<String>,
    #[serde(skip)]
    pub enabled: bool,
}

impl CompatibleAccount {
    pub fn qwen_media_origin(&self) -> Option<String> {
        match self.service {
            Service::QwenModelStudio if self.anthropic_base_url.is_none() => self
                .base_url
                .as_deref()
                .and_then(|base| Service::model_studio_base_url(base).ok()),
            Service::QwenTokenPlan => self
                .base_url
                .as_deref()
                .and_then(|base| Service::token_plan_media_base_url(base).ok()),
            _ => None,
        }
    }

    fn qwen_media_account_is_usable(&self) -> bool {
        !self.api_key.trim().is_empty() && self.qwen_media_origin().is_some()
    }
}

pub fn load_accounts(cfg: &crate::Config, disabled: &HashSet<String>) -> Vec<CompatibleAccount> {
    let Some(dir) = cfg.auth_dir.as_ref() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| {
            if path.extension()?.to_str()? != "json" {
                return None;
            }
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            if value.get("type")?.as_str()? != "compatible" {
                return None;
            }
            let mut account: CompatibleAccount = serde_json::from_value(value).ok()?;
            // Existing Qwen compatible accounts keep their IDs and routing.
            // Older editors wrote service:custom for known Qwen endpoints too.
            if account.service == Service::Custom {
                account.service = Service::detect(
                    account.base_url.as_deref(),
                    account.anthropic_base_url.as_deref(),
                );
            }
            if account.base_url.is_none() && account.anthropic_base_url.is_none() {
                (account.base_url, account.anthropic_base_url) = account.service.default_urls();
            }
            if account.api_key.trim().is_empty()
                || account.account_id.is_empty()
                || account.models.is_empty()
            {
                return None;
            }
            if account.base_url.is_none() && account.anthropic_base_url.is_none() {
                return None;
            }
            if account.service == Service::QwenModelStudio
                && !account.qwen_media_account_is_usable()
            {
                return None;
            }
            let file_name = path.file_name()?.to_str()?.to_string();
            account.enabled = !disabled.contains(&file_name);
            account.file_name = Some(file_name);
            Some(account)
        })
        .collect()
}

pub fn reload_state(state: &crate::AppState) {
    let disabled = state.disabled.lock().unwrap().clone();
    let loaded = load_accounts(&state.cfg, &disabled);
    let mut accounts = state.compatible_accounts.lock().unwrap();
    *accounts = loaded;
    state.quota_snapshots.lock().unwrap().remove("compatible");
    drop(accounts);
    crate::sync_usage_stats(state);
}

pub fn candidate_accounts(state: &crate::AppState, model: &str) -> Vec<CompatibleAccount> {
    let accounts: Vec<_> = state
        .compatible_accounts
        .lock()
        .unwrap()
        .iter()
        .filter(|account| {
            account.service != Service::QwenModelStudio
                && account.models.iter().any(|id| id == model)
        })
        .cloned()
        .collect();
    let mut rr = state.compatible_rr.lock().unwrap();
    let priority = crate::routing_priority_accounts_for_provider(state, "compatible");
    let picked = crate::select_ordered_account_indices_with_priority(
        accounts.len(),
        *rr,
        |idx| {
            accounts[idx].enabled
                && crate::router_account_eligible(
                    state,
                    "compatible",
                    &crate::compatible_stats_key(&accounts[idx]),
                )
        },
        |idx| priority.contains(&crate::compatible_stats_key(&accounts[idx])),
        |idx| crate::compatible_account_selection_score(state, &accounts[idx]),
    );
    if let Some(idx) = picked.first() {
        *rr = (idx + 1) % accounts.len();
        crate::router_reserve_account(
            state,
            "compatible",
            &crate::compatible_stats_key(&accounts[*idx]),
        );
    }
    picked
        .into_iter()
        .map(|idx| accounts[idx].clone())
        .collect()
}

pub fn candidate_qwen_media_accounts(
    state: &crate::AppState,
    model: &str,
) -> Vec<CompatibleAccount> {
    let accounts: Vec<_> = state
        .compatible_accounts
        .lock()
        .unwrap()
        .iter()
        .filter(|account| {
            account.qwen_media_account_is_usable() && account.models.iter().any(|id| id == model)
        })
        .cloned()
        .collect();
    let mut rr = state.compatible_rr.lock().unwrap();
    let priority = crate::routing_priority_accounts_for_provider(state, "compatible");
    let picked = crate::select_ordered_account_indices_with_priority(
        accounts.len(),
        *rr,
        |idx| {
            accounts[idx].enabled
                && crate::router_account_eligible(
                    state,
                    "compatible",
                    &crate::compatible_stats_key(&accounts[idx]),
                )
        },
        |idx| priority.contains(&crate::compatible_stats_key(&accounts[idx])),
        |idx| crate::compatible_account_selection_score(state, &accounts[idx]),
    );
    if let Some(idx) = picked.first() {
        *rr = (idx + 1) % accounts.len();
        crate::router_reserve_account(
            state,
            "compatible",
            &crate::compatible_stats_key(&accounts[*idx]),
        );
    }
    picked
        .into_iter()
        .map(|idx| accounts[idx].clone())
        .collect()
}

pub fn has_qwen_model_studio_account(state: &crate::AppState, model: &str) -> bool {
    state
        .compatible_accounts
        .lock()
        .unwrap()
        .iter()
        .any(|account| {
            account.enabled
                && account.service == Service::QwenModelStudio
                && account.qwen_media_account_is_usable()
                && account.models.iter().any(|id| id == model)
        })
}

pub fn model_entries(state: &crate::AppState) -> Vec<serde_json::Value> {
    let mut seen = HashSet::new();
    let accounts = state.compatible_accounts.lock().unwrap().clone();
    accounts
        .iter()
        .filter(|a| a.enabled)
        .flat_map(|a| a.models.iter())
        .filter(|id| seen.insert((*id).clone()))
        .map(|id| {
            let supports_audio = |endpoint: &str| {
                accounts.iter().any(|account| {
                    account.enabled
                        && account.qwen_media_account_is_usable()
                        && account.models.iter().any(|model| model == id)
                        && supports_audio_endpoint(account.service, id, endpoint)
                })
            };
            let supports_media = |endpoint: &str| {
                accounts.iter().any(|account| {
                    account.enabled
                        && account.qwen_media_account_is_usable()
                        && account.models.iter().any(|model| model == id)
                        && supports_media_endpoint(account.service, id, endpoint)
                })
            };
            serde_json::json!({
                "id":format!("cmp:{id}"),"object":"model","created":0,
                "owned_by":"compatible","provider_prefix":"cmp","upstream_model":id,
                "endpoint_support": {
                    "audio/transcriptions": supports_audio("audio/transcriptions"),
                    "audio/speech": supports_audio("audio/speech"),
                    "realtime": supports_audio("realtime"),
                    "images/generations": supports_media("images/generations"),
                    "videos/generations": supports_media("videos/generations"),
                    "videos/{task_id}": supports_media("videos/{task_id}")
                }
            })
        })
        .collect()
}

pub fn supports_audio_endpoint(service: Service, model: &str, endpoint: &str) -> bool {
    matches!(service, Service::QwenTokenPlan | Service::QwenModelStudio)
        && match endpoint {
            "audio/transcriptions" => is_asr_model(model),
            "audio/speech" => is_tts_model(model),
            "realtime" => is_realtime_model(model),
            _ => false,
        }
}

pub fn supports_qwen_audio_endpoint(model: &str, endpoint: &str) -> bool {
    supports_audio_endpoint(Service::QwenTokenPlan, model, endpoint)
}

fn is_asr_model(model: &str) -> bool {
    model == "qwen-audio-3.0-asr-flash"
}

fn is_tts_model(model: &str) -> bool {
    model == "qwen-audio-3.0-tts-plus"
}

fn is_realtime_model(model: &str) -> bool {
    model == "qwen-audio-3.0-realtime-plus"
}

pub fn supports_media_endpoint(service: Service, model: &str, endpoint: &str) -> bool {
    matches!(service, Service::QwenTokenPlan | Service::QwenModelStudio)
        && match endpoint {
            "images/generations" => matches!(
                model,
                "qwen-image-3.0-pro" | "wan2.7-image" | "wan2.7-image-pro"
            ),
            "videos/generations" | "videos/{task_id}" => model == "wan3.0-video",
            _ => false,
        }
}

pub fn supports_qwen_media_endpoint(model: &str, endpoint: &str) -> bool {
    supports_media_endpoint(Service::QwenTokenPlan, model, endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_both_qwen_protocols_without_matching_lookalike_hosts() {
        assert_eq!(
            Service::detect(
                None,
                Some("https://token-plan.maas.qwencloudapi.com/apps/anthropic")
            ),
            Service::QwenTokenPlan
        );
        assert_eq!(
            Service::detect(
                Some("https://ap-southeast-1.maas.qwencloudapi.com/compatible-mode/v1"),
                None
            ),
            Service::QwenPayg
        );
        assert_eq!(
            Service::detect(
                Some("https://token-plan.maas.qwencloudapi.com.example.org/v1"),
                None
            ),
            Service::Custom
        );
        assert_eq!(
            Service::detect(Some("https://example.org/v1"), None),
            Service::Custom
        );
    }
    #[test]
    fn known_qwen_profiles_are_detected_without_rewriting_credentials() {
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("iogw-qwen-profile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let cfg: crate::Config = serde_json::from_value(
            json!({"listen":"127.0.0.1:0","upstream_base":"http://127.0.0.1:1",
            "proxy_api_key":"test","tokens":[],"auth_dir":dir}),
        )
        .unwrap();
        let path = dir.join("existing.json");
        let original = json!({"type":"compatible","account_id":"stable-id","label":"Saved account","api_key":"sk-sp-synthetic",
            "base_url":"https://token-plan.maas.qwencloudapi.com/compatible-mode/v1","models":["auto"]});
        for (service, expected) in [
            (None, Service::QwenTokenPlan),
            (Some("custom"), Service::QwenTokenPlan),
            (Some("qwen_payg"), Service::QwenPayg),
        ] {
            let mut value = original.clone();
            if let Some(service) = service {
                value["service"] = json!(service);
            }
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            let loaded = load_accounts(&cfg, &HashSet::new());
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0].account_id, "stable-id");
            assert_eq!(loaded[0].service, expected);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap())
                    .unwrap(),
                value
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn serialized_accounts_never_include_inference_or_console_credentials() {
        let account = CompatibleAccount {
            api_key: "private-api-key".into(),
            console_cookie: Some("session=private-cookie".into()),
            service: Service::QwenTokenPlan,
            ..Default::default()
        };
        let value = serde_json::to_value(account).unwrap();
        assert_eq!(value["service"], "qwen_token_plan");
        assert!(value.get("api_key").is_none());
        assert!(value.get("console_cookie").is_none());
    }

    #[test]
    fn ac_002_and_ac_008_audio_capabilities_are_exact_and_service_scoped() {
        for (model, endpoint) in [
            ("qwen-audio-3.0-asr-flash", "audio/transcriptions"),
            ("qwen-audio-3.0-tts-plus", "audio/speech"),
            ("qwen-audio-3.0-realtime-plus", "realtime"),
        ] {
            assert!(supports_audio_endpoint(
                Service::QwenModelStudio,
                model,
                endpoint
            ));
            assert!(supports_audio_endpoint(
                Service::QwenTokenPlan,
                model,
                endpoint
            ));
            assert!(!supports_audio_endpoint(Service::Custom, model, endpoint));
            assert!(!supports_audio_endpoint(Service::QwenPayg, model, endpoint));
        }

        for (model, endpoint) in [
            ("vendor-qwen-audio-4-asr-fast", "audio/transcriptions"),
            ("qwen-audio-3.0-tts-plus-preview", "audio/speech"),
            ("qwen-audio-3.0-realtime-plus-other", "realtime"),
            ("qwen-audio-3.0-asr-flash", "audio/speech"),
            ("QWEN-AUDIO-3.0-ASR-FLASH", "audio/transcriptions"),
            ("qwen-audio-3.0-TTS-plus", "audio/speech"),
            ("qwen-audio-3.0-realtime-PLUS", "realtime"),
        ] {
            assert!(
                !supports_audio_endpoint(Service::QwenModelStudio, model, endpoint),
                "{model} must not implicitly gain {endpoint} support"
            );
            assert!(!supports_audio_endpoint(
                Service::QwenTokenPlan,
                model,
                endpoint
            ));
        }
    }

    #[test]
    fn ac_013_all_requested_cmp_models_have_only_their_documented_media_capabilities() {
        let models = [
            "auto",
            "deepseek-v4-flash-0731",
            "deepseek-v4-pro",
            "deepseek-v4-pro-0813",
            "deepseek-v4.1-flash",
            "deepseek-v4.1-flash-1017",
            "glm-5.2",
            "glm-5.3",
            "qwen-audio-3.0-asr-flash",
            "qwen-audio-3.0-realtime-plus",
            "qwen-audio-3.0-tts-plus",
            "qwen-image-3.0-pro",
            "qwen3.6-flash",
            "qwen3.7-max",
            "qwen3.7-plus",
            "qwen3.8-flash",
            "qwen3.8-max",
            "qwen4-max",
            "qwen4-max-preview",
            "wan2.7-image",
            "wan2.7-image-pro",
            "wan3.0-video",
        ];
        let endpoints = [
            "audio/transcriptions",
            "audio/speech",
            "realtime",
            "images/generations",
            "videos/generations",
            "videos/{task_id}",
        ];

        assert_eq!(models.len(), 22);
        for model in models {
            for endpoint in endpoints {
                let expected = match endpoint {
                    "audio/transcriptions" => model == "qwen-audio-3.0-asr-flash",
                    "audio/speech" => model == "qwen-audio-3.0-tts-plus",
                    "realtime" => model == "qwen-audio-3.0-realtime-plus",
                    "images/generations" => matches!(
                        model,
                        "qwen-image-3.0-pro" | "wan2.7-image" | "wan2.7-image-pro"
                    ),
                    "videos/generations" | "videos/{task_id}" => model == "wan3.0-video",
                    _ => false,
                };
                for service in [Service::QwenTokenPlan, Service::QwenModelStudio] {
                    let actual = if endpoint.starts_with("audio/") || endpoint == "realtime" {
                        supports_audio_endpoint(service, model, endpoint)
                    } else {
                        supports_media_endpoint(service, model, endpoint)
                    };
                    assert_eq!(
                        actual, expected,
                        "cmp:{model} on {endpoint} for {service:?}"
                    );
                }
                assert!(!supports_media_endpoint(Service::Custom, model, endpoint));
                assert!(!supports_media_endpoint(Service::QwenPayg, model, endpoint));
            }
        }
    }

    #[test]
    fn ac_003_workspace_rejects_non_qwen_origins_and_allows_loopback_mocks() {
        assert_eq!(
            Service::model_studio_base_url("https://workspace-123.cn-beijing.maas.aliyuncs.com/")
                .unwrap(),
            "https://workspace-123.cn-beijing.maas.aliyuncs.com"
        );

        for value in [
            "http://workspace-123.cn-beijing.maas.aliyuncs.com",
            "https://workspace-123.cn-beijing.maas.aliyuncs.com/v1",
            "https://unrelated.example",
            "https://dashscope.aliyuncs.com",
            "https://.cn-beijing.maas.aliyuncs.com",
            "https://workspace-123..maas.aliyuncs.com",
            "https://workspace-123.cn-beijing.maas.aliyuncs.com:8443",
            "https://user:pass@workspace-123.cn-beijing.maas.aliyuncs.com",
            "https://workspace-123.cn-beijing.maas.aliyuncs.com?api_key=secret",
            "https://workspace-123.cn-beijing.maas.aliyuncs.com/#fragment",
        ] {
            assert!(Service::model_studio_base_url(value).is_err(), "{value}");
        }

        assert_eq!(
            Service::model_studio_base_url("http://127.0.0.1:12345/").unwrap(),
            "http://127.0.0.1:12345"
        );
    }

    #[test]
    fn ac_008_model_catalog_reports_endpoint_capabilities_from_enabled_service_and_model() {
        let state = crate::test_app_state();
        *state.compatible_accounts.lock().unwrap() = vec![CompatibleAccount {
            service: Service::Custom,
            account_id: "generic-compatible".into(),
            label: "generic compatible".into(),
            api_key: "generic-secret".into(),
            base_url: Some("https://example.test/v1".into()),
            models: vec!["qwen-audio-3.0-asr-flash".into()],
            enabled: true,
            ..Default::default()
        }];
        let generic = model_entries(&state);
        assert_eq!(generic[0]["id"], "cmp:qwen-audio-3.0-asr-flash");
        assert_eq!(
            generic[0]["endpoint_support"]["audio/transcriptions"],
            false
        );
        assert_eq!(generic[0]["endpoint_support"]["audio/speech"], false);
        assert_eq!(generic[0]["endpoint_support"]["realtime"], false);
        assert_eq!(generic[0]["endpoint_support"]["images/generations"], false);
        assert_eq!(generic[0]["endpoint_support"]["videos/generations"], false);

        state
            .compatible_accounts
            .lock()
            .unwrap()
            .push(CompatibleAccount {
                service: Service::QwenModelStudio,
                account_id: "qwen-model-studio".into(),
                label: "Qwen Model Studio".into(),
                api_key: "qwen-secret".into(),
                base_url: Some("https://workspace.cn-beijing.maas.aliyuncs.com".into()),
                models: vec!["qwen-audio-3.0-asr-flash".into()],
                enabled: true,
                ..Default::default()
            });
        let qwen = model_entries(&state);
        assert_eq!(qwen[0]["endpoint_support"]["audio/transcriptions"], true);
        assert_eq!(qwen[0]["endpoint_support"]["audio/speech"], false);
        assert_eq!(qwen[0]["endpoint_support"]["images/generations"], false);
        assert_eq!(qwen[0]["endpoint_support"]["videos/generations"], false);
        assert_eq!(qwen[0]["endpoint_support"]["videos/{task_id}"], false);
    }

    #[test]
    fn ac_021_token_plan_catalog_advertises_exact_media_capabilities() {
        let state = crate::test_app_state();
        *state.compatible_accounts.lock().unwrap() = vec![CompatibleAccount {
            service: Service::QwenTokenPlan,
            account_id: "qwen-token-plan-media".into(),
            label: "Qwen Token Plan".into(),
            api_key: "qwen-token-plan-secret".into(),
            base_url: Some("https://token-plan.maas.qwencloudapi.com/compatible-mode/v1".into()),
            anthropic_base_url: Some(
                "https://token-plan.maas.qwencloudapi.com/apps/anthropic".into(),
            ),
            models: vec![
                "qwen-audio-3.0-asr-flash".into(),
                "qwen-audio-3.0-tts-plus".into(),
                "qwen-audio-3.0-realtime-plus".into(),
                "qwen-image-3.0-pro".into(),
                "wan2.7-image".into(),
                "wan2.7-image-pro".into(),
                "wan3.0-video".into(),
                "qwen3.8-max".into(),
            ],
            enabled: true,
            ..Default::default()
        }];

        let entries = model_entries(&state);
        let support = |model: &str| {
            entries
                .iter()
                .find(|entry| entry["upstream_model"] == model)
                .unwrap_or_else(|| panic!("missing cmp:{model}"))["endpoint_support"]
                .clone()
        };
        assert_eq!(
            support("qwen-audio-3.0-asr-flash")["audio/transcriptions"],
            true
        );
        assert_eq!(support("qwen-audio-3.0-asr-flash")["audio/speech"], false);
        assert_eq!(support("qwen-audio-3.0-tts-plus")["audio/speech"], true);
        assert_eq!(support("qwen-audio-3.0-realtime-plus")["realtime"], true);
        assert_eq!(support("qwen-image-3.0-pro")["images/generations"], true);
        assert_eq!(support("wan2.7-image")["images/generations"], true);
        assert_eq!(support("wan2.7-image-pro")["images/generations"], true);
        assert_eq!(support("wan3.0-video")["videos/generations"], true);
        assert_eq!(support("wan3.0-video")["videos/{task_id}"], true);
        assert_eq!(support("qwen3.8-max")["audio/transcriptions"], false);
        assert_eq!(support("qwen3.8-max")["images/generations"], false);

        assert_eq!(
            candidate_qwen_media_accounts(&state, "qwen-audio-3.0-tts-plus").len(),
            1
        );
    }

    #[test]
    fn ac_024_media_origin_rejects_unsupported_services_and_hosts() {
        let valid_url = "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1";
        for account in [
            CompatibleAccount {
                service: Service::Custom,
                api_key: "key".into(),
                base_url: Some(valid_url.into()),
                ..Default::default()
            },
            CompatibleAccount {
                service: Service::QwenPayg,
                api_key: "key".into(),
                base_url: Some(valid_url.into()),
                ..Default::default()
            },
            CompatibleAccount {
                service: Service::QwenTokenPlan,
                api_key: "key".into(),
                base_url: Some(
                    "https://token-plan.maas.qwencloudapi.com.example.org/compatible-mode/v1"
                        .into(),
                ),
                ..Default::default()
            },
            CompatibleAccount {
                service: Service::QwenTokenPlan,
                api_key: "key".into(),
                base_url: Some("https://token-plan.maas.qwencloudapi.com/v1".into()),
                ..Default::default()
            },
            CompatibleAccount {
                service: Service::QwenTokenPlan,
                api_key: "key".into(),
                base_url: Some("http://token-plan.maas.qwencloudapi.com/compatible-mode/v1".into()),
                ..Default::default()
            },
            CompatibleAccount {
                service: Service::QwenTokenPlan,
                api_key: "key".into(),
                base_url: Some(
                    "https://token-plan.maas.qwencloudapi.com:8443/compatible-mode/v1".into(),
                ),
                ..Default::default()
            },
            CompatibleAccount {
                service: Service::QwenTokenPlan,
                api_key: "key".into(),
                base_url: Some(
                    "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1?region=elsewhere"
                        .into(),
                ),
                ..Default::default()
            },
        ] {
            assert!(account.qwen_media_origin().is_none());
            assert!(!account.qwen_media_account_is_usable());
        }
    }

    #[test]
    fn ac_025_token_plan_media_origin_does_not_rewrite_chat_urls() {
        let account = CompatibleAccount {
            service: Service::QwenTokenPlan,
            base_url: Some("https://token-plan.maas.qwencloudapi.com/compatible-mode/v1".into()),
            anthropic_base_url: Some(
                "https://token-plan.maas.qwencloudapi.com/apps/anthropic".into(),
            ),
            ..Default::default()
        };

        assert_eq!(
            account.qwen_media_origin().as_deref(),
            Some("https://token-plan.maas.qwencloudapi.com")
        );
        assert_eq!(
            account.base_url.as_deref(),
            Some("https://token-plan.maas.qwencloudapi.com/compatible-mode/v1")
        );
        assert_eq!(
            account.anthropic_base_url.as_deref(),
            Some("https://token-plan.maas.qwencloudapi.com/apps/anthropic")
        );
    }

    #[test]
    fn ac_013_model_catalog_advertises_qwen_model_studio_image_and_video_routes() {
        let state = crate::test_app_state();
        *state.compatible_accounts.lock().unwrap() = vec![CompatibleAccount {
            service: Service::QwenModelStudio,
            account_id: "qwen-model-studio-media".into(),
            label: "Qwen Model Studio media".into(),
            api_key: "qwen-secret".into(),
            base_url: Some("https://workspace.cn-beijing.maas.aliyuncs.com".into()),
            models: vec![
                "qwen-image-3.0-pro".into(),
                "wan2.7-image".into(),
                "wan2.7-image-pro".into(),
                "wan3.0-video".into(),
            ],
            enabled: true,
            ..Default::default()
        }];

        let models = model_entries(&state);
        assert_eq!(models.len(), 4);
        for model in &models[..3] {
            assert_eq!(model["endpoint_support"]["images/generations"], true);
            assert_eq!(model["endpoint_support"]["videos/generations"], false);
            assert_eq!(model["endpoint_support"]["videos/{task_id}"], false);
        }
        assert_eq!(models[3]["id"], "cmp:wan3.0-video");
        assert_eq!(models[3]["endpoint_support"]["images/generations"], false);
        assert_eq!(models[3]["endpoint_support"]["videos/generations"], true);
        assert_eq!(models[3]["endpoint_support"]["videos/{task_id}"], true);
    }

    #[test]
    fn ac_008_invalid_model_studio_accounts_do_not_advertise_audio_support() {
        let state = crate::test_app_state();
        *state.compatible_accounts.lock().unwrap() = vec![
            CompatibleAccount {
                service: Service::QwenModelStudio,
                account_id: "wrong-origin".into(),
                api_key: "qwen-secret".into(),
                base_url: Some("https://unrelated.example".into()),
                models: vec!["qwen-audio-3.0-asr-flash".into()],
                enabled: true,
                ..Default::default()
            },
            CompatibleAccount {
                service: Service::QwenModelStudio,
                account_id: "anthropic-origin".into(),
                api_key: "qwen-secret".into(),
                base_url: Some("https://workspace.cn-beijing.maas.aliyuncs.com".into()),
                anthropic_base_url: Some("https://api.anthropic.com".into()),
                models: vec!["qwen-audio-3.0-asr-flash".into()],
                enabled: true,
                ..Default::default()
            },
            CompatibleAccount {
                service: Service::QwenModelStudio,
                account_id: "missing-key".into(),
                base_url: Some("https://workspace.cn-beijing.maas.aliyuncs.com".into()),
                models: vec!["qwen-audio-3.0-asr-flash".into()],
                enabled: true,
                ..Default::default()
            },
        ];

        let model = model_entries(&state).pop().unwrap();
        assert_eq!(model["endpoint_support"]["audio/transcriptions"], false);
    }

    #[test]
    fn ac_008_model_catalog_keeps_audio_capabilities_case_sensitive() {
        let state = crate::test_app_state();
        *state.compatible_accounts.lock().unwrap() = vec![CompatibleAccount {
            service: Service::QwenModelStudio,
            account_id: "case-variant-model".into(),
            label: "case variant model".into(),
            api_key: "qwen-secret".into(),
            base_url: Some("https://workspace.cn-beijing.maas.aliyuncs.com".into()),
            models: vec!["QWEN-AUDIO-3.0-ASR-FLASH".into()],
            enabled: true,
            ..Default::default()
        }];

        let model = model_entries(&state).pop().unwrap();
        assert_eq!(model["id"], "cmp:QWEN-AUDIO-3.0-ASR-FLASH");
        assert_eq!(model["endpoint_support"]["audio/transcriptions"], false);
    }
}
