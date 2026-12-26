mod a2a_channel;
mod a2a_stdio;
mod acp_agent;
mod app;
mod application;
mod atomic_file;
mod channel;
mod cli;
mod command;
pub mod chatgpt_setup;
mod config;
mod core;
mod external_agent;
mod desktop_bridge;
mod instance_profile;
mod model_input_store;
mod profile_api;
mod output_protocol;
mod proactive;
mod profile_command;
mod profile_hub;
pub mod profile_instance;
mod profile_registry;
mod runtime_config;
mod secret_store;
mod session;
mod sub_session;
mod telemetry;
mod tui_app;
mod tui_form;
mod tui_markdown;
mod tui_text;
mod tui_theme;
mod weaver_http;
mod web_chat;
mod workspace_files;

pub use a2a_channel::application_http_router as application_a2a_http_router;
pub use a2a_stdio::serve_application as serve_application_a2a_stdio;
pub use application::{
    ActiveRunInfo, ActiveRunState, Application, ApplicationBuilder, ApplicationCatalog,
    ApplicationEvent, ApplicationHandle, ApplicationInfo, ApplicationProfileInfo, PendingSessionTitle,
    ApplicationRuntimeConfig, ChannelConfig, ChannelHandle, ChatCompletion, ChatResponse,
    CommandPreprocessResult,
    EffectiveSessionConfig, HookMutationResult, HookReloadReport, RunControl, RunHandle,
    RunOptions, RunRequest, SentryAgentTracingOptions, SessionPatch, SubSessionEventPage, TurnSubmission,
};
pub use channel::feishu::{
    feishu_inline_images, parse_feishu_card_action, upload_feishu_image, FeishuCardAction,
    FeishuRun, MAX_OUTPUT_IMAGE_BYTES,
};
pub use im_feishu as feishu;
pub use bot_core::{
    AgentError, AgentProfile, BuiltinSkill, CatEvent, Content, DynamicTool, DynamicToolRisk,
    HookSource, HookStatus, HookTextFormat, ModelProfileConfig, ReasoningEffort, SandboxConfig,
    SteerSubmitResult, ThreadHistoryMessage, ToolOutput, ToolResult, WorkflowDefinition,
};
pub use external_agent::{
    ask_discovered_profile, ask_profile, ask_profile_stream, ask_ssh_profile_stream,
    ask_ssh_profile_stream_in_workspace, ask_ssh_profile_stream_with_questions,
    discover_available_profiles,
    ExternalAgentEvent,
};
pub use instance_profile::{
    ApplicationProfileManifest, InstanceProfile as ResolvedApplicationProfile, ProfileCapabilities,
    ProfileConfigRefs, ProfileEndpoint, ProfileEndpointAuth, ProfileResourceRefs, ProfileStateRefs,
    PROFILE_FILE_NAME, PROFILE_SCHEMA_VERSION,
};
pub use profile_api::{
    ProfileCheckReport, ProfileDetails, ProfileService, ProfileSummary, WorkspaceProfileBinding,
    WorkspaceProfileCreateInput, WorkspaceProfilePatch,
};
pub use profile_hub::{
    HubDeviceSnapshot, HubProfileRegistration, HubPublishResult, ProfileHubPublisher,
};
pub use profile_instance::{ProfileInstanceRecord, ProfileInstanceStatus};
pub use output_protocol::{
    parse_output, render_structured_fallbacks, resolve_image_resource_path, resolve_resource_path,
    A2aConversationContext, ChartKind, ChartPoint, ColumnKind, OutputCapabilities,
    OutputCapability, OutputChart, OutputDiagnostic, OutputDocument, OutputEntity,
    OutputEntityKind, OutputNode, OutputNodeKind, OutputProtocolContext, OutputTable,
    StructuredOutput, TableColumn, BROADCAST_ALL_REF, OUTPUT_PROTOCOL_VERSION,
};
pub use profile_registry::{ProfileRegistry, RegisteredProfile};
pub use runtime_config::{
    ChannelInstanceConfig, ChannelsConfig, FeishuChannelEventHookConfig, FeishuCredentialRefs,
    FeishuEventHookRuntimeConfig, FeishuTransport, ProfileHubConfig, WeaverNetworkConfig,
};
pub use session::{ChannelBinding, Session, SubSession, SubSessionKind};

pub async fn run_cli() -> anyhow::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("desktop-bridge") {
        return desktop_bridge::run().await;
    }
    app::run().await
}

#[cfg(test)]
pub(crate) use app::{
    direct_workflow_options, CLI_CHANNEL, CLI_USERNAME, MAX_COMMAND_PREPROCESS_DEPTH,
};
pub(crate) use app::{
    CLI_CHAT_ID, SESSION_AGENT_ID_METADATA_KEY, SESSION_INPUT_HISTORY_METADATA_KEY,
    SESSION_MODEL_PROFILE_METADATA_KEY,
};
pub(crate) use cli::CliConfig;
pub(crate) use core::{ChatChannel, ChatRequest, CoreChatEvent, Runtime};
