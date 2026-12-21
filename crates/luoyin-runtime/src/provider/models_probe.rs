use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::ProviderKind;
use crate::provider::sse::trim_base_url;

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const MAX_PROBE_ERROR_CHARS: usize = 400;

/// Single model descriptor returned by [`probe_models`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbedModelInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
}

/// Structured result of probing an upstream LLM provider's `/models` endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProbeResult {
    pub reachable: bool,
    #[serde(default)]
    pub models: Vec<ProbedModelInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_model: Option<ProbedModelInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ProviderProbeResult {
    fn err(message: impl Into<String>, api_key: Option<&str>) -> Self {
        Self {
            reachable: false,
            models: Vec::new(),
            matched_model: None,
            error: Some(sanitize_error_message(&message.into(), api_key)),
        }
    }
}

/// Probe upstream provider connectivity and available models (5s hard timeout, no retries).
///
/// - `ProviderKind::Mock`: offline, zero-network deterministic mock metadata.
/// - `ProviderKind::OpenAiChat` / `ProviderKind::OpenAiResponses`: `GET {base_url}/models` with Bearer auth.
/// - `ProviderKind::AnthropicMessages`: `GET {base_url}/models` (normalizing `/v1/models`) with
///   `x-api-key` + `anthropic-version`.
/// - Errors are bounded in length and NEVER echo `api_key`.
pub async fn probe_models(
    kind: ProviderKind,
    base_url: Option<&str>,
    api_key: Option<&str>,
    target_model: Option<&str>,
) -> ProviderProbeResult {
    let target = target_model
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if kind == ProviderKind::Mock {
        let mut models = Vec::new();
        let primary_id = target.unwrap_or("mock");
        models.push(ProbedModelInfo {
            id: primary_id.to_string(),
            display_name: Some(format!("Offline Mock ({primary_id})")),
            owned_by: Some("luoyin-mock".to_string()),
        });
        if primary_id != "mock" {
            models.push(ProbedModelInfo {
                id: "mock".to_string(),
                display_name: Some("Offline Mock (mock)".to_string()),
                owned_by: Some("luoyin-mock".to_string()),
            });
        }
        let matched_model = target
            .and_then(|t| find_matched_model(&models, t))
            .or_else(|| models.first().cloned());
        return ProviderProbeResult {
            reachable: true,
            models,
            matched_model,
            error: None,
        };
    }

    let raw_base = base_url.map(str::trim).unwrap_or("");
    if raw_base.is_empty() {
        return ProviderProbeResult::err("探针缺少非空 base_url", api_key);
    }
    if !(raw_base.starts_with("http://") || raw_base.starts_with("https://")) {
        return ProviderProbeResult::err("base_url 必须以 http:// 或 https:// 开头", api_key);
    }

    let endpoint = build_models_endpoint(kind, raw_base);
    let client = match Client::builder()
        .connect_timeout(PROBE_TIMEOUT)
        .timeout(PROBE_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return ProviderProbeResult::err(format!("初始化探针 HTTP 客户端失败: {e}"), api_key);
        }
    };

    let clean_key = api_key.map(str::trim).filter(|s| !s.is_empty());
    let mut req = client.get(&endpoint);
    match kind {
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => {
            if let Some(key) = clean_key {
                req = req.bearer_auth(key);
            }
        }
        ProviderKind::AnthropicMessages => {
            req = req.header("anthropic-version", DEFAULT_ANTHROPIC_VERSION);
            if let Some(key) = clean_key {
                req = req.header("x-api-key", key);
            }
        }
        ProviderKind::Mock => unreachable!(),
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            let reason = if e.is_timeout() {
                format!("探针请求超时（{}s）", PROBE_TIMEOUT.as_secs())
            } else {
                format!("探针请求失败: {e}")
            };
            return ProviderProbeResult::err(reason, clean_key);
        }
    };

    let status = resp.status();
    let body = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            return ProviderProbeResult::err(format!("读取探针响应体失败: {e}"), clean_key);
        }
    };

    if !status.is_success() {
        return ProviderProbeResult::err(format!("HTTP {status}: {body}"), clean_key);
    }

    let parsed: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return ProviderProbeResult::err(
                format!("解析 /models JSON 失败: {e}; body={body}"),
                clean_key,
            );
        }
    };

    let models = extract_models_from_payload(&parsed);
    let matched_model = target.and_then(|t| find_matched_model(&models, t));

    ProviderProbeResult {
        reachable: true,
        models,
        matched_model,
        error: None,
    }
}

fn build_models_endpoint(kind: ProviderKind, raw_base: &str) -> String {
    let base = trim_base_url(raw_base);
    if base.ends_with("/models") {
        return base;
    }
    match kind {
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => format!("{base}/models"),
        ProviderKind::AnthropicMessages => {
            if base.ends_with("/v1") {
                format!("{base}/models")
            } else {
                format!("{base}/v1/models")
            }
        }
        ProviderKind::Mock => base,
    }
}

fn extract_models_from_payload(val: &Value) -> Vec<ProbedModelInfo> {
    let list = val
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| val.get("models").and_then(Value::as_array));

    let Some(items) = list else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let display_name = item
            .get("display_name")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let owned_by = item
            .get("owned_by")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        out.push(ProbedModelInfo {
            id: id.to_string(),
            display_name,
            owned_by,
        });
    }
    out
}

fn find_matched_model(models: &[ProbedModelInfo], target: &str) -> Option<ProbedModelInfo> {
    models
        .iter()
        .find(|m| m.id == target)
        .or_else(|| models.iter().find(|m| m.id.eq_ignore_ascii_case(target)))
        .cloned()
}

fn sanitize_error_message(raw: &str, api_key: Option<&str>) -> String {
    let scrubbed = match api_key.map(str::trim).filter(|k| !k.is_empty()) {
        Some(key) => raw.replace(key, "[REDACTED]"),
        None => raw.to_string(),
    };
    let mut out: String = scrubbed.chars().take(MAX_PROBE_ERROR_CHARS).collect();
    if scrubbed.chars().count() > MAX_PROBE_ERROR_CHARS {
        out.push_str("...[truncated]");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn probe_models_mock_is_offline_and_deterministic() {
        let res = probe_models(ProviderKind::Mock, None, None, Some("mock-fast")).await;
        assert!(res.reachable);
        assert!(res.error.is_none());
        assert_eq!(
            res.matched_model.as_ref().map(|m| m.id.as_str()),
            Some("mock-fast")
        );
        assert!(res.models.iter().any(|m| m.id == "mock-fast"));
        assert!(res.models.iter().any(|m| m.id == "mock"));
    }

    #[test]
    fn sanitize_error_redacts_api_key_and_truncates() {
        let key = "sk-super-secret-probe-token";
        let huge = format!("auth failed with {key} {}", "x".repeat(600));
        let cleaned = sanitize_error_message(&huge, Some(key));
        assert!(!cleaned.contains(key));
        assert!(cleaned.contains("[REDACTED]"));
        assert!(cleaned.ends_with("...[truncated]"));
        assert!(cleaned.chars().count() <= MAX_PROBE_ERROR_CHARS + 20);
    }
}
