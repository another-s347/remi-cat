//! Thread-safe embedding API for host applications.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex as StdMutex};
use std::thread::JoinHandle;

use anyhow::{anyhow, Context};
use bot_core::{
    AgentProfile, BuiltinSkill, Content, DynamicTool, ModelProfileConfig, ReasoningEffort,
    SkillSummary, SteerQueuedEvent, SteerSubmitResult, ThreadHistoryMessage, ToolApprovalDecision,
    ToolApprovalRequest, UserQuestionRequest, UserQuestionResponse, WorkflowDefinition,
};
use futures::StreamExt;
use remi_agentloop::prelude::CancellationToken;
use remi_agentloop::prelude::{ProtocolEvent, RunId, SubSessionEvent, ThreadId};
use tokio::sync::{mpsc, oneshot};
use tracing::Instrument as _;

use crate::channel::feishu::LocalImFileBridge;
use crate::core::{ChatChannel, ChatRequest, CoreChatEvent, Runtime};
use crate::secret_store::SecretStore;
#[cfg(test)]
use crate::session::ChannelBinding;
use crate::session::{Session, SessionRuntime, SubSessionKind};
use crate::SESSION_AGENT_ID_METADATA_KEY;
use bot_core::tool_tasks::TOOL_TASK_RUNNING;
use bot_core::{CatBotBuilder, ImFileBridge};
use user_store::UserStore;

const COMMAND_CAPACITY: usize = 128;
const EVENT_CAPACITY: usize = 64;
const SESSION_APP_ID_METADATA_KEY: &str = "application_id";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicationProfileInfo {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub version: Option<String>,
    pub capabilities: crate::instance_profile::ProfileCapabilities,
    pub endpoint: crate::instance_profile::ProfileEndpoint,
}

impl ApplicationProfileInfo {
    fn generic(app_id: impl Into<String>) -> Self {
        let id = app_id.into();
        Self {
            name: id.clone(),
            id,
            description: None,
            version: None,
            capabilities: crate::instance_profile::ProfileCapabilities::default(),
            endpoint: crate::instance_profile::ProfileEndpoint::Local {
                command: String::new(),
            },
        }
    }
}

impl From<&crate::instance_profile::ApplicationProfileManifest> for ApplicationProfileInfo {
    fn from(profile: &crate::instance_profile::ApplicationProfileManifest) -> Self {
        Self {
            id: profile.id.clone(),
            name: profile.name.clone(),
            description: profile.description.clone(),
            version: profile.version.clone(),
            capabilities: profile.capabilities.clone(),
            endpoint: profile.endpoint.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicationInfo {
    pub app_id: String,
    pub profile: ApplicationProfileInfo,
    pub workspace: PathBuf,
    pub data_dir: PathBuf,
    pub telemetry_enabled: bool,
    pub agent_tracing_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentryAgentTracingOptions {
    pub sample_rate_percent: u8,
    pub capture_content: bool,
}

impl Default for SentryAgentTracingOptions {
    fn default() -> Self {
        Self {
            sample_rate_percent: 10,
            capture_content: false,
        }
    }
}

impl SentryAgentTracingOptions {
    pub const fn new(sample_rate_percent: u8) -> Self {
        Self {
            sample_rate_percent,
            capture_content: false,
        }
    }

    pub const fn with_content_capture(mut self, capture_content: bool) -> Self {
        self.capture_content = capture_content;
        self
    }

    fn validate(self) -> anyhow::Result<Self> {
        if !(1..=100).contains(&self.sample_rate_percent) {
            anyhow::bail!("Sentry Agent Tracing sample rate must be between 1 and 100");
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRunInfo {
    pub id: u64,
    pub app_id: String,
    pub session_id: String,
    pub state: ActiveRunState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveRunState {
    Running,
    Cancelling,
}

#[derive(Debug, Clone)]
pub struct HookReloadReport {
    pub hooks: Vec<bot_core::HookStatus>,
}

#[derive(Debug, Clone)]
pub struct HookMutationResult {
    pub found: bool,
    pub hook: Option<bot_core::HookStatus>,
}

#[derive(Debug, Clone, Default)]
pub struct ApplicationCatalog {
    pub default_model_profile_id: Option<String>,
    pub models: Vec<ModelProfileConfig>,
    pub agents: Vec<AgentProfile>,
    pub skills: Vec<SkillSummary>,
    pub workflows: Vec<WorkflowDefinition>,
}

#[derive(Debug, Clone, Default)]
pub struct SessionPatch {
    pub root_agent_id: Option<String>,
    pub metadata: serde_json::Map<String, serde_json::Value>,
    pub remove_metadata: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct EffectiveSessionConfig {
    pub session: Session,
    pub model_profile_id: Option<String>,
    pub agent_id: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub workspace: Option<PathBuf>,
    pub input_history: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum CommandPreprocessResult {
    Reply(String),
    Continue,
}

#[derive(Debug, Clone)]
pub struct SubSessionEventPage {
    pub events: Vec<SubSessionEvent>,
    pub next_offset: u64,
}

#[derive(Debug, Clone)]
pub struct ChannelConfig {
    pub id: String,
    pub sender_user_id: Option<String>,
    pub sender_username: Option<String>,
    pub chat_type: Option<String>,
}

impl ChannelConfig {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            sender_user_id: None,
            sender_username: None,
            chat_type: None,
        }
    }

    pub fn sender(mut self, user_id: impl Into<String>, username: impl Into<String>) -> Self {
        self.sender_user_id = Some(user_id.into());
        self.sender_username = Some(username.into());
        self
    }

    pub fn chat_type(mut self, value: impl Into<String>) -> Self {
        self.chat_type = Some(value.into());
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub model_profile_id: Option<String>,
    pub agent_id: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub async_agent: bool,
}

impl RunOptions {
    pub fn model_profile(mut self, id: impl Into<String>) -> Self {
        self.model_profile_id = Some(id.into());
        self
    }
    pub fn agent(mut self, id: impl Into<String>) -> Self {
        self.agent_id = Some(id.into());
        self
    }
    pub fn reasoning_effort(mut self, value: ReasoningEffort) -> Self {
        self.reasoning_effort = Some(value);
        self
    }
    pub fn async_agent(mut self, value: bool) -> Self {
        self.async_agent = value;
        self
    }
}

#[derive(Clone)]
struct RunResource {
    _lease: Arc<dyn Send + Sync>,
}

impl std::fmt::Debug for RunResource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RunResource")
    }
}

#[derive(Debug, Clone)]
pub struct RunRequest {
    pub session_id: String,
    pub content: Content,
    pub options: RunOptions,
    pub output_protocol_prompt: Option<String>,
    pub output_context: Option<crate::OutputProtocolContext>,
    /// Trusted embedding-host context, supplied separately from model arguments and user text.
    pub host_context: Option<serde_json::Value>,
    source: Option<ChannelConfig>,
    source_message_id: Option<String>,
    exclusive: bool,
    queue: bool,
    run_context: serde_json::Map<String, serde_json::Value>,
    resource: Option<RunResource>,
}

impl RunRequest {
    pub fn new(session_id: impl Into<String>, content: Content) -> Self {
        Self {
            session_id: session_id.into(),
            content,
            options: RunOptions::default(),
            output_protocol_prompt: None,
            output_context: None,
            host_context: None,
            source: None,
            source_message_id: None,
            exclusive: false,
            queue: false,
            run_context: Default::default(),
            resource: None,
        }
    }
    pub fn text(session_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(session_id, Content::text(text.into()))
    }
    pub fn options(mut self, options: RunOptions) -> Self {
        self.options = options;
        self
    }
    /// Set the origin and sender of this submission.
    pub fn source(mut self, source: ChannelConfig) -> Self {
        self.source = Some(source);
        self
    }
    /// Preserve the original message ID supplied by an authenticated channel.
    pub fn source_message_id(mut self, id: impl Into<String>) -> Self {
        self.source_message_id = Some(id.into());
        self
    }

    /// When a run is active, wait for its next turn instead of steering it.
    /// Admission, resource retention and the receipt stay on the chat stream.
    pub fn queue_next_turn(mut self, queue: bool) -> Self {
        self.queue = queue;
        self
    }

    /// Reject the submission if the specified session already has an active run.
    pub fn exclusive(mut self) -> Self {
        self.exclusive = true;
        self
    }
    pub fn output_protocol_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.output_protocol_prompt = Some(prompt.into());
        self
    }
    pub fn output_context(mut self, context: crate::OutputProtocolContext) -> Self {
        self.output_context = Some(context);
        self
    }
    pub fn host_context(mut self, context: serde_json::Value) -> Self {
        self.host_context = Some(context);
        self
    }
    /// Add trusted context that stays fixed when later submissions join this run.
    pub fn run_context(mut self, context: serde_json::Map<String, serde_json::Value>) -> Self {
        self.run_context = context;
        self
    }
    /// Keep a host resource alive while this message's run can use it.
    pub fn with_resource(mut self, resource: impl Send + Sync + 'static) -> Self {
        self.resource = Some(RunResource { _lease: Arc::new(resource) });
        self
    }

    pub(crate) fn with_optional_output_context(
        mut self,
        context: Option<crate::OutputProtocolContext>,
    ) -> Self {
        self.output_context = context;
        self
    }
}

#[derive(Debug)]
pub enum ApplicationEvent {
    Prefix(String),
    Reply(String),
    SupervisorStarted,
    Cat(bot_core::CatEvent),
    ResponseCompleted { message_id: String, text: String },
    Done,
}

pub enum TurnSubmission {
    Run(RunHandle),
    Steer(SteerQueuedEvent),
    NextTurn(SteerQueuedEvent),
}

/// Responses to a single submission through [`ApplicationHandle::chat`].
#[derive(Debug)]
pub enum ChatResponse {
    Started(RunControl),
    Steer(SteerQueuedEvent),
    NextTurn(SteerQueuedEvent),
    Event(ApplicationEvent),
    Finished(ChatCompletion),
}

/// The terminal response of a run that completed or was cancelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatCompletion {
    Completed,
    Cancelled,
    Interrupted { reason: String },
}

enum RunReply {
    Explicit(oneshot::Sender<anyhow::Result<RunHandle>>),
    Exclusive(oneshot::Sender<anyhow::Result<RunHandle>>),
    Submit(oneshot::Sender<anyhow::Result<TurnSubmission>>),
}

impl RunReply {
    fn send(self, result: anyhow::Result<RunHandle>) {
        match self {
            Self::Explicit(reply) | Self::Exclusive(reply) => { let _ = reply.send(result); }
            Self::Submit(reply) => { let _ = reply.send(result.map(TurnSubmission::Run)); }
        }
    }
}

pub struct RunHandle {
    id: u64,
    app_id: Arc<str>,
    rx: mpsc::Receiver<ApplicationEvent>,
    commands: mpsc::Sender<Command>,
}

#[derive(Clone, Debug)]
pub struct RunControl {
    id: u64,
    app_id: Arc<str>,
    commands: mpsc::Sender<Command>,
}

impl RunControl {
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn app_id(&self) -> &str {
        &self.app_id
    }
    pub async fn cancel(&self) -> anyhow::Result<bool> {
        request(&self.commands, |reply| Command::Cancel {
            run_id: self.id,
            force: false,
            reply,
        })
        .await
    }
    pub async fn terminate(&self) -> anyhow::Result<bool> {
        request(&self.commands, |reply| Command::Cancel {
            run_id: self.id,
            force: true,
            reply,
        })
        .await
    }
}

impl RunHandle {
    pub fn id(&self) -> u64 {
        self.id
    }
    pub async fn recv(&mut self) -> Option<ApplicationEvent> {
        self.rx.recv().await
    }
    pub async fn cancel(&self) -> anyhow::Result<bool> {
        request(&self.commands, |reply| Command::Cancel {
            run_id: self.id,
            force: false,
            reply,
        })
        .await
    }
    pub fn control(&self) -> RunControl {
        RunControl {
            id: self.id,
            app_id: self.app_id.clone(),
            commands: self.commands.clone(),
        }
    }
}

pub struct ApplicationBuilder {
    usage_sink: Option<bot_core::usage::Sink>,
    app_id: String,
    profile: Option<ApplicationProfileInfo>,
    data_dir: PathBuf,
    workspace: PathBuf,
    root_agent_id: String,
    default_model: Option<String>,
    model_profiles: Vec<ModelProfileConfig>,
    agent_profiles: Vec<AgentProfile>,
    workflows: Vec<WorkflowDefinition>,
    unsupported_extensions: Vec<String>,
    model_source: Option<PathBuf>,
    tools: Vec<DynamicTool>,
    builtin_skills: Vec<BuiltinSkill>,
    skill_providers: Vec<Arc<dyn bot_core::skill::store::SkillProvider>>,
    include_default_skills: bool,
    file_skills: bool,
    discover_hooks: bool,
    hook_data_dir: Option<PathBuf>,
    hook_sources: Vec<bot_core::HookSource>,
    external_agent_registry_root: Option<PathBuf>,
    sentry_dsn: Option<String>,
    sentry_agent_tracing: Option<SentryAgentTracingOptions>,
    credentials: Option<std::collections::BTreeMap<String, String>>,
    secret_store: Option<SecretStore>,
    runtime_config: ApplicationRuntimeConfig,
    resolved_paths: Option<ApplicationResolvedPaths>,
}

#[derive(Clone)]
struct ApplicationResolvedPaths {
    runtime_config: PathBuf,
    models: PathBuf,
    agents: PathBuf,
    skills: Vec<PathBuf>,
    workflows: PathBuf,
    memory: PathBuf,
    sessions: PathBuf,
    users: PathBuf,
    tasks: PathBuf,
}

/// Configuration applied only to one embedded [`Application`] instance.
/// Unlike installed extensions, none of these values are written to data_dir.
#[derive(Clone, Default)]
pub struct ApplicationRuntimeConfig {
    pub model_auth_data_dir: Option<PathBuf>,
    pub sandbox: Option<bot_core::SandboxConfig>,
    pub bash_experimental_pty_default: bool,
    pub compaction_percent: Option<usize>,
    pub disabled_builtin_tools: Vec<String>,
    pub agent_profiles: Vec<AgentProfile>,
}

impl ApplicationRuntimeConfig {
    pub fn sandbox(mut self, config: bot_core::SandboxConfig) -> Self {
        self.sandbox = Some(config);
        self
    }

    pub fn disable_builtin_tool(mut self, name: impl Into<String>) -> Self {
        self.disabled_builtin_tools.push(name.into());
        self
    }

    pub fn bash_experimental_pty_default(mut self, enabled: bool) -> Self {
        self.bash_experimental_pty_default = enabled;
        self
    }

    pub fn agent_profile(mut self, profile: AgentProfile) -> Self {
        self.agent_profiles.push(profile);
        self
    }
}

impl ApplicationBuilder {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            usage_sink: None,
            app_id: "remi-cat".into(),
            profile: None,
            data_dir: data_dir.into(),
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            root_agent_id: "default".into(),
            default_model: None,
            model_profiles: Vec::new(),
            agent_profiles: Vec::new(),
            workflows: Vec::new(),
            unsupported_extensions: Vec::new(),
            model_source: None,
            tools: Vec::new(),
            builtin_skills: Vec::new(),
            skill_providers: Vec::new(),
            include_default_skills: true,
            file_skills: true,
            discover_hooks: true,
            hook_data_dir: None,
            hook_sources: Vec::new(),
            external_agent_registry_root: None,
            sentry_dsn: None,
            sentry_agent_tracing: None,
            credentials: None,
            secret_store: None,
            runtime_config: ApplicationRuntimeConfig::default(),
            resolved_paths: None,
        }
    }

    pub fn usage_sink(mut self, sink: bot_core::usage::Sink) -> Self {
        self.usage_sink = Some(sink);
        self
    }

    pub fn app_id(mut self, app_id: impl Into<String>) -> Self {
        self.app_id = app_id.into();
        self
    }

    /// Attach the application profile identity and declared capabilities.
    /// The profile id becomes the application id so every public handle and
    /// protocol adapter observes the same identity.
    pub fn profile(
        mut self,
        profile: &crate::instance_profile::ApplicationProfileManifest,
    ) -> Self {
        let profile = ApplicationProfileInfo::from(profile);
        self.app_id = profile.id.clone();
        self.profile = Some(profile);
        self
    }

    /// Bind all profile-owned resource and state paths to this application
    /// instance without mutating process-global REMI_* environment variables.
    pub fn resolved_profile(mut self, profile: &crate::instance_profile::InstanceProfile) -> Self {
        self.app_id = profile.manifest.id.clone();
        self.profile = Some(ApplicationProfileInfo::from(&profile.manifest));
        self.data_dir = profile.data_dir.clone();
        if let Some(workspace) = &profile.workspace {
            self.workspace = workspace.clone();
        }
        self.resolved_paths = Some(ApplicationResolvedPaths {
            runtime_config: profile.runtime_config.clone(),
            models: profile.models_dir.clone(),
            agents: profile.agents_dir.clone(),
            skills: profile.skills_dirs.clone(),
            workflows: profile.workflows_dir.clone(),
            memory: profile.memory_dir.clone(),
            sessions: profile.sessions_path.clone(),
            users: profile.users_path.clone(),
            tasks: profile.tasks_dir.clone(),
        });
        self
    }
    /// Enable application-scoped telemetry using the embedding host's DSN.
    /// Applications that do not call this method never initialize Sentry.
    pub fn sentry_dsn(mut self, dsn: impl Into<String>) -> Self {
        self.sentry_dsn = Some(dsn.into());
        self
    }

    /// Explicitly enable application-scoped Sentry Agent Tracing.
    ///
    /// A DSN must also be supplied with [`Self::sentry_dsn`].
    pub fn sentry_agent_tracing(mut self, options: SentryAgentTracingOptions) -> Self {
        self.sentry_agent_tracing = Some(options);
        self
    }
    pub fn credentials(mut self, credentials: std::collections::BTreeMap<String, String>) -> Self {
        self.credentials = Some(credentials);
        self
    }
    pub(crate) fn secret_store(mut self, secret_store: SecretStore) -> Self {
        self.secret_store = Some(secret_store);
        self
    }
    pub fn workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = workspace.into();
        self
    }

    pub fn from_env() -> Self {
        Self::new(
            std::env::var_os("REMI_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".remi-cat")),
        )
    }

    pub fn default_agent(mut self, id: impl Into<String>) -> Self {
        self.root_agent_id = id.into();
        self
    }
    pub fn default_model(mut self, id: impl Into<String>) -> Self {
        self.default_model = Some(id.into());
        self
    }
    pub fn model_profile(mut self, profile: ModelProfileConfig) -> Self {
        self.model_profiles.push(profile);
        self
    }
    pub fn agent_profile(mut self, profile: AgentProfile) -> Self {
        self.agent_profiles.push(profile);
        self
    }
    /// Configure this application instance without mutating data_dir.
    pub fn runtime_config(mut self, config: ApplicationRuntimeConfig) -> Self {
        self.runtime_config = config;
        self
    }
    pub fn workflow(mut self, workflow: WorkflowDefinition) -> Self {
        self.workflows.push(workflow);
        self
    }
    pub fn model_source(mut self, path: impl Into<PathBuf>) -> Self {
        self.model_source = Some(path.into());
        self
    }
    pub fn tool(mut self, tool: DynamicTool) -> Self {
        self.tools.push(tool);
        self
    }
    pub fn skill_provider(mut self, provider: Arc<dyn bot_core::skill::store::SkillProvider>) -> Self {
        self.skill_providers.push(provider);
        self
    }

    pub fn builtin_skill(mut self, skill: BuiltinSkill) -> Self {
        self.builtin_skills.push(skill);
        self
    }
    pub fn include_default_skills(mut self, include: bool) -> Self {
        self.include_default_skills = include;
        self
    }
    pub fn file_skills(mut self, include: bool) -> Self {
        self.file_skills = include;
        self
    }
    pub fn discover_hooks(mut self, discover: bool) -> Self {
        self.discover_hooks = discover;
        self
    }
    /// Use a separate Remi hook configuration and state root for this
    /// application. Defaults to the application's data directory.
    pub fn hook_data_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.hook_data_dir = Some(path.into());
        self
    }
    pub fn hook_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.hook_sources
            .push(bot_core::HookSource::File(path.into()));
        self
    }
    pub fn hook_text(
        mut self,
        id: impl Into<String>,
        format: bot_core::HookTextFormat,
        text: impl Into<String>,
    ) -> Self {
        self.hook_sources.push(bot_core::HookSource::Text {
            id: id.into(),
            format,
            text: text.into(),
        });
        self
    }

    /// Enable discovery and A2A conversations with profiles registered beneath
    /// the supplied remi-cat data root.
    pub fn external_agents(mut self, registry_root: impl Into<PathBuf>) -> Self {
        self.external_agent_registry_root = Some(registry_root.into());
        self
    }

    /// Reserved until bot-core exposes registry injection. Fails at `spawn` rather than silently ignoring it.
    pub fn extension(mut self, description: impl Into<String>) -> Self {
        self.unsupported_extensions.push(description.into());
        self
    }

    pub async fn spawn(self) -> anyhow::Result<Application> {
        let app_id = self.app_id.trim().to_string();
        validate_app_id(&app_id)?;
        if let Some(profile) = &self.profile {
            if profile.id != app_id {
                return Err(anyhow!(
                    "application id `{app_id}` does not match attached profile id `{}`",
                    profile.id
                ));
            }
        }
        let sentry_agent_tracing = self
            .sentry_agent_tracing
            .map(SentryAgentTracingOptions::validate)
            .transpose()?;
        if sentry_agent_tracing.is_some() && self.sentry_dsn.is_none() {
            return Err(anyhow!(
                "Sentry Agent Tracing requires an Application Sentry DSN"
            ));
        }
        let traces_sample_rate = sentry_agent_tracing
            .map(|options| f32::from(options.sample_rate_percent) / 100.0)
            .unwrap_or(0.0);
        let telemetry = match self.sentry_dsn.as_deref() {
            None => None,
            Some(dsn) if dsn.trim().is_empty() => {
                return Err(anyhow!("Application Sentry DSN must not be empty"));
            }
            Some(dsn) => Some(Arc::new(crate::telemetry::ApplicationTelemetry::new(
                dsn.trim(),
                &app_id,
                traces_sample_rate,
            )?)),
        };
        if !self.unsupported_extensions.is_empty() {
            return Err(anyhow!(
                "custom extension registration is not supported by this bot-core build: {}",
                self.unsupported_extensions.join(", ")
            ));
        }
        let (tx, rx) = mpsc::channel(COMMAND_CAPACITY);
        let (ready_tx, ready_rx) = oneshot::channel();
        let profile = self
            .profile
            .unwrap_or_else(|| ApplicationProfileInfo::generic(app_id.clone()));
        let info = Arc::new(ApplicationInfo {
            app_id: app_id.clone(),
            profile,
            workspace: self.workspace.clone(),
            data_dir: self.data_dir.clone(),
            telemetry_enabled: telemetry.is_some(),
            agent_tracing_enabled: sentry_agent_tracing.is_some(),
        });
        let users = Arc::new(UserStore::load(
            self.resolved_paths
                .as_ref()
                .map(|paths| paths.users.clone())
                .or_else(|| std::env::var_os("REMI_USERS_PATH").map(PathBuf::from))
                .unwrap_or_else(|| self.data_dir.join("users.json")),
        )?);
        let handle = ApplicationHandle {
            users: users.clone(),
            pairs: user_store::PairTokenStore::default(),
            commands: tx.clone(),
            info: Arc::clone(&info),
        };
        let a2a_delegate_transport: Arc<dyn bot_core::A2aDelegateTransport> = Arc::new(
            crate::a2a_channel::ApplicationMemoryA2aTransport::new(handle.clone()),
        );
        let data_dir = self.data_dir;
        let workspace = self.workspace;
        let root_agent_id = self.root_agent_id;
        let default_model = self.default_model;
        let model_source = self.model_source;
        let mut tools = self.tools;
        if let Some(registry_root) = self.external_agent_registry_root {
            tools.extend(crate::external_agent::external_agent_tools_for(
                registry_root,
                info.profile.id.clone(),
                Vec::new(),
            ));
        }
        let builtin_skills = self.builtin_skills;
        let skill_providers = self.skill_providers;
        let include_default_skills = self.include_default_skills;
        let file_skills = self.file_skills;
        let discover_hooks = self.discover_hooks;
        let hook_data_dir = self.hook_data_dir.unwrap_or_else(|| data_dir.clone());
        let hook_sources = self.hook_sources;
        let credentials = self.credentials;
        let secret_store = self.secret_store;
        let runtime_config = self.runtime_config;
        let resolved_paths = self.resolved_paths;
        let thread_telemetry = telemetry.clone();
        let usage_sink = self.usage_sink;
        let agent_tracing = sentry_agent_tracing
            .map(|options| bot_core::AgentTracingOptions::enabled(options.capture_content))
            .unwrap_or_default();
        let mut text_ids = std::collections::HashSet::new();
        for source in &hook_sources {
            if let bot_core::HookSource::Text { id, .. } = source {
                if id.trim().is_empty() || !text_ids.insert(id.clone()) {
                    return Err(anyhow!(
                        "hook text ids must be non-empty and unique: `{id}`"
                    ));
                }
            }
        }
        if model_source.is_none() {
            bot_core::install_embedded_model_profiles(data_dir.join("models"))?;
        }
        install_extensions(
            &data_dir,
            &self.model_profiles,
            &self.agent_profiles,
            &self.workflows,
        )?;
        let thread_tx = tx.clone();
        let thread = std::thread::Builder::new()
            .name("remi-cat-application".into())
            .spawn(move || {
                let execute_telemetry = thread_telemetry.clone();
                let execute = || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            if let Some(telemetry) = &execute_telemetry {
                                telemetry
                                    .capture_system_error(error.to_string(), "application.runtime");
                            }
                            let _ = ready_tx.send(Err(anyhow!(error)));
                            return;
                        }
                    };
                    let local = tokio::task::LocalSet::new();
                    local.block_on(&runtime, async move {
                        match build_runtime(
                            users,
                            data_dir,
                            workspace,
                            root_agent_id,
                            default_model,
                            model_source,
                            tools,
                            builtin_skills,
                            skill_providers,
                            include_default_skills,
                            file_skills,
                            discover_hooks,
                            hook_data_dir,
                            hook_sources,
                            credentials,
                            secret_store,
                            agent_tracing,
                            a2a_delegate_transport,
                            runtime_config,
                            resolved_paths,
                        )
                        .await
                        {
                            Ok(runtime) => {
                                let _ = ready_tx.send(Ok(()));
                                dispatch(
                                    runtime,
                                    rx,
                                    thread_tx,
                                    Arc::from(app_id),
                                    execute_telemetry.clone(),
                                    usage_sink,
                                )
                                .await;
                            }
                            Err(error) => {
                                if let Some(telemetry) = &execute_telemetry {
                                    telemetry.capture_system_error(
                                        error.to_string(),
                                        "application.startup",
                                    );
                                }
                                let _ = ready_tx.send(Err(error));
                            }
                        }
                    });
                };
                if let Some(telemetry) = &thread_telemetry {
                    telemetry.run(execute);
                    telemetry.flush();
                } else {
                    execute();
                }
            })
            .context("spawning remi-cat application thread")?;
        ready_rx
            .await
            .context("application thread exited during startup")??;
        Ok(Application {
            handle,
            thread: Arc::new(StdMutex::new(Some(thread))),
        })
    }
}

pub struct Application {
    handle: ApplicationHandle,
    thread: Arc<StdMutex<Option<JoinHandle<()>>>>,
}

impl Application {
    pub fn handle(&self) -> ApplicationHandle {
        self.handle.clone()
    }
    pub async fn shutdown(self) -> anyhow::Result<()> {
        let _ = request(&self.handle.commands, Command::Shutdown).await;
        let thread = self
            .thread
            .lock()
            .expect("application thread mutex poisoned")
            .take();
        if let Some(thread) = thread {
            tokio::task::spawn_blocking(move || thread.join())
                .await
                .context("joining application thread")?
                .map_err(|_| anyhow!("application thread panicked"))?;
        }
        Ok(())
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        let (reply, _) = oneshot::channel();
        let _ = self.handle.commands.try_send(Command::Shutdown(reply));
    }
}

#[derive(Clone)]
pub struct ApplicationHandle {
    users: Arc<UserStore>,
    pairs: user_store::PairTokenStore,
    commands: mpsc::Sender<Command>,
    info: Arc<ApplicationInfo>,
}

/// Dropping this on cancellation or failure leaves the provisional title intact.
pub struct PendingSessionTitle {
    finish: oneshot::Sender<String>,
    updated: oneshot::Receiver<bool>,
}

impl PendingSessionTitle {
    pub fn finish(
        self,
        assistant: &str,
    ) -> impl std::future::Future<Output = bool> + Send + 'static {
        let excerpt: String = assistant.chars().take(1200).collect();
        async move {
            if excerpt.trim().is_empty() || self.finish.send(excerpt).is_err() {
                return false;
            }
            self.updated.await.unwrap_or(false)
        }
    }
}

impl ApplicationHandle {
    pub fn users(&self) -> &UserStore {
        &self.users
    }

    pub fn pairs(&self) -> &user_store::PairTokenStore {
        &self.pairs
    }

    pub async fn begin_session_title(
        &self,
        id: &str,
        user: &str,
        options: RunOptions,
    ) -> anyhow::Result<Option<PendingSessionTitle>> {
        request(&self.commands, |reply| Command::BeginSessionTitle {
            id: id.into(),
            user: user.chars().take(1600).collect(),
            options,
            reply,
        }).await
    }

    pub fn app_id(&self) -> &str {
        &self.info.app_id
    }
    pub fn info(&self) -> ApplicationInfo {
        (*self.info).clone()
    }
    pub fn profile(&self) -> &ApplicationProfileInfo {
        &self.info.profile
    }
    /// Protect new secret values without changing model credentials or rebuilding.
    pub async fn protect_secrets(&self,entries:std::collections::HashMap<String,String>)->anyhow::Result<()>{request(&self.commands,|reply|Command::ProtectSecrets{entries,reply}).await}
    pub async fn catalog(&self) -> anyhow::Result<ApplicationCatalog> {
        request(&self.commands, |reply| Command::Catalog { reply }).await
    }
    pub async fn resolve_session(
        &self,
        platform: impl Into<String>,
        channel_id: impl Into<String>,
    ) -> anyhow::Result<Session> {
        request(&self.commands, |reply| Command::ResolveSession {
            platform: platform.into(),
            channel_id: channel_id.into(),
            reply,
        })
        .await
    }
    pub async fn sessions(&self) -> anyhow::Result<Vec<Session>> {
        request(&self.commands, |reply| Command::ListSessions { reply }).await
    }
    pub async fn session(&self, id: impl Into<String>) -> anyhow::Result<Option<Session>> {
        request(&self.commands, |reply| Command::GetSession {
            id: id.into(),
            reply,
        })
        .await
    }
    pub async fn bind_desktop_session(
        &self,
        id: String,
        expected_update: String,
        platform: String,
        channel_id: String,
        fields: serde_json::Map<String, serde_json::Value>,
    ) -> anyhow::Result<Session> {
        request(&self.commands, |reply| Command::BindDesktopSession {
            id, expected_update, platform, channel_id, fields, reply,
        }).await
    }

    /// Backfill navigation metadata without overwriting changes made since the snapshot.
    pub async fn fill_session_metadata(
        &self,
        defaults: Vec<(String, serde_json::Map<String, serde_json::Value>)>,
    ) -> anyhow::Result<usize> {
        request(&self.commands, |reply| Command::FillSessionMetadata { defaults, reply }).await
    }

    pub async fn patch_session(
        &self,
        id: impl Into<String>,
        patch: SessionPatch,
    ) -> anyhow::Result<Option<Session>> {
        request(&self.commands, |reply| Command::PatchSession {
            id: id.into(),
            patch,
            reply,
        })
        .await
    }
    pub async fn compact(&self, id: impl Into<String>) -> anyhow::Result<usize> {
        request(&self.commands, |reply| Command::Compact {
            id: id.into(),
            reply,
        })
        .await
    }
    pub async fn decide_approval(
        &self,
        id: impl Into<String>,
        decision: ToolApprovalDecision,
    ) -> anyhow::Result<Option<ToolApprovalRequest>> {
        request(&self.commands, |reply| Command::DecideApproval {
            id: id.into(),
            decision,
            reply,
        })
        .await
    }
    pub async fn answer_user_question(
        &self,
        id: impl Into<String>,
        response: UserQuestionResponse,
    ) -> anyhow::Result<Option<UserQuestionRequest>> {
        request(&self.commands, |reply| Command::AnswerQuestion {
            id: id.into(),
            response,
            reply,
        })
        .await
    }
    pub async fn cancel_user_question(
        &self,
        id: impl Into<String>,
        source: Option<String>,
    ) -> anyhow::Result<Option<UserQuestionRequest>> {
        request(&self.commands, |reply| Command::CancelQuestion {
            id: id.into(),
            source,
            reply,
        })
        .await
    }
    pub async fn preprocess_command(
        &self,
        session_id: impl Into<String>,
        command: impl Into<String>,
    ) -> anyhow::Result<CommandPreprocessResult> {
        request(&self.commands, |reply| Command::PreprocessCommand {
            session_id: session_id.into(),
            command: command.into(),
            reply,
        })
        .await
    }
    pub async fn tool_tasks(
        &self,
        session_id: impl Into<String>,
    ) -> anyhow::Result<Vec<bot_core::ToolTaskRecord>> {
        request(&self.commands, |reply| Command::ToolTasks {
            session_id: session_id.into(),
            reply,
        })
        .await
    }
    pub async fn rename_session(
        &self,
        id: impl Into<String>,
        title: impl Into<String>,
    ) -> anyhow::Result<Option<Session>> {
        request(&self.commands, |reply| Command::RenameSession {
            id: id.into(),
            title: title.into(),
            reply,
        })
        .await
    }
    pub async fn fork_session_at(
        &self,
        source_id: impl Into<String>,
        message_id: impl Into<String>,
        platform: impl Into<String>,
        channel_id: impl Into<String>,
        title: Option<String>,
    ) -> anyhow::Result<Option<Session>> {
        request(&self.commands, |reply| Command::ForkSessionAt {
            source_id: source_id.into(),
            message_id: message_id.into(),
            platform: platform.into(),
            channel_id: channel_id.into(),
            title,
            reply,
        })
        .await
    }
    pub async fn delete_session(&self, id: impl Into<String>) -> anyhow::Result<Option<Session>> {
        request(&self.commands, |reply| Command::DeleteSession {
            id: id.into(),
            reply,
        })
        .await
    }
    pub async fn history(
        &self,
        id: impl Into<String>,
    ) -> anyhow::Result<Vec<ThreadHistoryMessage>> {
        request(&self.commands, |reply| Command::History {
            id: id.into(),
            reply,
        })
        .await
    }
    pub async fn control_steer(
        &self,
        session_id: String,
        steer_id: String,
        platform: String,
        control: bot_core::SteerControl,
    ) -> anyhow::Result<bot_core::SteerQueuedEvent> {
        request(&self.commands, |reply| Command::ControlSteer {
            session_id, steer_id, platform, control, reply,
        }).await
    }

    pub async fn cancel(&self, run_id: u64) -> anyhow::Result<bool> {
        request(&self.commands, |reply| Command::Cancel {
            run_id,
            force: false,
            reply,
        })
        .await
    }
    pub async fn active_runs(&self) -> anyhow::Result<Vec<ActiveRunInfo>> {
        request(&self.commands, |reply| Command::ActiveRuns { reply }).await
    }

    pub fn channel(&self, config: ChannelConfig) -> ChannelHandle {
        ChannelHandle {
            application: self.clone(),
            config,
        }
    }
    /// Submit a chat turn when the stream is first polled.
    ///
    /// A new run yields its control, its events, and one terminal item
    /// (`Finished` or an error). Input accepted by an existing run yields only
    /// a receipt. Its events continue on the original stream.
    ///
    /// The source defaults to the application's ID. Dropping the stream
    /// detaches delivery; use the control to cancel a run.
    pub fn chat(
        &self,
        mut request_: RunRequest,
    ) -> impl futures::Stream<Item = anyhow::Result<ChatResponse>> + Send + 'static {
        let commands = self.commands.clone();
        let config = request_
            .source
            .take()
            .unwrap_or_else(|| ChannelConfig::new(self.app_id()));
        async_stream::try_stream! {
            let submission = request(&commands, |reply| Command::Run {
                request: request_,
                config,
                reply: RunReply::Submit(reply),
            }).await?;
            match submission {
                TurnSubmission::Run(mut run) => {
                    yield ChatResponse::Started(run.control());
                    let mut completion = Ok(ChatCompletion::Completed);
                    while let Some(event) = run.recv().await {
                        match event {
                            ApplicationEvent::Cat(bot_core::CatEvent::Done) => {}
                            ApplicationEvent::Cat(bot_core::CatEvent::Cancelled) => {
                                if matches!(completion, Ok(ChatCompletion::Completed)) {
                                    completion = Ok(ChatCompletion::Cancelled);
                                }
                            }
                            ApplicationEvent::Cat(bot_core::CatEvent::UserInterrupted { reason }) => {
                                if completion.is_ok() {
                                    completion = Ok(ChatCompletion::Interrupted { reason });
                                }
                            }
                            ApplicationEvent::Cat(bot_core::CatEvent::Error(error)) => {
                                completion = Err(error);
                            }
                            ApplicationEvent::Done => {
                                yield ChatResponse::Finished(completion?);
                                return;
                            }
                            event => yield ChatResponse::Event(event),
                        }
                    }
                    Err(anyhow!("chat run stream closed before completion"))?;
                }
                TurnSubmission::Steer(event) => yield ChatResponse::Steer(event),
                TurnSubmission::NextTurn(event) => yield ChatResponse::NextTurn(event),
            }
        }
    }
    pub async fn hooks(&self) -> anyhow::Result<Vec<bot_core::HookStatus>> {
        request(&self.commands, |reply| Command::Hooks { reply }).await
    }
    pub async fn set_hook_trusted(
        &self,
        hash: impl Into<String>,
        trusted: bool,
    ) -> anyhow::Result<HookMutationResult> {
        let hash = hash.into();
        let found = request(&self.commands, |reply| Command::SetHookTrusted {
            hash: hash.clone(),
            trusted,
            reply,
        })
        .await?;
        let hook = if found {
            self.hooks()
                .await?
                .into_iter()
                .find(|hook| hook.hash == hash)
        } else {
            None
        };
        Ok(HookMutationResult { found, hook })
    }
    pub async fn set_hook_enabled(
        &self,
        hash: impl Into<String>,
        enabled: bool,
    ) -> anyhow::Result<HookMutationResult> {
        let hash = hash.into();
        let found = request(&self.commands, |reply| Command::SetHookEnabled {
            hash: hash.clone(),
            enabled,
            reply,
        })
        .await?;
        let hook = if found {
            self.hooks()
                .await?
                .into_iter()
                .find(|hook| hook.hash == hash)
        } else {
            None
        };
        Ok(HookMutationResult { found, hook })
    }
    pub async fn reload_models(
        &self,
        models: PathBuf,
        default: String,
        compaction_percent: usize,
        credentials: std::collections::BTreeMap<String, String>,
    ) -> anyhow::Result<()> {
        request(&self.commands, |reply| Command::ReloadModels {
            models, default, compaction_percent, credentials, reply,
        }).await
    }

    pub async fn reload_hooks(&self) -> anyhow::Result<HookReloadReport> {
        request(&self.commands, |reply| Command::ReloadHooks { reply }).await
    }
}

#[derive(Clone)]
pub struct ChannelHandle {
    application: ApplicationHandle,
    config: ChannelConfig,
}

impl ChannelHandle {
    pub fn app_id(&self) -> &str {
        self.application.app_id()
    }
    pub fn application_info(&self) -> ApplicationInfo {
        self.application.info()
    }
    pub async fn resolve_session(&self, channel_id: impl Into<String>) -> anyhow::Result<Session> {
        self.application
            .resolve_session(self.config.id.clone(), channel_id)
            .await
    }
    pub async fn sessions(&self) -> anyhow::Result<Vec<Session>> {
        self.application.sessions().await
    }
    pub async fn session(&self, id: impl Into<String>) -> anyhow::Result<Option<Session>> {
        self.application.session(id).await
    }
    pub async fn catalog(&self) -> anyhow::Result<ApplicationCatalog> {
        self.application.catalog().await
    }
    pub async fn patch_session(
        &self,
        id: impl Into<String>,
        patch: SessionPatch,
    ) -> anyhow::Result<Option<Session>> {
        self.application.patch_session(id, patch).await
    }
    pub async fn effective_session_config(
        &self,
        id: impl Into<String>,
    ) -> anyhow::Result<Option<EffectiveSessionConfig>> {
        let Some(session) = self.session(id).await? else {
            return Ok(None);
        };
        let model_profile_id = session
            .metadata
            .get(crate::SESSION_MODEL_PROFILE_METADATA_KEY)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let agent_id = session
            .metadata
            .get(crate::SESSION_AGENT_ID_METADATA_KEY)
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&session.root_agent_id)
            .to_string();
        let reasoning_effort = session
            .metadata
            .get(crate::app::SESSION_REASONING_EFFORT_METADATA_KEY)
            .and_then(serde_json::Value::as_str)
            .and_then(ReasoningEffort::parse);
        let workspace = session
            .metadata
            .get("tui_workspace_dir")
            .and_then(serde_json::Value::as_str)
            .map(PathBuf::from);
        let input_history = session
            .metadata
            .get(crate::SESSION_INPUT_HISTORY_METADATA_KEY)
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        Ok(Some(EffectiveSessionConfig {
            session,
            model_profile_id,
            agent_id,
            reasoning_effort,
            workspace,
            input_history,
        }))
    }
    pub async fn compact(&self, id: impl Into<String>) -> anyhow::Result<usize> {
        self.application.compact(id).await
    }
    pub async fn decide_approval(
        &self,
        id: impl Into<String>,
        decision: ToolApprovalDecision,
    ) -> anyhow::Result<Option<ToolApprovalRequest>> {
        self.application.decide_approval(id, decision).await
    }
    pub async fn answer_user_question(
        &self,
        id: impl Into<String>,
        response: UserQuestionResponse,
    ) -> anyhow::Result<Option<UserQuestionRequest>> {
        self.application.answer_user_question(id, response).await
    }
    pub async fn cancel_user_question(
        &self,
        id: impl Into<String>,
        source: Option<String>,
    ) -> anyhow::Result<Option<UserQuestionRequest>> {
        self.application.cancel_user_question(id, source).await
    }
    pub async fn record_sub_session(
        &self,
        parent_id: impl Into<String>,
        event: SubSessionEvent,
    ) -> anyhow::Result<String> {
        request(&self.application.commands, |reply| Command::RecordSubSession {
            parent_id: parent_id.into(),
            event,
            config: self.config.clone(),
            reply,
        })
        .await
    }
    pub async fn preprocess_command(
        &self,
        session_id: impl Into<String>,
        command: impl Into<String>,
    ) -> anyhow::Result<CommandPreprocessResult> {
        self.application.preprocess_command(session_id, command).await
    }
    pub async fn background_tasks(
        &self,
        session_id: impl Into<String>,
    ) -> anyhow::Result<Vec<bot_core::ToolTaskRecord>> {
        request(&self.application.commands, |reply| Command::BackgroundTasks {
            session_id: session_id.into(),
            reply,
        })
        .await
    }
    pub async fn tool_tasks(
        &self,
        session_id: impl Into<String>,
    ) -> anyhow::Result<Vec<bot_core::ToolTaskRecord>> {
        self.application.tool_tasks(session_id).await
    }
    pub async fn background_task(
        &self,
        task_id: impl Into<String>,
    ) -> anyhow::Result<Option<bot_core::ToolTaskRecord>> {
        request(&self.application.commands, |reply| Command::BackgroundTask {
            task_id: task_id.into(),
            reply,
        })
        .await
    }
    pub async fn cancel_background_task(
        &self,
        task_id: impl Into<String>,
    ) -> anyhow::Result<Option<bot_core::ToolTaskRecord>> {
        request(&self.application.commands, |reply| Command::CancelBackgroundTask {
            task_id: task_id.into(),
            reply,
        })
        .await
    }
    pub async fn wait_background_task(
        &self,
        task_id: impl Into<String>,
    ) -> anyhow::Result<Option<bot_core::ToolTaskRecord>> {
        request(&self.application.commands, |reply| Command::WaitBackgroundTask {
            task_id: task_id.into(),
            reply,
        })
        .await
    }
    pub async fn todo(&self, session_id: impl Into<String>) -> anyhow::Result<Option<String>> {
        request(&self.application.commands, |reply| Command::Todo {
            session_id: session_id.into(),
            reply,
        })
        .await
    }
    pub async fn workflow_status(
        &self,
        session_id: impl Into<String>,
    ) -> anyhow::Result<Option<bot_core::WorkflowInstance>> {
        request(&self.application.commands, |reply| Command::WorkflowStatus {
            session_id: session_id.into(),
            reply,
        })
        .await
    }
    pub async fn start_workflow(
        &self,
        session_id: impl Into<String>,
        workflow_id: impl Into<String>,
        context: serde_json::Value,
        max_rounds: bot_core::WorkflowMaxRounds,
    ) -> anyhow::Result<bot_core::WorkflowInstance> {
        request(&self.application.commands, |reply| Command::StartWorkflow {
            session_id: session_id.into(),
            workflow_id: workflow_id.into(),
            context,
            max_rounds,
            reply,
        })
        .await
    }
    pub async fn pause_workflow(&self, session_id: impl Into<String>) -> anyhow::Result<()> {
        request(&self.application.commands, |reply| Command::PauseWorkflow {
            session_id: session_id.into(),
            reply,
        })
        .await
    }
    pub async fn stop_workflow(&self, session_id: impl Into<String>) -> anyhow::Result<()> {
        request(&self.application.commands, |reply| Command::StopWorkflow {
            session_id: session_id.into(),
            reply,
        })
        .await
    }
    pub async fn model_inputs(
        &self,
        session_id: impl Into<String>,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<serde_json::Value>> {
        request(&self.application.commands, |reply| Command::ModelInputs {
            session_id: session_id.into(),
            limit,
            reply,
        })
        .await
    }
    pub async fn context_estimate(&self, session_id: impl Into<String>) -> anyhow::Result<u32> {
        request(&self.application.commands, |reply| Command::ContextEstimate {
            session_id: session_id.into(),
            reply,
        })
        .await
    }
    pub async fn sub_sessions(
        &self,
        parent_id: impl Into<String>,
    ) -> anyhow::Result<Vec<crate::session::SubSession>> {
        Ok(self
            .session(parent_id)
            .await?
            .map(|session| session.sub_sessions)
            .unwrap_or_default())
    }
    pub async fn sub_session_events(
        &self,
        session_id: impl Into<String>,
        offset: u64,
        limit: usize,
    ) -> anyhow::Result<SubSessionEventPage> {
        request(&self.application.commands, |reply| Command::SubSessionEvents {
            session_id: session_id.into(),
            offset,
            limit,
            reply,
        })
        .await
    }
    pub async fn steer_sub_session(
        &self,
        thread_id: impl Into<String>,
        content: Content,
    ) -> anyhow::Result<SteerSubmitResult> {
        request(&self.application.commands, |reply| Command::SteerSubSession {
            thread_id: thread_id.into(),
            content,
            config: self.config.clone(),
            reply,
        })
        .await
    }
    pub async fn cancel_sub_session(&self, thread_id: impl Into<String>) -> anyhow::Result<bool> {
        request(&self.application.commands, |reply| Command::CancelSubSession {
            thread_id: thread_id.into(),
            reply,
        })
        .await
    }
    pub async fn rename_session(
        &self,
        id: impl Into<String>,
        title: impl Into<String>,
    ) -> anyhow::Result<Option<Session>> {
        self.application.rename_session(id, title).await
    }
    pub async fn fork_session(
        &self,
        source_id: impl Into<String>,
        channel_id: impl Into<String>,
        title: Option<String>,
    ) -> anyhow::Result<Option<Session>> {
        request(&self.application.commands, |reply| Command::ForkSession {
            source_id: source_id.into(),
            platform: self.config.id.clone(),
            channel_id: channel_id.into(),
            title,
            user_id: self.config.sender_user_id.clone(),
            reply,
        })
        .await
    }
    pub async fn fork_session_at(
        &self,
        source_id: impl Into<String>,
        message_id: impl Into<String>,
        channel_id: impl Into<String>,
        title: Option<String>,
    ) -> anyhow::Result<Option<Session>> {
        self.application
            .fork_session_at(
                source_id,
                message_id,
                self.config.id.clone(),
                channel_id,
                title,
            )
            .await
    }
    pub async fn delete_session(&self, id: impl Into<String>) -> anyhow::Result<Option<Session>> {
        self.application.delete_session(id).await
    }
    pub async fn history(
        &self,
        id: impl Into<String>,
    ) -> anyhow::Result<Vec<ThreadHistoryMessage>> {
        self.application.history(id).await
    }
    pub async fn run(&self, request_: RunRequest) -> anyhow::Result<RunHandle> {
        let config = self.config.clone();
        request(&self.application.commands, |reply| Command::Run {
            request: request_,
            config,
            reply: RunReply::Explicit(reply),
        })
        .await
    }
    /// Choose a new turn, a steer, or a queued next turn in the application worker.
    pub async fn submit_turn(&self, request_: RunRequest) -> anyhow::Result<TurnSubmission> {
        request(&self.application.commands, |reply| Command::Run {
            request: request_,
            config: self.config.clone(),
            reply: RunReply::Submit(reply),
        }).await
    }
    pub async fn run_exclusive(&self, request_: RunRequest) -> anyhow::Result<RunHandle> {
        request(&self.application.commands, |reply| Command::Run {
            request: request_,
            config: self.config.clone(),
            reply: RunReply::Exclusive(reply),
        }).await
    }
    pub async fn steer(&self, request_: RunRequest) -> anyhow::Result<SteerSubmitResult> {
        self.submit(request_, false).await
    }
    pub async fn next_turn(&self, request_: RunRequest) -> anyhow::Result<SteerSubmitResult> {
        self.submit(request_, true).await
    }
    async fn submit(&self, request_: RunRequest, next: bool) -> anyhow::Result<SteerSubmitResult> {
        request(&self.application.commands, |reply| Command::Submit {
            request: request_,
            config: self.config.clone(),
            next,
            reply,
        })
        .await
    }
    pub async fn cancel(&self, run_id: u64) -> anyhow::Result<bool> {
        self.application.cancel(run_id).await
    }
    pub async fn active_runs(&self) -> anyhow::Result<Vec<ActiveRunInfo>> {
        self.application.active_runs().await
    }
    pub async fn hooks(&self) -> anyhow::Result<Vec<bot_core::HookStatus>> {
        self.application.hooks().await
    }
    pub async fn set_hook_trusted(
        &self,
        hash: impl Into<String>,
        trusted: bool,
    ) -> anyhow::Result<HookMutationResult> {
        self.application.set_hook_trusted(hash, trusted).await
    }
    pub async fn set_hook_enabled(
        &self,
        hash: impl Into<String>,
        enabled: bool,
    ) -> anyhow::Result<HookMutationResult> {
        self.application.set_hook_enabled(hash, enabled).await
    }
    pub async fn reload_hooks(&self) -> anyhow::Result<HookReloadReport> {
        self.application.reload_hooks().await
    }
}

enum Command {
    ProtectSecrets{entries:std::collections::HashMap<String,String>,reply:oneshot::Sender<anyhow::Result<()>>},
    ContextEstimate {
        session_id: String,
        reply: oneshot::Sender<anyhow::Result<u32>>,
    },
    Catalog {
        reply: oneshot::Sender<anyhow::Result<ApplicationCatalog>>,
    },
    BindDesktopSession {
        id: String,
        expected_update: String,
        platform: String,
        channel_id: String,
        fields: serde_json::Map<String, serde_json::Value>,
        reply: oneshot::Sender<anyhow::Result<Session>>,
    },
    FillSessionMetadata {
        defaults: Vec<(String, serde_json::Map<String, serde_json::Value>)>,
        reply: oneshot::Sender<anyhow::Result<usize>>,
    },
    PatchSession {
        id: String,
        patch: SessionPatch,
        reply: oneshot::Sender<anyhow::Result<Option<Session>>>,
    },
    Compact {
        id: String,
        reply: oneshot::Sender<anyhow::Result<usize>>,
    },
    DecideApproval {
        id: String,
        decision: ToolApprovalDecision,
        reply: oneshot::Sender<anyhow::Result<Option<ToolApprovalRequest>>>,
    },
    AnswerQuestion {
        id: String,
        response: UserQuestionResponse,
        reply: oneshot::Sender<anyhow::Result<Option<UserQuestionRequest>>>,
    },
    CancelQuestion {
        id: String,
        source: Option<String>,
        reply: oneshot::Sender<anyhow::Result<Option<UserQuestionRequest>>>,
    },
    RecordSubSession {
        parent_id: String,
        event: SubSessionEvent,
        config: ChannelConfig,
        reply: oneshot::Sender<anyhow::Result<String>>,
    },
    PreprocessCommand {
        session_id: String,
        command: String,
        reply: oneshot::Sender<anyhow::Result<CommandPreprocessResult>>,
    },
    BackgroundTasks {
        session_id: String,
        reply: oneshot::Sender<anyhow::Result<Vec<bot_core::ToolTaskRecord>>>,
    },
    ToolTasks {
        session_id: String,
        reply: oneshot::Sender<anyhow::Result<Vec<bot_core::ToolTaskRecord>>>,
    },
    BackgroundTask {
        task_id: String,
        reply: oneshot::Sender<anyhow::Result<Option<bot_core::ToolTaskRecord>>>,
    },
    CancelBackgroundTask {
        task_id: String,
        reply: oneshot::Sender<anyhow::Result<Option<bot_core::ToolTaskRecord>>>,
    },
    WaitBackgroundTask {
        task_id: String,
        reply: oneshot::Sender<anyhow::Result<Option<bot_core::ToolTaskRecord>>>,
    },
    Todo {
        session_id: String,
        reply: oneshot::Sender<anyhow::Result<Option<String>>>,
    },
    WorkflowStatus {
        session_id: String,
        reply: oneshot::Sender<anyhow::Result<Option<bot_core::WorkflowInstance>>>,
    },
    StartWorkflow {
        session_id: String,
        workflow_id: String,
        context: serde_json::Value,
        max_rounds: bot_core::WorkflowMaxRounds,
        reply: oneshot::Sender<anyhow::Result<bot_core::WorkflowInstance>>,
    },
    PauseWorkflow {
        session_id: String,
        reply: oneshot::Sender<anyhow::Result<()>>,
    },
    StopWorkflow {
        session_id: String,
        reply: oneshot::Sender<anyhow::Result<()>>,
    },
    ModelInputs {
        session_id: String,
        limit: Option<usize>,
        reply: oneshot::Sender<anyhow::Result<Vec<serde_json::Value>>>,
    },
    SubSessionEvents {
        session_id: String,
        offset: u64,
        limit: usize,
        reply: oneshot::Sender<anyhow::Result<SubSessionEventPage>>,
    },
    SteerSubSession {
        thread_id: String,
        content: Content,
        config: ChannelConfig,
        reply: oneshot::Sender<anyhow::Result<SteerSubmitResult>>,
    },
    CancelSubSession {
        thread_id: String,
        reply: oneshot::Sender<anyhow::Result<bool>>,
    },
    ResolveSession {
        platform: String,
        channel_id: String,
        reply: oneshot::Sender<anyhow::Result<Session>>,
    },
    ListSessions {
        reply: oneshot::Sender<anyhow::Result<Vec<Session>>>,
    },
    GetSession {
        id: String,
        reply: oneshot::Sender<anyhow::Result<Option<Session>>>,
    },
    BeginSessionTitle {
        id: String,
        user: String,
        options: RunOptions,
        reply: oneshot::Sender<anyhow::Result<Option<PendingSessionTitle>>>,
    },
    RenameSession {
        id: String,
        title: String,
        reply: oneshot::Sender<anyhow::Result<Option<Session>>>,
    },
    ForkSession {
        source_id: String,
        platform: String,
        channel_id: String,
        title: Option<String>,
        user_id: Option<String>,
        reply: oneshot::Sender<anyhow::Result<Option<Session>>>,
    },
    ForkSessionAt {
        source_id: String,
        message_id: String,
        platform: String,
        channel_id: String,
        title: Option<String>,
        reply: oneshot::Sender<anyhow::Result<Option<Session>>>,
    },
    DeleteSession {
        id: String,
        reply: oneshot::Sender<anyhow::Result<Option<Session>>>,
    },
    History {
        id: String,
        reply: oneshot::Sender<anyhow::Result<Vec<ThreadHistoryMessage>>>,
    },
    Run {
        request: RunRequest,
        config: ChannelConfig,
        reply: RunReply,
    },
    Submit {
        request: RunRequest,
        config: ChannelConfig,
        next: bool,
        reply: oneshot::Sender<anyhow::Result<SteerSubmitResult>>,
    },
    ControlSteer {
        session_id: String,
        steer_id: String,
        platform: String,
        control: bot_core::SteerControl,
        reply: oneshot::Sender<anyhow::Result<bot_core::SteerQueuedEvent>>,
    },
    Cancel {
        run_id: u64,
        force: bool,
        reply: oneshot::Sender<anyhow::Result<bool>>,
    },
    ActiveRuns {
        reply: oneshot::Sender<anyhow::Result<Vec<ActiveRunInfo>>>,
    },
    Hooks {
        reply: oneshot::Sender<anyhow::Result<Vec<bot_core::HookStatus>>>,
    },
    SetHookTrusted {
        hash: String,
        trusted: bool,
        reply: oneshot::Sender<anyhow::Result<bool>>,
    },
    SetHookEnabled {
        hash: String,
        enabled: bool,
        reply: oneshot::Sender<anyhow::Result<bool>>,
    },
    ReloadHooks {
        reply: oneshot::Sender<anyhow::Result<HookReloadReport>>,
    },
    ReloadModels {
        models: PathBuf,
        default: String,
        compaction_percent: usize,
        credentials: std::collections::BTreeMap<String, String>,
        reply: oneshot::Sender<anyhow::Result<()>>,
    },
    RunFinished(u64, Option<mpsc::OwnedPermit<ApplicationEvent>>),
    Shutdown(oneshot::Sender<anyhow::Result<()>>),
}

struct ActiveRun {
    session_id: String,
    receipts: mpsc::WeakSender<ApplicationEvent>,
    cancel: CancellationToken,
    stop_delivery: CancellationToken,
    join: tokio::task::JoinHandle<()>,
    background_waiting: Rc<Cell<bool>>,
    _resource: Option<RunResource>,
    steer_resources: HashMap<String, RunResource>,
    run_context: serde_json::Map<String, serde_json::Value>,
}

async fn request<T>(
    tx: &mpsc::Sender<Command>,
    make: impl FnOnce(oneshot::Sender<anyhow::Result<T>>) -> Command,
) -> anyhow::Result<T> {
    let (reply, rx) = oneshot::channel();
    tx.send(make(reply))
        .await
        .map_err(|_| anyhow!("application is shut down"))?;
    rx.await
        .map_err(|_| anyhow!("application command was abandoned"))?
}

fn install_extensions(
    data_dir: &std::path::Path,
    models: &[ModelProfileConfig],
    agents: &[AgentProfile],
    workflows: &[WorkflowDefinition],
) -> anyhow::Result<()> {
    let mut ids = std::collections::HashSet::new();
    for model in models {
        model.validate()?;
        validate_id(&model.id)?;
        if !ids.insert(("model", model.id.as_str())) {
            return Err(anyhow!("duplicate model profile `{}`", model.id));
        }
        let dir = data_dir.join("models");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join(format!("{}.yaml", model.id)),
            serde_yaml::to_string(model)?,
        )?;
    }
    for agent in agents {
        validate_id(&agent.id)?;
        if !ids.insert(("agent", agent.id.as_str())) {
            return Err(anyhow!("duplicate agent profile `{}`", agent.id));
        }
        let dir = data_dir.join("agents");
        std::fs::create_dir_all(&dir)?;
        let frontmatter = serde_yaml::to_string(agent)?;
        std::fs::write(
            dir.join(format!("{}.md", agent.id)),
            format!("---\n{frontmatter}---\n\n{}\n", agent.system_prompt),
        )?;
    }
    for workflow in workflows {
        validate_id(&workflow.id)?;
        workflow
            .validate()
            .map_err(|error| anyhow!("invalid workflow `{}`: {error}", workflow.id))?;
        if !ids.insert(("workflow", workflow.id.as_str())) {
            return Err(anyhow!("duplicate workflow `{}`", workflow.id));
        }
        let dir = data_dir.join("workflows");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join(format!("{}.json", workflow.id)),
            serde_json::to_vec_pretty(workflow)?,
        )?;
    }
    Ok(())
}

fn validate_id(id: &str) -> anyhow::Result<()> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(anyhow!(
            "extension id `{id}` must contain only ASCII letters, digits, `_`, or `-`"
        ));
    }
    Ok(())
}

fn validate_app_id(id: &str) -> anyhow::Result<()> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    {
        return Err(anyhow!(
            "app id must be 1-64 ASCII letters, digits, `.`, `_`, or `-`"
        ));
    }
    Ok(())
}

async fn build_runtime(
    users: Arc<UserStore>,
    data_dir: PathBuf,
    workspace: PathBuf,
    root_agent_id: String,
    default_model: Option<String>,
    model_source: Option<PathBuf>,
    tools: Vec<DynamicTool>,
    builtin_skills: Vec<BuiltinSkill>,
    skill_providers: Vec<Arc<dyn bot_core::skill::store::SkillProvider>>,
    include_default_skills: bool,
    file_skills: bool,
    discover_hooks: bool,
    hook_data_dir: PathBuf,
    hook_sources: Vec<bot_core::HookSource>,
    credentials: Option<std::collections::BTreeMap<String, String>>,
    configured_secret_store: Option<SecretStore>,
    agent_tracing: bot_core::AgentTracingOptions,
    a2a_delegate_transport: Arc<dyn bot_core::A2aDelegateTransport>,
    runtime_config: ApplicationRuntimeConfig,
    resolved_paths: Option<ApplicationResolvedPaths>,
) -> anyhow::Result<Rc<Runtime>> {
    std::fs::create_dir_all(&data_dir)?;
    let bridge: Arc<dyn ImFileBridge> = Arc::new(LocalImFileBridge::new(None));
    let source = model_source.as_ref().unwrap_or(&data_dir);
    let secrets =
        configured_secret_store.unwrap_or_else(|| SecretStore::dotenv(source.join(".env")));
    let secret_entries = match credentials {
        Some(credentials) => credentials,
        None => secrets.entries()?,
    };
    let selected = default_model
        .or_else(|| {
            std::env::var("REMI_MODEL_PROFILE")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .or_else(|| {
            match resolved_paths.as_ref() {
                Some(paths) => {
                    crate::runtime_config::load_runtime_config_at(&paths.runtime_config, &data_dir)
                }
                None => crate::runtime_config::load_runtime_config(source),
            }
            .ok()
            .flatten()
            .map(|config| config.model_profile)
        });
    let hook_manager = bot_core::HookManager::with_sources(
        workspace.clone(),
        hook_data_dir,
        discover_hooks,
        hook_sources,
    )
    .context("loading application hook sources")?;
    let models_dir = resolved_paths
        .as_ref()
        .map(|paths| paths.models.clone())
        .or_else(|| std::env::var_os("REMI_MODELS_DIR").map(PathBuf::from))
        .unwrap_or_else(|| source.join("models"));
    let model_auth_data_dir = runtime_config.model_auth_data_dir.unwrap_or_else(|| data_dir.clone());
    let mut builder = CatBotBuilder::from_models_dir_with_shared_auth(
        &data_dir,
        models_dir,
        selected.as_deref(),
        &secret_entries,
        &model_auth_data_dir,
    )?
    .memory_dir(
        resolved_paths
            .as_ref()
            .map(|paths| paths.memory.clone())
            .or_else(|| std::env::var_os("REMI_MEMORY_DIR").map(PathBuf::from))
            .unwrap_or_else(|| data_dir.join("memory")),
    )
    .workspace(workspace)
    .agent_tracing(agent_tracing)
    .a2a_delegate_transport(a2a_delegate_transport)
    .hook_manager(hook_manager);
    let runtime_config_path = resolved_paths.as_ref().map(|paths| paths.runtime_config.clone())
        .or_else(|| std::env::var_os("REMI_RUNTIME_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| source.join("runtime.yaml"));
    if let Some(runtime_config) =
        crate::runtime_config::load_runtime_config_at(&runtime_config_path, source)?
    {
        builder = builder
            .compact_tools(runtime_config.compact_tools)
            .web_search_backend(runtime_config.search.backend);
        let config = runtime_config.experimental_jev_approval;
        if config.enabled {
            let dir = std::env::var_os("REMI_DECISION_MODELS_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| source.join("decision-models"));
            bot_core::install_embedded_decision_model_profiles(&dir)?;
            let profile = bot_core::load_decision_model_profile(&dir, &config.profile)?;
            let key = profile
                .api_key(Some(&secret_entries))
                .or_else(|_| profile.api_key(None))?;
            builder = builder.jev_approval(profile, key, config.min_low_probability_bps);
        }
    }
    if let Some(config) = runtime_config.sandbox {
        builder = builder.sandbox_config(config);
    }
    builder = builder.bash_experimental_pty_default(runtime_config.bash_experimental_pty_default).compaction_percent(runtime_config.compaction_percent);
    for name in runtime_config.disabled_builtin_tools {
        builder = builder.disable_builtin_tool(name);
    }
    let runtime_profile = runtime_config
        .agent_profiles
        .into_iter()
        .find(|profile| profile.id == root_agent_id);
    if let Some(profile) = runtime_profile {
        builder = builder.agent_profile(profile)?;
    } else {
        let agents_dir = resolved_paths
            .as_ref()
            .map(|paths| paths.agents.clone())
            .or_else(|| std::env::var_os("REMI_AGENTS_DIR").map(PathBuf::from))
            .unwrap_or_else(|| data_dir.join("agents"));
        let agents = bot_core::AgentRegistry::load(agents_dir)?;
        if let Some(profile) = agents.get(&root_agent_id) {
            builder = builder.agent_profile(profile.clone())?;
        }
    }
    builder = builder
        .im_bridge(bridge.clone())
        .include_default_agents(false)
        .include_default_skills(include_default_skills)
        .file_skills(file_skills);
    if let Some(paths) = &resolved_paths {
        builder = builder
            .agents_dir(paths.agents.clone())
            .skills_dirs(paths.skills.clone())
            .tasks_dir(paths.tasks.clone())
            .workflows_dir(paths.workflows.clone());
    }
    for tool in tools {
        builder = builder.enabled_tool(tool);
    }
    for provider in skill_providers {
        builder = builder.skill_provider(provider);
    }
    for skill in builtin_skills {
        builder = builder.builtin_skill(skill);
    }
    let bot = Rc::new(builder.build_with_shared_model_auth(model_auth_data_dir)?);
    bot.update_secret_redactor(&crate::secret_store::redaction_entries(&secret_entries));
    let secret_store = Arc::new(tokio::sync::Mutex::new(secrets));
    Ok(Rc::new(Runtime {
        bot,
        secret_store,
        user_store: users,
        sessions: Arc::new(tokio::sync::Mutex::new(SessionRuntime::load_path(
            resolved_paths
                .as_ref()
                .map(|paths| paths.sessions.clone())
                .or_else(|| std::env::var_os("REMI_SESSIONS_PATH").map(PathBuf::from))
                .unwrap_or_else(|| data_dir.join("sessions.json")),
        )?)),
        im_bridge: bridge,
        root_agent_id,
        data_dir,
    }))
}

fn chat_request(
    mut request: RunRequest,
    config: ChannelConfig,
    cancel: Option<CancellationToken>,
    app_id: &str,
) -> ChatRequest {
    if !request.run_context.is_empty() {
        let mut context = match request.host_context.take() {
            Some(serde_json::Value::Object(context)) => context,
            _ => serde_json::Map::new(),
        };
        context.extend(request.run_context);
        request.host_context = Some(context.into());
    }
    let mut result = ChatRequest::text(request.session_id, ChatChannel::Cli, "")
        .with_content(request.content)
        .with_platform(Some(config.id))
        .with_app_id(app_id)
        .with_host_context(request.host_context)
        .with_output_protocol_prompt(request.output_protocol_prompt.or_else(|| request.output_context.map(|context| context.prompt())));
    if let Some(user_id) = config.sender_user_id {
        result = result.with_sender(user_id, config.sender_username);
    }
    if let Some(chat_type) = config.chat_type {
        result = result.with_message(request.source_message_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()), chat_type);
    }
    result = result.with_runtime_overrides(
        request.options.model_profile_id,
        request.options.reasoning_effort,
        request.options.agent_id,
        Some(request.options.async_agent),
    );
    if let Some(cancel) = cancel {
        result = result.with_cancel(cancel);
    }
    result
}

async fn dispatch(
    runtime: Rc<Runtime>,
    mut commands: mpsc::Receiver<Command>,
    command_tx: mpsc::Sender<Command>,
    app_id: Arc<str>,
    telemetry: Option<Arc<crate::telemetry::ApplicationTelemetry>>,
    usage_sink: Option<bot_core::usage::Sink>,
) {
    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel();
    let mut runs: HashMap<u64, ActiveRun> = HashMap::new();
    let mut next_id = 1_u64;
    loop {
        let command = tokio::select! { value = commands.recv() => value, value = internal_rx.recv() => value };
        let Some(command) = command else { break };
        match command {
            Command::Catalog { reply } => {
                let (default, models) = runtime.bot.current_model_catalog();
                let value = runtime
                    .bot
                    .workflow_definitions()
                    .map(|workflows| ApplicationCatalog {
                        default_model_profile_id: Some(default),
                        models,
                        agents: runtime.bot.agent_profiles().into_iter().cloned().collect(),
                        skills: runtime.bot.skill_summaries(),
                        workflows,
                    })
                    .map_err(anyhow::Error::from);
                let _ = reply.send(value);
            }
            Command::BindDesktopSession { id, expected_update, platform, channel_id, fields, reply } => {
                let result = if runs.values().any(|run| run.session_id == id && !run.join.is_finished()) {
                    Err(anyhow!("请等待会话运行结束再同步"))
                } else {
                    runtime.sessions.lock().await.bind_desktop_session(
                        &id, &expected_update, &platform, &channel_id, fields,
                    )
                };
                let _ = reply.send(result);
            }
            Command::FillSessionMetadata { defaults, reply } => {
                let _ = reply.send(runtime.sessions.lock().await.fill_metadata(defaults));
            }
            Command::PatchSession { id, patch, reply } => {
                let mut metadata = patch.metadata;
                metadata.insert(
                    SESSION_APP_ID_METADATA_KEY.into(),
                    serde_json::Value::String(app_id.to_string()),
                );
                let value = runtime.sessions.lock().await.patch(
                    &id,
                    patch.root_agent_id.as_deref(),
                    metadata,
                    &patch.remove_metadata,
                );
                let _ = reply.send(value);
            }
            Command::Compact { id, reply } => {
                let bot = runtime.bot.clone();
                let app_id = app_id.clone();
                let session = runtime.sessions.lock().await.get(&id);
                let data_dir = runtime.data_dir.clone();
                tokio::task::spawn_local(bot_core::usage::scope(usage_sink.clone(), id.clone(), "compression", async move {
                    let model_profile_id = session.as_ref().and_then(|session| {
                        session
                            .metadata
                            .get(crate::SESSION_MODEL_PROFILE_METADATA_KEY)
                            .and_then(serde_json::Value::as_str)
                    });
                    let agent_id = session.as_ref().and_then(|session| {
                        session
                            .metadata
                            .get(crate::SESSION_AGENT_ID_METADATA_KEY)
                            .and_then(serde_json::Value::as_str)
                            .or(Some(session.root_agent_id.as_str()))
                    });
                    let reasoning_effort = session.as_ref().and_then(|session| {
                        session
                            .metadata
                            .get(crate::app::SESSION_REASONING_EFFORT_METADATA_KEY)
                            .and_then(serde_json::Value::as_str)
                            .and_then(ReasoningEffort::parse)
                    });
                    let value = bot
                        .compact_memory_with_profile_for_app(
                            &id,
                            model_profile_id,
                            agent_id,
                            reasoning_effort,
                            &app_id,
                        )
                        .await
                        .map_err(anyhow::Error::from);
                    if value.is_ok() {
                        if let Err(err) =
                            crate::model_input_store::delete_model_input_snapshots(&data_dir, &id)
                        {
                            tracing::warn!(session_id = %id, error = %err, "could not clear stale model input snapshots after compaction");
                        }
                    }
                    let _ = reply.send(value);
                }));
            }
            Command::DecideApproval {
                id,
                decision,
                reply,
            } => {
                let value = runtime.bot.approval_manager().decide(&id, decision).await;
                let _ = reply.send(Ok(value));
            }
            Command::AnswerQuestion {
                id,
                response,
                reply,
            } => {
                let value = runtime.bot.answer_user_question(&id, response).await;
                let _ = reply.send(Ok(value));
            }
            Command::CancelQuestion { id, source, reply } => {
                let value = runtime
                    .bot
                    .user_question_manager()
                    .cancel(&id, source)
                    .await;
                let _ = reply.send(Ok(value));
            }
            Command::RecordSubSession {
                parent_id,
                event,
                config,
                reply,
            } => {
                let runtime = runtime.clone();
                let app_id = app_id.clone();
                tokio::task::spawn_local(async move {
                    let value =
                        record_sub_session(&runtime, &parent_id, &event, &app_id, &config).await;
                    let _ = reply.send(value);
                });
            }
            Command::PreprocessCommand {
                session_id,
                command,
                reply,
            } => {
                let runtime = runtime.clone();
                tokio::task::spawn_local(async move {
                    let value =
                        crate::command::process_runtime_commands(&runtime, &session_id, &command)
                            .await
                            .map(|result| match result {
                                crate::command::RuntimeCommandPipelineResult::Reply(text) => {
                                    CommandPreprocessResult::Reply(text)
                                }
                                crate::command::RuntimeCommandPipelineResult::StartWorkflow {
                                    ..
                                }
                                | crate::command::RuntimeCommandPipelineResult::Continue {
                                    ..
                                } => CommandPreprocessResult::Continue,
                            });
                    let _ = reply.send(value);
                });
            }
            Command::BackgroundTasks { session_id, reply } => {
                let value = runtime
                    .bot
                    .tool_task_manager()
                    .list_session_background(&session_id)
                    .await;
                let _ = reply.send(Ok(value));
            }
            Command::ToolTasks { session_id, reply } => {
                let value = runtime.bot.tool_task_manager().list_session_timeline(&session_id).await;
                let _ = reply.send(Ok(value));
            }
            Command::BackgroundTask { task_id, reply } => {
                let value = runtime.bot.tool_task_manager().get(&task_id).await;
                let _ = reply.send(Ok(value));
            }
            Command::CancelBackgroundTask { task_id, reply } => {
                let value = runtime.bot.tool_task_manager().cancel(&task_id).await;
                let _ = reply.send(Ok(value));
            }
            Command::WaitBackgroundTask { task_id, reply } => {
                let manager = runtime.bot.tool_task_manager().clone();
                tokio::task::spawn_local(async move {
                    let Some(current) = manager.get(&task_id).await else {
                        let _ = reply.send(Ok(None));
                        return;
                    };
                    if current.status != TOOL_TASK_RUNNING {
                        let _ = reply.send(Ok(Some(current)));
                        return;
                    }
                    let mut completed = manager.subscribe_completed(&current.thread_id).await;
                    if let Some(latest) = manager.get(&task_id).await {
                        if latest.status != TOOL_TASK_RUNNING {
                            let _ = reply.send(Ok(Some(latest)));
                            return;
                        }
                    }
                    loop {
                        match completed.recv().await {
                            Ok(record) if record.task_id == task_id => {
                                let _ = reply.send(Ok(Some(record)));
                                return;
                            }
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                let _ = reply.send(Ok(manager.get(&task_id).await));
                                return;
                            }
                        }
                    }
                });
            }
            Command::Todo { session_id, reply } => {
                let _ = reply.send(Ok(runtime.bot.todo_card(&session_id).await));
            }
            Command::WorkflowStatus { session_id, reply } => {
                let _ = reply.send(Ok(runtime.bot.workflow_status(&session_id).await));
            }
            Command::StartWorkflow {
                session_id,
                workflow_id,
                context,
                max_rounds,
                reply,
            } => {
                let bot = runtime.bot.clone();
                tokio::task::spawn_local(async move {
                    let value = bot
                        .start_workflow_by_id(&session_id, &workflow_id, context, max_rounds)
                        .await
                        .map_err(anyhow::Error::from);
                    let _ = reply.send(value);
                });
            }
            Command::PauseWorkflow { session_id, reply } => {
                let bot = runtime.bot.clone();
                tokio::task::spawn_local(async move {
                    let value = bot
                        .pause_workflow(&session_id)
                        .await
                        .map_err(anyhow::Error::from);
                    let _ = reply.send(value);
                });
            }
            Command::StopWorkflow { session_id, reply } => {
                let bot = runtime.bot.clone();
                tokio::task::spawn_local(async move {
                    let value = bot
                        .stop_workflow(&session_id)
                        .await
                        .map_err(anyhow::Error::from);
                    let _ = reply.send(value);
                });
            }
            Command::ModelInputs {
                session_id,
                limit,
                reply,
            } => {
                let data_dir = runtime.data_dir.clone();
                tokio::task::spawn_blocking(move || {
                    let value = crate::model_input_store::list_model_input_snapshot_json(
                        &data_dir,
                        &session_id,
                        limit,
                    )
                    .and_then(|items| {
                        items
                            .into_iter()
                            .map(|json| serde_json::from_str(&json).map_err(anyhow::Error::from))
                            .collect()
                    });
                    let _ = reply.send(value);
                });
            }
            Command::SubSessionEvents {
                session_id,
                offset,
                limit,
                reply,
            } => {
                let data_dir = runtime.data_dir.clone();
                tokio::task::spawn_local(async move {
                    let value =
                        read_sub_session_events(&data_dir, &session_id, offset, limit).await;
                    let _ = reply.send(value);
                });
            }
            Command::SteerSubSession {
                thread_id,
                content,
                config,
                reply,
            } => {
                let input = bot_core::SteerInput {
                    session_id: thread_id.clone(),
                    content,
                    sender_user_id: config.sender_user_id,
                    sender_username: config.sender_username,
                    message_id: Some(uuid::Uuid::new_v4().to_string()),
                    chat_type: config.chat_type,
                    platform: Some(config.id),
                    app_id: Some(app_id.to_string()),
                    host_context: None,
                    im_attachments: Vec::new(),
                    im_documents: Vec::new(),
                };
                let _ = reply.send(Ok(runtime.bot.submit_subagent_steer(&thread_id, input)));
            }
            Command::CancelSubSession { thread_id, reply } => {
                let _ = reply.send(Ok(runtime.bot.cancel_subagent(&thread_id)));
            }
            Command::ResolveSession {
                platform,
                channel_id,
                reply,
            } => {
                let mut sessions = runtime.sessions.lock().await;
                let value = sessions
                    .create_channel(&platform, &channel_id, &runtime.root_agent_id, None)
                    .and_then(|session| {
                        sessions.set_metadata_string(
                            &session.id,
                            SESSION_APP_ID_METADATA_KEY,
                            &app_id,
                        )?;
                        sessions
                            .get(&session.id)
                            .context("resolved session disappeared after metadata update")
                    });
                let _ = reply.send(value);
            }
            Command::ListSessions { reply } => {
                let mut sessions = runtime.sessions.lock().await.list();
                for session in &mut sessions {
                    interpret_legacy_app_id(session, &app_id);
                }
                let _ = reply.send(Ok(sessions));
            }
            Command::GetSession { id, reply } => {
                let mut session = runtime.sessions.lock().await.get(&id);
                if let Some(session) = &mut session {
                    interpret_legacy_app_id(session, &app_id);
                }
                let _ = reply.send(Ok(session));
            }
            Command::BeginSessionTitle { id, user, options, reply } => {
                let result = begin_session_title(&runtime, id, user, options, usage_sink.clone()).await;
                let _ = reply.send(result);
            }
            Command::RenameSession { id, title, reply } => {
                let value = runtime.sessions.lock().await.rename(&id, &title);
                let _ = reply.send(value);
            }
            Command::ForkSession {
                source_id,
                platform,
                channel_id,
                title,
                user_id,
                reply,
            } => {
                let fork_result = runtime.sessions.lock().await.fork_session(
                    &source_id,
                    &platform,
                    &channel_id,
                    title,
                );
                let value = match fork_result {
                    Ok(Some(mut fork)) => {
                        let metadata_result = runtime.sessions.lock().await.set_metadata_string(
                            &fork.id,
                            SESSION_APP_ID_METADATA_KEY,
                            &app_id,
                        );
                        if !matches!(metadata_result, Ok(true)) {
                            let cleanup = runtime.sessions.lock().await.delete(&fork.id);
                            let error = match metadata_result {
                                Ok(false) => {
                                    anyhow!("forked session disappeared before metadata update")
                                }
                                Err(error) => error,
                                Ok(true) => unreachable!(),
                            };
                            let value = match cleanup {
                                Ok(_) => Err(error.context("persisting fork app id (new session rolled back)")),
                                Err(cleanup_error) => Err(error.context(format!("persisting fork app id; rollback also failed: {cleanup_error:#}"))),
                            };
                            let _ = reply.send(value);
                            continue;
                        }
                        fork.metadata.insert(
                            SESSION_APP_ID_METADATA_KEY.into(),
                            serde_json::Value::String(app_id.to_string()),
                        );
                        match runtime
                            .bot
                            .fork_thread_data(&source_id, &fork.id, user_id.as_deref())
                            .await
                        {
                            Ok(()) => Ok(Some(fork)),
                            Err(error) => {
                                let cleanup = runtime.sessions.lock().await.delete(&fork.id);
                                match cleanup {
                                    Ok(_) => Err(anyhow!(error).context("copying forked session state (new session rolled back)")),
                                    Err(cleanup_error) => Err(anyhow!(error).context(format!("copying forked session state; rollback also failed: {cleanup_error:#}"))),
                                }
                            }
                        }
                    }
                    other => other,
                };
                let _ = reply.send(value);
            }
            Command::ForkSessionAt {
                source_id,
                message_id,
                platform,
                channel_id,
                title,
                reply,
            } => {
                let fork_result = {
                    runtime.sessions.lock().await.fork_session(
                        &source_id,
                        &platform,
                        &channel_id,
                        title,
                    )
                };
                let value = match fork_result {
                    Ok(Some(mut fork)) => {
                        let copied = runtime
                            .bot
                            .fork_thread_data_at(&source_id, &fork.id, &message_id)
                            .await;
                        if let Err(error) = copied {
                            let _ = runtime.sessions.lock().await.delete(&fork.id);
                            let _ = runtime.bot.delete_thread_data(&fork.id, None).await;
                            Err(anyhow!(error).context(
                                "copying forked session history at selected message (new session rolled back)",
                            ))
                        } else {
                            let metadata_result = {
                                let mut sessions = runtime.sessions.lock().await;
                                sessions
                                    .set_metadata_string(
                                        &fork.id,
                                        SESSION_APP_ID_METADATA_KEY,
                                        &app_id,
                                    )
                                    .and_then(|found| {
                                        if found {
                                            sessions.set_metadata_string(
                                                &fork.id,
                                                "forked_from_message_id",
                                                &message_id,
                                            )
                                        } else {
                                            Ok(false)
                                        }
                                    })
                            };
                            if !matches!(metadata_result, Ok(true)) {
                                let _ = runtime.sessions.lock().await.delete(&fork.id);
                                let _ = runtime.bot.delete_thread_data(&fork.id, None).await;
                                Err(anyhow!("fork target disappeared while persisting metadata"))
                            } else {
                                fork.metadata.insert(
                                    SESSION_APP_ID_METADATA_KEY.into(),
                                    serde_json::Value::String(app_id.to_string()),
                                );
                                fork.metadata.insert(
                                    "forked_from_message_id".into(),
                                    serde_json::Value::String(message_id),
                                );
                                Ok(Some(fork))
                            }
                        }
                    }
                    other => other,
                };
                let _ = reply.send(value);
            }
            Command::DeleteSession { id, reply } => {
                let value = runtime.sessions.lock().await.delete(&id);
                let _ = reply.send(value);
            }
            Command::History { id, reply } => {
                let bot = runtime.bot.clone();
                tokio::task::spawn_local(async move {
                    let _ = reply.send(Ok(bot.thread_history(&id).await));
                });
            }
            Command::ContextEstimate { session_id, reply } => {
                let bot = runtime.bot.clone();
                let (agent_id, model_profile_id) = runtime
                    .sessions
                    .lock()
                    .await
                    .get(&session_id)
                    .map(|session| {
                        let value = |key| {
                            session
                                .metadata
                                .get(key)
                                .and_then(|value| value.as_str().map(str::to_string))
                        };
                        (
                            value(SESSION_AGENT_ID_METADATA_KEY),
                            value(crate::SESSION_MODEL_PROFILE_METADATA_KEY),
                        )
                    })
                    .unwrap_or_default();
                tokio::task::spawn_local(async move {
                    let value = bot
                        .persisted_context_estimate(
                            &session_id,
                            agent_id.as_deref(),
                            model_profile_id.as_deref(),
                        )
                        .await
                        .map_err(anyhow::Error::from);
                    let _ = reply.send(value);
                });
            }
            Command::Submit {
                request,
                config,
                next,
                reply,
            } => {
                tracing::debug!(app_id = %app_id, session_id = %request.session_id, next, "application.submit");
                let req = chat_request(request, config, None, &app_id);
                let value = if next {
                    runtime.submit_next_turn(req)
                } else {
                    runtime.submit_steer(req)
                };
                let _ = reply.send(Ok(value));
            }
            Command::Run {
                mut request,
                config,
                reply,
            } => {
                let exclusive = request.exclusive || matches!(reply, RunReply::Exclusive(_));
                if exclusive && runs.values()
                    .any(|run| run.session_id == request.session_id && !run.join.is_finished())
                {
                    reply.send(Err(anyhow!("session is already running")));
                    continue;
                }
                let reply = match reply {
                    RunReply::Submit(reply) if !exclusive => {
                        if let Some((_, active)) = runs.iter_mut()
                            .filter(|(_, run)| run.session_id == request.session_id)
                            .max_by_key(|(id, _)| *id)
                        {
                            let next = request.queue || active.background_waiting.get();
                            let mut queued_request = request.clone();
                            queued_request.run_context = active.run_context.clone();
                            let input = chat_request(queued_request, config.clone(), None, &app_id);
                            let result = if next { runtime.submit_next_turn(input) } else { runtime.submit_steer(input) };
                            if let SteerSubmitResult::Queued(event) = result {
                                if let Some(resource) = request.resource.take() {
                                    active.steer_resources.insert(event.steer_id.clone(), resource);
                                }
                                // A reconnect can lose the submitting client's reply. Mirror the
                                // receipt on the active stream before injection. Never block the
                                // command loop on a slow reader or keep the run alive for this.
                                if let Some(tx) = active.receipts.upgrade() {
                                    let _ = tx.try_send(ApplicationEvent::Cat(bot_core::CatEvent::SteerQueued(event.clone())));
                                }
                                let result = if next { TurnSubmission::NextTurn(event) } else { TurnSubmission::Steer(event) };
                                let _ = reply.send(Ok(result));
                                continue;
                            }
                        }
                        RunReply::Submit(reply)
                    }
                    reply => reply,
                };
                let unified = !matches!(reply, RunReply::Explicit(_));
                let id = next_id;
                next_id += 1;
                let session_id = request.session_id.clone();
                let metadata_updated = runtime.sessions.lock().await.set_metadata_string(
                    &session_id,
                    SESSION_APP_ID_METADATA_KEY,
                    &app_id,
                );
                match metadata_updated {
                    Ok(true) => {}
                    Ok(false) => {
                        reply.send(Err(anyhow!("session not found: {session_id}")));
                        continue;
                    }
                    Err(error) => {
                        reply.send(Err(error));
                        continue;
                    }
                }
                crate::command::restore_approval_mode(&runtime, &session_id).await;
                let resource = request.resource.take();
                let run_context = request.run_context.clone();
                let background_waiting = Rc::new(Cell::new(false));
                let run_background_waiting = background_waiting.clone();
                let reservation = unified.then(|| runtime.bot.reserve_turn_queue(&session_id));
                let cancel = CancellationToken::new();
                let stop_delivery = CancellationToken::new();
                let (event_tx, event_rx) = mpsc::channel(EVENT_CAPACITY);
                let receipts = event_tx.downgrade();
                let runtime = runtime.clone();
                let finished = internal_tx.clone();
                let run_cancel = cancel.clone();
                let run_stop_delivery = stop_delivery.clone();
                let run_app_id = app_id.clone();
                let run_session_id = session_id.clone();
                let run_telemetry = telemetry.clone();
                let span = tracing::info_span!("application.run", app_id = %run_app_id, session_id = %run_session_id, run_id = id);
                let usage_session = run_context.get("personalInterface")
                    .and_then(serde_json::Value::as_str).unwrap_or(&session_id).to_owned();
                let join = tokio::task::spawn_local(bot_core::usage::scope(usage_sink.clone(), usage_session, "chat", async move {
                    let sub_session_config = config.clone();
                    let mut sub_session_tool_owners = HashMap::<String, String>::new();
                    let mut deliver_events = true;
                    let mut done = false;
                    let mut request = chat_request(
                        request,
                        config,
                        Some(run_cancel),
                        &run_app_id,
                    );
                    request.steer_existing_turn = !unified;
                    let mut stream = Box::pin(Rc::clone(&runtime).chat(request));
                    while let Some(event) = stream.next().await {
                        match &event {
                            CoreChatEvent::Bot(bot_core::CatEvent::BackgroundTasksWaiting { .. }) => run_background_waiting.set(true),
                            CoreChatEvent::Bot(bot_core::CatEvent::SteerInjected(_)) => run_background_waiting.set(false),
                            _ => {}
                        }
                        if let CoreChatEvent::Bot(bot_core::CatEvent::SubSession(child)) = &event {
                            // A delegated stream can forward a child event as a sibling
                            // of the event for the tool that started it.
                            let parent = sub_session_tool_owners.get(&child.parent_tool_call_id)
                                .unwrap_or(&run_session_id);
                            match record_sub_session(&runtime, parent, child, &run_app_id, &sub_session_config).await {
                                Ok(session_id) => {
                                    if let ProtocolEvent::ToolCallStart { id, .. } = child.event.as_ref() {
                                        sub_session_tool_owners.insert(id.clone(), session_id);
                                    }
                                }
                                Err(error) => tracing::warn!(error = %error, "failed to persist sub-session conversation"),
                            }
                        }
                        if let CoreChatEvent::Bot(bot_core::CatEvent::ModelInputSnapshot(snapshot)) = &event {
                            if let Ok(json) = serde_json::to_string(snapshot) {
                                if let Err(error) = crate::model_input_store::upsert_model_input_snapshot_json(
                                    &runtime.data_dir,
                                    &run_session_id,
                                    &snapshot.run_id,
                                    &json,
                                ) {
                                    tracing::warn!(session_id = %run_session_id, error = %error, "failed to persist model input snapshot");
                                }
                            }
                        }
                        if let CoreChatEvent::Bot(bot_core::CatEvent::Error(error)) = &event {
                            if let Some(telemetry) = &run_telemetry {
                                telemetry.capture_agent_error(error, "application.run");
                            }
                        }
                        if !deliver_events { continue; }
                        let event = match event {
                            CoreChatEvent::Prefix(v) => ApplicationEvent::Prefix(v),
                            CoreChatEvent::Reply(v) => ApplicationEvent::Reply(v),
                            CoreChatEvent::SupervisorStarted => ApplicationEvent::SupervisorStarted,
                            CoreChatEvent::Bot(v) => ApplicationEvent::Cat(v),
                            CoreChatEvent::ResponseCompleted { message_id, text } => {
                                ApplicationEvent::ResponseCompleted { message_id, text }
                            }
                            CoreChatEvent::Done => {
                                done = true;
                                continue;
                            }
                        };
                        // Execution cancellation must still deliver History,
                        // Cancelled and Done. Only shutdown/termination disables delivery.
                        tokio::select! {
                            result = event_tx.send(event) => {
                                if result.is_err() { deliver_events = false; }
                            }
                            _ = run_stop_delivery.cancelled() => { deliver_events = false; }
                        }
                    }
                    drop(stream);
                    drop(reservation);
                    // Reserve space on the producer side so the command loop never
                    // waits for a slow reader. Only the owner of the run table can
                    // publish Done after releasing the session and its resources.
                    let terminal = if done && deliver_events {
                        tokio::select! {
                            permit = event_tx.reserve_owned() => permit.ok(),
                            _ = run_stop_delivery.cancelled() => None,
                        }
                    } else {
                        None
                    };
                    let _ = finished.send(Command::RunFinished(id, terminal));
                }).instrument(span));
                runs.insert(
                    id,
                    ActiveRun {
                        session_id,
                        receipts,
                        cancel,
                        stop_delivery,
                        join,
                        background_waiting,
                        _resource: resource,
                        steer_resources: HashMap::new(),
                        run_context,
                    },
                );
                reply.send(Ok(RunHandle {
                    id,
                    app_id: app_id.clone(),
                    rx: event_rx,
                    commands: command_tx.clone(),
                }));
            }
            Command::ControlSteer { session_id, steer_id, platform, control, reply } => {
                let result = (|| {
                    let (_, owner) = runs.iter_mut()
                        .filter(|(_, run)| run.session_id == session_id)
                        .max_by_key(|(id, _)| *id)
                        .ok_or_else(|| anyhow!("消息已出队或不存在，无法再编辑或取消。"))?;
                    let active = owner.receipts.upgrade()
                        .ok_or_else(|| anyhow!("消息已出队或不存在，无法再编辑或取消。"))?;
                    // Reserve before changing the queue so reconnects cannot miss a successful change.
                    let permit = if matches!(control, bot_core::SteerControl::Get) {
                        None
                    } else {
                        Some(active.try_reserve().map_err(|_| anyhow!("会话事件流繁忙，请稍后重试。"))?)
                    };
                    let event = runtime.bot.control_steer(&session_id, &steer_id, &platform, control)?;
                    if event.cancelled {
                        owner.steer_resources.remove(&steer_id);
                    }
                    if let Some(permit) = permit {
                        permit.send(ApplicationEvent::Cat(bot_core::CatEvent::SteerQueued(event.clone())));
                    }
                    Ok(event)
                })();
                let _ = reply.send(result);
            }
            Command::Cancel {
                run_id,
                force,
                reply,
            } => {
                let found = if force {
                    runs.remove(&run_id)
                        .map(|run| {
                            run.stop_delivery.cancel();
                            run.cancel.cancel();
                            run.join.abort();
                            true
                        })
                        .unwrap_or(false)
                } else {
                    runs.get(&run_id)
                        .map(|run| {
                            run.cancel.cancel();
                            true
                        })
                        .unwrap_or(false)
                };
                let _ = reply.send(Ok(found));
            }
            Command::ActiveRuns { reply } => {
                let _ = reply.send(Ok(runs
                    .iter()
                    .map(|(&id, run)| ActiveRunInfo {
                        id,
                        app_id: app_id.to_string(),
                        session_id: run.session_id.clone(),
                        state: if run.cancel.is_cancelled() {
                            ActiveRunState::Cancelling
                        } else {
                            ActiveRunState::Running
                        },
                    })
                    .collect()));
            }
            Command::Hooks { reply } => {
                let _ = reply.send(Ok(runtime.bot.hook_manager().statuses().await));
            }
            Command::SetHookTrusted {
                hash,
                trusted,
                reply,
            } => {
                let value = runtime
                    .bot
                    .hook_manager()
                    .set_trusted(&hash, trusted)
                    .await
                    .map_err(anyhow::Error::from);
                let _ = reply.send(value);
            }
            Command::SetHookEnabled {
                hash,
                enabled,
                reply,
            } => {
                let value = runtime
                    .bot
                    .hook_manager()
                    .set_enabled(&hash, enabled)
                    .await
                    .map_err(anyhow::Error::from);
                let _ = reply.send(value);
            }
            Command::ProtectSecrets{entries,reply}=>{runtime.bot.extend_secret_redactor(&entries);let _=reply.send(Ok(()));}
            Command::ReloadHooks { reply } => {
                let manager = runtime.bot.hook_manager();
                let value = match manager.reload().await {
                    Ok(()) => Ok(HookReloadReport {
                        hooks: manager.statuses().await,
                    }),
                    Err(error) => Err(anyhow!(error)),
                };
                let _ = reply.send(value);
            }
            Command::ReloadModels { models, default, compaction_percent, credentials, reply } => {
                let _ = reply.send(runtime.bot.update_model_settings(&models, &default, compaction_percent, credentials));
            }
            Command::RunFinished(id, terminal) => {
                if runs.remove(&id).is_some() {
                    if let Some(permit) = terminal {
                        permit.send(ApplicationEvent::Done);
                    }
                }
            }
            Command::Shutdown(reply) => {
                for run in runs.values() {
                    run.stop_delivery.cancel();
                    run.cancel.cancel();
                }
                for (_, run) in runs.drain() {
                    let mut join = run.join;
                    if tokio::time::timeout(std::time::Duration::from_secs(5), &mut join)
                        .await
                        .is_err()
                    {
                        join.abort();
                        let _ = join.await;
                    }
                }
                let _ = reply.send(Ok(()));
                break;
            }
        }
    }
}

fn interpret_legacy_app_id(session: &mut Session, app_id: &str) {
    if app_id == "remi-cat" {
        session
            .metadata
            .entry(SESSION_APP_ID_METADATA_KEY)
            .or_insert_with(|| serde_json::Value::String("remi-cat".into()));
    }
}

async fn begin_session_title(
    runtime: &Runtime,
    id: String,
    user: String,
    options: RunOptions,
    usage_sink: Option<bot_core::usage::Sink>,
) -> anyhow::Result<Option<PendingSessionTitle>> {
    let sessions = runtime.sessions.clone();
    let mut store = sessions.lock().await;
    let Some(session) = store.get(&id).filter(|s| s.title.is_none()) else {
        return Ok(None);
    };
    let user = runtime.bot.redact_title_text(&user);
    let fallback = if user.trim().is_empty() {
        "图片对话"
    } else {
        &user
    };
    store.set_title_if_empty(&id, fallback)?;
    let expected = store.get(&id).and_then(|s| s.title);
    drop(store);

    let stored = |key: &str| {
        session
            .metadata
            .get(key)
            .and_then(serde_json::Value::as_str)
    };
    let generate = runtime.bot.session_title_generator(
        options
            .model_profile_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .or_else(|| stored(crate::SESSION_MODEL_PROFILE_METADATA_KEY)),
        options
            .agent_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .or_else(|| stored(SESSION_AGENT_ID_METADATA_KEY)),
    )?;
    let (finish, input) = oneshot::channel();
    let (updated, result) = oneshot::channel();
    tokio::task::spawn_local(async move {
        let Ok(assistant) = input.await else { return };
        let unchanged =
            |store: &SessionRuntime| store.get(&id).is_some_and(|s| s.title == expected);
        if !unchanged(&*sessions.lock().await) {
            return;
        }
        let Ok(Ok(title)) = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            bot_core::usage::scope(usage_sink, id.clone(), "title", generate(user, assistant)),
        )
        .await
        else {
            tracing::debug!("session title unavailable, keeping provisional title");
            return;
        };
        // Recheck under the write lock: a user may rename or delete during inference.
        let mut store = sessions.lock().await;
        if unchanged(&store) {
            let _ = updated.send(matches!(store.rename(&id, &title), Ok(Some(_))));
        }
    });
    Ok(Some(PendingSessionTitle {
        finish,
        updated: result,
    }))
}

async fn record_sub_session(
    runtime: &Rc<Runtime>,
    parent_id: &str,
    event: &SubSessionEvent,
    app_id: &str,
    config: &ChannelConfig,
) -> anyhow::Result<String> {
    let outer_id = record_one_sub_session(runtime, parent_id, event, app_id, config).await?;
    let mut parent_id = outer_id.clone();
    let mut protocol = event.event.as_ref();
    while let ProtocolEvent::SubSession {
        parent_tool_call_id, sub_thread_id, sub_run_id, agent_name, title, depth, event,
    } = protocol {
        let child = SubSessionEvent::new(
            parent_tool_call_id.clone(),
            ThreadId(sub_thread_id.clone()),
            RunId(sub_run_id.clone()),
            agent_name.clone(),
            title.clone(),
            *depth,
            event.as_ref().clone(),
        );
        parent_id = record_one_sub_session(runtime, &parent_id, &child, app_id, config).await?;
        protocol = event.as_ref();
    }
    Ok(outer_id)
}

async fn record_one_sub_session(
    runtime: &Rc<Runtime>,
    parent_id: &str,
    event: &SubSessionEvent,
    app_id: &str,
    config: &ChannelConfig,
) -> anyhow::Result<String> {
    let thread_id = event.sub_thread_id.0.as_str();
    let kind = if event.agent_name == "acp" {
        SubSessionKind::Acp
    } else {
        SubSessionKind::Agent
    };
    let status = match event.event.as_ref() {
        ProtocolEvent::Done => "done",
        ProtocolEvent::Custom { event_type, .. }
            if matches!(
                event_type.as_str(),
                "sub_session_done" | "sub_session_handed_off"
            ) =>
        {
            "done"
        }
        ProtocolEvent::Error { .. } | ProtocolEvent::Cancelled => "error",
        _ => "running",
    };
    let persists_session_state = match event.event.as_ref() {
        ProtocolEvent::RunStart { .. }
        | ProtocolEvent::Done
        | ProtocolEvent::Error { .. }
        | ProtocolEvent::Cancelled => true,
        ProtocolEvent::Custom { event_type, .. } => {
            matches!(
                event_type.as_str(),
                "sub_session_done" | "sub_session_handed_off"
            )
        }
        _ => false,
    };
    let acp_session_id = if persists_session_state && event.agent_name == "acp" {
        runtime.bot.acp_session_id_for_sub_session(thread_id).await
    } else {
        None
    };
    let mut child_metadata = vec![
        (
            "sub_session_parent_session_id".into(),
            serde_json::Value::String(parent_id.into()),
        ),
        (
            "sub_session_thread_id".into(),
            serde_json::Value::String(thread_id.into()),
        ),
        (
            "sub_session_agent".into(),
            serde_json::Value::String(event.agent_name.clone()),
        ),
        (
            SESSION_APP_ID_METADATA_KEY.into(),
            serde_json::Value::String(app_id.to_string()),
        ),
    ];
    if let Some(acp_session_id) = acp_session_id {
        child_metadata.push((
            "sub_session_acp_session_id".into(),
            serde_json::Value::String(acp_session_id),
        ));
    }
    let mut sessions = runtime.sessions.lock().await;
    // Desktop used the TUI binding for child sessions before sharing its run channel.
    let platform = if config.id == "desktop"
        && sessions.channel_session_id("tui", thread_id).is_some()
    {
        "tui"
    } else {
        config.id.as_str()
    };
    let child =
        if persists_session_state || sessions.channel_session_id(platform, thread_id).is_none() {
            sessions.upsert_sub_session_channel(
                parent_id,
                thread_id,
                kind,
                &event.agent_name,
                event.title.clone(),
                status,
                platform,
                &runtime.root_agent_id,
                child_metadata,
            )?
        } else {
            let child_id = sessions
                .channel_session_id(platform, thread_id)
                .context("sub-session channel disappeared")?;
            sessions
                .get(&child_id)
                .context("sub-session channel references a missing session")?
        };
    drop(sessions);
    let messages =
        crate::sub_session::history_messages_for_run(&runtime.data_dir, &child.id, event).await;
    if !messages.is_empty() {
        runtime
            .bot
            .append_thread_messages(&child.id, messages)
            .await
            .map_err(anyhow::Error::from)?;
    }
    crate::sub_session::append_event_log(&runtime.data_dir, &child.id, event).await?;
    let metadata_path = runtime
        .data_dir
        .join("tui-subsession-events")
        .join(format!("{}.meta.json", child.id));
    if persists_session_state || !tokio::fs::try_exists(&metadata_path).await? {
        tokio::fs::write(
            metadata_path,
            serde_json::to_vec_pretty(
                &serde_json::json!({"app_id": app_id, "session_id": &child.id}),
            )?,
        )
        .await?;
    }
    Ok(child.id)
}

async fn read_sub_session_events(
    data_dir: &std::path::Path,
    session_id: &str,
    offset: u64,
    limit: usize,
) -> anyhow::Result<SubSessionEventPage> {
    use tokio::io::{AsyncBufReadExt as _, AsyncSeekExt as _};
    let path = data_dir
        .join("tui-subsession-events")
        .join(format!("{session_id}.jsonl"));
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SubSessionEventPage {
                events: Vec::new(),
                next_offset: offset,
            })
        }
        Err(error) => return Err(error.into()),
    };
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut reader = tokio::io::BufReader::new(file);
    let mut events = Vec::new();
    let mut consumed = 0_u64;
    let mut line = String::new();
    while events.len() < limit.max(1) {
        line.clear();
        let bytes = reader.read_line(&mut line).await?;
        if bytes == 0 {
            break;
        }
        consumed += bytes as u64;
        events.push(serde_json::from_str(line.trim_end())?);
    }
    Ok(SubSessionEventPage {
        events,
        next_offset: offset + consumed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Clone)]
    struct ApplicationE2eModel {
        responses: Arc<StdMutex<VecDeque<String>>>,
        requests: Arc<StdMutex<Vec<String>>>,
    }

    async fn application_e2e_model_response(
        axum::extract::State(state): axum::extract::State<ApplicationE2eModel>,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        state
            .requests
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(&body).to_string());
        let response = state.responses.lock().unwrap().pop_front().unwrap();
        axum::response::Response::builder()
            .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
            .body(axum::body::Body::from(response))
            .unwrap()
    }

    fn application_e2e_sse_text(content: &str) -> String {
        let chunk = serde_json::json!({
            "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": null}]
        });
        format!("data: {chunk}\n\ndata: [DONE]\n\n")
    }

    fn application_e2e_sse_tool_call() -> String {
        application_e2e_worker_chat("call-memory-worker", serde_json::json!({"agent":"local:worker"}))
    }

    fn application_e2e_worker_chat(id: &str, mut arguments: serde_json::Value) -> String {
        arguments["message"] = serde_json::json!("Return MEMORY_A2A_CHILD_OK exactly.");
        let chunk = serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": if arguments.get("agent").is_some() { "agent__start" } else { "agent__chat" },
                        "arguments": arguments.to_string()
                    }
                }]},
                "finish_reason": null
            }]
        });
        format!("data: {chunk}\n\ndata: [DONE]\n\n")
    }
    include!("application/portable_apps_test.rs");
    include!("application/chat_stream_tests.rs");

    fn assert_send_sync<T: Send + Sync>() {}
    #[test]
    fn handles_are_send_sync() {
        assert_send_sync::<ApplicationHandle>();
        assert_send_sync::<ChannelHandle>();
        assert_send_sync::<RunControl>();
    }

    #[tokio::test]
    async fn session_title_is_tool_free_and_respects_manual_names() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let state = ApplicationE2eModel {
            requests: requests.clone(),
            responses: Arc::new(StdMutex::new(VecDeque::from([
                application_e2e_sse_text("“修复登录超时”"),
                application_e2e_sse_text("  "),
            ]))),
        };
        let server = tokio::spawn(async move {
            let router = axum::Router::new()
                .route(
                    "/v1/chat/completions",
                    axum::routing::post(application_e2e_model_response),
                )
                .with_state(state);
            axum::serve(listener, router).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let model = serde_yaml::from_str(&format!(
            "id: title-test\nname: Title test\nmodel: mock-model\nprovider: openai\nbase_url: http://{address}/v1\ncontext_tokens: 32768\nmax_output_tokens: 1024\nsupports_images: false\noverflow_bytes: 32768\ncontext_compaction: off\n"
        )).unwrap();
        let app = ApplicationBuilder::new(dir.path())
            .workspace(dir.path())
            .default_model("title-test")
            .model_profile(model)
            .credentials(std::collections::BTreeMap::from([(
                "OPENAI_API_KEY".into(),
                "test-only".into(),
            )]))
            .discover_hooks(false)
            .include_default_skills(false)
            .file_skills(false)
            .spawn()
            .await
            .unwrap();
        let handle = app.handle();
        let channel = handle.channel(ChannelConfig::new("desktop"));
        let id = channel.resolve_session("first").await.unwrap().id;
        let job = handle
            .begin_session_title(
                &id,
                "登录超时怎么办",
                RunOptions::default().model_profile("").agent(""),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(requests.lock().unwrap().is_empty());
        assert!(job.finish("检查连接").await);
        assert_eq!(
            handle.session(&id).await.unwrap().unwrap().title.as_deref(),
            Some("修复登录超时")
        );
        assert!(handle
            .begin_session_title(&id, "第二轮", RunOptions::default())
            .await
            .unwrap()
            .is_none());
        assert!(channel.history(&id).await.unwrap().is_empty());
        let id = channel.resolve_session("manual").await.unwrap().id;
        let job = handle
            .begin_session_title(&id, "临时标题", RunOptions::default())
            .await
            .unwrap()
            .unwrap();
        handle.rename_session(&id, "手动命名").await.unwrap();
        assert!(!job.finish("回复").await);
        assert_eq!(
            handle.session(&id).await.unwrap().unwrap().title.as_deref(),
            Some("手动命名")
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
        let id = channel.resolve_session("fallback").await.unwrap().id;
        let job = handle
            .begin_session_title(&id, "临时标题", RunOptions::default())
            .await
            .unwrap()
            .unwrap();
        assert!(!job.finish("回复").await);
        assert_eq!(
            handle.session(&id).await.unwrap().unwrap().title.as_deref(),
            Some("临时标题")
        );
        let recorded = requests.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        let request: serde_json::Value = serde_json::from_str(&recorded[0]).unwrap();
        assert!(request["tools"].is_null() || request["tools"] == serde_json::json!([]));
        assert!(recorded[0].contains("登录超时怎么办") && recorded[0].contains("检查连接"));
        server.abort();
    }

    #[test]
    fn application_ids_are_validated() {
        for valid in ["remi-cat", "host.app_2", "A"] {
            assert!(validate_app_id(valid).is_ok());
        }
        for invalid in ["", "has space", "应用", &"a".repeat(65)] {
            assert!(validate_app_id(invalid).is_err());
        }
        assert_eq!(ApplicationBuilder::new("data").app_id, "remi-cat");
    }

    #[test]
    fn application_telemetry_is_opt_in() {
        let builder = ApplicationBuilder::new("data");
        assert!(builder.sentry_dsn.is_none());
        assert!(builder.sentry_agent_tracing.is_none());
        let builder = builder.sentry_dsn("https://public@example.com/1");
        assert_eq!(
            builder.sentry_dsn.as_deref(),
            Some("https://public@example.com/1")
        );
    }

    #[test]
    fn application_builder_exposes_profile_identity_and_capabilities() {
        let mut profile = crate::instance_profile::InstanceProfile::default_instance().manifest;
        profile.id = "travel.planner".into();
        profile.name = "Travel Planner".into();
        profile.capabilities.intents = vec!["plan-trip".into()];
        let builder = ApplicationBuilder::new("data").profile(&profile);
        assert_eq!(builder.app_id, "travel.planner");
        let info = builder.profile.unwrap();
        assert_eq!(info.name, "Travel Planner");
        assert_eq!(info.capabilities.intents, vec!["plan-trip"]);
    }

    #[tokio::test]
    async fn embedded_application_installs_external_agent_tools_during_spawn() {
        let data_dir = tempfile::tempdir().unwrap();
        let registry_root = tempfile::tempdir().unwrap();
        let mut profile = crate::instance_profile::InstanceProfile::default_instance().manifest;
        profile.id = "embedded.ferret".into();
        profile.name = "Ferret".into();
        let duplicate = DynamicTool::from_parts(
            "external_agent_discover",
            "duplicate used to prove external tools are installed",
            serde_json::json!({"type": "object", "properties": {}}),
            |_arguments, _resume, _ctx| async {
                Ok::<_, remi_agentloop::prelude::AgentError>(
                    remi_agentloop::prelude::ToolResult::Output(futures::stream::empty::<
                        remi_agentloop::prelude::ToolOutput,
                    >()),
                )
            },
        );

        let error = ApplicationBuilder::new(data_dir.path())
            .profile(&profile)
            .workspace(data_dir.path())
            .credentials(std::collections::BTreeMap::from([(
                "OPENAI_API_KEY".to_string(),
                "test-key".to_string(),
            )]))
            .discover_hooks(false)
            .include_default_skills(false)
            .file_skills(false)
            .tool(duplicate)
            .external_agents(registry_root.path())
            .spawn()
            .await
            .err()
            .expect("spawn should reject the externally installed duplicate tool");

        assert!(
            error.to_string().contains("external_agent_discover"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn attached_profile_and_application_id_cannot_diverge() {
        let profile = crate::instance_profile::InstanceProfile::default_instance().manifest;
        let error = ApplicationBuilder::new("data")
            .profile(&profile)
            .app_id("other.application")
            .spawn()
            .await
            .err()
            .expect("mismatched identities should fail");
        assert!(error
            .to_string()
            .contains("does not match attached profile"));
    }

    #[tokio::test]
    async fn application_agent_tracing_requires_dsn_and_valid_sample_rate() {
        let error = ApplicationBuilder::new("data")
            .sentry_agent_tracing(SentryAgentTracingOptions::default())
            .spawn()
            .await
            .err()
            .expect("tracing without a DSN should fail");
        assert!(error
            .to_string()
            .contains("requires an Application Sentry DSN"));

        let error = ApplicationBuilder::new("data")
            .sentry_dsn("https://public@example.com/1")
            .sentry_agent_tracing(SentryAgentTracingOptions::new(0))
            .spawn()
            .await
            .err()
            .expect("zero sample rate should fail");
        assert!(error.to_string().contains("between 1 and 100"));
    }

    #[test]
    fn runtime_configuration_is_instance_scoped() {
        let profile = AgentProfile::from_markdown(
            "---\nid: desktop\nname: Desktop\ntools: [powershell]\n---\nDesktop agent.",
        )
        .unwrap();
        let builder = ApplicationBuilder::new("data").runtime_config(
            ApplicationRuntimeConfig::default()
                .sandbox(bot_core::SandboxConfig::NoSandbox {
                    host_dir: PathBuf::from("workspace"),
                })
                .disable_builtin_tool("bash")
                .agent_profile(profile),
        );
        assert_eq!(builder.runtime_config.disabled_builtin_tools, ["bash"]);
        assert_eq!(builder.runtime_config.agent_profiles[0].id, "desktop");
        assert!(builder.agent_profiles.is_empty());
    }

    #[test]
    fn application_can_use_an_independent_hook_data_directory() {
        let builder = ApplicationBuilder::new("application-data").hook_data_dir("shared-hooks");

        assert_eq!(builder.data_dir, PathBuf::from("application-data"));
        assert_eq!(builder.hook_data_dir, Some(PathBuf::from("shared-hooks")));
    }

    #[tokio::test]
    async fn empty_application_sentry_dsn_is_rejected() {
        let error = ApplicationBuilder::new("data")
            .sentry_dsn("  ")
            .spawn()
            .await
            .err()
            .expect("empty DSN should fail");
        assert!(error.to_string().contains("must not be empty"));
    }

    #[test]
    fn legacy_sessions_are_interpreted_only_by_remi_cat() {
        let mut session = Session {
            id: "legacy".into(),
            channel_binding: ChannelBinding {
                platform: "tui".into(),
                channel_id: "legacy".into(),
            },
            root_agent_id: "default".into(),
            title: None,
            metadata: serde_json::Map::new(),
            sub_sessions: Vec::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        interpret_legacy_app_id(&mut session, "embedded-host");
        assert!(!session.metadata.contains_key(SESSION_APP_ID_METADATA_KEY));
        interpret_legacy_app_id(&mut session, "remi-cat");
        assert_eq!(session.metadata[SESSION_APP_ID_METADATA_KEY], "remi-cat");
    }

    #[test]
    fn tui_does_not_reference_internal_runtime_types() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        for relative in ["src/tui_app.rs", "src/channel/tui.rs"] {
            let source = std::fs::read_to_string(root.join(relative)).unwrap();
            assert!(
                !source.contains("Rc<Runtime>"),
                "{relative} references Rc<Runtime>"
            );
            assert!(
                !source.contains("CancellationToken"),
                "{relative} references an internal cancellation token"
            );
            assert!(
                !source.contains("JoinHandle"),
                "{relative} owns a run JoinHandle"
            );
        }
    }

    #[test]
    fn application_id_is_not_added_to_http_headers() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut sources = String::new();
        for relative in [
            "crates/bot-core/src/runtime/mod.rs",
            "crates/bot-core/src/runtime/model_provider.rs",
            "src/core/chat.rs",
        ] {
            let path = root.join(relative);
            if let Ok(source) = std::fs::read_to_string(path) {
                sources.push_str(&source);
            }
        }
        assert!(!sources.contains("X-Remi-App-Id"));
        assert!(!sources.contains("X-Remi-Application"));
    }

    #[tokio::test]
    async fn duplicate_hook_text_ids_fail_before_runtime_start() {
        let dir = tempfile::tempdir().unwrap();
        let result = ApplicationBuilder::new(dir.path())
            .hook_text("same", bot_core::HookTextFormat::Json, "{}")
            .hook_text("same", bot_core::HookTextFormat::Toml, "")
            .spawn()
            .await;
        let error = match result {
            Ok(_) => panic!("duplicate hook ids unexpectedly succeeded"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("unique"));
    }

    #[tokio::test]
    async fn missing_explicit_hook_file_fails_application_start() {
        let dir = tempfile::tempdir().unwrap();
        let result = ApplicationBuilder::new(dir.path())
            .workspace(dir.path())
            .hook_file("missing.json")
            .spawn()
            .await;
        let error = match result {
            Ok(_) => panic!("missing hook file unexpectedly succeeded"),
            Err(error) => error,
        }
        .to_string();
        assert!(
            error.contains("hook") || error.contains("No such file"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn resolved_sessions_return_and_persist_application_id() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "OPENAI_API_KEY=test-key\n").unwrap();
        let mut profile = crate::instance_profile::InstanceProfile::default_instance().manifest;
        profile.id = "embedded-host".into();
        profile.name = "Embedded Host".into();
        profile.capabilities.channels = vec!["a2a".into()];
        let application = ApplicationBuilder::new(dir.path())
            .profile(&profile)
            .workspace(dir.path())
            .credentials(std::collections::BTreeMap::from([(
                "OPENAI_API_KEY".to_string(),
                "test-key".to_string(),
            )]))
            .discover_hooks(false)
            .include_default_skills(false)
            .file_skills(false)
            .spawn()
            .await
            .unwrap();
        assert_eq!(application.handle().profile().name, "Embedded Host");
        assert_eq!(
            application.handle().profile().capabilities.channels,
            vec!["a2a"]
        );
        let channel = application
            .handle()
            .channel(ChannelConfig::new("host-channel"));
        let session = channel.resolve_session("conversation").await.unwrap();
        assert_eq!(
            session.metadata[SESSION_APP_ID_METADATA_KEY],
            "embedded-host"
        );
        let persisted = channel.session(&session.id).await.unwrap().unwrap();
        assert_eq!(
            persisted.metadata[SESSION_APP_ID_METADATA_KEY],
            "embedded-host"
        );
        let event = SubSessionEvent::new(
            "parent-tool",
            remi_agentloop::prelude::ThreadId("child-thread".into()),
            remi_agentloop::prelude::RunId("child-run".into()),
            "coder",
            Some("child".into()),
            1,
            ProtocolEvent::RunStart {
                thread_id: "child-thread".into(),
                run_id: "child-run".into(),
                metadata: None,
            },
        );
        let child_id = channel
            .record_sub_session(&session.id, event)
            .await
            .unwrap();
        let child = channel.session(child_id).await.unwrap().unwrap();
        assert_eq!(child.channel_binding.platform, "host-channel");
        assert_eq!(child.metadata[SESSION_APP_ID_METADATA_KEY], "embedded-host");
        let data_dir = application.handle().info().data_dir;
        let sessions_before_delta = std::fs::read(data_dir.join("sessions.json"))
            .expect("read session store before streaming event");
        let delta = SubSessionEvent::new(
            "parent-tool",
            remi_agentloop::prelude::ThreadId("child-thread".into()),
            remi_agentloop::prelude::RunId("child-run".into()),
            "coder",
            Some("child".into()),
            2,
            ProtocolEvent::ThinkingEnd {
                content: "streaming".into(),
            },
        );
        channel
            .record_sub_session(&session.id, delta)
            .await
            .unwrap();
        let sessions_after_delta = std::fs::read(data_dir.join("sessions.json"))
            .expect("read session store after streaming event");
        assert_eq!(sessions_after_delta, sessions_before_delta);
        let handed_off = SubSessionEvent::new(
            "parent-tool",
            remi_agentloop::prelude::ThreadId("child-thread".into()),
            remi_agentloop::prelude::RunId("child-run".into()),
            "coder",
            Some("child".into()),
            3,
            ProtocolEvent::Custom {
                event_type: "sub_session_handed_off".into(),
                extra: serde_json::json!({}),
            },
        );
        channel
            .record_sub_session(&session.id, handed_off)
            .await
            .unwrap();
        let parent = channel.session(&session.id).await.unwrap().unwrap();
        assert_eq!(parent.sub_sessions[0].status, "done");
        let nested = SubSessionEvent::new(
            "parent-tool",
            ThreadId("child-thread".into()),
            RunId("child-run".into()),
            "coder",
            None,
            1,
            ProtocolEvent::SubSession {
                parent_tool_call_id: "nested-tool".into(),
                sub_thread_id: "grandchild-thread".into(),
                sub_run_id: "grandchild-run".into(),
                agent_name: "acp".into(),
                title: Some("grandchild".into()),
                depth: 2,
                event: Box::new(ProtocolEvent::RunStart {
                    thread_id: "grandchild-thread".into(),
                    run_id: "grandchild-run".into(),
                    metadata: None,
                }),
            },
        );
        channel.record_sub_session(&session.id, nested).await.unwrap();
        let persisted = channel.sessions().await.unwrap();
        let grandchild = persisted.iter().find(|s| s.title.as_deref() == Some("grandchild")).unwrap();
        assert_eq!(grandchild.metadata["sub_session_parent_session_id"], child.id);
        let saved_child = persisted.iter().find(|s| s.id == child.id).unwrap();
        assert_eq!(saved_child.sub_sessions[0].kind, SubSessionKind::Acp);
        application.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn subagent_a2a_approval_round_trip_waits_for_parent_decision() {
        use axum::routing::post;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let state = ApplicationE2eModel {
            responses: Arc::new(StdMutex::new(VecDeque::from([
                application_e2e_sse_tool_call(),
                format!("data: {}\n\ndata: [DONE]\n\n", serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"guarded-call","type":"function","function":{"name":"test_guarded","arguments":"{}"}}]},"finish_reason":null}]})),
                serde_json::json!({"choices":[{"message":{"content":r#"{"risk":"risky","decision":"deny","reason":"Requires confirmation","concerns":[]}"#}}]}).to_string(),
                application_e2e_sse_text("MEMORY_A2A_CHILD_OK"),
                application_e2e_sse_text("MEMORY_A2A_E2E_OK"),
            ]))),
            requests: Arc::clone(&requests),
        };
        // The worker is a separate A2A session. Wait for its registration
        // before selecting strict approval on the session that runs the tool.
        let worker_ready = Arc::new(tokio::sync::Notify::new());
        let worker_resume = Arc::new(tokio::sync::Notify::new());
        let ready = worker_ready.clone();
        let resume = worker_resume.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new()
                    .route("/v1/chat/completions", post(move |state: axum::extract::State<ApplicationE2eModel>, body: axum::body::Bytes| async move {
                        let worker = state.requests.lock().unwrap().len() == 1;
                        if worker {
                            ready.notify_one();
                            resume.notified().await;
                        }
                        application_e2e_model_response(state, body).await
                    }))
                    .with_state(state),
            )
            .await
            .unwrap();
        });

        let data_dir = tempfile::tempdir().unwrap();
        let model = bot_core::ModelProfileConfig {
            id: "memory-e2e".into(),
            name: "Memory A2A E2E".into(),
            model: "mock-model".into(),
            base_url: Some(format!("http://{address}/v1")),
            thinking: None,
            reasoning_effort: None,
            max_output_tokens: 1024,
            context_tokens: 16_384,
            supports_images: false,
            legacy_short_term_tokens: None,
            overflow_bytes: 16_384,
            context_compaction: bot_core::ContextCompactionMode::Off,
            description: None,
            provider: Some("openai".into()),
            extra_options: serde_json::Map::new(),
        };
        let root = bot_core::AgentProfile {
            id: "default".into(),
            name: "Default".into(),
            description: "E2E parent".into(),
            model: Some("mock-model".into()),
            base_url: None,
            models: bot_core::AgentModelBindings::default(),
            tools: vec!["agent__worker".into()],
            delegates: vec!["worker".into()],
            max_turns: Some(4),
            persistent_sessions: true,
            system_prompt: "Use the worker, then report its result.".into(),
        };
        let worker = bot_core::AgentProfile {
            id: "worker".into(),
            name: "Worker".into(),
            description: "E2E child".into(),
            model: Some("mock-model".into()),
            base_url: None,
            models: bot_core::AgentModelBindings::default(),
            tools: vec!["test_guarded".into()],
            delegates: Vec::new(),
            max_turns: Some(2),
            persistent_sessions: true,
            system_prompt: "Return the requested marker.".into(),
        };
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = Arc::clone(&executions);
        let guarded = DynamicTool::from_parts(
            "test_guarded", "An inert tool requiring approval",
            serde_json::json!({"type":"object","properties":{}}),
            move |_args, _resume, _ctx| {
                let observed = Arc::clone(&observed);
                async move {
                    observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok::<_, remi_agentloop::prelude::AgentError>(remi_agentloop::prelude::ToolResult::Output(
                        futures::stream::iter(vec![remi_agentloop::prelude::ToolOutput::text("GUARDED_TOOL_EXECUTED")])
                    ))
                }
            },
        ).risk(bot_core::DynamicToolRisk::Medium);
        let application = ApplicationBuilder::new(data_dir.path())
            .tool(guarded)
            .workspace(data_dir.path())
            .default_model("memory-e2e")
            .model_profile(model)
            .agent_profile(root)
            .agent_profile(worker)
            .credentials(std::collections::BTreeMap::from([(
                "OPENAI_API_KEY".to_string(),
                "test-key".to_string(),
            )]))
            .discover_hooks(false)
            .include_default_skills(false)
            .file_skills(false)
            .spawn()
            .await
            .unwrap();

        let channel = application.handle().channel(ChannelConfig::new("tui"));
        let session = channel.resolve_session("approval-round-trip").await.unwrap();
        let mut run = channel.run(RunRequest::text(session.id, "Ask worker to run the guarded tool.")).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), worker_ready.notified())
            .await.unwrap();
        let worker_session = channel.sessions().await.unwrap().into_iter()
            .find(|session| session.channel_binding.platform == "a2a")
            .expect("A2A worker session");
        channel.preprocess_command(&worker_session.id, "/permissions strict").await.unwrap();
        worker_resume.notify_one();
        let request = loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), run.recv()).await.unwrap().unwrap() {
                ApplicationEvent::Cat(bot_core::CatEvent::ToolApprovalRequested(request))
                    if request.tool_name == "test_guarded" => break request,
                ApplicationEvent::Done => panic!("parent ended before receiving child approval"),
                _ => {},
            }
        };
        assert!(request.id.starts_with("a2a-"), "approval must cross the A2A proxy");
        assert_eq!(request.platform.as_deref(), Some("a2a"));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(100);
        while let Ok(Some(event)) = tokio::time::timeout_at(deadline, run.recv()).await {
            match event {
                ApplicationEvent::Cat(bot_core::CatEvent::ToolApprovalResolved { request: resolved, .. }) if resolved.id == request.id => panic!("child approval resolved without a caller decision"),
                ApplicationEvent::Done => panic!("parent ended while child approval should be pending"),
                _ => {},
            }
        }
        assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(channel.decide_approval(request.id.clone(), bot_core::ToolApprovalDecision::AllowOnce).await.unwrap().is_some());
        let mut text = String::new();
        while let Some(event) = tokio::time::timeout(std::time::Duration::from_secs(5), run.recv()).await.unwrap() {
            match event {
                ApplicationEvent::Cat(bot_core::CatEvent::Text(delta)) => text.push_str(&delta),
                ApplicationEvent::Done => break,
                _ => {},
            }
        }
        assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(text.contains("MEMORY_A2A_E2E_OK"), "{text}");
        assert_eq!(requests.lock().unwrap().len(), 5);
        application.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn local_subagent_runs_end_to_end_over_in_memory_a2a_with_http_port_occupied() {
        use axum::routing::post;

        let reserved_a2a_port = std::net::TcpListener::bind("127.0.0.1:8788")
            .expect("test requires the default A2A port to be available for reservation");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let state = ApplicationE2eModel {
            responses: Arc::new(StdMutex::new(VecDeque::from([
                application_e2e_sse_tool_call(),
                application_e2e_sse_text("MEMORY_A2A_CHILD_OK"),
                application_e2e_sse_text("MEMORY_A2A_E2E_OK"),
                application_e2e_sse_text("MEMORY_A2A_CONTINUE_OK"),
            ]))),
            requests: Arc::clone(&requests),
        };
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new()
                    .route("/v1/chat/completions", post(application_e2e_model_response))
                    .with_state(state),
            )
            .await
            .unwrap();
        });

        let data_dir = tempfile::tempdir().unwrap();
        let model = bot_core::ModelProfileConfig {
            id: "memory-e2e".into(),
            name: "Memory A2A E2E".into(),
            model: "mock-model".into(),
            base_url: Some(format!("http://{address}/v1")),
            thinking: None,
            reasoning_effort: None,
            max_output_tokens: 1024,
            context_tokens: 16_384,
            supports_images: false,
            legacy_short_term_tokens: None,
            overflow_bytes: 16_384,
            context_compaction: bot_core::ContextCompactionMode::Off,
            description: None,
            provider: Some("openai".into()),
            extra_options: serde_json::Map::new(),
        };
        let root = bot_core::AgentProfile {
            id: "default".into(),
            name: "Default".into(),
            description: "E2E parent".into(),
            model: Some("mock-model".into()),
            base_url: None,
            models: bot_core::AgentModelBindings::default(),
            tools: vec!["agent__worker".into()],
            delegates: vec!["worker".into()],
            max_turns: Some(4),
            persistent_sessions: true,
            system_prompt: "Use the worker, then report its result.".into(),
        };
        let worker = bot_core::AgentProfile {
            id: "worker".into(),
            name: "Worker".into(),
            description: "E2E child".into(),
            model: Some("mock-model".into()),
            base_url: None,
            models: bot_core::AgentModelBindings::default(),
            tools: Vec::new(),
            delegates: Vec::new(),
            max_turns: Some(2),
            persistent_sessions: true,
            system_prompt: "Return the requested marker.".into(),
        };
        let application = ApplicationBuilder::new(data_dir.path())
            .workspace(data_dir.path())
            .default_model("memory-e2e")
            .model_profile(model)
            .agent_profile(root)
            .agent_profile(worker)
            .credentials(std::collections::BTreeMap::from([(
                "OPENAI_API_KEY".to_string(),
                "test-key".to_string(),
            )]))
            .discover_hooks(false)
            .include_default_skills(false)
            .file_skills(false)
            .spawn()
            .await
            .unwrap();
        let channel = application
            .handle()
            .channel(ChannelConfig::new("memory-a2a-e2e"));
        let session = channel.resolve_session("conversation").await.unwrap();
        let parent_session_id = session.id.clone();
        let mut run = channel
            .run(RunRequest::text(
                session.id,
                "Ask the worker for the marker.",
            ))
            .await
            .unwrap();
        let mut final_text = String::new();
        let mut saw_child_output = false;
        while let Some(event) = tokio::time::timeout(std::time::Duration::from_secs(10), run.recv())
            .await
            .expect("in-memory A2A run timed out")
        {
            match event {
                ApplicationEvent::Prefix(text) | ApplicationEvent::Reply(text) => {
                    final_text.push_str(&text)
                }
                ApplicationEvent::Cat(bot_core::CatEvent::Text(text)) => final_text.push_str(&text),
                ApplicationEvent::Cat(bot_core::CatEvent::SubSession(event)) => {
                    saw_child_output |= serde_json::to_string(&event)
                        .unwrap()
                        .contains("MEMORY_A2A_CHILD_OK");
                }
                ApplicationEvent::Done => break,
                _ => {}
            }
        }

        assert!(final_text.contains("MEMORY_A2A_E2E_OK"), "{final_text}");
        assert!(
            saw_child_output,
            "child output did not cross the A2A event stream"
        );
        let recorded_requests = requests.lock().unwrap();
        assert_eq!(recorded_requests.len(), 3);
        assert!(recorded_requests[1].contains("Return MEMORY_A2A_CHILD_OK exactly."));
        assert!(recorded_requests[2].contains("MEMORY_A2A_CHILD_OK"));
        drop(recorded_requests);
        let persisted_parent = channel.session(&parent_session_id).await.unwrap().unwrap();
        let persisted_child = persisted_parent
            .sub_sessions
            .iter()
            .find(|child| child.target == "worker")
            .expect("worker sub-session should be persisted");
        assert_eq!(
            persisted_child.status, "done",
            "{:?}",
            persisted_parent.sub_sessions
        );
        let persisted_child_session = channel.resolve_session(&persisted_child.id).await.unwrap();
        let persisted_events = channel
            .sub_session_events(&persisted_child_session.id, 0, 256)
            .await
            .unwrap();
        let persisted_events_json = serde_json::to_string(&persisted_events.events).unwrap();
        assert!(
            persisted_events_json.contains("MEMORY_A2A_CHILD_OK"),
            "{persisted_events_json}"
        );
        assert!(persisted_events_json.contains("Return MEMORY_A2A_CHILD_OK exactly."));
        let history = channel.history(&persisted_child_session.id).await.unwrap();
        assert!(history.iter().any(|message| message.role == "user"
            && message.text.contains("Return MEMORY_A2A_CHILD_OK exactly.")));
        assert!(history
            .iter()
            .any(|message| message.role == "assistant"
                && message.text.contains("MEMORY_A2A_CHILD_OK")));
        let fork = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            channel.fork_session(&persisted_child_session.id, "fork-child", None),
        )
        .await
        .expect("fork must not deadlock the session store")
        .unwrap()
        .unwrap();
        let fork_history = channel.history(&fork.id).await.unwrap();
        assert_eq!(
            crate::sub_session::transcript(&fork_history),
            crate::sub_session::transcript(&history)
        );
        let mut continuation = channel
            .run(RunRequest::text(
                &persisted_child_session.id,
                "Continue the worker conversation.",
            ))
            .await
            .unwrap();
        let mut continuation_text = String::new();
        while let Some(event) =
            tokio::time::timeout(std::time::Duration::from_secs(10), continuation.recv())
                .await
                .unwrap()
        {
            if let ApplicationEvent::Cat(bot_core::CatEvent::Text(text)) = event {
                continuation_text.push_str(&text);
            }
        }
        assert!(continuation_text.contains("MEMORY_A2A_CONTINUE_OK"));
        let recorded_requests = requests.lock().unwrap();
        assert_eq!(recorded_requests.len(), 4);
        assert!(recorded_requests[3].contains("Return the requested marker."));
        assert!(recorded_requests[3].contains("MEMORY_A2A_CHILD_OK"));
        assert!(!recorded_requests[3].contains("Use the worker, then report its result."));
        drop(recorded_requests);
        application.shutdown().await.unwrap();
        server.abort();
        drop(reserved_a2a_port);
    }

    #[tokio::test]
    async fn message_fork_round_trips_through_application_and_cleans_future_state() {
        use remi_agentloop::prelude::Message;

        let dir = tempfile::tempdir().unwrap();
        let application = ApplicationBuilder::new(dir.path())
            .workspace(dir.path())
            .credentials(std::collections::BTreeMap::from([(
                "OPENAI_API_KEY".to_string(),
                "test-key".to_string(),
            )]))
            .discover_hooks(false)
            .include_default_skills(false)
            .file_skills(false)
            .spawn()
            .await
            .unwrap();
        let channel = application
            .handle()
            .channel(ChannelConfig::new("desktop-e2e"));
        let source = channel.resolve_session("source-channel").await.unwrap();
        let mut blocked = Message::assistant("background work still running");
        blocked.metadata = Some(serde_json::json!({"fork_background_tasks": 1}));
        let blocked_id = blocked.id.0.clone();
        let mut boundary = Message::assistant("fork from this final answer");
        boundary.metadata = Some(serde_json::json!({"fork_background_tasks": 0}));
        let boundary_id = boundary.id.0.clone();
        let messages = vec![
            Message::user("first question"),
            blocked,
            Message::user("second question"),
            boundary,
            Message::user("future question"),
            Message::assistant("future answer"),
        ];
        let source_memory = dir.path().join("memory").join(&source.id);
        tokio::fs::create_dir_all(source_memory.join("mid_term"))
            .await
            .unwrap();
        let mut ledger = Vec::new();
        for message in &messages {
            ledger.extend(serde_json::to_vec(message).unwrap());
            ledger.push(b'\n');
        }
        tokio::fs::write(source_memory.join("short_term.jsonl"), ledger)
            .await
            .unwrap();
        tokio::fs::write(
            source_memory.join("user_state.json"),
            br#"{"todos":[{"content":"future"}],"workflow":{"node":"future"}}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(source_memory.join("mid_term/future.md"), "future summary")
            .await
            .unwrap();

        let source_history = channel.history(&source.id).await.unwrap();
        assert_eq!(source_history.len(), 6);
        assert!(!source_history[1].forkable);
        assert_eq!(
            source_history[1].fork_block_reason.as_deref(),
            Some("background_tasks_pending")
        );
        assert!(source_history[3].forkable);
        let sessions_before_rejected_fork = channel.sessions().await.unwrap().len();
        assert!(channel
            .fork_session_at(&source.id, &blocked_id, "blocked-target", None)
            .await
            .is_err());
        assert_eq!(
            channel.sessions().await.unwrap().len(),
            sessions_before_rejected_fork
        );

        let target = channel
            .fork_session_at(
                &source.id,
                &boundary_id,
                "fork-target",
                Some("Forked session".to_string()),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(target.title.as_deref(), Some("Forked session"));
        assert_eq!(target.metadata["forked_from_session_id"], source.id);
        assert_eq!(target.metadata["forked_from_message_id"], boundary_id);
        let target_history = channel.history(&target.id).await.unwrap();
        assert_eq!(target_history.len(), 4);
        assert_eq!(
            target_history.last().unwrap().text,
            "fork from this final answer"
        );
        assert_eq!(channel.history(&source.id).await.unwrap().len(), 6);
        let target_memory = dir.path().join("memory").join(&target.id);
        assert!(!target_memory.join("user_state.json").exists());
        assert!(!target_memory.join("mid_term").exists());

        application.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_a2a_worker_can_retry_same_name_and_return_to_parent() {
        use axum::{
            body::{Body, Bytes},
            extract::State,
            routing::post,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let started = Arc::new(tokio::sync::Notify::new());
        let disconnected = Arc::new(tokio::sync::Notify::new());
        struct DisconnectNotice(Arc<tokio::sync::Notify>);
        impl Drop for DisconnectNotice {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }
        let state = ApplicationE2eModel {
            requests: Arc::clone(&requests),
            responses: Arc::new(StdMutex::new(VecDeque::from([
                application_e2e_sse_tool_call(),
                "__hold_child__".into(),
                application_e2e_sse_text("CHILD_RETRY_OK"),
                application_e2e_sse_text("PARENT_RETRY_OK"),
            ]))),
        };
        let scripted_responses = Arc::clone(&state.responses);
        let notice = Arc::clone(&started);
        let closed = Arc::clone(&disconnected);
        let app = axum::Router::new().route("/v1/chat/completions", post(
            move |State(state): State<ApplicationE2eModel>, body: Bytes| {
                let notice = Arc::clone(&notice);
                let closed = Arc::clone(&closed);
                async move {
                    state.requests.lock().unwrap().push(String::from_utf8_lossy(&body).into_owned());
                    let text = state.responses.lock().unwrap().pop_front().expect("unexpected extra model request");
                    let body = if text == "__hold_child__" {
                        Body::from_stream(async_stream::stream! {
                            let _guard = DisconnectNotice(closed);
                            notice.notify_one();
                            yield Ok::<_, std::io::Error>(Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"working\"},\"finish_reason\":null}]}\n\n"));
                            std::future::pending::<()>().await;
                        })
                    } else { Body::from(text) };
                    axum::response::Response::builder().header("content-type", "text/event-stream").body(body).unwrap()
                }
            }
        )).with_state(state);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let model: bot_core::ModelProfileConfig = serde_yaml::from_str(&format!(
            "id: retry-test\nname: Retry test\nmodel: mock-model\nprovider: openai\nbase_url: http://{address}/v1\ncontext_tokens: 32768\nmax_output_tokens: 1024\nsupports_images: false\noverflow_bytes: 32768\ncontext_compaction: off\n"
        )).unwrap();
        let root = bot_core::AgentProfile::from_markdown("---\nid: default\nname: Parent\ndescription: Parent\ntools: []\ndelegates: [worker]\nmax_turns: 2\n---\nUse the worker, then report its result.\n").unwrap();
        let worker = bot_core::AgentProfile::from_markdown("---\nid: worker\nname: Worker\ndescription: Worker\ntools: []\ndelegates: []\nmax_turns: 2\npersistent_sessions: true\n---\nReturn the requested marker.\n").unwrap();
        let application = ApplicationBuilder::new(dir.path())
            .workspace(dir.path())
            .default_model("retry-test")
            .model_profile(model)
            .agent_profile(root)
            .agent_profile(worker)
            .credentials(std::collections::BTreeMap::from([(
                "OPENAI_API_KEY".into(),
                "test-only".into(),
            )]))
            .discover_hooks(false)
            .include_default_skills(false)
            .file_skills(false)
            .spawn()
            .await
            .unwrap();
        let channel = application
            .handle()
            .channel(ChannelConfig::new("a2a-retry-test"));
        let session = channel.resolve_session("conversation").await.unwrap();
        let mut run = channel
            .run(RunRequest::text(&session.id, "Ask the worker to inspect."))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    _ = started.notified() => break,
                    event = run.recv() => match event {
                        Some(ApplicationEvent::Cat(bot_core::CatEvent::Error(error))) => panic!("run failed before child started: {error}"),
                        Some(ApplicationEvent::Done) | None => panic!("run ended before child started"),
                        _ => {}
                    }
                }
            }
        }).await.unwrap();
        assert!(run.cancel().await.unwrap());
        let mut saw_cancelled = false;
        let mut saw_done = false;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(event) = run.recv().await {
                saw_cancelled |= matches!(event, ApplicationEvent::Cat(bot_core::CatEvent::Cancelled));
                if matches!(event, ApplicationEvent::Done) {
                    saw_done = true;
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(saw_cancelled, "consumer must receive the cancellation event");
        assert!(saw_done, "consumer must receive completion after cancellation");
        tokio::time::timeout(std::time::Duration::from_secs(10), disconnected.notified())
            .await
            .expect("cancel must close the worker's model stream");
        // An agent target always creates a new session. Resume the cancelled session by ID.
        let scope = std::fs::read_dir(dir.path().join("agent-sessions")).unwrap()
            .next().unwrap().unwrap().path();
        let record = std::fs::read_dir(scope).unwrap().flatten().map(|f|f.path())
            .find(|p|p.extension().is_some_and(|ext|ext=="json")).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
        scripted_responses.lock().unwrap().push_front(application_e2e_worker_chat(
            "call-retry-worker",serde_json::json!({"session":saved["id"]}),
        ));
        let mut retry = channel
            .run(RunRequest::text(
                &session.id,
                "Continue using the same named worker.",
            ))
            .await
            .unwrap();
        let mut reply = String::new();
        let mut child_reply = false;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(event) = retry.recv().await {
                match event {
                    ApplicationEvent::Cat(bot_core::CatEvent::Text(text)) => reply.push_str(&text),
                    ApplicationEvent::Cat(bot_core::CatEvent::ToolCallResult { success: false, result, .. }) => panic!("retry tool failed: {result}"),
                    ApplicationEvent::Cat(bot_core::CatEvent::SubSession(event)) => {
                        child_reply |= serde_json::to_string(&event)
                            .unwrap()
                            .contains("CHILD_RETRY_OK")
                    }
                    ApplicationEvent::Cat(bot_core::CatEvent::Error(error)) => {
                        panic!("retry failed: {error}")
                    }
                    ApplicationEvent::Done => break,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(reply.contains("PARENT_RETRY_OK"), "{reply}");
        assert!(child_reply, "worker result must reach parent");
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), 5);
        assert!(captured[4].contains("CHILD_RETRY_OK"));
        assert!(!captured[4].contains("A2A task is not active"));
        drop(captured);
        // A consumer disconnect must also stop a child that emits no more events.
        scripted_responses
            .lock()
            .unwrap()
            .push_back("__hold_child__".into());
        let transport =
            crate::a2a_channel::ApplicationMemoryA2aTransport::new(application.handle());
        let mut message = a2a::Message::new(
            a2a::Role::User,
            vec![a2a::Part::text("Inspect until cancelled.")],
        );
        message.context_id = Some("disconnect-test".into());
        message.metadata = Some(std::collections::HashMap::from([(
            "urn:remi:a2a:invocation-context:v1".into(),
            serde_json::json!({"agentId":"worker"}),
        )]));
        let mut receiver = bot_core::A2aDelegateTransport::invoke(
            &transport,
            a2a::SendMessageRequest {
                message,
                configuration: None,
                metadata: None,
                tenant: None,
            },
        )
        .await
        .unwrap();
        let task_id = match receiver.recv().await.unwrap().unwrap() {
            a2a::StreamResponse::StatusUpdate(event) => event.task_id,
            other => panic!("unexpected first event: {other:?}"),
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
            .await
            .unwrap();
        drop(receiver);
        tokio::time::timeout(std::time::Duration::from_secs(10), disconnected.notified())
            .await
            .expect("disconnect must cancel a silent child");
        let error = bot_core::A2aDelegateTransport::steer(
            &transport,
            &task_id,
            bot_core::Content::text("late input"),
        )
        .await
        .unwrap_err();
        assert_eq!(error, "A2A task is not active");
        application.shutdown().await.unwrap();
        server.abort();
    }

    #[test]
    fn embedding_sources_are_independent() {
        let builder = ApplicationBuilder::new("/tmp/ferret-runtime")
            .model_source("/tmp/remi-models")
            .include_default_skills(false)
            .file_skills(false);
        assert_eq!(builder.data_dir, PathBuf::from("/tmp/ferret-runtime"));
        assert_eq!(
            builder.model_source,
            Some(PathBuf::from("/tmp/remi-models"))
        );
        assert!(!builder.include_default_skills);
        assert!(!builder.file_skills);
    }

    #[test]
    fn application_credentials_are_not_exported_to_process_environment() {
        let source = include_str!("application.rs");
        let forbidden = ["apply_entries", "_to_env"].concat();
        assert!(!source.contains(&forbidden));
        assert!(source.contains("from_model_source_with_api_keys"));
    }
}
