use std::sync::Arc;

use async_stream::stream;
use bot_runtime_core::ToolContext;
use futures::{stream::LocalBoxStream, Stream, StreamExt};
use remi_agentloop::prelude::{AgentError, CancellationToken, ProtocolEvent, Tool, ToolOutput, ToolResult};
use remi_agentloop::types::{ResumePayload, RunId, SubSessionEvent, ThreadId};
use serde::Deserialize;
use uuid::Uuid;

use crate::approval::{
    ApprovalEvent, ApprovalResolution, ApprovalWait, ModelApprovalReviewer, ToolApprovalDecision,
    ToolApprovalManager, ToolApprovalRequest,
};

use super::backend::{
    AcpApprovalDecision, AcpBackend, AcpBoundChannel, AcpToolRequest, AcpToolTaskEvent,
    AcpToolTaskStatus,
};

const DEFAULT_ACP_WAIT_MS: u64 = 30_000;

fn sub_session_done_event(final_output: Option<String>) -> ProtocolEvent {
    match final_output {
        Some(final_output) => ProtocolEvent::Custom {
            event_type: "sub_session_done".to_string(),
            extra: serde_json::json!({ "final_output": final_output }),
        },
        None => ProtocolEvent::Done,
    }
}

pub struct AcpChatTool {
    backend: Arc<AcpBackend>,
    approval_manager: Arc<ToolApprovalManager>,
    reviewer: Option<Arc<ModelApprovalReviewer>>,
    name: String,
    description: String,
}

impl AcpChatTool {
    pub fn new(
        backend: Arc<AcpBackend>,
        approval_manager: Arc<ToolApprovalManager>,
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            backend,
            approval_manager,
            reviewer: None,
            name: name.into(),
            description: description.into(),
        }
    }

    pub(super) fn with_reviewer(mut self, reviewer: Option<Arc<ModelApprovalReviewer>>) -> Self {
        self.reviewer = reviewer;
        self
    }

    pub fn codex(backend: Arc<AcpBackend>, approval_manager: Arc<ToolApprovalManager>) -> Self {
        Self::new(
            backend,
            approval_manager,
            "codex",
            "Open or resume the configured Codex ACP adapter session. Provide `message` to start work; the tool streams the ACP sub-session until it completes. Optionally pass `working_directory` when creating a session, `session_id` to resume it, or `title` for a new session.",
        )
    }
}

#[derive(Debug, Deserialize)]
struct AcpChatArguments {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    wait_ms: Option<u64>,
    #[serde(default)]
    startup_args: Vec<String>,
    #[serde(default, alias = "cwd")]
    working_directory: Option<std::path::PathBuf>,
}

impl Tool for AcpChatTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "message": { "type": "string", "description": "The user message to send to the configured ACP client." },
                "session_id": { "type": "string", "description": "Optional ACP session id to resume. The tool result also returns the session_id to reuse later." },
                "title": { "type": "string", "description": "Optional title for a newly created ACP session." },
                "working_directory": { "type": "string", "description": "Directory for the ACP session. Relative paths resolve from Remi's process directory. Set it when creating the session; resumed turns reuse the saved directory." },
                "task_id": { "type": "string", "description": "Compatibility-only: poll a background task created by an older running result." },
                "action": { "type": "string", "enum": ["poll"], "description": "Compatibility-only action for an existing task_id." },
                "wait_ms": { "type": "integer", "description": "Deprecated for initial Codex runs; the tool now streams until completion. Poll actions still return the current task status." },
                "startup_args": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Deprecated. Configure local adapter argv in the ACP profile instead."
                }
            }
        })
    }

    fn execute(
        &self,
        arguments: serde_json::Value,
        _resume: Option<ResumePayload>,
        ctx: ToolContext,
    ) -> impl std::future::Future<
        Output = Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError>,
    > {
        let backend = Arc::clone(&self.backend);
        let approval_manager = Arc::clone(&self.approval_manager);
        let reviewer = self.reviewer.as_ref().map(|base| match crate::approval::current_review_history() {
            Some(history) => Arc::new(base.with_history(history)),
            None => base.clone(),
        });
        let review_metadata = crate::approval::current_review_metadata();
        let tool_name = self.name.clone();
        let ctx = ctx.clone();
        async move {
            let args: AcpChatArguments = serde_json::from_value(arguments).map_err(|_| {
                AgentError::tool(
                    &tool_name,
                    "expected {message?, session_id?, title?, working_directory?, task_id?, action?, wait_ms?, startup_args?}",
                )
            })?;
            if let Some(task_id) = args
                .task_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                let action = args.action.as_deref().unwrap_or("poll");
                if action != "poll" {
                    return Err(AgentError::tool(&tool_name, "unsupported ACP task action"));
                }
                let channel = current_bound_channel(&tool_name, &ctx)?;
                let status = backend.poll_channel_task(task_id, Some(&channel)).await;
                let preview = serde_json::to_string_pretty(&status)
                    .map_err(|err| AgentError::tool(&tool_name, err.to_string()))?;
                return Ok(ToolResult::Output(status_stream(status, preview)));
            }

            let message = args
                .message
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| AgentError::tool(&tool_name, "missing message or task_id"))?;
            let current_channel = current_bound_channel(&tool_name, &ctx)?;
            let prepared = backend
                .prepare_tool_turn(AcpToolRequest {
                    message,
                    session_id: args.session_id,
                    title: args.title,
                    current_channel: Some(current_channel),
                    startup_args: args.startup_args,
                    working_directory: args.working_directory,
                })
                .await
                .map_err(|err| AgentError::tool(&tool_name, err.to_string()))?;

            let sub_thread_id = ThreadId(prepared.sub_session_id.clone());
            let sub_run_id = RunId(Uuid::new_v4().to_string());
            let title = prepared.title.clone();
            let _wait_ms = args.wait_ms.unwrap_or(DEFAULT_ACP_WAIT_MS);

            Ok(ToolResult::Output(
                stream! {
                    yield ToolOutput::SubSession(SubSessionEvent::new(
                        "",
                        sub_thread_id.clone(),
                        sub_run_id.clone(),
                        "acp",
                        title.clone(),
                        1,
                        ProtocolEvent::RunStart {
                            thread_id: sub_thread_id.to_string(),
                            run_id: sub_run_id.to_string(),
                            metadata: Some(serde_json::json!({"input": prepared.message})),
                        },
                    ));
                    yield ToolOutput::SubSession(SubSessionEvent::new(
                        "",
                        sub_thread_id.clone(),
                        sub_run_id.clone(),
                        "acp",
                        title.clone(),
                        1,
                        ProtocolEvent::ThinkingStart,
                    ));
                    let mut spawned = backend
                        .spawn_prepared_tool_turn_with_events(prepared.clone())
                        .await;
                    let decision_tx = spawned.decisions.clone();
                    let mut saw_output = false;
                    let mut accumulated_output = String::new();
                    while let Some(event) = spawned.events.recv().await {
                        match event {
                            AcpToolTaskEvent::Delta(content) => {
                                saw_output = true;
                                accumulated_output.push_str(&content);
                                yield acp_task_event_output(
                                    AcpToolTaskEvent::Delta(content),
                                    &sub_thread_id,
                                    &sub_run_id,
                                    title.clone(),
                                );
                            }
                            AcpToolTaskEvent::ApprovalRequested(request) => {
                                let mut approval = begin_acp_approval_request(
                                    request,
                                    &approval_manager,
                                    reviewer.as_deref(),
                                    review_metadata.as_ref(),
                                    decision_tx.clone(),
                                    &ctx,
                                    &sub_thread_id,
                                    &sub_run_id,
                                    title.clone(),
                                ).await;
                                for output in std::mem::take(&mut approval.initial_outputs) {
                                    yield output;
                                }
                                // Yield the pending marker before awaiting the
                                // decision so channel UIs can render it and
                                // submit the response that releases this wait.
                                let Some(outputs) = finish_acp_approval_request(
                                    approval,
                                    &approval_manager,
                                    decision_tx.clone(),
                                    &ctx.runtime().cancellation(),
                                    &sub_thread_id,
                                    &sub_run_id,
                                    title.clone(),
                                ).await else {
                                    backend.abort_tool_task(&spawned.task_id).await;
                                    return;
                                };
                                for output in outputs {
                                    yield output;
                                }
                            }
                            AcpToolTaskEvent::ApprovalUpdated(request) => {
                                let request = normalize_acp_approval_request(request, &ctx);
                                yield crate::tool_approval_updated_marker(
                                    &sub_thread_id,
                                    &sub_run_id,
                                    &request,
                                );
                            }
                            AcpToolTaskEvent::ApprovalResolved { request, decision } => {
                                let request = normalize_acp_approval_request(request, &ctx);
                                yield crate::tool_approval_resolved_marker(
                                    &sub_thread_id,
                                    &sub_run_id,
                                    &request,
                                    decision,
                                );
                                if decision == ToolApprovalDecision::Deny {
                                    yield ToolOutput::text(crate::approval::USER_TOOL_DENIAL);
                                }
                            }
                            event => {
                                yield acp_task_event_output(
                                    event,
                                    &sub_thread_id,
                                    &sub_run_id,
                                    title.clone(),
                                );
                            }
                        }
                    }
                    let status = wait_for_finished_status(&backend, &spawned.task_id).await;
                    let preview = serde_json::to_string_pretty(&status)
                        .unwrap_or_else(|_| serde_json::to_string(&status).unwrap_or_else(|_| status.status.clone()));
                    for output in status_sub_session_outputs(
                        status.clone(),
                        &sub_thread_id,
                        &sub_run_id,
                        title.clone(),
                        !saw_output,
                        if accumulated_output.trim().is_empty() {
                            None
                        } else {
                            Some(accumulated_output.clone())
                        },
                    ) {
                        yield output;
                    }
                    yield ToolOutput::text(preview);
                }
                .boxed_local(),
            ))
        }
    }
}

fn status_stream(status: AcpToolTaskStatus, preview: String) -> LocalBoxStream<'static, ToolOutput> {
    stream! {
        let sub_thread_id = ThreadId(status.sub_session_id.clone());
        let sub_run_id = RunId(Uuid::new_v4().to_string());
        let title = Some("ACP".to_string());
        for output in status_sub_session_outputs(status.clone(), &sub_thread_id, &sub_run_id, title, true, None) {
            yield output;
        }
        yield ToolOutput::text(preview);
    }
    .boxed_local()
}

async fn wait_for_finished_status(backend: &Arc<AcpBackend>, task_id: &str) -> AcpToolTaskStatus {
    loop {
        let status = backend.poll_tool_task(task_id).await;
        if status.status != "running" {
            return status;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

fn status_sub_session_outputs(
    status: AcpToolTaskStatus,
    sub_thread_id: &ThreadId,
    sub_run_id: &RunId,
    title: Option<String>,
    include_response_delta: bool,
    final_output_override: Option<String>,
) -> Vec<ToolOutput> {
    let mut outputs = Vec::new();
    if let Some(response) = status.response.clone() {
        if include_response_delta {
            outputs.push(ToolOutput::SubSession(SubSessionEvent::new(
                "",
                sub_thread_id.clone(),
                sub_run_id.clone(),
                "acp",
                title.clone(),
                1,
                ProtocolEvent::Delta {
                    content: response.reply.clone(),
                    role: None,
                },
            )));
        }
        outputs.push(ToolOutput::SubSession(SubSessionEvent::new(
            "",
            sub_thread_id.clone(),
            sub_run_id.clone(),
            "acp",
            title,
            1,
            sub_session_done_event(Some(
                final_output_override.unwrap_or(response.final_summary.clone()),
            )),
        )));
    } else if let Some(error) = status.error.clone() {
        outputs.push(ToolOutput::SubSession(SubSessionEvent::new(
            "",
            sub_thread_id.clone(),
            sub_run_id.clone(),
            "acp",
            title,
            1,
            ProtocolEvent::Error {
                message: error,
                code: None,
            },
        )));
    } else if status.status == "running" {
        outputs.push(ToolOutput::SubSession(SubSessionEvent::new(
            "",
            sub_thread_id.clone(),
            sub_run_id.clone(),
            "acp",
            title,
            1,
            ProtocolEvent::ThinkingEnd {
                content: status
                    .poll_hint
                    .clone()
                    .unwrap_or_else(|| "ACP task is still running.".to_string()),
            },
        )));
    }
    outputs
}

fn acp_task_event_output(
    event: AcpToolTaskEvent,
    sub_thread_id: &ThreadId,
    sub_run_id: &RunId,
    title: Option<String>,
) -> ToolOutput {
    let event = match event {
        AcpToolTaskEvent::Delta(content) => ProtocolEvent::Delta {
            content,
            role: None,
        },
        AcpToolTaskEvent::ToolCallArguments { id, arguments } => ProtocolEvent::ToolCallDelta {
            id,
            arguments_delta: arguments,
        },
        AcpToolTaskEvent::Thinking(content) => ProtocolEvent::ThinkingEnd { content },
        AcpToolTaskEvent::ToolCallStart { id, name } => ProtocolEvent::ToolCallStart { id, name },
        AcpToolTaskEvent::ToolDelta { id, name, delta } => {
            ProtocolEvent::ToolDelta { id, name, delta }
        }
        AcpToolTaskEvent::ToolResult { id, name, result } => {
            ProtocolEvent::ToolResult { id, name, result }
        }
        AcpToolTaskEvent::ApprovalRequested(request)
        | AcpToolTaskEvent::ApprovalUpdated(request)
        | AcpToolTaskEvent::ApprovalResolved { request, .. } => ProtocolEvent::Error {
            message: format!(
                "ACP approval event was not handled before rendering: {}",
                request.id
            ),
            code: None,
        },
    };
    ToolOutput::SubSession(SubSessionEvent::new(
        "",
        sub_thread_id.clone(),
        sub_run_id.clone(),
        "acp",
        title,
        1,
        event,
    ))
}

struct PendingAcpApproval {
    initial_outputs: Vec<ToolOutput>,
    current_request: ToolApprovalRequest,
    wait: Option<ApprovalWait>,
}

#[allow(clippy::too_many_arguments)]
async fn begin_acp_approval_request(
    request: ToolApprovalRequest,
    approval_manager: &Arc<ToolApprovalManager>,
    reviewer: Option<&ModelApprovalReviewer>,
    metadata: Option<&serde_json::Value>,
    decision_tx: Option<tokio::sync::mpsc::UnboundedSender<AcpApprovalDecision>>,
    ctx: &ToolContext,
    sub_thread_id: &ThreadId,
    sub_run_id: &RunId,
    title: Option<String>,
) -> PendingAcpApproval {
    let mut request = normalize_acp_approval_request(request, ctx);
    let mut outputs = Vec::new();

    if decision_tx.is_none() {
        outputs.push(acp_sub_session_error(
            sub_thread_id,
            sub_run_id,
            title,
            "ACP approval requested, but this ACP backend does not expose a decision channel.",
        ));
        return PendingAcpApproval {
            initial_outputs: outputs,
            current_request: request,
            wait: None,
        };
    }

    if request.tool_name == "acp_bash" {
        let args = request.verified_args().unwrap_or_default();
        approval_manager
            .review_shell(&mut request, &args, metadata, reviewer)
            .await;
    }
    if request.tool_name != "acp_bash" {
        // A title alone cannot establish the operation or its scope.
        request.review = Some(crate::approval::review_failure("ACP 未提供可核实的完整操作参数。"));
    }
    let (wait, events) = approval_manager.start_reviewed_request(request.clone()).await;
    let mut current_request = request;
    for event in events {
        match event {
            ApprovalEvent::Requested(request) => {
                current_request = request.clone();
                outputs.push(crate::tool_approval_requested_marker(
                    sub_thread_id,
                    sub_run_id,
                    &request,
                ));
            }
            ApprovalEvent::Updated(request) => {
                current_request = request.clone();
                outputs.push(crate::tool_approval_updated_marker(
                    sub_thread_id,
                    sub_run_id,
                    &request,
                ));
            }
            ApprovalEvent::Resolved { request, decision } => {
                current_request = request.clone();
                outputs.push(crate::tool_approval_resolved_marker(
                    sub_thread_id,
                    sub_run_id,
                    &request,
                    decision,
                ));
            }
        }
    }

    PendingAcpApproval {
        initial_outputs: outputs,
        current_request,
        wait: Some(wait),
    }
}

async fn finish_acp_approval_request(
    approval: PendingAcpApproval,
    approval_manager: &Arc<ToolApprovalManager>,
    decision_tx: Option<tokio::sync::mpsc::UnboundedSender<AcpApprovalDecision>>,
    cancel: &CancellationToken,
    sub_thread_id: &ThreadId,
    sub_run_id: &RunId,
    title: Option<String>,
) -> Option<Vec<ToolOutput>> {
    let PendingAcpApproval {
        mut current_request,
        wait,
        ..
    } = approval;
    let wait = wait?;
    let mut outputs = Vec::new();

    let automatic = matches!(wait, ApprovalWait::Immediate(_));
    let decision = match wait {
        ApprovalWait::Immediate(ApprovalResolution::Approved) => {
            ToolApprovalDecision::AllowOnce
        }
        ApprovalWait::Immediate(ApprovalResolution::Denied | ApprovalResolution::ApprovedHidden) => ToolApprovalDecision::Deny,
        ApprovalWait::Pending(rx) => approval_manager
            .wait_for_decision(&current_request.id, rx, Some(cancel))
            .await?,
    };

    if automatic {
        if decision == ToolApprovalDecision::Deny {
            if let Some(review) = &current_request.review {
                outputs.push(ToolOutput::text(review.refusal()));
            }
        }
    } else {
        let (_, event) = approval_manager.finish_request(&current_request, decision).await;
        if let ApprovalEvent::Resolved { request, decision } = event {
            current_request = request.clone();
            outputs.push(crate::tool_approval_resolved_marker(
                sub_thread_id, sub_run_id, &request, decision,
            ));
            if decision == ToolApprovalDecision::Deny {
                outputs.push(ToolOutput::text(crate::approval::USER_TOOL_DENIAL));
            }
        }
    }

    if let Some(tx) = decision_tx {
        if tx
            .send(AcpApprovalDecision {
                approval_id: current_request.id.clone(),
                decision,
            })
            .is_err()
        {
            outputs.push(acp_sub_session_error(
                sub_thread_id,
                sub_run_id,
                title,
                "ACP approval decision could not be delivered; the ACP session is no longer accepting decisions.",
            ));
        }
    }
    Some(outputs)
}

fn normalize_acp_approval_request(
    mut request: ToolApprovalRequest,
    ctx: &ToolContext,
) -> ToolApprovalRequest {
    request.session_id = crate::agent::outer_thread_id_from_metadata(&ctx.thread_id().0, ctx.metadata().as_ref());
    if request.run_id.trim().is_empty() {
        request.run_id = ctx.run_id().0;
    }
    if request.platform.as_deref().is_none_or(str::is_empty) {
        let metadata = ctx.metadata();
        request.platform = metadata
            .as_ref()
            .and_then(|value| value.get("platform"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| Some("cli".to_string()));
    }
    request
}

fn acp_sub_session_error(
    sub_thread_id: &ThreadId,
    sub_run_id: &RunId,
    title: Option<String>,
    message: impl Into<String>,
) -> ToolOutput {
    ToolOutput::SubSession(SubSessionEvent::new(
        "",
        sub_thread_id.clone(),
        sub_run_id.clone(),
        "acp",
        title,
        1,
        ProtocolEvent::Error {
            message: message.into(),
            code: None,
        },
    ))
}

fn current_bound_channel(
    tool_name: &str,
    ctx: &ToolContext,
) -> Result<AcpBoundChannel, AgentError> {
    let metadata = ctx.metadata();
    let platform = metadata
        .as_ref()
        .and_then(|value| value.get("platform"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("cli");
    let thread_id = crate::agent::outer_thread_id_from_metadata(&ctx.thread_id().0, metadata.as_ref());
    let channel_id = thread_id.trim();
    if channel_id.is_empty() {
        return Err(AgentError::tool(
            tool_name,
            "missing thread/channel id in tool context",
        ));
    }
    Ok(AcpBoundChannel {
        platform: platform.to_string(),
        channel_id: channel_id.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        begin_acp_approval_request, current_bound_channel, finish_acp_approval_request,
        status_sub_session_outputs, AcpChatTool,
    };
    use crate::acp::backend::{AcpBackend, AcpToolResponse, AcpToolTaskStatus};
    use crate::approval::{
        ApprovalWait, ToolApprovalDecision, ToolApprovalManager, ToolApprovalRequest, ToolRiskLevel,
    };
    use bot_runtime_core::{ChatCtxState, ToolContext};
    use remi_agentloop::prelude::{CancellationToken, ProtocolEvent, ThreadId, Tool, ToolOutput};
    use remi_agentloop::types::RunId;
    use std::sync::Arc;

    fn tool_context(metadata: Option<serde_json::Value>) -> ToolContext {
        ToolContext::with_ids(
            serde_json::from_value(serde_json::json!("thread-1")).unwrap(),
            serde_json::from_value(serde_json::json!("run-1")).unwrap(),
            ChatCtxState {
                metadata,
                ..ChatCtxState::default()
            },
        )
    }

    #[test]
    fn bound_channel_uses_metadata_platform() {
        let channel = current_bound_channel(
            "codex",
            &tool_context(Some(serde_json::json!({
                "platform": "feishu"
            }))),
        )
        .unwrap();

        assert_eq!(channel.platform, "feishu");
        assert_eq!(channel.channel_id, "thread-1");
    }

    #[test]
    fn polling_keeps_the_conversation_id_across_agent_turns() {
        let ctx = tool_context(Some(serde_json::json!({"thread_id":"conversation"})));
        assert_eq!(
            current_bound_channel("codex", &ctx).unwrap().channel_id,
            "conversation"
        );
    }

    #[test]
    fn bound_channel_defaults_to_cli_without_metadata_platform() {
        let channel = current_bound_channel("codex", &tool_context(None)).unwrap();

        assert_eq!(channel.platform, "cli");
        assert_eq!(channel.channel_id, "thread-1");
    }

    #[test]
    fn codex_tool_exposes_session_id_contract() {
        let tempdir = tempfile::tempdir().unwrap();
        let tool = AcpChatTool::codex(
            Arc::new(AcpBackend::new(tempdir.path().to_path_buf(), None)),
            ToolApprovalManager::new(),
        );
        let schema = tool.parameters_schema();

        assert_eq!(tool.name(), "codex");
        assert!(tool.description().contains("session_id"));
        assert!(schema["properties"].get("session_id").is_some());
        assert!(tool.description().contains("working_directory"));
        assert_eq!(schema["properties"]["working_directory"]["type"], "string");
        let parsed: super::AcpChatArguments = serde_json::from_value(serde_json::json!({
            "message": "inspect repository",
            "working_directory": "/tmp/project"
        }))
        .unwrap();
        assert_eq!(
            parsed.working_directory.as_deref(),
            Some(std::path::Path::new("/tmp/project"))
        );
    }

    #[tokio::test]
    async fn acp_sub_session_start_carries_the_actual_message() {
        use crate::im_tools::{
            AcpBindingDeleteRequest, AcpBindingUpsertRequest, DownloadedImFile, ImDownloadRequest,
            ImFileBridge, ImUploadRequest, UploadedImFile,
        };
        use futures::StreamExt;
        use remi_agentloop::prelude::ToolResult;
        type BridgeFuture<'a, T> =
            std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<T>> + Send + 'a>>;
        struct BindingBridge;
        impl ImFileBridge for BindingBridge {
            fn download<'a>(&'a self, _: ImDownloadRequest) -> BridgeFuture<'a, DownloadedImFile> {
                Box::pin(async { anyhow::bail!("unused file download") })
            }
            fn upload<'a>(&'a self, _: ImUploadRequest) -> BridgeFuture<'a, UploadedImFile> {
                Box::pin(async { anyhow::bail!("unused file upload") })
            }
            fn acp_binding_upsert<'a>(
                &'a self,
                _: AcpBindingUpsertRequest,
            ) -> BridgeFuture<'a, ()> {
                Box::pin(async { Ok(()) })
            }
            fn acp_binding_delete<'a>(
                &'a self,
                _: AcpBindingDeleteRequest,
            ) -> BridgeFuture<'a, ()> {
                Box::pin(async { Ok(()) })
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let tool = AcpChatTool::codex(
            Arc::new(AcpBackend::new(
                directory.path().to_path_buf(),
                Some(Arc::new(BindingBridge)),
            )),
            ToolApprovalManager::new(),
        );
        let result = tool
            .execute(
                serde_json::json!({"message":"Actual ACP request", "title":"Display title"}),
                None,
                tool_context(None),
            )
            .await
            .unwrap();
        let ToolResult::Output(stream) = result else {
            panic!("expected streaming output");
        };
        let mut stream = Box::pin(stream);
        let Some(ToolOutput::SubSession(event)) = stream.next().await else {
            panic!("expected sub-session start");
        };
        let ProtocolEvent::RunStart {
            metadata: Some(metadata),
            ..
        } = event.event.as_ref()
        else {
            panic!("missing input metadata");
        };
        assert_eq!(metadata["input"], "Actual ACP request");
        assert_eq!(event.title.as_deref(), Some("Display title"));
    }

    #[tokio::test]
    async fn approval_marker_is_ready_before_waiting_for_decision() {
        for decision in [ToolApprovalDecision::AllowOnce, ToolApprovalDecision::Deny] {
            check_approval_delivery(decision).await;
        }
    }

    async fn check_approval_delivery(decision: ToolApprovalDecision) {
        let manager = ToolApprovalManager::new();
        let (decision_tx, mut decision_rx) = tokio::sync::mpsc::unbounded_channel();
        let sub_thread_id = ThreadId("sub-1".into());
        let sub_run_id = RunId("run-1".into());
        let request = ToolApprovalRequest {
            id: "approval-1".into(),
            session_id: "external-session".into(),
            run_id: String::new(),
            tool_call_id: "call-1".into(),
            tool_name: "codex_acp".into(),
            risk: ToolRiskLevel::Risky,
            args_summary: "write a file".into(),
            command_key: None,
            model_review_reason: None,
            platform: Some("desktop".into()),
            app_id: None,
            review: None,
        };

        manager.set_session_policy("strict", crate::approval::ApprovalSessionPolicy::Strict).await;
        let mut approval = begin_acp_approval_request(
            request,
            &manager,
            None,
            None,
            Some(decision_tx.clone()),
            &tool_context(Some(serde_json::json!({"platform": "desktop","thread_id":"strict"}))),
            &sub_thread_id,
            &sub_run_id,
            Some("Codex ACP".into()),
        )
        .await;
        assert!(!approval.initial_outputs.is_empty());
        assert!(matches!(approval.wait, Some(ApprovalWait::Pending(_))));

        manager
            .decide("approval-1", decision)
            .await
            .unwrap();
        let initial = std::mem::take(&mut approval.initial_outputs);
        assert!(!initial.is_empty());
        let resolved = finish_acp_approval_request(
            approval,
            &manager,
            Some(decision_tx),
            &CancellationToken::new(),
            &sub_thread_id,
            &sub_run_id,
            Some("Codex ACP".into()),
        )
        .await
        .unwrap();
        assert_eq!(resolved.len(), if decision == ToolApprovalDecision::Deny { 2 } else { 1 });
        let delivered = decision_rx.recv().await.unwrap();
        assert_eq!(delivered.approval_id, "approval-1");
        assert_eq!(delivered.decision, decision);
    }

    #[test]
    fn status_outputs_use_accumulated_stream_as_final_output() {
        let outputs = status_sub_session_outputs(
            AcpToolTaskStatus {
                status: "completed".to_string(),
                task_id: "task-1".to_string(),
                session_id: "session-1".to_string(),
                sub_session_id: "sub-1".to_string(),
                poll_hint: None,
                response: Some(AcpToolResponse {
                    session_id: "session-1".to_string(),
                    reply: "fallback reply".to_string(),
                    final_summary: "fallback summary".to_string(),
                }),
                error: None,
            },
            &ThreadId("sub-1".to_string()),
            &RunId("run-1".to_string()),
            Some("Codex ACP".to_string()),
            false,
            Some("part one, part two".to_string()),
        );

        let final_output = outputs.into_iter().find_map(|output| {
            let ToolOutput::SubSession(event) = output else {
                return None;
            };
            match event.event.as_ref() {
                ProtocolEvent::Custom { event_type, extra } if event_type == "sub_session_done" => {
                    extra
                        .get("final_output")
                        .and_then(|value| value.as_str())
                        .map(ToOwned::to_owned)
                }
                _ => None,
            }
        });
        assert_eq!(final_output.as_deref(), Some("part one, part two"));
    }
}
