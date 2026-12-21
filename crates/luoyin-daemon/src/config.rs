use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use luoyin_ledger::ActorIdentity;
use luoyin_runtime::{
    AgentConfig, ProviderConfig, ProviderKind, ReasoningEffort, RuntimeProfile,
};

/// Default loopback host for `luoyind`.
pub const DEFAULT_DAEMON_HOST: &str = "127.0.0.1";
/// Default TCP port (`0` selects an OS-assigned ephemeral port).
pub const DEFAULT_DAEMON_PORT: u16 = 0;

/// Supported CLI provider selector values for `luoyind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliProviderKind {
    Mock,
    #[value(name = "openai-chat", alias = "openai_chat")]
    OpenAiChat,
    #[value(name = "openai-responses", alias = "openai_responses")]
    OpenAiResponses,
    #[value(name = "anthropic-messages", alias = "anthropic_messages", alias = "anthropic")]
    AnthropicMessages,
}

/// Supported CLI reasoning effort selector values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliReasoningEffort {
    Low,
    Medium,
    High,
}

impl From<CliReasoningEffort> for ReasoningEffort {
    fn from(value: CliReasoningEffort) -> Self {
        match value {
            CliReasoningEffort::Low => Self::Low,
            CliReasoningEffort::Medium => Self::Medium,
            CliReasoningEffort::High => Self::High,
        }
    }
}

/// Provider configuration carried by [`DaemonConfig`].
#[derive(Debug, Clone)]
pub enum DaemonProviderSpec {
    /// Offline deterministic mock provider (for local testing and headless dry-runs).
    Mock { model: String },
    /// Standard HTTP streaming provider (`OpenAiChat` / `OpenAiResponses` / `AnthropicMessages`).
    Remote(ProviderConfig),
}

impl DaemonProviderSpec {
    pub fn kind(&self) -> ProviderKind {
        match self {
            Self::Mock { .. } => ProviderKind::Mock,
            Self::Remote(cfg) => cfg.kind,
        }
    }

    pub fn model(&self) -> &str {
        match self {
            Self::Mock { model } => model,
            Self::Remote(cfg) => &cfg.model,
        }
    }

    pub fn base_url(&self) -> Option<&str> {
        match self {
            Self::Mock { .. } => None,
            Self::Remote(cfg) => Some(&cfg.base_url),
        }
    }

    pub fn api_key(&self) -> Option<&str> {
        match self {
            Self::Mock { .. } => None,
            Self::Remote(cfg) => Some(&cfg.api_key),
        }
    }

    pub fn max_tokens(&self) -> Option<u32> {
        match self {
            Self::Mock { .. } => None,
            Self::Remote(cfg) => cfg.max_tokens,
        }
    }

    pub fn anthropic_version(&self) -> Option<&str> {
        match self {
            Self::Mock { .. } => None,
            Self::Remote(cfg) => cfg.anthropic_version.as_deref(),
        }
    }
}

/// Core configuration for `luoyin-daemon`.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: Option<PathBuf>,
    pub source_dir: Option<PathBuf>,
    pub provider: DaemonProviderSpec,
    pub profile: RuntimeProfile,
    pub agent: AgentConfig,
    pub default_actor: ActorIdentity,
    /// Opt-in userspace assembly tool (`luoyin_runtime::tools::optional::PluginAuthorTool`).
    pub enable_plugin_author: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_DAEMON_HOST.to_string(),
            port: DEFAULT_DAEMON_PORT,
            data_dir: None,
            source_dir: None,
            provider: DaemonProviderSpec::Mock {
                model: "mock".to_string(),
            },
            profile: RuntimeProfile::default(),
            agent: AgentConfig::default(),
            default_actor: ActorIdentity::default(),
            enable_plugin_author: false,
        }
    }
}

impl DaemonConfig {
    pub fn bind_addr(&self) -> Result<SocketAddr, String> {
        let raw = format!("{}:{}", self.host, self.port);
        raw.parse::<SocketAddr>()
            .map_err(|err| format!("无效的监听地址 '{raw}': {err}"))
    }
}

/// Top-level CLI for `luoyind`.
#[derive(Debug, Parser)]
#[command(
    name = "luoyind",
    version,
    about = "Headless HTTP/SSE syscall daemon for the luoyin fact-ledger and cognitive kernel"
)]
pub struct DaemonCli {
    #[command(subcommand)]
    pub command: DaemonCommand,
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Start the headless HTTP/SSE syscall daemon.
    Serve(ServeArgs),
}

#[derive(Debug, clap::Args)]
pub struct ServeArgs {
    /// Loopback bind host (default: 127.0.0.1).
    #[arg(long, env = "LUOYIN_HOST", default_value = DEFAULT_DAEMON_HOST)]
    pub host: String,

    /// TCP listen port (`0` allocates an ephemeral OS port).
    #[arg(long, env = "LUOYIN_PORT", default_value_t = DEFAULT_DAEMON_PORT)]
    pub port: u16,

    /// Out-of-repo data root storing ledgers/, transcripts/, attachments/, plugins/, and OPERATOR.md.
    #[arg(long, env = "LUOYIN_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Read-only source root directory for deterministic `verify_quote` and source inspection.
    #[arg(long, env = "LUOYIN_SOURCE_DIR")]
    pub source_dir: Option<PathBuf>,

    /// Upstream LLM wire protocol (or `mock` for offline mode).
    #[arg(long, env = "LUOYIN_PROVIDER", value_enum, default_value_t = CliProviderKind::Mock)]
    pub provider: CliProviderKind,

    /// Upstream model identifier.
    #[arg(long, env = "LUOYIN_MODEL")]
    pub model: Option<String>,

    /// Upstream API base URL (required for remote providers unless default applies).
    #[arg(long, env = "LUOYIN_BASE_URL")]
    pub base_url: Option<String>,

    /// Upstream API key.
    #[arg(long, env = "LUOYIN_API_KEY")]
    pub api_key: Option<String>,

    /// Optional max output tokens forwarded to the upstream provider.
    #[arg(long, env = "LUOYIN_MAX_TOKENS")]
    pub max_tokens: Option<u32>,

    /// Optional default reasoning effort (`low`, `medium`, `high`).
    #[arg(long, env = "LUOYIN_REASONING_EFFORT", value_enum)]
    pub reasoning_effort: Option<CliReasoningEffort>,

    /// Optional neutral role header injected at the top of the static system prompt prefix.
    #[arg(long, env = "LUOYIN_ROLE_HEADER")]
    pub role_header: Option<String>,

    /// Custom operator preference filename inside `--data-dir` (default: OPERATOR.md).
    #[arg(long, env = "LUOYIN_OPERATOR_FILE")]
    pub operator_file: Option<String>,

    /// Disable loading any operator preference file.
    #[arg(long, default_value_t = false)]
    pub no_operator_file: bool,

    /// Default Git commit author/committer name for new ledgers.
    #[arg(long, env = "LUOYIN_ACTOR_NAME")]
    pub actor_name: Option<String>,

    /// Default Git commit author/committer email for new ledgers (default: ledger@localhost).
    #[arg(long, env = "LUOYIN_ACTOR_EMAIL")]
    pub actor_email: Option<String>,

    /// Opt-in userspace tool allowing the agent to author local `.claude-plugin` packages.
    #[arg(long, default_value_t = false)]
    pub enable_plugin_author: bool,
}

impl ServeArgs {
    pub fn into_daemon_config(self) -> Result<DaemonConfig, String> {
        let mut profile = RuntimeProfile::default();
        if let Some(header) = self.role_header {
            profile = profile.with_role_header(header);
        }
        if self.no_operator_file {
            profile = profile.with_operator_filename(None::<String>);
        } else if let Some(filename) = self.operator_file {
            profile = profile.with_operator_filename(Some(filename));
        }

        let mut actor = ActorIdentity::default();
        if let Some(name) = self.actor_name.filter(|s| !s.trim().is_empty()) {
            actor.name = name.trim().to_string();
        }
        if let Some(email) = self.actor_email.filter(|s| !s.trim().is_empty()) {
            actor.email = email.trim().to_string();
        }

        let provider = match self.provider {
            CliProviderKind::Mock => DaemonProviderSpec::Mock {
                model: self
                    .model
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "mock".to_string()),
            },
            CliProviderKind::OpenAiChat => {
                build_remote_spec(ProviderKind::OpenAiChat, self.base_url, self.api_key, self.model, self.max_tokens)?
            }
            CliProviderKind::OpenAiResponses => build_remote_spec(
                ProviderKind::OpenAiResponses,
                self.base_url,
                self.api_key,
                self.model,
                self.max_tokens,
            )?,
            CliProviderKind::AnthropicMessages => build_remote_spec(
                ProviderKind::AnthropicMessages,
                self.base_url,
                self.api_key,
                self.model,
                self.max_tokens,
            )?,
        };

        let agent = AgentConfig {
            reasoning_effort: self.reasoning_effort.map(Into::into),
            ..AgentConfig::default()
        };

        let cfg = DaemonConfig {
            host: self.host,
            port: self.port,
            data_dir: self.data_dir,
            source_dir: self.source_dir,
            provider,
            profile,
            agent,
            default_actor: actor,
            enable_plugin_author: self.enable_plugin_author,
        };
        let _ = cfg.bind_addr()?;
        Ok(cfg)
    }
}

fn build_remote_spec(
    kind: ProviderKind,
    base_url: Option<String>,
    api_key: Option<String>,
    model: Option<String>,
    max_tokens: Option<u32>,
) -> Result<DaemonProviderSpec, String> {
    let default_base = match kind {
        ProviderKind::Mock => {
            return Ok(DaemonProviderSpec::Mock {
                model: model
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "mock".to_string()),
            });
        }
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => "https://api.openai.com/v1",
        ProviderKind::AnthropicMessages => "https://api.anthropic.com",
    };
    let resolved_base = base_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_base.to_string());
    let resolved_model = model
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "使用远程 Provider 时必须指定 --model / LUOYIN_MODEL".to_string())?;
    let resolved_key = api_key.unwrap_or_default();
    Ok(DaemonProviderSpec::Remote(ProviderConfig {
        kind,
        base_url: resolved_base,
        api_key: resolved_key,
        model: resolved_model,
        max_tokens,
        anthropic_version: None,
    }))
}
