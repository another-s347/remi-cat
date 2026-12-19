use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use bot_core::search::{WebSearchBackend, WEB_SEARCH_BACKEND_ENV};
use figment::{
    providers::{Format, Serialized, Yaml},
    Figment,
};
use serde::{Deserialize, Serialize};

const RUNTIME_FILE_NAME: &str = "runtime.yaml";

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeConfig {
    pub data_dir: String,
    pub root_agent_id: String,
    #[serde(default = "default_true")]
    pub compact_tools: bool,
    pub model_profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compress_context_percent: Option<u8>,
    #[serde(default)]
    pub experimental_jev_approval: ExperimentalJevApprovalConfig,
    #[serde(default)]
    pub tool_output: ToolOutputConfig,
    #[serde(default)]
    pub search: SearchConfig,
    #[serde(default)]
    pub sandbox: RuntimeSandboxConfig,
    #[serde(default)]
    pub im: ImConfig,
    #[serde(default)]
    pub shell: ShellConfig,
    #[serde(default)]
    pub acp: AcpConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    #[serde(default)]
    pub weaver_networks: Vec<WeaverNetworkConfig>,
    #[serde(default)]
    pub profile_hubs: Vec<ProfileHubConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ExperimentalJevApprovalConfig {
    pub enabled: bool,
    pub profile: String,
    /// 9900 means P(low) >= 0.99.
    pub min_low_probability_bps: u16,
}

impl Default for ExperimentalJevApprovalConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            profile: "jev".into(),
            min_low_probability_bps: 9900,
        }
    }
}

impl ExperimentalJevApprovalConfig {
    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if self.profile.is_empty()
            || !self
                .profile
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        {
            anyhow::bail!("experimental_jev_approval.profile must be a valid profile id");
        }
        if !(1..=10_000).contains(&self.min_low_probability_bps) {
            anyhow::bail!("experimental_jev_approval.min_low_probability_bps must be 1..=10000");
        }
        Ok(())
    }
}

/// One already-provisioned Weaver membership shared by any number of Hub entries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct WeaverNetworkConfig {
    pub id: String,
    pub data_dir: String,
    pub master_key_file: String,
    pub root_public_key: String,
    pub app_addr: String,
    pub device_id: String,
    #[serde(default)]
    pub relay_only: bool,
}

impl Default for WeaverNetworkConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            data_dir: String::new(),
            master_key_file: String::new(),
            root_public_key: String::new(),
            app_addr: String::new(),
            device_id: String::new(),
            relay_only: false,
        }
    }
}

impl WeaverNetworkConfig {
    pub fn validate(&self) -> Result<()> {
        validate_named_id("weaver_networks", &self.id)?;
        if self.data_dir.trim().is_empty() || self.master_key_file.trim().is_empty() {
            anyhow::bail!("weaver_networks[].data_dir and master_key_file must not be empty");
        }
        let root = hex::decode(&self.root_public_key)
            .context("weaver_networks[].root_public_key must be hexadecimal")?;
        if root.len() != 32 {
            anyhow::bail!("weaver_networks[].root_public_key must contain exactly 32 bytes");
        }
        self.app_addr
            .parse::<weaver_core::AppAddr>()
            .context("weaver_networks[].app_addr is invalid")?;
        self.device_id
            .parse::<weaver_core::DeviceId>()
            .context("weaver_networks[].device_id is invalid")?;
        Ok(())
    }
}

/// Read-only access to one named Profile Hub used by this runtime.
///
/// Hub replication and profile registration are server-side concerns. Remi Cat
/// only consumes the directory exposed by the configured Hub.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ProfileHubConfig {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub url: String,
    pub weaver_network: String,
    pub token_env: String,
    pub request_timeout_ms: u64,
}

impl Default for ProfileHubConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            enabled: true,
            url: String::new(),
            weaver_network: String::new(),
            token_env: "REMI_PROFILE_HUB_TOKEN".to_string(),
            request_timeout_ms: 5_000,
        }
    }
}

impl ProfileHubConfig {
    pub fn validate(&self) -> Result<()> {
        validate_named_id("profile_hubs", &self.id)?;
        if !self.enabled {
            return Ok(());
        }
        let url = reqwest::Url::parse(&self.url).context("profile_hubs[].url is invalid")?;
        if url.scheme() != "http" || url.host_str().is_none() {
            anyhow::bail!("profile_hubs[].url must be an absolute http URL");
        }
        if !url.path().is_empty() && url.path() != "/" {
            anyhow::bail!("profile_hubs[].url must not contain a path");
        }
        if url.port().is_some() {
            anyhow::bail!("profile_hubs[].url must not contain a TCP port");
        }
        let host = url.host_str().unwrap_or_default();
        host.parse::<weaver_core::VirtualName>()
            .context("profile_hubs[].url host must be a lowercase .virtual name")?;
        if self.weaver_network.trim().is_empty() {
            anyhow::bail!("profile_hubs[].weaver_network must not be empty");
        }
        if self.token_env.trim().is_empty() {
            anyhow::bail!("profile_hubs[].token_env must not be empty");
        }
        if self.request_timeout_ms == 0 {
            anyhow::bail!("profile_hubs[].request_timeout_ms must be greater than zero");
        }
        Ok(())
    }
}

fn validate_named_id(kind: &str, id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        anyhow::bail!("invalid {kind} id `{id}`");
    }
    Ok(())
}

fn validate_weaver_networks(networks: &[WeaverNetworkConfig]) -> Result<()> {
    let mut ids = std::collections::HashSet::new();
    for network in networks {
        network.validate()?;
        if !ids.insert(network.id.as_str()) {
            anyhow::bail!("duplicate weaver_networks id `{}`", network.id);
        }
    }
    Ok(())
}

fn validate_profile_hubs(hubs: &[ProfileHubConfig]) -> Result<()> {
    let mut ids = std::collections::HashSet::new();
    for hub in hubs {
        hub.validate()?;
        if !ids.insert(hub.id.as_str()) {
            anyhow::bail!("duplicate profile_hubs id `{}`", hub.id);
        }
    }
    Ok(())
}

fn validate_profile_hub_network_refs(config: &RuntimeConfig) -> Result<()> {
    let network_ids = config
        .weaver_networks
        .iter()
        .map(|network| network.id.as_str())
        .collect::<std::collections::HashSet<_>>();
    for hub in config.profile_hubs.iter().filter(|hub| hub.enabled) {
        if !network_ids.contains(hub.weaver_network.as_str()) {
            anyhow::bail!(
                "profile_hubs `{}` references unknown Weaver network `{}`",
                hub.id,
                hub.weaver_network
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TelemetryConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub agent_tracing: bool,
    #[serde(default = "default_agent_trace_sample_rate_percent")]
    pub agent_trace_sample_rate_percent: u8,
    #[serde(default)]
    pub capture_agent_content: bool,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            agent_tracing: false,
            agent_trace_sample_rate_percent: default_agent_trace_sample_rate_percent(),
            capture_agent_content: false,
        }
    }
}

const fn default_agent_trace_sample_rate_percent() -> u8 {
    10
}

impl TelemetryConfig {
    pub fn validate(&self) -> Result<()> {
        if !(1..=100).contains(&self.agent_trace_sample_rate_percent) {
            anyhow::bail!("telemetry.agent_trace_sample_rate_percent must be between 1 and 100");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeConfigResolutionSource {
    Initialized,
    LegacyTuiDefaults,
    Unresolved,
}

#[derive(Debug, Clone)]
pub struct RuntimeConfigResolution {
    pub data_dir: PathBuf,
    pub config: Option<RuntimeConfig>,
    pub source: RuntimeConfigResolutionSource,
}

impl RuntimeConfig {
    fn validate_auto_compress_context_percent(&self) -> Result<()> {
        if matches!(self.auto_compress_context_percent, Some(0))
            || self
                .auto_compress_context_percent
                .is_some_and(|percent| percent > 100)
        {
            anyhow::bail!("auto_compress_context_percent must be between 1 and 100");
        }
        Ok(())
    }

    pub fn default_for(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.display().to_string(),
            root_agent_id: "default".to_string(),
            model_profile: "default".to_string(),
            auto_compress_context_percent: None,
            experimental_jev_approval: ExperimentalJevApprovalConfig::default(),
            compact_tools: true,
            tool_output: ToolOutputConfig::default(),
            search: SearchConfig::default(),
            sandbox: RuntimeSandboxConfig::default_for(data_dir),
            im: ImConfig::default(),
            shell: ShellConfig::default(),
            acp: AcpConfig::default(),
            telemetry: TelemetryConfig::default(),
            weaver_networks: Vec::new(),
            profile_hubs: Vec::new(),
        }
    }

    pub fn apply_env_defaults(&self) {
        set_env_if_absent("REMI_DATA_DIR", &self.data_dir);
        set_env_if_absent("REMI_AGENT_ID", &self.root_agent_id);
        set_env_if_absent("REMI_COMPACT_TOOLS", if self.compact_tools { "true" } else { "false" });
        set_env_if_absent("REMI_MODEL_PROFILE", &self.model_profile);
        if let Some(percent) = self.auto_compress_context_percent {
            set_env_if_absent("REMI_AUTO_COMPRESS_CONTEXT_PERCENT", &percent.to_string());
        }
        if self.experimental_jev_approval.enabled {
            set_env_if_absent(
                "REMI_JEV_APPROVAL_PROFILE",
                &self.experimental_jev_approval.profile,
            );
            set_env_if_absent(
                "REMI_JEV_APPROVAL_MIN_LOW_BPS",
                &self
                    .experimental_jev_approval
                    .min_low_probability_bps
                    .to_string(),
            );
        }
        set_env_if_absent(
            "REMI_SENTRY_AGENT_TRACING",
            if self.telemetry.agent_tracing {
                "true"
            } else {
                "false"
            },
        );
        set_env_if_absent(
            "REMI_SENTRY_CAPTURE_AGENT_CONTENT",
            if self.telemetry.capture_agent_content {
                "true"
            } else {
                "false"
            },
        );
        if let Some(overflow_bytes) = self.tool_output.overflow_bytes {
            set_env_if_absent(
                "REMI_TOOL_OUTPUT_OVERFLOW_BYTES",
                &overflow_bytes.to_string(),
            );
        }
        if let Some(timeout_ms) = self.tool_output.foreground_timeout_ms {
            set_env_if_absent("REMI_TOOL_FOREGROUND_TIMEOUT_MS", &timeout_ms.to_string());
        }
        set_env_if_absent(
            "REMI_ASYNC_AGENT",
            if self.tool_output.async_agent {
                "true"
            } else {
                "false"
            },
        );
        set_env_if_absent("REMI_SANDBOX_KIND", self.sandbox.kind.as_env_value());
        set_env_if_absent(
            "REMI_SANDBOX_HOST_DIR",
            &self.sandbox.host_dir_or_data_dir(&self.data_dir),
        );
        set_env_if_absent("REMI_SANDBOX_CONTAINER_DIR", &self.sandbox.container_dir);
        set_env_if_absent("REMI_SANDBOX_IMAGE", &self.sandbox.image);
        set_env_if_absent("REMI_SANDBOX_CONTAINER_NAME", &self.sandbox.container_name);
        set_env_if_absent("REMI_IM_MODE", self.im.mode.as_env_value());
        set_env_if_absent("REMI_FEISHU_TRANSPORT", self.im.transport.as_env_value());
        set_env_if_absent("REMI_FEISHU_HOOK_HOST", &self.im.event_hook.host);
        set_env_if_absent(
            "REMI_FEISHU_HOOK_PORT",
            &self.im.event_hook.port.to_string(),
        );
        set_env_if_absent("REMI_FEISHU_HOOK_PATH", &self.im.event_hook.path);
        if !self.im.event_hook.verification_token.trim().is_empty() {
            set_env_if_absent(
                "REMI_FEISHU_HOOK_VERIFICATION_TOKEN",
                &self.im.event_hook.verification_token,
            );
        }
        set_env_if_absent(WEB_SEARCH_BACKEND_ENV, self.search.backend.as_str());
        set_env_if_absent("REMI_SHELL_MODE", self.shell.mode.as_env_value());
        set_env_if_absent("REMI_ACP_MODE", self.acp.mode.as_env_value());
        set_env_if_absent("REMI_ACP_CLIENT", self.acp.client.as_str());
        if let Some(tool_name) = self
            .acp
            .tool_name
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            set_env_if_absent("REMI_ACP_TOOL_NAME", tool_name);
        }
        if let Some(base_url) = self
            .acp
            .base_url
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            set_env_if_absent("REMI_ACP_BASE_URL", base_url);
        }
        if let Some(model) = self
            .acp
            .model
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            set_env_if_absent("REMI_ACP_MODEL", model);
        }
        if let Some(api_key) = self
            .acp
            .api_key
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            set_env_if_absent("REMI_ACP_API_KEY", api_key);
        }
        if let Some(agent_name) = self
            .acp
            .agent_name
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            set_env_if_absent("REMI_ACP_AGENT_NAME", agent_name);
        }
        if let Some(local_bin) = self.acp.local_bin.as_deref() {
            set_env_if_absent("REMI_ACP_LOCAL_BIN", local_bin);
        }
        if !self.acp.local_args.is_empty() {
            match serde_json::to_string(&self.acp.local_args) {
                Ok(value) => set_env_if_absent("REMI_ACP_LOCAL_ARGS", &value),
                Err(err) => {
                    tracing::warn!(error = %err, "failed to serialize ACP local startup args")
                }
            }
        }
    }

    pub fn apply_env_overrides(&self) {
        self.apply_env_defaults();
        set_env("REMI_DATA_DIR", &self.data_dir);
        set_env("REMI_AGENT_ID", &self.root_agent_id);
        set_env("REMI_COMPACT_TOOLS", if self.compact_tools { "true" } else { "false" });
        set_env("REMI_MODEL_PROFILE", &self.model_profile);
        if let Some(percent) = self.auto_compress_context_percent {
            set_env("REMI_AUTO_COMPRESS_CONTEXT_PERCENT", &percent.to_string());
        }
        set_env_optional(
            "REMI_JEV_APPROVAL_PROFILE",
            self.experimental_jev_approval
                .enabled
                .then_some(self.experimental_jev_approval.profile.as_str()),
        );
        set_env_optional(
            "REMI_JEV_APPROVAL_MIN_LOW_BPS",
            self.experimental_jev_approval
                .enabled
                .then(|| {
                    self.experimental_jev_approval
                        .min_low_probability_bps
                        .to_string()
                })
                .as_deref(),
        );
        if let Some(overflow_bytes) = self.tool_output.overflow_bytes {
            set_env(
                "REMI_TOOL_OUTPUT_OVERFLOW_BYTES",
                &overflow_bytes.to_string(),
            );
        } else {
            remove_env("REMI_TOOL_OUTPUT_OVERFLOW_BYTES");
        }
        if let Some(timeout_ms) = self.tool_output.foreground_timeout_ms {
            set_env("REMI_TOOL_FOREGROUND_TIMEOUT_MS", &timeout_ms.to_string());
        } else {
            remove_env("REMI_TOOL_FOREGROUND_TIMEOUT_MS");
        }
        set_env(
            "REMI_ASYNC_AGENT",
            if self.tool_output.async_agent {
                "true"
            } else {
                "false"
            },
        );
        set_env("REMI_SANDBOX_KIND", self.sandbox.kind.as_env_value());
        set_env(
            "REMI_SANDBOX_HOST_DIR",
            &self.sandbox.host_dir_or_data_dir(&self.data_dir),
        );
        set_env("REMI_SANDBOX_CONTAINER_DIR", &self.sandbox.container_dir);
        set_env("REMI_SANDBOX_IMAGE", &self.sandbox.image);
        set_env("REMI_SANDBOX_CONTAINER_NAME", &self.sandbox.container_name);
        set_env("REMI_IM_MODE", self.im.mode.as_env_value());
        set_env("REMI_FEISHU_TRANSPORT", self.im.transport.as_env_value());
        set_env("REMI_FEISHU_HOOK_HOST", &self.im.event_hook.host);
        set_env(
            "REMI_FEISHU_HOOK_PORT",
            &self.im.event_hook.port.to_string(),
        );
        set_env("REMI_FEISHU_HOOK_PATH", &self.im.event_hook.path);
        set_env_optional(
            "REMI_FEISHU_HOOK_VERIFICATION_TOKEN",
            nonempty_str(&self.im.event_hook.verification_token),
        );
        set_env(WEB_SEARCH_BACKEND_ENV, self.search.backend.as_str());
        set_env("REMI_SHELL_MODE", self.shell.mode.as_env_value());
        set_env("REMI_ACP_MODE", self.acp.mode.as_env_value());
        set_env("REMI_ACP_CLIENT", self.acp.client.as_str());
        set_env_optional("REMI_ACP_TOOL_NAME", self.acp.tool_name.as_deref());
        set_env_optional("REMI_ACP_BASE_URL", self.acp.base_url.as_deref());
        set_env_optional("REMI_ACP_MODEL", self.acp.model.as_deref());
        set_env_optional("REMI_ACP_API_KEY", self.acp.api_key.as_deref());
        set_env_optional("REMI_ACP_AGENT_NAME", self.acp.agent_name.as_deref());
        set_env_optional("REMI_ACP_LOCAL_BIN", self.acp.local_bin.as_deref());
        set_env_json_array("REMI_ACP_LOCAL_ARGS", &self.acp.local_args);
    }
}

pub fn resolve_runtime_config_for_run(
    data_dir: &Path,
    tui_mode: bool,
) -> Result<RuntimeConfigResolution> {
    resolve_runtime_config_at_for_run(&runtime_config_path(data_dir), data_dir, tui_mode)
}

pub fn resolve_runtime_config_at_for_run(
    config_path: &Path,
    data_dir: &Path,
    tui_mode: bool,
) -> Result<RuntimeConfigResolution> {
    match detect_setup_state_at(config_path, data_dir) {
        SetupState::Initialized { config, .. } => {
            config.apply_env_overrides();
            let data_dir = PathBuf::from(
                std::env::var("REMI_DATA_DIR").unwrap_or_else(|_| config.data_dir.clone()),
            );
            Ok(RuntimeConfigResolution {
                data_dir,
                config: Some(config),
                source: RuntimeConfigResolutionSource::Initialized,
            })
        }
        SetupState::LegacyEnvCompatible { .. } if tui_mode => {
            let config = RuntimeConfig::default_for(data_dir);
            config.apply_env_defaults();
            let data_dir = PathBuf::from(
                std::env::var("REMI_DATA_DIR").unwrap_or_else(|_| config.data_dir.clone()),
            );
            Ok(RuntimeConfigResolution {
                data_dir,
                config: Some(config),
                source: RuntimeConfigResolutionSource::LegacyTuiDefaults,
            })
        }
        SetupState::Invalid { error, .. } => anyhow::bail!("runtime config is invalid: {error}"),
        SetupState::LegacyEnvCompatible { .. } | SetupState::Uninitialized { .. } => {
            Ok(RuntimeConfigResolution {
                data_dir: data_dir.to_path_buf(),
                config: None,
                source: RuntimeConfigResolutionSource::Unresolved,
            })
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolOutputConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_timeout_ms: Option<u64>,
    #[serde(default)]
    pub async_agent: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SearchConfig {
    pub backend: WebSearchBackend,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeSandboxConfig {
    pub kind: RuntimeSandboxKind,
    #[serde(default)]
    pub host_dir: String,
    #[serde(default = "default_container_dir")]
    pub container_dir: String,
    #[serde(default = "default_sandbox_image")]
    pub image: String,
    #[serde(default = "default_container_name")]
    pub container_name: String,
}

impl RuntimeSandboxConfig {
    pub fn default_for(data_dir: &Path) -> Self {
        Self {
            kind: RuntimeSandboxKind::NoSandbox,
            host_dir: data_dir.display().to_string(),
            container_dir: default_container_dir(),
            image: default_sandbox_image(),
            container_name: default_container_name(),
        }
    }

    pub fn host_dir_or_data_dir(&self, data_dir: &str) -> String {
        if self.host_dir.trim().is_empty() {
            data_dir.to_string()
        } else {
            self.host_dir.clone()
        }
    }
}

impl Default for RuntimeSandboxConfig {
    fn default() -> Self {
        Self {
            kind: RuntimeSandboxKind::Disabled,
            host_dir: String::new(),
            container_dir: default_container_dir(),
            image: default_sandbox_image(),
            container_name: default_container_name(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSandboxKind {
    Disabled,
    NoSandbox,
    Docker,
}

impl RuntimeSandboxKind {
    pub fn as_env_value(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NoSandbox => "no_sandbox",
            Self::Docker => "docker",
        }
    }
}

fn default_container_dir() -> String {
    "/workspace".to_string()
}

fn default_sandbox_image() -> String {
    "mcr.microsoft.com/devcontainers/base:bookworm".to_string()
}

fn default_container_name() -> String {
    "remi-cat-sandbox".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImConfig {
    /// Automatically create IM channels for ACP and agent sub-sessions.
    /// Explicit forks always create their channel independently of this switch.
    #[serde(default)]
    pub auto_open_sub_session_channel: bool,
    #[serde(default)]
    pub mode: ImMode,
    #[serde(default)]
    pub transport: FeishuTransport,
    #[serde(default)]
    pub event_hook: FeishuEventHookRuntimeConfig,
}

/// Non-secret configuration for the concrete IM connectors assembled by a
/// profile. Credential fields name environment/secret-store keys; they never
/// contain credential values.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ChannelsConfig {
    pub channels: Vec<ChannelInstanceConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChannelInstanceConfig {
    Feishu {
        id: String,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default)]
        transport: FeishuTransport,
        #[serde(default)]
        event_hook: FeishuChannelEventHookConfig,
        #[serde(default)]
        credentials: FeishuCredentialRefs,
    },
}

impl ChannelInstanceConfig {
    pub fn id(&self) -> &str {
        match self {
            Self::Feishu { id, .. } => id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct FeishuCredentialRefs {
    pub app_id_env: String,
    pub app_secret_env: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct FeishuChannelEventHookConfig {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub verification_token_env: Option<String>,
}

impl Default for FeishuChannelEventHookConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8788,
            path: "/feishu/events".to_string(),
            verification_token_env: None,
        }
    }
}

impl Default for FeishuCredentialRefs {
    fn default() -> Self {
        Self {
            app_id_env: "FEISHU_APP_ID".to_string(),
            app_secret_env: "FEISHU_APP_SECRET".to_string(),
        }
    }
}

impl ChannelsConfig {
    pub fn from_legacy(im: &ImConfig) -> Self {
        let channels = if matches!(im.mode, ImMode::Disabled) {
            Vec::new()
        } else {
            vec![ChannelInstanceConfig::Feishu {
                id: "feishu.default".to_string(),
                enabled: true,
                transport: im.transport.clone(),
                event_hook: FeishuChannelEventHookConfig {
                    host: im.event_hook.host.clone(),
                    port: im.event_hook.port,
                    path: im.event_hook.path.clone(),
                    verification_token_env: (!im.event_hook.verification_token.trim().is_empty())
                        .then(|| "REMI_FEISHU_HOOK_VERIFICATION_TOKEN".to_string()),
                },
                credentials: FeishuCredentialRefs::default(),
            }]
        };
        Self { channels }
    }

    pub fn validate(&self) -> Result<()> {
        let mut ids = std::collections::HashSet::new();
        let mut event_hooks = std::collections::HashSet::new();
        for channel in &self.channels {
            let id = channel.id().trim();
            if id.is_empty()
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
            {
                anyhow::bail!("invalid channel instance id `{id}`");
            }
            if !ids.insert(id) {
                anyhow::bail!("duplicate channel instance id `{id}`");
            }
            match channel {
                ChannelInstanceConfig::Feishu { credentials, .. }
                    if credentials.app_id_env.trim().is_empty()
                        || credentials.app_secret_env.trim().is_empty() =>
                {
                    anyhow::bail!("channel `{id}` credential environment names must not be empty")
                }
                ChannelInstanceConfig::Feishu {
                    enabled: true,
                    transport: FeishuTransport::EventHook,
                    event_hook,
                    ..
                } => {
                    if event_hook
                        .verification_token_env
                        .as_deref()
                        .is_some_and(|value| value.trim().is_empty())
                    {
                        anyhow::bail!("channel `{id}` verification_token_env must not be empty");
                    }
                    let endpoint = (event_hook.host.trim().to_string(), event_hook.port);
                    if !event_hooks.insert(endpoint) {
                        anyhow::bail!(
                            "multiple enabled Feishu event_hook channels cannot bind the same host and port"
                        );
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Default for ImConfig {
    fn default() -> Self {
        Self {
            auto_open_sub_session_channel: false,
            mode: ImMode::Feishu,
            transport: FeishuTransport::WebSocket,
            event_hook: FeishuEventHookRuntimeConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ImMode {
    #[default]
    Feishu,
    Disabled,
}

impl ImMode {
    pub fn as_env_value(&self) -> &'static str {
        match self {
            Self::Feishu => "feishu",
            Self::Disabled => "disabled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FeishuTransport {
    #[default]
    WebSocket,
    EventHook,
}

impl FeishuTransport {
    pub fn as_env_value(&self) -> &'static str {
        match self {
            Self::WebSocket => "websocket",
            Self::EventHook => "event_hook",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeishuEventHookRuntimeConfig {
    pub host: String,
    pub port: u16,
    pub path: String,
    #[serde(default)]
    pub verification_token: String,
}

impl Default for FeishuEventHookRuntimeConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8788,
            path: "/feishu/events".to_string(),
            verification_token: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellConfig {
    pub mode: ShellMode,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            mode: ShellMode::Disabled,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShellMode {
    Disabled,
    Local,
}

impl ShellMode {
    pub fn as_env_value(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Local => "local",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcpConfig {
    pub mode: AcpMode,
    #[serde(default)]
    pub client: AcpClient,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_bin: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_args: Vec<String>,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            mode: AcpMode::LocalStub,
            client: AcpClient::Codex,
            tool_name: None,
            agent_name: None,
            base_url: None,
            model: None,
            api_key: None,
            local_bin: None,
            local_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpClient {
    Remi,
    Codex,
    Other(String),
}

impl Default for AcpClient {
    fn default() -> Self {
        Self::Codex
    }
}

impl AcpClient {
    pub fn new(value: impl Into<String>) -> Self {
        match value.into().trim().to_ascii_lowercase().as_str() {
            "remi" => Self::Remi,
            "codex" => Self::Codex,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Remi => "remi",
            Self::Codex => "codex",
            Self::Other(value) => value,
        }
    }
}

impl Serialize for AcpClient {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AcpClient {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(serde::de::Error::custom("acp.client must not be empty"));
        }
        Ok(Self::new(trimmed))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AcpMode {
    LocalStub,
    Remote,
}

impl AcpMode {
    pub fn as_env_value(&self) -> &'static str {
        match self {
            Self::LocalStub => "local",
            Self::Remote => "remote",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupState {
    Initialized {
        config_path: PathBuf,
        config: RuntimeConfig,
    },
    Invalid {
        config_path: PathBuf,
        error: String,
    },
    LegacyEnvCompatible {
        data_dir: PathBuf,
    },
    Uninitialized {
        data_dir: PathBuf,
    },
}

impl SetupState {
    pub fn is_initialized(&self) -> bool {
        matches!(self, Self::Initialized { .. })
    }

    pub fn config_path(&self) -> PathBuf {
        match self {
            Self::Initialized { config_path, .. } | Self::Invalid { config_path, .. } => {
                config_path.clone()
            }
            Self::LegacyEnvCompatible { data_dir } | Self::Uninitialized { data_dir } => {
                runtime_config_path(data_dir)
            }
        }
    }
}

pub fn runtime_config_path(data_dir: &Path) -> PathBuf {
    data_dir.join(RUNTIME_FILE_NAME)
}

pub fn load_runtime_config(data_dir: &Path) -> Result<Option<RuntimeConfig>> {
    let path = runtime_config_path(data_dir);
    load_runtime_config_at(&path, data_dir)
}

pub fn load_runtime_config_at(path: &Path, data_dir: &Path) -> Result<Option<RuntimeConfig>> {
    if !path.exists() {
        return Ok(None);
    }
    let config: RuntimeConfig =
        Figment::from(Serialized::defaults(RuntimeConfig::default_for(data_dir)))
            .merge(Yaml::file(&path))
            .extract()
            .with_context(|| format!("loading runtime config {}", path.display()))?;
    config.telemetry.validate()?;
    config.experimental_jev_approval.validate()?;
    config.validate_auto_compress_context_percent()?;
    validate_weaver_networks(&config.weaver_networks)?;
    validate_profile_hubs(&config.profile_hubs)?;
    validate_profile_hub_network_refs(&config)?;
    Ok(Some(config))
}

pub fn load_channels_config_at(path: &Path) -> Result<Option<ChannelsConfig>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading channel config {}", path.display()))?;
    let config: ChannelsConfig = serde_yaml::from_str(&raw)
        .with_context(|| format!("parsing channel config {}", path.display()))?;
    config.validate()?;
    Ok(Some(config))
}

pub fn write_channels_config_at(path: &Path, config: &ChannelsConfig) -> Result<PathBuf> {
    config.validate()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let raw = serde_yaml::to_string(config).context("serializing channel config")?;
    let temporary = path.with_extension(format!(
        "{}.{}.tmp",
        path.extension()
            .and_then(|value| value.to_str())
            .unwrap_or("yaml"),
        std::process::id()
    ));
    std::fs::write(&temporary, raw).with_context(|| format!("writing {}", temporary.display()))?;
    crate::atomic_file::replace(&temporary, path)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(path.to_path_buf())
}

pub fn write_runtime_config(data_dir: &Path, config: &RuntimeConfig) -> Result<PathBuf> {
    write_runtime_config_at(&runtime_config_path(data_dir), config)
}

pub fn write_runtime_config_at(path: &Path, config: &RuntimeConfig) -> Result<PathBuf> {
    config.telemetry.validate()?;
    config.validate_auto_compress_context_percent()?;
    validate_weaver_networks(&config.weaver_networks)?;
    validate_profile_hubs(&config.profile_hubs)?;
    validate_profile_hub_network_refs(config)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let raw = serde_yaml::to_string(config).context("serializing runtime config")?;
    crate::atomic_file::write(path, raw.as_bytes())
        .with_context(|| format!("replacing runtime config {}", path.display()))?;
    Ok(path.to_path_buf())
}

pub fn detect_setup_state(data_dir: &Path) -> SetupState {
    let path = runtime_config_path(data_dir);
    detect_setup_state_at(&path, data_dir)
}

pub fn detect_setup_state_at(path: &Path, data_dir: &Path) -> SetupState {
    let path = path.to_path_buf();
    if path.exists() {
        match load_runtime_config_at(&path, data_dir) {
            Ok(Some(config)) => SetupState::Initialized {
                config_path: path,
                config,
            },
            Ok(None) => SetupState::Uninitialized {
                data_dir: data_dir.to_path_buf(),
            },
            Err(err) => SetupState::Invalid {
                config_path: path,
                error: err.to_string(),
            },
        }
    } else if has_legacy_env_credentials() {
        SetupState::LegacyEnvCompatible {
            data_dir: data_dir.to_path_buf(),
        }
    } else {
        SetupState::Uninitialized {
            data_dir: data_dir.to_path_buf(),
        }
    }
}

pub fn has_legacy_env_credentials() -> bool {
    std::env::var("MIMO_API_KEY")
        .or_else(|_| std::env::var("MOONSHOT_API_KEY"))
        .or_else(|_| std::env::var("KIMI_API_KEY"))
        .or_else(|_| std::env::var("GLM_API_KEY"))
        .or_else(|_| std::env::var("ZHIPU_API_KEY"))
        .or_else(|_| std::env::var("BIGMODEL_API_KEY"))
        .or_else(|_| std::env::var("OPENAI_API_KEY"))
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

pub fn load_dotenv_pairs(path: &Path) -> Result<BTreeMap<String, String>> {
    let mut pairs = BTreeMap::new();
    if !path.exists() {
        return Ok(pairs);
    }
    for item in
        dotenvy::from_path_iter(path).with_context(|| format!("reading {}", path.display()))?
    {
        let (key, value) = item?;
        pairs.insert(key, value);
    }
    Ok(pairs)
}

pub fn write_dotenv_pairs(path: &Path, pairs: &BTreeMap<String, String>) -> Result<()> {
    let mut lines = String::new();
    for (key, value) in pairs {
        lines.push_str(key);
        lines.push('=');
        lines.push_str(value);
        lines.push('\n');
    }
    std::fs::write(path, lines).with_context(|| format!("writing {}", path.display()))
}

pub fn upsert_dotenv_value(path: &Path, key: &str, value: &str) -> Result<()> {
    let mut pairs = load_dotenv_pairs(path)?;
    pairs.insert(key.to_string(), value.to_string());
    write_dotenv_pairs(path, &pairs)
}

fn set_env_if_absent(key: &str, value: &str) {
    if std::env::var_os(key).is_none() {
        set_env(key, value);
    }
}

fn set_env(key: &str, value: &str) {
    unsafe {
        std::env::set_var(key, value);
    }
}

fn remove_env(key: &str) {
    unsafe {
        std::env::remove_var(key);
    }
}

fn nonempty_str(value: &str) -> Option<&str> {
    (!value.trim().is_empty()).then_some(value)
}

fn set_env_optional(key: &str, value: Option<&str>) {
    match value.filter(|value| !value.trim().is_empty()) {
        Some(value) => set_env(key, value),
        None => remove_env(key),
    }
}

fn set_env_json_array(key: &str, values: &[String]) {
    if values.is_empty() {
        remove_env(key);
        return;
    }
    match serde_json::to_string(values) {
        Ok(value) => set_env(key, &value),
        Err(err) => tracing::warn!(key, error = %err, "failed to serialize runtime env array"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        detect_setup_state, load_runtime_config, resolve_runtime_config_for_run,
        runtime_config_path, validate_profile_hubs, validate_weaver_networks, write_runtime_config,
        AcpClient, ImMode, RuntimeConfig, RuntimeConfigResolutionSource, SetupState,
    };
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn sub_session_channels_are_opt_in() {
        let default = RuntimeConfig::default_for(std::path::Path::new(".remi-cat"));
        assert!(!default.im.auto_open_sub_session_channel);
        for im in [
            "",
            "im: {}",
            "im:\n  auto_open_sub_session_channel: false",
            "im:\n  auto_open_sub_session_channel: true",
        ] {
            let raw = format!(
                "data_dir: .remi-cat\nroot_agent_id: default\nmodel_profile: default\n{im}\n"
            );
            let config: RuntimeConfig = serde_yaml::from_str(&raw).unwrap();
            assert_eq!(
                config.im.auto_open_sub_session_channel,
                im.ends_with("true")
            );
            let restored: RuntimeConfig =
                serde_yaml::from_str(&serde_yaml::to_string(&config).unwrap()).unwrap();
            assert_eq!(restored.im, config.im);
        }
    }

    #[test]
    fn experimental_jev_approval_is_opt_in_and_validated() {
        let default = RuntimeConfig::default_for(std::path::Path::new(".remi-cat"));
        assert!(!default.experimental_jev_approval.enabled);
        let raw = r#"
data_dir: .remi-cat
root_agent_id: default
model_profile: default
experimental_jev_approval:
  enabled: true
  profile: custom-jev
  min_low_probability_bps: 9950
"#;
        let config: RuntimeConfig = serde_yaml::from_str(raw).unwrap();
        assert!(config.experimental_jev_approval.enabled);
        assert_eq!(config.experimental_jev_approval.profile, "custom-jev");
        config.experimental_jev_approval.validate().unwrap();
        let mut invalid = config.experimental_jev_approval;
        invalid.min_low_probability_bps = 10_001;
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn runtime_config_round_trip() {
        let dir =
            std::env::temp_dir().join(format!("remi-runtime-config-{}", uuid::Uuid::new_v4()));
        let mut cfg = RuntimeConfig {
            data_dir: dir.display().to_string(),
            root_agent_id: "default".into(),
            model_profile: "deepseek-v4-flash".into(),
            auto_compress_context_percent: Some(75),
            compact_tools: false,
            tool_output: super::ToolOutputConfig {
                overflow_bytes: Some(32_768),
                foreground_timeout_ms: Some(15_000),
                async_agent: true,
            },
            search: super::SearchConfig {
                backend: bot_core::search::WebSearchBackend::DeepSeek,
            },
            sandbox: super::RuntimeSandboxConfig::default_for(&dir),
            im: Default::default(),
            shell: Default::default(),
            acp: Default::default(),
            experimental_jev_approval: Default::default(),
            telemetry: Default::default(),
            weaver_networks: Default::default(),
            profile_hubs: Default::default(),
        };
        cfg.acp.local_bin = Some("codex-acp".into());
        cfg.acp.local_args = vec!["--some-acp-option".into()];
        write_runtime_config(&dir, &cfg).unwrap();
        let loaded = load_runtime_config(&dir).unwrap().unwrap();
        assert_eq!(loaded, cfg);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn auto_compress_context_percent_must_be_within_one_to_one_hundred() {
        let mut config = RuntimeConfig::default_for(std::path::Path::new(".remi-cat"));
        assert!(config.validate_auto_compress_context_percent().is_ok());
        config.auto_compress_context_percent = Some(75);
        assert!(config.validate_auto_compress_context_percent().is_ok());
        config.auto_compress_context_percent = Some(0);
        assert!(config.validate_auto_compress_context_percent().is_err());
        config.auto_compress_context_percent = Some(101);
        assert!(config.validate_auto_compress_context_percent().is_err());
    }

    #[test]
    fn configured_auto_compress_context_percent_sets_runtime_environment() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let previous = std::env::var_os("REMI_AUTO_COMPRESS_CONTEXT_PERCENT");
        let mut config = RuntimeConfig::default_for(std::path::Path::new(".remi-cat"));
        config.auto_compress_context_percent = Some(70);
        config.apply_env_overrides();
        assert_eq!(
            std::env::var("REMI_AUTO_COMPRESS_CONTEXT_PERCENT").unwrap(),
            "70"
        );
        unsafe {
            match previous {
                Some(value) => std::env::set_var("REMI_AUTO_COMPRESS_CONTEXT_PERCENT", value),
                None => std::env::remove_var("REMI_AUTO_COMPRESS_CONTEXT_PERCENT"),
            }
        }
    }

    #[test]
    fn runtime_config_defaults_missing_tool_output() {
        let raw = r#"
data_dir: .remi-cat
root_agent_id: default
model_profile: default
"#;
        let cfg: RuntimeConfig = serde_yaml::from_str(raw).unwrap();

        assert!(cfg.compact_tools);
        assert_eq!(cfg.tool_output.overflow_bytes, None);
        assert_eq!(cfg.tool_output.foreground_timeout_ms, None);
        assert!(cfg.telemetry.enabled);
        assert!(!cfg.telemetry.agent_tracing);
        assert_eq!(cfg.telemetry.agent_trace_sample_rate_percent, 10);
        assert!(!cfg.telemetry.capture_agent_content);
        assert!(cfg.weaver_networks.is_empty());
        assert!(cfg.profile_hubs.is_empty());
    }

    #[test]
    fn legacy_admin_config_is_ignored_and_not_serialized() {
        let raw = r#"
data_dir: .remi-cat
root_agent_id: default
model_profile: default
admin:
  enabled: true
  host: 0.0.0.0
  port: 8787
"#;
        let cfg: RuntimeConfig = serde_yaml::from_str(raw).unwrap();
        let serialized = serde_yaml::to_string(&cfg).unwrap();
        assert!(!serialized.contains("admin:"));
        assert!(!serialized.contains("8787"));
    }

    #[test]
    fn profile_hub_config_is_read_only_and_validated() {
        let raw = r#"
data_dir: .remi-cat
root_agent_id: default
model_profile: default
weaver_networks:
  - id: office-net
    data_dir: weaver/office
    master_key_file: secrets/office.key
    root_public_key: "0000000000000000000000000000000000000000000000000000000000000000"
    app_addr: "1111111111111111111111111111111111111111111111111111111111111111"
    device_id: "2222222222222222222222222222222222222222222222222222222222222222"
profile_hubs:
  - id: office
    url: http://office-hub.virtual
    weaver_network: office-net
    token_env: OFFICE_PROFILE_HUB_TOKEN
    request_timeout_ms: 2500
  - id: home
    enabled: false
    url: http://home-hub.virtual
    token_env: HOME_PROFILE_HUB_TOKEN
"#;
        let cfg: RuntimeConfig = serde_yaml::from_str(raw).unwrap();
        validate_weaver_networks(&cfg.weaver_networks).unwrap();
        validate_profile_hubs(&cfg.profile_hubs).unwrap();
        assert_eq!(cfg.profile_hubs.len(), 2);
        assert_eq!(cfg.profile_hubs[0].id, "office");
        assert_eq!(cfg.profile_hubs[0].url, "http://office-hub.virtual");
        assert_eq!(cfg.profile_hubs[0].weaver_network, "office-net");
        assert_eq!(cfg.profile_hubs[0].token_env, "OFFICE_PROFILE_HUB_TOKEN");

        let mut invalid = cfg.profile_hubs[0].clone();
        invalid.url = "http://office-hub.virtual/api/v1".to_string();
        assert!(invalid.validate().is_err());

        let duplicate = vec![cfg.profile_hubs[0].clone(), cfg.profile_hubs[0].clone()];
        assert!(validate_profile_hubs(&duplicate).is_err());
    }

    #[test]
    fn channel_config_supports_multiple_named_feishu_instances() {
        let config: super::ChannelsConfig = serde_yaml::from_str(
            r#"
channels:
  - kind: feishu
    id: work
    credentials:
      app_id_env: FEISHU_WORK_APP_ID
      app_secret_env: FEISHU_WORK_APP_SECRET
  - kind: feishu
    id: travel
    transport: event_hook
    event_hook:
      host: 127.0.0.1
      port: 9788
      path: /travel/events
      verification_token_env: FEISHU_TRAVEL_VERIFICATION_TOKEN
    credentials:
      app_id_env: FEISHU_TRAVEL_APP_ID
      app_secret_env: FEISHU_TRAVEL_APP_SECRET
"#,
        )
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.channels.len(), 2);
        assert_eq!(config.channels[0].id(), "work");
        assert_eq!(config.channels[1].id(), "travel");
    }

    #[test]
    fn channel_config_rejects_duplicate_instance_ids() {
        let config = super::ChannelsConfig {
            channels: vec![
                super::ChannelInstanceConfig::Feishu {
                    id: "work".into(),
                    enabled: true,
                    transport: Default::default(),
                    event_hook: Default::default(),
                    credentials: Default::default(),
                },
                super::ChannelInstanceConfig::Feishu {
                    id: "work".into(),
                    enabled: true,
                    transport: Default::default(),
                    event_hook: Default::default(),
                    credentials: Default::default(),
                },
            ],
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn telemetry_rejects_invalid_agent_trace_sample_rate() {
        for percent in [0, 101] {
            let telemetry = super::TelemetryConfig {
                agent_trace_sample_rate_percent: percent,
                ..Default::default()
            };
            assert!(telemetry.validate().is_err());
        }
        assert!(super::TelemetryConfig {
            agent_trace_sample_rate_percent: 100,
            ..Default::default()
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn detects_invalid_runtime_config() {
        let dir =
            std::env::temp_dir().join(format!("remi-runtime-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(runtime_config_path(&dir), "not: [valid").unwrap();
        match detect_setup_state(&dir) {
            SetupState::Invalid { .. } => {}
            other => panic!("expected invalid state, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn detects_legacy_env_compatibility_without_runtime_yaml() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir =
            std::env::temp_dir().join(format!("remi-runtime-config-{}", uuid::Uuid::new_v4()));
        unsafe {
            std::env::set_var("OPENAI_API_KEY", "test-key");
        }
        match detect_setup_state(&dir) {
            SetupState::LegacyEnvCompatible { .. } => {}
            other => panic!("expected legacy env state, got {other:?}"),
        }
        unsafe {
            std::env::remove_var("OPENAI_API_KEY");
        }
    }

    #[test]
    fn default_acp_client_is_codex() {
        let cfg = RuntimeConfig::default_for(std::path::Path::new(".remi-cat"));
        assert_eq!(cfg.acp.client, AcpClient::Codex);
    }

    #[test]
    fn apply_env_defaults_sets_local_args_as_json() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::remove_var("REMI_ACP_LOCAL_ARGS");
        }
        let mut cfg = RuntimeConfig::default_for(std::path::Path::new(".remi-cat"));
        cfg.acp.local_args = vec!["--some-acp-option".into()];
        cfg.apply_env_defaults();
        assert_eq!(
            std::env::var("REMI_ACP_LOCAL_ARGS").unwrap(),
            r#"["--some-acp-option"]"#
        );
        unsafe {
            std::env::remove_var("REMI_ACP_LOCAL_ARGS");
        }
    }

    #[test]
    fn apply_env_overrides_replaces_stale_model_profile_env() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::set_var("REMI_MODEL_PROFILE", "default");
            std::env::set_var("REMI_AGENT_ID", "old-agent");
        }
        let mut cfg = RuntimeConfig::default_for(std::path::Path::new(".remi-cat"));
        cfg.root_agent_id = "default".to_string();
        cfg.model_profile = "deepseek-v4-flash".to_string();
        cfg.apply_env_overrides();
        assert_eq!(
            std::env::var("REMI_MODEL_PROFILE").unwrap(),
            "deepseek-v4-flash"
        );
        assert_eq!(std::env::var("REMI_AGENT_ID").unwrap(), "default");
        unsafe {
            std::env::remove_var("REMI_MODEL_PROFILE");
            std::env::remove_var("REMI_AGENT_ID");
        }
    }

    #[test]
    fn apply_env_overrides_uses_configured_acp_process() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::remove_var("REMI_ACP_LOCAL_BIN");
            std::env::remove_var("REMI_ACP_LOCAL_ARGS");
        }

        let mut cfg = RuntimeConfig::default_for(std::path::Path::new(".remi-cat"));
        cfg.acp.client = AcpClient::Codex;
        cfg.acp.local_bin = Some("/usr/local/bin/codex-acp".to_string());
        cfg.acp.local_args = vec!["--some-acp-option".to_string()];
        cfg.apply_env_overrides();

        assert_eq!(
            std::env::var("REMI_ACP_LOCAL_BIN").unwrap(),
            "/usr/local/bin/codex-acp"
        );
        assert_eq!(
            std::env::var("REMI_ACP_LOCAL_ARGS").unwrap(),
            r#"["--some-acp-option"]"#
        );

        unsafe {
            std::env::remove_var("REMI_ACP_LOCAL_BIN");
            std::env::remove_var("REMI_ACP_LOCAL_ARGS");
        }
    }

    #[test]
    fn apply_env_overrides_replaces_stale_runtime_env() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::set_var("REMI_ACP_CLIENT", "codex");
            std::env::set_var("REMI_ACP_TOOL_NAME", "old_acp");
            std::env::set_var("REMI_ACP_LOCAL_ARGS", r#"["old"]"#);
            std::env::set_var("REMI_SHELL_MODE", "disabled");
            std::env::set_var(super::WEB_SEARCH_BACKEND_ENV, "exa");
            std::env::set_var("REMI_SANDBOX_KIND", "docker");
            std::env::set_var("REMI_IM_MODE", "feishu");
            std::env::set_var("REMI_TOOL_OUTPUT_OVERFLOW_BYTES", "1");
            std::env::set_var("REMI_TOOL_FOREGROUND_TIMEOUT_MS", "1");
        }

        let mut cfg = RuntimeConfig::default_for(std::path::Path::new(".remi-cat"));
        cfg.tool_output.overflow_bytes = Some(7777);
        cfg.tool_output.foreground_timeout_ms = Some(12_345);
        cfg.sandbox.kind = super::RuntimeSandboxKind::NoSandbox;
        cfg.shell.mode = super::ShellMode::Local;
        cfg.search.backend = bot_core::search::WebSearchBackend::DeepSeek;
        cfg.im.mode = ImMode::Disabled;
        cfg.acp.client = AcpClient::Remi;
        cfg.acp.tool_name = Some("e2e_acp".to_string());
        cfg.acp.local_args = vec!["hello".to_string(), "world".to_string()];

        cfg.apply_env_overrides();

        assert_eq!(std::env::var("REMI_ACP_CLIENT").unwrap(), "remi");
        assert_eq!(std::env::var("REMI_ACP_TOOL_NAME").unwrap(), "e2e_acp");
        assert_eq!(
            std::env::var("REMI_ACP_LOCAL_ARGS").unwrap(),
            r#"["hello","world"]"#
        );
        assert_eq!(std::env::var("REMI_SHELL_MODE").unwrap(), "local");
        assert_eq!(
            std::env::var(super::WEB_SEARCH_BACKEND_ENV).unwrap(),
            "deepseek"
        );
        assert_eq!(std::env::var("REMI_SANDBOX_KIND").unwrap(), "no_sandbox");
        assert_eq!(std::env::var("REMI_IM_MODE").unwrap(), "disabled");
        assert_eq!(
            std::env::var("REMI_TOOL_OUTPUT_OVERFLOW_BYTES").unwrap(),
            "7777"
        );
        assert_eq!(
            std::env::var("REMI_TOOL_FOREGROUND_TIMEOUT_MS").unwrap(),
            "12345"
        );

        unsafe {
            std::env::remove_var("REMI_ACP_CLIENT");
            std::env::remove_var("REMI_ACP_TOOL_NAME");
            std::env::remove_var("REMI_ACP_LOCAL_ARGS");
            std::env::remove_var("REMI_SHELL_MODE");
            std::env::remove_var(super::WEB_SEARCH_BACKEND_ENV);
            std::env::remove_var("REMI_SANDBOX_KIND");
            std::env::remove_var("REMI_IM_MODE");
            std::env::remove_var("REMI_TOOL_OUTPUT_OVERFLOW_BYTES");
            std::env::remove_var("REMI_TOOL_FOREGROUND_TIMEOUT_MS");
        }
    }

    #[test]
    fn resolver_uses_initialized_runtime_config_as_authority() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir =
            std::env::temp_dir().join(format!("remi-runtime-config-{}", uuid::Uuid::new_v4()));
        let mut cfg = RuntimeConfig::default_for(&dir);
        cfg.model_profile = "deepseek-v4-flash".to_string();
        write_runtime_config(&dir, &cfg).unwrap();
        unsafe {
            std::env::set_var("REMI_MODEL_PROFILE", "default");
        }

        let resolution = resolve_runtime_config_for_run(&dir, false).unwrap();
        assert_eq!(
            resolution.source,
            RuntimeConfigResolutionSource::Initialized
        );
        assert_eq!(resolution.data_dir, dir);
        assert_eq!(
            resolution.config.unwrap().model_profile,
            "deepseek-v4-flash"
        );
        assert_eq!(
            std::env::var("REMI_MODEL_PROFILE").unwrap(),
            "deepseek-v4-flash"
        );

        unsafe {
            std::env::remove_var("REMI_MODEL_PROFILE");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resolver_applies_legacy_defaults_only_for_tui_mode() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir =
            std::env::temp_dir().join(format!("remi-runtime-config-{}", uuid::Uuid::new_v4()));
        unsafe {
            std::env::remove_var("REMI_DATA_DIR");
            std::env::remove_var("REMI_MODEL_PROFILE");
            std::env::set_var("OPENAI_API_KEY", "test-key");
        }

        let unresolved = resolve_runtime_config_for_run(&dir, false).unwrap();
        assert_eq!(unresolved.source, RuntimeConfigResolutionSource::Unresolved);
        assert!(unresolved.config.is_none());

        let tui_resolution = resolve_runtime_config_for_run(&dir, true).unwrap();
        assert_eq!(
            tui_resolution.source,
            RuntimeConfigResolutionSource::LegacyTuiDefaults
        );
        assert_eq!(
            std::env::var("REMI_MODEL_PROFILE").unwrap(),
            RuntimeConfig::default_for(&dir).model_profile
        );

        unsafe {
            std::env::remove_var("REMI_DATA_DIR");
            std::env::remove_var("REMI_MODEL_PROFILE");
            std::env::remove_var("OPENAI_API_KEY");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disabled_im_mode_round_trips() {
        let dir =
            std::env::temp_dir().join(format!("remi-runtime-config-{}", uuid::Uuid::new_v4()));
        let mut cfg = RuntimeConfig::default_for(&dir);
        cfg.im.mode = ImMode::Disabled;
        write_runtime_config(&dir, &cfg).unwrap();
        let loaded = load_runtime_config(&dir).unwrap().unwrap();
        assert_eq!(loaded.im.mode, ImMode::Disabled);
        assert_eq!(loaded.im.mode.as_env_value(), "disabled");
        let _ = std::fs::remove_dir_all(dir);
    }
}
