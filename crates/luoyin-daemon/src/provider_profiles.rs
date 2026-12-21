use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use luoyin_runtime::{ProviderConfig, ProviderKind, ReasoningEffort};
use serde::{Deserialize, Serialize};

use crate::config::DaemonProviderSpec;
use crate::error::DaemonError;

/// Local provider profiles filename stored under `<data_dir>/`.
pub const PROVIDER_PROFILES_FILENAME: &str = "provider_profiles.json";

/// Internal persisted record for one named provider profile.
///
/// SECURITY: NEVER serialize this struct directly into HTTP responses; always convert via
/// [`ProviderProfileRecord::to_redacted_view`].
#[derive(Clone, Serialize, Deserialize)]
pub struct ProviderProfileRecord {
    pub profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub kind: ProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl std::fmt::Debug for ProviderProfileRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderProfileRecord")
            .field("profile_id", &self.profile_id)
            .field("label", &self.label)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field("anthropic_version", &self.anthropic_version)
            .field("reasoning_effort", &self.reasoning_effort)
            .finish()
    }
}

impl ProviderProfileRecord {
    pub fn to_provider_spec(&self) -> Result<DaemonProviderSpec, DaemonError> {
        spec_from_fields(
            self.kind,
            self.base_url.as_deref(),
            &self.api_key,
            &self.model,
            self.max_tokens,
            self.anthropic_version.as_deref(),
        )
    }

    pub fn to_redacted_view(&self, active_profile_id: Option<&str>) -> ProviderConfigView {
        ProviderConfigView {
            profile_id: Some(self.profile_id.clone()),
            label: self.label.clone(),
            kind: self.kind,
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            has_api_key: !self.api_key.trim().is_empty(),
            api_key_masked: mask_api_key(&self.api_key),
            max_tokens: self.max_tokens,
            anthropic_version: self.anthropic_version.clone(),
            reasoning_effort: self.reasoning_effort,
            is_active: active_profile_id == Some(self.profile_id.as_str()),
        }
    }
}

/// On-disk JSON envelope stored at `<data_dir>/provider_profiles.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderProfilesFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_profile_id: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, ProviderProfileRecord>,
}

/// Redacted provider configuration view safe for HTTP GET/POST/PUT responses.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderConfigView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub kind: ProviderKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    pub model: String,
    pub has_api_key: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_masked: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    pub is_active: bool,
}

/// Redacted list snapshot returned by `GET /api/provider/profiles`.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderProfilesSnapshot {
    pub active_profile_id: Option<String>,
    pub profiles: Vec<ProviderConfigView>,
}

/// Input payload for `POST /api/provider/config` (runtime active provider hot-switch).
#[derive(Debug, Clone, Deserialize)]
pub struct UpdateProviderConfigInput {
    pub kind: ProviderKind,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub anthropic_version: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Input payload for `PUT /api/provider/profiles/{profile_id}`.
#[derive(Debug, Clone, Deserialize)]
pub struct UpsertProviderProfileInput {
    #[serde(default)]
    pub label: Option<String>,
    pub kind: ProviderKind,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub anthropic_version: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Input payload for `POST /api/provider/probe`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProbeProviderInput {
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub kind: Option<ProviderKind>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// Mask an API key so responses NEVER leak plaintext secrets.
pub fn mask_api_key(key: &str) -> Option<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() < 12 {
        return Some("****".to_string());
    }
    let prefix: String = chars[..3].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    Some(format!("{prefix}****{suffix}"))
}

/// Validate a profile identifier (1..=64 safe ASCII slug characters).
pub fn is_valid_profile_id(id: &str) -> bool {
    let len = id.len();
    if len == 0 || len > 64 {
        return false;
    }
    if id == "." || id == ".." || id.contains("..") {
        return false;
    }
    id.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub fn profiles_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(PROVIDER_PROFILES_FILENAME)
}

/// Read `<data_dir>/provider_profiles.json` strictly read-only.
///
/// INVARIANT: NEVER creates `<data_dir>` or any file when absent.
pub fn load_profiles_readonly(data_dir: Option<&Path>) -> Result<ProviderProfilesFile, DaemonError> {
    let Some(dir) = data_dir else {
        return Ok(ProviderProfilesFile::default());
    };
    let path = profiles_file_path(dir);
    if !path.is_file() {
        return Ok(ProviderProfilesFile::default());
    }
    let raw = fs::read_to_string(&path).map_err(|e| {
        DaemonError::Io(format!(
            "读取 provider_profiles.json 失败 ({}): {e}",
            path.display()
        ))
    })?;
    if raw.trim().is_empty() {
        return Ok(ProviderProfilesFile::default());
    }
    serde_json::from_str(&raw).map_err(|e| {
        DaemonError::Io(format!(
            "解析 provider_profiles.json 失败 ({}): {e}",
            path.display()
        ))
    })
}

/// Persist `<data_dir>/provider_profiles.json` (creates `<data_dir>` only on write).
pub fn save_profiles_file(data_dir: &Path, file: &ProviderProfilesFile) -> Result<(), DaemonError> {
    fs::create_dir_all(data_dir).map_err(|e| {
        DaemonError::Io(format!(
            "创建数据目录 '{}' 失败: {e}",
            data_dir.display()
        ))
    })?;
    let path = profiles_file_path(data_dir);
    let tmp_path = data_dir.join(format!(
        ".{PROVIDER_PROFILES_FILENAME}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let serialized = serde_json::to_string_pretty(file)
        .map_err(|e| DaemonError::Io(format!("序列化 provider_profiles.json 失败: {e}")))?;
    fs::write(&tmp_path, serialized.as_bytes()).map_err(|e| {
        DaemonError::Io(format!(
            "写入临时文件 '{}' 失败: {e}",
            tmp_path.display()
        ))
    })?;
    if let Err(rename_err) = fs::rename(&tmp_path, &path) {
        // Windows `fs::rename` cannot replace an existing target; fall back to direct write + cleanup.
        let write_res = fs::write(&path, serialized.as_bytes());
        let _ = fs::remove_file(&tmp_path);
        write_res.map_err(|e| {
            DaemonError::Io(format!(
                "写入 '{}' 失败（rename: {rename_err}; write: {e}）",
                path.display()
            ))
        })?;
    }
    Ok(())
}

pub fn default_base_url(kind: ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::Mock => None,
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => {
            Some("https://api.openai.com/v1")
        }
        ProviderKind::AnthropicMessages => Some("https://api.anthropic.com"),
    }
}

pub fn spec_from_fields(
    kind: ProviderKind,
    base_url: Option<&str>,
    api_key: &str,
    model: &str,
    max_tokens: Option<u32>,
    anthropic_version: Option<&str>,
) -> Result<DaemonProviderSpec, DaemonError> {
    let trimmed_model = model.trim();
    match kind {
        ProviderKind::Mock => Ok(DaemonProviderSpec::Mock {
            model: if trimmed_model.is_empty() {
                "mock".to_string()
            } else {
                trimmed_model.to_string()
            },
        }),
        ProviderKind::OpenAiChat
        | ProviderKind::OpenAiResponses
        | ProviderKind::AnthropicMessages => {
            if trimmed_model.is_empty() {
                return Err(DaemonError::InvalidInput {
                    code: "missing_model",
                    message: "远程 Provider 配置必须提供非空 model".to_string(),
                });
            }
            let resolved_base = base_url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| default_base_url(kind))
                .unwrap_or_default()
                .to_string();
            if !(resolved_base.starts_with("http://") || resolved_base.starts_with("https://")) {
                return Err(DaemonError::InvalidInput {
                    code: "invalid_base_url",
                    message: "base_url 必须以 http:// 或 https:// 开头".to_string(),
                });
            }
            Ok(DaemonProviderSpec::Remote(ProviderConfig {
                kind,
                base_url: resolved_base,
                api_key: api_key.to_string(),
                model: trimmed_model.to_string(),
                max_tokens,
                anthropic_version: anthropic_version
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
            }))
        }
    }
}

pub fn view_from_spec(
    spec: &DaemonProviderSpec,
    active_profile_id: Option<String>,
    label: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
) -> ProviderConfigView {
    match spec {
        DaemonProviderSpec::Mock { model } => ProviderConfigView {
            profile_id: active_profile_id,
            label,
            kind: ProviderKind::Mock,
            base_url: None,
            model: model.clone(),
            has_api_key: false,
            api_key_masked: None,
            max_tokens: None,
            anthropic_version: None,
            reasoning_effort,
            is_active: true,
        },
        DaemonProviderSpec::Remote(cfg) => ProviderConfigView {
            profile_id: active_profile_id,
            label,
            kind: cfg.kind,
            base_url: Some(cfg.base_url.clone()),
            model: cfg.model.clone(),
            has_api_key: !cfg.api_key.trim().is_empty(),
            api_key_masked: mask_api_key(&cfg.api_key),
            max_tokens: cfg.max_tokens,
            anthropic_version: cfg.anthropic_version.clone(),
            reasoning_effort,
            is_active: true,
        },
    }
}
