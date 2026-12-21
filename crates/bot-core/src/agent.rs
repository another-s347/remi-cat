//! Core drive loop for `CatBot`.
//!
//! `run()` wraps any `AgentLoop` (or composable inner agent), registers
//! skill and todo tools locally, drives the inner agent, handles
//! `NeedToolExecution` by executing local tools and resuming, and finally
//! emits `CatEvent::History` + `CatEvent::Done` when the run finishes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use async_stream::stream;
use futures::{
    future::{FutureExt, LocalBoxFuture},
    stream::FuturesUnordered,
    Stream, StreamExt,
};
use tracing::debug;

use bot_runtime_core::ToolContext;
use bot_runtime_core::{
    build_tool_definition_ctx, chat_ctx_from_input, inject_extra_tools,
    tool_ctx_from_state_with_cancel, CoreAgentLoop, CoreCancelKind, CoreDriveConfig,
    CoreDriveEvent, CoreSteerBatch, CoreSteerBehavior, CoreStreamOptions, CoreUsageStats,
};
use remi_agentloop::prelude::{
    AgentError, AgentState, CancellationToken, Content, ContentPart, ContextOperation, LoopInput,
    Message, ParsedToolCall, ToolCallOutcome, ToolDefinition, ToolDefinitionContext, ToolOutput,
    ToolResult,
};
use remi_agentloop::tool::registry::{DefaultToolRegistry, ToolRegistry};
use remi_agentloop::tool::BoxedToolResult;
use remi_agentloop::types::{AgentEvent, ResumePayload};
use tokio::sync::{mpsc, oneshot};

use crate::approval::{
    approval_args, classify_tool_risk_assessment, command_key,
    ApprovalEvent, ApprovalResolution, ApprovalWait, ModelApprovalReviewer, ToolApprovalDecision,
    ToolApprovalManager, ToolApprovalRequest, ToolRiskAssessment, ToolRiskLevel, ToolRiskReview,
};
use crate::events::CatEvent;
use crate::hooks::{
    remi_tool_input_from_hook_update, HookContext, HookEventName, HookManager,
    HookPermissionDecision, ToolHookContext,
};
use crate::im_tools::{register_im_tools, ImFileBridge};
use crate::skill;
use crate::todo;
use crate::user_question::UserQuestionManager;

const SUPERVISOR_MAX_TOOL_ROUNDS: usize = 8;
const INTERRUPTED_TOOL_RESULT_ERROR: &str = "tool execution was interrupted before completion";

fn has_malformed_tool_calls(calls: &[ParsedToolCall]) -> bool {
    calls
        .iter()
        .any(|call| call.id.trim().is_empty() || call.name.trim().is_empty())
}

#[derive(Debug, Clone, Copy)]
enum UnavailableToolReason {
    NotFound,
    NotAllowed,
}

impl UnavailableToolReason {
    fn error_message(self, tool_name: &str) -> String {
        match self {
            Self::NotFound => format!("error: tool not found: {tool_name}"),
            Self::NotAllowed => {
                format!("error: tool is not allowed for current agent: {tool_name}")
            }
        }
    }

    fn tool_kind(self) -> &'static str {
        match self {
            Self::NotFound => "missing",
            Self::NotAllowed => "not_allowed",
        }
    }
}

fn stats_event(stats: CoreUsageStats) -> CatEvent {
    CatEvent::Stats {
        prompt_tokens: stats.prompt_tokens,
        completion_tokens: stats.completion_tokens,
        max_prompt_tokens: stats.max_prompt_tokens,
        elapsed_ms: stats.elapsed_ms,
    }
}

fn log_tool_call_started(kind: &str, thread_id: &str, run_id: &str, tc: &ParsedToolCall) {
    tracing::info!(
        thread_id,
        run_id,
        tool_kind = kind,
        tool_call_id = %tc.id,
        tool_name = %tc.name,
        args_len = tc.arguments.to_string().len(),
        "tool_call.start"
    );
}

fn log_tool_call_finished(
    kind: &str,
    thread_id: &str,
    run_id: &str,
    tc: &ParsedToolCall,
    collected: &CollectedToolResult,
    success: bool,
    elapsed_ms: u64,
) {
    if success {
        tracing::info!(
            thread_id,
            run_id,
            tool_kind = kind,
            tool_call_id = %tc.id,
            tool_name = %tc.name,
            success,
            elapsed_ms,
            preview_len = collected.preview.len(),
            multimodal = collected.content.is_multimodal(),
            side_events = collected.side_events.len(),
            "tool_call.completed"
        );
    } else {
        tracing::warn!(
            thread_id,
            run_id,
            tool_kind = kind,
            tool_call_id = %tc.id,
            tool_name = %tc.name,
            success,
            elapsed_ms,
            preview_len = collected.preview.len(),
            multimodal = collected.content.is_multimodal(),
            side_events = collected.side_events.len(),
            "tool_call.failed"
        );
    }
}

fn is_denied_approval_event(event: &CatEvent) -> bool {
    matches!(
        event,
        CatEvent::ToolApprovalResolved {
            decision: ToolApprovalDecision::Deny,
            ..
        }
    )
}

/// Track interrupts per tool, before forwarding them to the UI. A batch may
/// contain multiple approvals/questions; resolving one must not resume the
/// timeout while another is still waiting for the user.
fn track_pending_interaction(event: &CatEvent, pending: &mut HashSet<(bool, String)>) {
    let (key, waiting) = match event {
        CatEvent::ToolApprovalRequested(request) | CatEvent::ToolApprovalUpdated(request) => {
            ((false, request.id.clone()), true)
        }
        CatEvent::ToolApprovalResolved { request, .. } => ((false, request.id.clone()), false),
        CatEvent::UserQuestionRequested(request) | CatEvent::UserQuestionUpdated(request) => {
            ((true, request.id.clone()), true)
        }
        CatEvent::UserQuestionResolved { request, .. } => ((true, request.id.clone()), false),
        _ => return,
    };
    if waiting {
        pending.insert(key);
    } else {
        pending.remove(&key);
    }
}

// ── CatAgent ─────────────────────────────────────────────────────────────────

/// Drives an inner agent loop, handling skill and todo tools locally.
pub struct CatAgent<I> {
    /// The inner agent (AgentLoop or composed layers).
    pub inner: I,
    /// Locally-handled tools shared across model/runtime variants.
    pub local_tools: Arc<DefaultToolRegistry>,
    /// Model-bound local tools, such as delegate agents with baked-in model options.
    pub model_tools: Option<DefaultToolRegistry>,
    /// Workspace root — oversized tool outputs are spilled here.
    pub data_dir: PathBuf,
    /// Workspace root used by workspace file tools.
    pub workspace_root: PathBuf,
    /// User/container-facing workspace root label.
    pub workspace_root_label: String,
    /// Whether local file tools may accept host absolute paths.
    pub allow_host_absolute_paths: bool,
    /// Tool-output byte threshold above which output is spilled to a temp file.
    /// Configured from the model profile; can be overridden per-builder.
    pub overflow_bytes: usize,
    /// Hard request ceiling enforced between agent tool rounds. Present for
    /// agent-managed context compaction sessions.
    pub context_absolute_budget_tokens: Option<u32>,
    /// Optional daemon-mediated IM bridge used for per-platform upload/download tools.
    pub im_bridge: Option<Arc<dyn ImFileBridge>>,
    /// Optional explicit tool allowlist from the active agent profile.
    pub tool_allowlist: Option<Vec<String>>,
    /// Shared in-memory approval manager for risky tool calls.
    pub approval_manager: Arc<ToolApprovalManager>,
    /// Optional model-backed reviewer for tool calls not covered by hard-coded rules.
    pub approval_reviewer: Option<Arc<ModelApprovalReviewer>>,
    /// Shared in-memory user-question manager for interactive clarification.
    pub user_question_manager: Arc<UserQuestionManager>,
    /// Codex-compatible hook runner.
    pub hook_manager: Arc<HookManager>,
    /// Background tool task registry.
    pub tool_tasks: Arc<crate::tool_tasks::ToolTaskManager>,
}

impl<I> CatAgent<I>
where
    I: remi_agentloop::prelude::Agent<
        Request = LoopInput,
        Response = AgentEvent,
        Error = AgentError,
    >,
{
    fn execution_workspace(&self, metadata: Option<&serde_json::Value>) -> (PathBuf, String) {
        if self.allow_host_absolute_paths {
            if let Some(path) = crate::sandbox::execution_metadata(metadata)
                .and_then(|scope| scope["workspace"].as_str())
            {
                return (PathBuf::from(path), path.to_owned());
            }
        }
        (self.workspace_root.clone(), self.workspace_root_label.clone())
    }

    /// Materialize the exact runtime tool definitions that will be injected
    /// for this input. Budget preflight and dispatch must share this path.
    pub(crate) fn tool_definitions_for_input(
        &self,
        input: &LoopInput,
        tool_allowlist_override: Option<&[String]>,
    ) -> Vec<ToolDefinition> {
        let tool_def_ctx = build_tool_definition_ctx(input);
        let (workspace_root, workspace_root_label) = self.execution_workspace(tool_def_ctx.metadata.as_ref());
        let dynamic_tools = build_dynamic_tools(
            tool_def_ctx.metadata.clone(),
            workspace_root,
            workspace_root_label,
            self.allow_host_absolute_paths,
            self.im_bridge.clone(),
        );
        let tool_allowlist = tool_allowlist_override.or(self.tool_allowlist.as_deref());
        merge_runtime_tool_definitions(
            &self.local_tools,
            self.model_tools.as_ref(),
            &dynamic_tools,
            &tool_def_ctx,
            &[],
            tool_allowlist,
        )
    }

    /// Drive the agent from a pre-built `LoopInput`.
    ///
    /// Called by `CatBot::stream()` in lib.rs after injecting memory context.
    pub fn stream_with_input<'a>(&'a self, input: LoopInput) -> impl Stream<Item = CatEvent> + 'a {
        self.stream_with_input_and_tool_allowlist_and_options(
            input,
            None,
            CoreStreamOptions::default(),
        )
    }

    pub fn stream_with_input_and_tool_allowlist<'a>(
        &'a self,
        input: LoopInput,
        tool_allowlist_override: Option<Vec<String>>,
    ) -> impl Stream<Item = CatEvent> + 'a {
        self.stream_with_input_and_tool_allowlist_and_options(
            input,
            tool_allowlist_override,
            CoreStreamOptions::default(),
        )
    }

    pub fn stream_with_input_and_options<'a>(
        &'a self,
        input: LoopInput,
        options: CoreStreamOptions,
    ) -> impl Stream<Item = CatEvent> + 'a {
        self.stream_with_input_and_tool_allowlist_and_options(input, None, options)
    }

    pub fn stream_with_input_and_tool_allowlist_and_options<'a>(
        &'a self,
        input: LoopInput,
        tool_allowlist_override: Option<Vec<String>>,
        options: CoreStreamOptions,
    ) -> impl Stream<Item = CatEvent> + 'a {
        let data_dir = self.data_dir.clone();
        let allow_host_absolute_paths = self.allow_host_absolute_paths;
        let overflow_bytes = self.overflow_bytes;
        let tool_allowlist = tool_allowlist_override.or_else(|| self.tool_allowlist.clone());
        let hook_manager = Arc::clone(&self.hook_manager);
        let approval_reviewer = self.approval_reviewer.clone();
        let tool_def_ctx = build_tool_definition_ctx(&input);
        let (workspace_root, workspace_root_label) = self.execution_workspace(tool_def_ctx.metadata.as_ref());
        let supervisor_run =
            crate::metadata_flag_enabled(tool_def_ctx.metadata.as_ref(), "supervisor_run");
        let log_thread_id = tool_def_ctx
            .thread_id
            .as_ref()
            .map(|value| value.0.clone())
            .unwrap_or_default();
        let log_run_id = tool_def_ctx
            .run_id
            .as_ref()
            .map(|value| value.0.clone())
            .unwrap_or_default();
        let dynamic_tools = build_dynamic_tools(
            tool_def_ctx.metadata.clone(),
            workspace_root.clone(),
            workspace_root_label,
            allow_host_absolute_paths,
            self.im_bridge.clone(),
        );
        let dynamic_tool_count = dynamic_tools.definitions_with_context(&tool_def_ctx).len();
        let extra_defs = merge_runtime_tool_definitions(
            &self.local_tools,
            self.model_tools.as_ref(),
            &dynamic_tools,
            &tool_def_ctx,
            &[],
            tool_allowlist.as_deref(),
        );
        let tool_names = extra_defs
            .iter()
            .map(|definition| definition.function.name.clone())
            .collect::<Vec<_>>();

        stream! {
            let run_start = Instant::now();
            let cancel_signal = options.cancel.clone();
            tracing::info!(
                thread_id = %log_thread_id,
                run_id = %log_run_id,
                supervisor_run,
                dynamic_tools = dynamic_tool_count,
                tool_count = tool_names.len(),
                tools = ?tool_names,
                allowlist = ?tool_allowlist,
                "agent_run.start"
            );
            let mut agent_loop = CoreAgentLoop::new(CoreDriveConfig {
                cancel: cancel_signal.clone(),
                max_tool_rounds: supervisor_run.then_some(SUPERVISOR_MAX_TOOL_ROUNDS),
            });

            let mut current = input;
            let mut last_messages: Vec<Message> = vec![];
            let mut last_user_state: serde_json::Value = serde_json::Value::Null;

            loop {
                let run_input = inject_extra_tools(current, extra_defs.clone());
                crate::local_trace::record_tool_definitions_for_input(&run_input);
                if let Some(absolute_budget) = self.context_absolute_budget_tokens {
                    if matches!(run_input, LoopInput::Resume { .. }) {
                        let model = match &run_input {
                            LoopInput::Resume { state, .. } => state.config.model.as_str(),
                            LoopInput::Start { .. } => "",
                        };
                        let estimated = crate::runtime::model_input_snapshot_from_loop_input(
                            &run_input,
                            &extra_defs,
                            &log_thread_id,
                            Some(&log_run_id),
                            "",
                            model,
                        )
                        .map(|snapshot| snapshot.totals.estimated_tokens)
                        .unwrap_or(0);
                        if estimated >= absolute_budget {
                            yield CatEvent::Error(AgentError::other(format!(
                                "model request became too large after tool execution: estimated {estimated} tokens, safe limit {absolute_budget} tokens; run `/compact` to perform manual hard compression"
                            )));
                            return;
                        }
                    }
                }
                let handoff_fallback = handoff_history_from_input(&run_input);
                let run_ctx = chat_ctx_from_input(&run_input, cancel_signal.clone());
                let inner_stream = match self.inner.chat(run_ctx, run_input).await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!(
                            thread_id = %log_thread_id,
                            run_id = %log_run_id,
                            supervisor_run,
                            elapsed_ms = run_start.elapsed().as_millis() as u64,
                            error = %e,
                            "agent_run.failed"
                        );
                        yield CatEvent::Error(e);
                        return;
                    }
                };
                let mut inner_stream = std::pin::pin!(agent_loop.drive(inner_stream));
                let mut next_input: Option<LoopInput> = None;
                let mut last_checkpoint_state: Option<remi_agentloop::prelude::AgentState> = None;

                loop {
                    let ev = if options.steer_behavior == CoreSteerBehavior::Handoff {
                        if let Some(steer) = options.steer.as_ref() {
                            tokio::select! {
                                ev = inner_stream.next() => ev,
                                _ = steer.notified() => {
                                    if let Some(batch) = steer.drain_batch() {
                                        yield CatEvent::SteerInjected(crate::SteerInjectedEvent::from_batch(&batch, log_thread_id.clone()));
                                        let (messages, user_state) = last_checkpoint_state
                                            .take()
                                            .map(|mut state| {
                                                complete_pending_tool_calls_in_state(&mut state);
                                                (state.messages, state.user_state)
                                            })
                                            .unwrap_or_else(|| handoff_fallback.clone());
                                        yield CatEvent::History(messages, user_state);
                                        yield CatEvent::Done;
                                        return;
                                    }
                                    continue;
                                }
                            }
                        } else {
                            inner_stream.next().await
                        }
                    } else {
                        inner_stream.next().await
                    };
                    let Some(ev) = ev else {
                        break;
                    };
                    match ev {
                        CoreDriveEvent::Text(t) => {
                            yield CatEvent::Text(t);
                            if let (Some(steer), Some(state)) =
                                (options.steer.as_ref(), last_checkpoint_state.clone())
                            {
                                if let Some(batch) = steer.drain_batch() {
                                    let notification = crate::SteerInjectedEvent::from_batch(&batch, state.thread_id.0.clone());
                                    if options.steer_behavior == CoreSteerBehavior::Handoff {
                                        yield CatEvent::SteerInjected(notification);
                                        let mut state = state;
                                        complete_pending_tool_calls_in_state(&mut state);
                                        yield CatEvent::History(state.messages, state.user_state);
                                        yield CatEvent::Done;
                                        return;
                                    }
                                    let injected = steer_start_input(state, batch);
                                    let (messages, user_state) = handoff_history_from_input(&injected);
                                    yield CatEvent::History(messages, user_state);
                                    yield CatEvent::SteerInjected(notification);
                                    next_input = Some(injected);
                                    break;
                                }
                            }
                        }
                        CoreDriveEvent::Thinking(content) => {
                            yield CatEvent::Thinking(content);
                        }
                        CoreDriveEvent::ThinkingDelta(delta) => {
                            yield CatEvent::Thinking(delta);
                        }
                        CoreDriveEvent::ToolCallStart { id, name } => {
                            yield CatEvent::ToolCallStart { id, name };
                        }
                        CoreDriveEvent::ToolCallArgumentsDelta { id, delta } => {
                            yield CatEvent::ToolCallArgumentsDelta { id, delta };
                        }
                        // Only a provider usage report advances the counters. Tool
                        // dispatch and termination carry the same cumulative snapshot.
                        CoreDriveEvent::Usage(stats) => {
                            yield stats_event(stats);
                        }
                        CoreDriveEvent::ToolDispatch(bot_runtime_core::CoreToolDispatch {
                            mut state,
                            tool_calls,
                            completed_results,
                            ..
                        }) => {
                            if has_malformed_tool_calls(&tool_calls) {
                                tracing::warn!(
                                    thread_id = %state.thread_id.0,
                                    run_id = %state.run_id.0,
                                    tool_count = tool_calls.len(),
                                    "model emitted a tool call without an id or function name"
                                );
                                yield CatEvent::Error(AgentError::other(
                                    "model emitted a malformed tool call; no tools were executed"
                                        .to_string(),
                                ));
                                return;
                            }
                            let mut local = Vec::new();
                            let mut dynamic = Vec::new();
                            let mut unavailable = Vec::new();
                            for tc in tool_calls.iter().cloned() {
                                let is_runtime_tool = runtime_tools_contains(
                                    &self.local_tools,
                                    self.model_tools.as_ref(),
                                    &tc.name,
                                );
                                let is_dynamic_tool = dynamic_tools.contains(&tc.name);
                                if !is_runtime_tool && !is_dynamic_tool {
                                    unavailable.push((tc, UnavailableToolReason::NotFound));
                                } else if !tool_allowed(tool_allowlist.as_deref(), &tc.name) {
                                    unavailable.push((tc, UnavailableToolReason::NotAllowed));
                                } else if is_runtime_tool {
                                    local.push(tc);
                                } else {
                                    dynamic.push(tc);
                                }
                            }

                            if !local.is_empty() {
                                let names: Vec<&str> = local.iter().map(|t| t.name.as_str()).collect();
                                debug!(tools = ?names, "agent: dispatching local tools");
                            }
                            if !dynamic.is_empty() {
                                let names: Vec<&str> = dynamic.iter().map(|t| t.name.as_str()).collect();
                                debug!(tools = ?names, "agent: dispatching dynamic tools");
                            }

                            let tool_ctx =
                                tool_ctx_from_state_with_cancel(&state, cancel_signal.clone());
                            crate::tools::set_fs_read_output_budget(&tool_ctx, overflow_bytes);
                            self.approval_manager.attach_skill_warnings(&tool_ctx, &state.messages);
                            let approval_metadata = self.approval_manager.approval_metadata(tool_ctx.metadata(), &state.messages);
                            let mut all_outcomes: Vec<ToolCallOutcome> = completed_results;
                            let mut context_operation: Option<ContextOperation> = None;

                            if !local.is_empty() {
                                let mut approved_local = Vec::new();
                                for original_tc in &local {
                                    let mut tc = original_tc.clone();
                                    let hook_context = hook_context_from_state(
                                        &state,
                                        &workspace_root,
                                    );
                                    let pre_hook = hook_manager
                                        .run_tool(
                                            HookEventName::PreToolUse,
                                            &hook_context,
                                            &tool_hook_context(&tc, None),
                                        )
                                        .await;
                                    if let Some(updated_input) = pre_hook.updated_input {
                                        tc.arguments = remi_tool_input_from_hook_update(
                                            &tc.name,
                                            &tc.arguments,
                                            updated_input,
                                        );
                                    }
                                    if pre_hook.blocked || pre_hook.permission_decision == Some(HookPermissionDecision::Deny) {
                                        let result = pre_hook
                                            .reason
                                            .unwrap_or_else(|| "error: tool execution blocked by hook".to_string());
                                        yield CatEvent::ToolCallResult {
                                            id: tc.id.clone(),
                                            background_task_id: None,
                                            name: tc.name.clone(),
                                            args: tc.arguments.clone(),
                                            result: result.clone(),
                                            success: false,
                                            elapsed_ms: 0,
                                        };
                                        all_outcomes.push(ToolCallOutcome::Error {
                                            tool_call_id: tc.id.clone(),
                                            tool_name: tc.name.clone(),
                                            error: result,
                                        });
                                        continue;
                                    }
                                    if let Some(mut approval_request) = prepare_approval_request_for_tool(
                                        &tc,
                                        &state.thread_id.0,
                                        &state.run_id.0,
                                        approval_metadata.as_ref(),
                                        &self.approval_manager,
                                        approval_reviewer.as_deref(),
                                    )
                                    .await {
                                        let (wait, approval_events) = self
                                            .approval_manager
                                            .start_reviewed_request(approval_request.clone())
                                            .await;
                                        let mut user_interrupted_by_approval_deny = false;
                                        let approval_resolution = match wait {
                                            ApprovalWait::Immediate(ApprovalResolution::Denied) => {
                                                let (event, outcome) = denied_tool_result(&approval_request);
                                                yield event;
                                                all_outcomes.push(outcome);
                                                continue;
                                            }
                                            ApprovalWait::Immediate(resolution) => {
                                                tracing::info!(
                                                    thread_id = %state.thread_id.0,
                                                    run_id = %state.run_id.0,
                                                    tool_call_id = %tc.id,
                                                    tool_name = %tc.name,
                                                    resolution = ?resolution,
                                                    "tool_approval.ready"
                                                );
                                                resolution
                                            }
                                            ApprovalWait::Pending(rx) => {
                                                let decision = if let Some(decision) = permission_hook_decision(
                                                    &hook_manager, &hook_context, &tc,
                                                ).await {
                                                    decision
                                                } else {
                                                    for event in approval_events {
                                                        match event {
                                                            ApprovalEvent::Requested(request) => {
                                                                approval_request = request.clone();
                                                                yield CatEvent::ToolApprovalRequested(request);
                                                            }
                                                            ApprovalEvent::Updated(request) => {
                                                                approval_request = request.clone();
                                                                yield CatEvent::ToolApprovalUpdated(request);
                                                            }
                                                            ApprovalEvent::Resolved { request, decision } => {
                                                                yield CatEvent::ToolApprovalResolved { request, decision };
                                                            }
                                                        }
                                                    }
                                                    let wait_started = Instant::now();
                                                    let Some(decision) = self.approval_manager
                                                        .wait_for_decision(
                                                            &approval_request.id, rx, cancel_signal.as_ref(),
                                                        )
                                                        .await
                                                    else {
                                                        yield CatEvent::Cancelled;
                                                        return;
                                                    };
                                                    user_interrupted_by_approval_deny = decision == ToolApprovalDecision::Deny;
                                                    tracing::info!(
                                                        thread_id = %state.thread_id.0,
                                                        run_id = %state.run_id.0,
                                                        approval_id = %approval_request.id,
                                                        tool_call_id = %tc.id,
                                                        tool_name = %tc.name,
                                                        decision = ?decision,
                                                        waited_ms = wait_started.elapsed().as_millis() as u64,
                                                        "tool_approval.wait_done"
                                                    );
                                                    decision
                                                };
                                                let (resolution, event) = self.approval_manager
                                                    .finish_request(&approval_request, decision)
                                                    .await;
                                                if let ApprovalEvent::Resolved { request, decision } = event {
                                                    yield CatEvent::ToolApprovalResolved { request, decision };
                                                }
                                                resolution
                                            }
                                        };
                                        if approval_resolution != ApprovalResolution::Approved {
                                            tracing::info!(
                                                thread_id = %state.thread_id.0,
                                                run_id = %state.run_id.0,
                                                tool_call_id = %tc.id,
                                                tool_name = %tc.name,
                                                "tool_approval.denied_abort"
                                            );
                                            if user_interrupted_by_approval_deny {
                                                yield CatEvent::UserInterrupted {
                                                    reason: "tool approval denied by user".to_string(),
                                                };
                                            }
                                            yield CatEvent::Done;
                                            return;
                                        }
                                        crate::approval::investigation::bind_script(&tool_ctx, &approval_request);
                                        crate::sandbox::bind_reviewed(&tool_ctx, &tc.name, &tc.arguments);
                                    }
                                    log_tool_call_started(
                                        "local",
                                        &state.thread_id.0,
                                        &state.run_id.0,
                                        &tc,
                                    );
                                    yield CatEvent::ToolCall {
                                        id: tc.id.clone(),
                                        name: tc.name.clone(),
                                        args: tc.arguments.clone(),
                                    };
                                    approved_local.push(tc.clone());
                                }

                                let resume_map = HashMap::new();
                                let tool_names: HashMap<String, String> = approved_local
                                    .iter()
                                    .map(|tc| (tc.id.clone(), tc.name.clone()))
                                    .collect();
                                let started_at: HashMap<String, Instant> = approved_local
                                    .iter()
                                    .map(|tc| (tc.id.clone(), Instant::now()))
                                    .collect();
                                tracing::info!(
                                    thread_id = %state.thread_id.0,
                                    run_id = %state.run_id.0,
                                    tool_kind = "local",
                                    requested_count = local.len(),
                                    approved_count = approved_local.len(),
                                    tool_names = %approved_local.iter().map(|tc| tc.name.as_str()).collect::<Vec<_>>().join(","),
                                    "tool_batch.execute_start"
                                );
                                let batch_started = Instant::now();
                                let execute_fut = execute_runtime_tools(
                                    &self.local_tools,
                                    self.model_tools.as_ref(),
                                    &approved_local,
                                    &resume_map,
                                    &tool_ctx,
                                );
                                let execute_fut = crate::approval::scope_review(
                                    self.approval_manager.clone(), approval_reviewer.clone(),
                                    outer_thread_id_from_metadata(&state.thread_id.0, approval_metadata.as_ref()),
                                    approval_metadata.clone(), execute_fut,
                                );
                                tokio::pin!(execute_fut);
                                let (results, task_cancellations) = if let Some(cancel) = cancel_signal.as_ref() {
                                    tokio::select! {
                                        _ = cancel.cancelled() => {
                                            tracing::info!(
                                                thread_id = %state.thread_id.0,
                                                run_id = %state.run_id.0,
                                                tool_kind = "local",
                                                approved_count = approved_local.len(),
                                                elapsed_ms = batch_started.elapsed().as_millis() as u64,
                                                "tool_batch.cancelled"
                                            );
                                            state.user_state = tool_ctx.user_state();
                                            complete_interrupted_tool_results(
                                                &mut state,
                                                &approved_local,
                                                &mut all_outcomes,
                                            );
                                            yield CatEvent::History(
                                                state.messages.clone(),
                                                state.user_state.clone(),
                                            );
                                            yield CatEvent::Cancelled;
                                            return;
                                        }
                                        results = &mut execute_fut => results,
                                    }
                                } else {
                                    execute_fut.await
                                };
                                tracing::info!(
                                    thread_id = %state.thread_id.0,
                                    run_id = %state.run_id.0,
                                    tool_kind = "local",
                                    approved_count = approved_local.len(),
                                    elapsed_ms = batch_started.elapsed().as_millis() as u64,
                                    "tool_batch.execute_returned"
                                );

                                let (side_tx, mut side_rx) = mpsc::unbounded_channel();
                                let task_thread_id = outer_thread_id_from_metadata(
                                    &state.thread_id.0,
                                    state.config.metadata.as_ref(),
                                );
                                let mut pending_results = collect_tool_result_futures_with_timeout(
                                    results,
                                    &approved_local,
                                    &tool_names,
                                    &data_dir,
                                    overflow_bytes,
                                    Some(side_tx),
                                    Arc::clone(&self.tool_tasks),
                                    task_thread_id.clone(),
                                    state.run_id.0.clone(),
                                    metadata_string(state.config.metadata.as_ref(), "app_id"),
                                    task_cancellations,
                                    tool_foreground_timeout(options.async_agent),
                                    options.async_agent,
                                );
                                let mut completed_contents: HashMap<String, Content> = HashMap::new();
                                let mut forward_background_side_events = false;
                                while !pending_results.is_empty() {
                                    tokio::select! {
                                        Some(side_event) = side_rx.recv() => {
                                            let denied = is_denied_approval_event(&side_event);
                                            yield side_event;
                                            if denied {
                                                tracing::info!(
                                                    thread_id = %state.thread_id.0,
                                                    run_id = %state.run_id.0,
                                                    tool_kind = "local",
                                                    "tool_approval.denied_side_event_abort"
                                                );
                                                yield CatEvent::Done;
                                                return;
                                            }
                                        }
                                        Some(outcome) = pending_results.next() => {
                                            let (call_id, mut collected, timed_out_task_id) = match outcome {
                                                ForegroundToolOutcome::Completed { call_id, collected } => (call_id, collected, None),
                                                ForegroundToolOutcome::TimedOut { call_id, task_id } => {
                                                    let tc = approved_local.iter().find(|t| t.id == call_id).unwrap();
                                                    forward_background_side_events = options.async_agent;
                                                    let collected = if options.async_agent {
                                                        background_task_tool_result(&task_id, &tc.name)
                                                    } else {
                                                        manual_task_tool_result(&task_id, &tc.name)
                                                    };
                                                    (call_id, collected, Some(task_id))
                                                }
                                            };
                                            let tc = approved_local.iter().find(|t| t.id == call_id).unwrap();
                                            let elapsed_ms = started_at
                                                .get(&call_id)
                                                .map(|instant| instant.elapsed().as_millis() as u64)
                                                .unwrap_or(0);
                                            let hook_context = hook_context_from_state(
                                                &state,
                                                &workspace_root,
                                            );
                                            let post_hook = if timed_out_task_id.is_none() {
                                                hook_manager
                                                .run_tool(
                                                    HookEventName::PostToolUse,
                                                    &hook_context,
                                                    &tool_hook_context(
                                                        tc,
                                                        Some(serde_json::Value::String(collected.preview.clone())),
                                                    ),
                                                )
                                                .await
                                            } else {
                                                Default::default()
                                            };
                                            if post_hook.blocked {
                                                let blocked = post_hook
                                                    .reason
                                                    .unwrap_or_else(|| "error: tool result blocked by hook".to_string());
                                                collected = CollectedToolResult::text(blocked);
                                            }
                                            let success = crate::tool_pretty::tool_success(&collected.preview) && !post_hook.blocked;
                                            log_tool_call_finished(
                                                "local",
                                                &state.thread_id.0,
                                                &state.run_id.0,
                                                tc,
                                                &collected,
                                                success,
                                                elapsed_ms,
                                            );

                                            yield CatEvent::ToolCallResult {
                                                id: call_id.clone(),
                                                background_task_id: timed_out_task_id,
                                                name: tc.name.clone(),
                                                args: tc.arguments.clone(),
                                                result: collected.preview.clone(),
                                                success,
                                                elapsed_ms,
                                            };

                                            for side_ev in make_side_events(tc, &collected.preview) {
                                                yield side_ev;
                                            }
                                            for side_ev in collected.side_events.clone() {
                                                yield side_ev;
                                            }

                                            if let Some(operation) = collected.context_operation.take() {
                                                if context_operation.replace(operation).is_some() {
                                                    yield CatEvent::Error(AgentError::other(
                                                        "multiple context operations in one tool batch are not allowed"
                                                    ));
                                                    return;
                                                }
                                            }
                                            completed_contents.insert(call_id, collected.content);
                                        }
                                        _ = async {
                                            if let Some(cancel) = cancel_signal.as_ref() {
                                                cancel.cancelled().await;
                                            } else {
                                                std::future::pending::<()>().await;
                                            }
                                        } => {
                                            tracing::info!(
                                                thread_id = %state.thread_id.0,
                                                run_id = %state.run_id.0,
                                                tool_kind = "local",
                                                "tool_result_collection.cancelled"
                                            );
                                            push_completed_tool_contents(
                                                &approved_local,
                                                &mut completed_contents,
                                                &mut all_outcomes,
                                            );
                                            state.user_state = tool_ctx.user_state();
                                            complete_interrupted_tool_results(
                                                &mut state,
                                                &approved_local,
                                                &mut all_outcomes,
                                            );
                                            yield CatEvent::History(
                                                state.messages.clone(),
                                                state.user_state.clone(),
                                            );
                                            yield CatEvent::Cancelled;
                                            return;
                                        }
                                    }
                                }
                                // A completed tool future can win select while its last
                                // sub-session events are still queued. Deliver them before
                                // dropping the receiver or handing it to the background.
                                while let Ok(side_event) = side_rx.try_recv() {
                                    let denied = is_denied_approval_event(&side_event);
                                    yield side_event;
                                    if denied {
                                        yield CatEvent::Done;
                                        return;
                                    }
                                }
                                if forward_background_side_events {
                                    spawn_background_side_event_forwarder(
                                        task_thread_id,
                                        Arc::clone(&self.tool_tasks),
                                        side_rx,
                                    );
                                }
                                push_completed_tool_contents(
                                    &approved_local,
                                    &mut completed_contents,
                                    &mut all_outcomes,
                                );
                                state.user_state = tool_ctx.user_state();
                                yield CatEvent::StateUpdate(state.user_state.clone());
                            }

                            if !dynamic.is_empty() {
                                let mut approved_dynamic = Vec::new();
                                for original_tc in &dynamic {
                                    let mut tc = original_tc.clone();
                                    let hook_context = hook_context_from_state(
                                        &state,
                                        &workspace_root,
                                    );
                                    let pre_hook = hook_manager
                                        .run_tool(
                                            HookEventName::PreToolUse,
                                            &hook_context,
                                            &tool_hook_context(&tc, None),
                                        )
                                        .await;
                                    if let Some(updated_input) = pre_hook.updated_input {
                                        tc.arguments = remi_tool_input_from_hook_update(
                                            &tc.name,
                                            &tc.arguments,
                                            updated_input,
                                        );
                                    }
                                    if pre_hook.blocked || pre_hook.permission_decision == Some(HookPermissionDecision::Deny) {
                                        let result = pre_hook
                                            .reason
                                            .unwrap_or_else(|| "error: tool execution blocked by hook".to_string());
                                        yield CatEvent::ToolCallResult {
                                            id: tc.id.clone(),
                                            background_task_id: None,
                                            name: tc.name.clone(),
                                            args: tc.arguments.clone(),
                                            result: result.clone(),
                                            success: false,
                                            elapsed_ms: 0,
                                        };
                                        all_outcomes.push(ToolCallOutcome::Error {
                                            tool_call_id: tc.id.clone(),
                                            tool_name: tc.name.clone(),
                                            error: result,
                                        });
                                        continue;
                                    }
                                    if let Some(mut approval_request) = prepare_approval_request_for_tool(
                                        &tc,
                                        &state.thread_id.0,
                                        &state.run_id.0,
                                        approval_metadata.as_ref(),
                                        &self.approval_manager,
                                        approval_reviewer.as_deref(),
                                    )
                                    .await {
                                        let (wait, approval_events) = self
                                            .approval_manager
                                            .start_reviewed_request(approval_request.clone())
                                            .await;
                                        let mut user_interrupted_by_approval_deny = false;
                                        let approval_resolution = match wait {
                                            ApprovalWait::Immediate(ApprovalResolution::Denied) => {
                                                let (event, outcome) = denied_tool_result(&approval_request);
                                                yield event;
                                                all_outcomes.push(outcome);
                                                continue;
                                            }
                                            ApprovalWait::Immediate(resolution) => {
                                                tracing::info!(
                                                    thread_id = %state.thread_id.0,
                                                    run_id = %state.run_id.0,
                                                    tool_call_id = %tc.id,
                                                    tool_name = %tc.name,
                                                    resolution = ?resolution,
                                                    "tool_approval.ready"
                                                );
                                                resolution
                                            }
                                            ApprovalWait::Pending(rx) => {
                                                let decision = if let Some(decision) = permission_hook_decision(
                                                    &hook_manager, &hook_context, &tc,
                                                ).await {
                                                    decision
                                                } else {
                                                    for event in approval_events {
                                                        match event {
                                                            ApprovalEvent::Requested(request) => {
                                                                approval_request = request.clone();
                                                                yield CatEvent::ToolApprovalRequested(request);
                                                            }
                                                            ApprovalEvent::Updated(request) => {
                                                                approval_request = request.clone();
                                                                yield CatEvent::ToolApprovalUpdated(request);
                                                            }
                                                            ApprovalEvent::Resolved { request, decision } => {
                                                                yield CatEvent::ToolApprovalResolved { request, decision };
                                                            }
                                                        }
                                                    }
                                                    let wait_started = Instant::now();
                                                    let Some(decision) = self.approval_manager
                                                        .wait_for_decision(
                                                            &approval_request.id, rx, cancel_signal.as_ref(),
                                                        )
                                                        .await
                                                    else {
                                                        yield CatEvent::Cancelled;
                                                        return;
                                                    };
                                                    user_interrupted_by_approval_deny = decision == ToolApprovalDecision::Deny;
                                                    tracing::info!(
                                                        thread_id = %state.thread_id.0,
                                                        run_id = %state.run_id.0,
                                                        approval_id = %approval_request.id,
                                                        tool_call_id = %tc.id,
                                                        tool_name = %tc.name,
                                                        decision = ?decision,
                                                        waited_ms = wait_started.elapsed().as_millis() as u64,
                                                        "tool_approval.wait_done"
                                                    );
                                                    decision
                                                };
                                                let (resolution, event) = self.approval_manager
                                                    .finish_request(&approval_request, decision)
                                                    .await;
                                                if let ApprovalEvent::Resolved { request, decision } = event {
                                                    yield CatEvent::ToolApprovalResolved { request, decision };
                                                }
                                                resolution
                                            }
                                        };
                                        if approval_resolution != ApprovalResolution::Approved {
                                            tracing::info!(
                                                thread_id = %state.thread_id.0,
                                                run_id = %state.run_id.0,
                                                tool_call_id = %tc.id,
                                                tool_name = %tc.name,
                                                "tool_approval.denied_abort"
                                            );
                                            if user_interrupted_by_approval_deny {
                                                yield CatEvent::UserInterrupted {
                                                    reason: "tool approval denied by user".to_string(),
                                                };
                                            }
                                            yield CatEvent::Done;
                                            return;
                                        }
                                        crate::approval::investigation::bind_script(&tool_ctx, &approval_request);
                                        crate::sandbox::bind_reviewed(&tool_ctx, &tc.name, &tc.arguments);
                                    }
                                    log_tool_call_started(
                                        "dynamic",
                                        &state.thread_id.0,
                                        &state.run_id.0,
                                        &tc,
                                    );
                                    yield CatEvent::ToolCall {
                                        id: tc.id.clone(),
                                        name: tc.name.clone(),
                                        args: tc.arguments.clone(),
                                    };
                                    approved_dynamic.push(tc.clone());
                                }

                                let resume_map = HashMap::new();
                                let tool_names: HashMap<String, String> = approved_dynamic
                                    .iter()
                                    .map(|tc| (tc.id.clone(), tc.name.clone()))
                                    .collect();
                                let started_at: HashMap<String, Instant> = approved_dynamic
                                    .iter()
                                    .map(|tc| (tc.id.clone(), Instant::now()))
                                    .collect();
                                tracing::info!(
                                    thread_id = %state.thread_id.0,
                                    run_id = %state.run_id.0,
                                    tool_kind = "dynamic",
                                    requested_count = dynamic.len(),
                                    approved_count = approved_dynamic.len(),
                                    tool_names = %approved_dynamic.iter().map(|tc| tc.name.as_str()).collect::<Vec<_>>().join(","),
                                    "tool_batch.execute_start"
                                );
                                let batch_started = Instant::now();
                                let execute_fut = execute_tools_with_task_cancellation(
                                    &dynamic_tools,
                                    &approved_dynamic,
                                    &resume_map,
                                    &tool_ctx,
                                );
                                let execute_fut = crate::approval::scope_review(
                                    self.approval_manager.clone(), approval_reviewer.clone(),
                                    outer_thread_id_from_metadata(&state.thread_id.0, approval_metadata.as_ref()),
                                    approval_metadata.clone(), execute_fut,
                                );
                                tokio::pin!(execute_fut);
                                let (results, task_cancellations) = if let Some(cancel) = cancel_signal.as_ref() {
                                    tokio::select! {
                                        _ = cancel.cancelled() => {
                                            tracing::info!(
                                                thread_id = %state.thread_id.0,
                                                run_id = %state.run_id.0,
                                                tool_kind = "dynamic",
                                                approved_count = approved_dynamic.len(),
                                                elapsed_ms = batch_started.elapsed().as_millis() as u64,
                                                "tool_batch.cancelled"
                                            );
                                            state.user_state = tool_ctx.user_state();
                                            complete_interrupted_tool_results(
                                                &mut state,
                                                &approved_dynamic,
                                                &mut all_outcomes,
                                            );
                                            yield CatEvent::History(
                                                state.messages.clone(),
                                                state.user_state.clone(),
                                            );
                                            yield CatEvent::Cancelled;
                                            return;
                                        }
                                        results = &mut execute_fut => results,
                                    }
                                } else {
                                    execute_fut.await
                                };
                                tracing::info!(
                                    thread_id = %state.thread_id.0,
                                    run_id = %state.run_id.0,
                                    tool_kind = "dynamic",
                                    approved_count = approved_dynamic.len(),
                                    elapsed_ms = batch_started.elapsed().as_millis() as u64,
                                    "tool_batch.execute_returned"
                                );

                                let (side_tx, mut side_rx) = mpsc::unbounded_channel();
                                let task_thread_id = outer_thread_id_from_metadata(
                                    &state.thread_id.0,
                                    state.config.metadata.as_ref(),
                                );
                                let mut pending_results = collect_tool_result_futures_with_timeout(
                                    results,
                                    &approved_dynamic,
                                    &tool_names,
                                    &data_dir,
                                    overflow_bytes,
                                    Some(side_tx),
                                    Arc::clone(&self.tool_tasks),
                                    task_thread_id.clone(),
                                    state.run_id.0.clone(),
                                    metadata_string(state.config.metadata.as_ref(), "app_id"),
                                    task_cancellations,
                                    tool_foreground_timeout(options.async_agent),
                                    options.async_agent,
                                );
                                let mut completed_contents: HashMap<String, Content> = HashMap::new();
                                let mut forward_background_side_events = false;
                                while !pending_results.is_empty() {
                                    tokio::select! {
                                        Some(side_event) = side_rx.recv() => {
                                            let denied = is_denied_approval_event(&side_event);
                                            yield side_event;
                                            if denied {
                                                tracing::info!(
                                                    thread_id = %state.thread_id.0,
                                                    run_id = %state.run_id.0,
                                                    tool_kind = "dynamic",
                                                    "tool_approval.denied_side_event_abort"
                                                );
                                                yield CatEvent::Done;
                                                return;
                                            }
                                        }
                                        Some(outcome) = pending_results.next() => {
                                            let (call_id, mut collected, timed_out_task_id) = match outcome {
                                                ForegroundToolOutcome::Completed { call_id, collected } => (call_id, collected, None),
                                                ForegroundToolOutcome::TimedOut { call_id, task_id } => {
                                                    let tc = approved_dynamic.iter().find(|t| t.id == call_id).unwrap();
                                                    forward_background_side_events = options.async_agent;
                                                    let collected = if options.async_agent {
                                                        background_task_tool_result(&task_id, &tc.name)
                                                    } else {
                                                        manual_task_tool_result(&task_id, &tc.name)
                                                    };
                                                    (call_id, collected, Some(task_id))
                                                }
                                            };
                                            let tc = approved_dynamic.iter().find(|t| t.id == call_id).unwrap();
                                            let elapsed_ms = started_at
                                                .get(&call_id)
                                                .map(|instant| instant.elapsed().as_millis() as u64)
                                                .unwrap_or(0);
                                            let hook_context = hook_context_from_state(
                                                &state,
                                                &workspace_root,
                                            );
                                            let post_hook = if timed_out_task_id.is_none() {
                                                hook_manager
                                                .run_tool(
                                                    HookEventName::PostToolUse,
                                                    &hook_context,
                                                    &tool_hook_context(
                                                        tc,
                                                        Some(serde_json::Value::String(collected.preview.clone())),
                                                    ),
                                                )
                                                .await
                                            } else {
                                                Default::default()
                                            };
                                            if post_hook.blocked {
                                                let blocked = post_hook
                                                    .reason
                                                    .unwrap_or_else(|| "error: tool result blocked by hook".to_string());
                                                collected = CollectedToolResult::text(blocked);
                                            }
                                            let success = crate::tool_pretty::tool_success(&collected.preview) && !post_hook.blocked;
                                            log_tool_call_finished(
                                                "dynamic",
                                                &state.thread_id.0,
                                                &state.run_id.0,
                                                tc,
                                                &collected,
                                                success,
                                                elapsed_ms,
                                            );

                                            yield CatEvent::ToolCallResult {
                                                id: call_id.clone(),
                                                background_task_id: timed_out_task_id,
                                                name: tc.name.clone(),
                                                args: tc.arguments.clone(),
                                                result: collected.preview.clone(),
                                                success,
                                                elapsed_ms,
                                            };
                                            for side_ev in collected.side_events.clone() {
                                                yield side_ev;
                                            }

                                            if let Some(operation) = collected.context_operation.take() {
                                                if context_operation.replace(operation).is_some() {
                                                    yield CatEvent::Error(AgentError::other(
                                                        "multiple context operations in one tool batch are not allowed"
                                                    ));
                                                    return;
                                                }
                                            }
                                            completed_contents.insert(call_id, collected.content);
                                        }
                                        _ = async {
                                            if let Some(cancel) = cancel_signal.as_ref() {
                                                cancel.cancelled().await;
                                            } else {
                                                std::future::pending::<()>().await;
                                            }
                                        } => {
                                            tracing::info!(
                                                thread_id = %state.thread_id.0,
                                                run_id = %state.run_id.0,
                                                tool_kind = "dynamic",
                                                "tool_result_collection.cancelled"
                                            );
                                            push_completed_tool_contents(
                                                &approved_dynamic,
                                                &mut completed_contents,
                                                &mut all_outcomes,
                                            );
                                            state.user_state = tool_ctx.user_state();
                                            complete_interrupted_tool_results(
                                                &mut state,
                                                &approved_dynamic,
                                                &mut all_outcomes,
                                            );
                                            yield CatEvent::History(
                                                state.messages.clone(),
                                                state.user_state.clone(),
                                            );
                                            yield CatEvent::Cancelled;
                                            return;
                                        }
                                    }
                                }
                                // A completed tool future can win select while its last
                                // sub-session events are still queued. Deliver them before
                                // dropping the receiver or handing it to the background.
                                while let Ok(side_event) = side_rx.try_recv() {
                                    let denied = is_denied_approval_event(&side_event);
                                    yield side_event;
                                    if denied {
                                        yield CatEvent::Done;
                                        return;
                                    }
                                }
                                if forward_background_side_events {
                                    spawn_background_side_event_forwarder(
                                        task_thread_id,
                                        Arc::clone(&self.tool_tasks),
                                        side_rx,
                                    );
                                }
                                push_completed_tool_contents(
                                    &approved_dynamic,
                                    &mut completed_contents,
                                    &mut all_outcomes,
                                );
                            }

                            if !unavailable.is_empty() {
                                let names = unavailable
                                    .iter()
                                    .map(|(t, _)| t.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                tracing::warn!(
                                    thread_id = %state.thread_id.0,
                                    run_id = %state.run_id.0,
                                    tool_names = %names,
                                    tool_count = unavailable.len(),
                                    "tool_call.failed"
                                );
                                for (tc, reason) in &unavailable {
                                    let result = reason.error_message(&tc.name);
                                    log_tool_call_started(
                                        reason.tool_kind(),
                                        &state.thread_id.0,
                                        &state.run_id.0,
                                        tc,
                                    );
                                    yield CatEvent::ToolCall {
                                        id: tc.id.clone(),
                                        name: tc.name.clone(),
                                        args: tc.arguments.clone(),
                                    };
                                    yield CatEvent::ToolCallResult {
                                        id: tc.id.clone(),
                                        background_task_id: None,
                                        name: tc.name.clone(),
                                        args: tc.arguments.clone(),
                                        result: result.clone(),
                                        success: false,
                                        elapsed_ms: 0,
                                    };
                                    all_outcomes.push(ToolCallOutcome::Error {
                                        tool_call_id: tc.id.clone(),
                                        tool_name: tc.name.clone(),
                                        error: result,
                                    });
                                }
                            }

                            if let Some(operation) = context_operation {
                                if let Err(error) = state.apply_context_operation(operation) {
                                    yield CatEvent::Error(error);
                                    return;
                                }
                            }

                            refresh_runtime_tool_definitions(
                                &mut state,
                                &self.local_tools,
                                self.model_tools.as_ref(),
                                &dynamic_tools,
                                tool_allowlist.as_deref(),
                            );

                            if let Some(steer) = options.steer.as_ref() {
                                if let Some(batch) = steer.drain_batch() {
                                    let notification = crate::SteerInjectedEvent::from_batch(&batch, state.thread_id.0.clone());
                                    if options.steer_behavior == CoreSteerBehavior::Handoff {
                                        yield CatEvent::SteerInjected(notification);
                                        append_tool_results_to_history(&mut state.messages, all_outcomes);
                                        complete_pending_tool_calls_in_state(&mut state);
                                        yield CatEvent::History(state.messages, state.user_state);
                                        yield CatEvent::Done;
                                        return;
                                    }
                                    let injected = steer_start_input_after_tool_results(state, all_outcomes, batch);
                                    let (messages, user_state) = handoff_history_from_input(&injected);
                                    yield CatEvent::History(messages, user_state);
                                    yield CatEvent::SteerInjected(notification);
                                    next_input = Some(injected);
                                    break;
                                }
                            }

                            next_input = Some(LoopInput::Resume {
                                state,
                                pending_interrupts: Vec::new(),
                                results: all_outcomes,
                            });
                            break;
                        }
                        CoreDriveEvent::Checkpoint { state } => {
                            if let Some(steer) = options.steer.as_ref() {
                                if let Some(batch) = steer.drain_batch() {
                                    let notification = crate::SteerInjectedEvent::from_batch(&batch, state.thread_id.0.clone());
                                    if options.steer_behavior == CoreSteerBehavior::Handoff {
                                        yield CatEvent::SteerInjected(notification);
                                        let mut state = state;
                                        complete_pending_tool_calls_in_state(&mut state);
                                        yield CatEvent::History(state.messages, state.user_state);
                                        yield CatEvent::Done;
                                        return;
                                    }
                                    let injected = steer_start_input(state, batch);
                                    let (messages, user_state) = handoff_history_from_input(&injected);
                                    yield CatEvent::History(messages, user_state);
                                    yield CatEvent::SteerInjected(notification);
                                    next_input = Some(injected);
                                    break;
                                }
                            }
                            last_messages = state.messages.clone();
                            last_user_state = state.user_state.clone();
                            last_checkpoint_state = Some(state);
                        }
                        CoreDriveEvent::Done {
                            stats,
                            tool_rounds,
                            ..
                        } => {
                            tracing::info!(
                                thread_id = %log_thread_id,
                                run_id = %log_run_id,
                                supervisor_run,
                                tool_rounds,
                                prompt_tokens = stats.prompt_tokens,
                                completion_tokens = stats.completion_tokens,
                                max_prompt_tokens = stats.max_prompt_tokens,
                                elapsed_ms = stats.elapsed_ms,
                                "agent_run.completed"
                            );
                            yield CatEvent::History(last_messages.clone(), last_user_state.clone());
                            yield CatEvent::Done;
                            return;
                        }
                        CoreDriveEvent::Error {
                            error: e,
                            stats,
                            tool_rounds,
                            ..
                        } => {
                            tracing::warn!(
                                thread_id = %log_thread_id,
                                run_id = %log_run_id,
                                supervisor_run,
                                tool_rounds,
                                prompt_tokens = stats.prompt_tokens,
                                completion_tokens = stats.completion_tokens,
                                max_prompt_tokens = stats.max_prompt_tokens,
                                elapsed_ms = stats.elapsed_ms,
                                error = %e,
                                "agent_run.failed"
                            );
                            yield CatEvent::Error(e);
                            return;
                        }
                        CoreDriveEvent::Cancelled {
                            kind,
                            state,
                            stats,
                            tool_rounds,
                            ..
                        } => {
                            tracing::info!(
                                thread_id = %log_thread_id,
                                run_id = %log_run_id,
                                supervisor_run,
                                tool_rounds,
                                elapsed_ms = stats.elapsed_ms,
                                "agent_run.cancelled"
                            );
                            if let Some(mut state) = state {
                                complete_pending_tool_calls_in_state(&mut state);
                                yield CatEvent::History(
                                    state.messages.clone(),
                                    state.user_state.clone(),
                                );
                                if kind == CoreCancelKind::Signal {
                                    yield CatEvent::Cancelled;
                                } else {
                                    yield CatEvent::Done;
                                }
                                return;
                            }
                            if kind == CoreCancelKind::Signal {
                                yield CatEvent::Cancelled;
                                return;
                            }
                            yield CatEvent::History(last_messages.clone(), last_user_state.clone());
                            yield CatEvent::Done;
                            return;
                        }
                        CoreDriveEvent::ToolDelta { id, name, delta } => {
                            yield CatEvent::ToolDelta { id, name, delta };
                        }
                        CoreDriveEvent::ToolResult { .. }
                        | CoreDriveEvent::SubSession(_)
                        | CoreDriveEvent::Ignored => {}
                    }
                }

                match next_input {
                    Some(n) => current = n,
                    None => return,
                }
            }
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

const STEER_CONTEXT_KEYS: [&str; 9] = [
    "host_context",
    "sender_user_id",
    "sender_username",
    "message_id",
    "chat_type",
    "platform",
    "app_id",
    "im_attachments",
    "im_documents",
];
const BACKGROUND_STEER_CONTEXT_KEYS: [&str; 5] = [
    "sender_user_id",
    "sender_username",
    "message_id",
    "im_attachments",
    "im_documents",
];

fn steer_start_input(mut state: AgentState, batch: CoreSteerBatch) -> LoopInput {
    complete_pending_tool_calls_in_state(&mut state);
    let mut metadata = state
        .config
        .metadata
        .unwrap_or_else(|| serde_json::json!({}));
    if !metadata.is_object() {
        metadata = serde_json::json!({});
    }
    let runtime_metadata = metadata.as_object_mut().expect("object metadata");
    let stale_keys: &[&str] = if batch.is_background_only() {
        &BACKGROUND_STEER_CONTEXT_KEYS
    } else {
        &STEER_CONTEXT_KEYS
    };
    for key in stale_keys {
        runtime_metadata.remove(*key);
    }
    if let Some(steer_metadata) = batch
        .message_metadata
        .as_ref()
        .and_then(serde_json::Value::as_object)
    {
        for key in STEER_CONTEXT_KEYS {
            if let Some(value) = steer_metadata.get(key) {
                runtime_metadata.insert(key.to_string(), value.clone());
            }
        }
    }
    if let Some(user_name) = batch.user_name.as_ref() {
        runtime_metadata.insert(
            "sender_username".into(),
            serde_json::Value::String(user_name.clone()),
        );
    }
    let mut input = LoopInput::start_content(batch.content)
        .history(state.messages)
        .user_state(state.user_state)
        .metadata(metadata);
    if let Some(message_metadata) = batch.message_metadata {
        input = input.message_metadata(message_metadata);
    }
    if let Some(user_name) = batch.user_name {
        input = input.user_name(user_name);
    }
    input
}

fn handoff_history_from_input(input: &LoopInput) -> (Vec<Message>, serde_json::Value) {
    match input {
        LoopInput::Start {
            message,
            history,
            user_state,
            ..
        } => {
            let mut messages = history.clone();
            messages.push(message.clone());
            (
                messages,
                user_state.clone().unwrap_or(serde_json::Value::Null),
            )
        }
        LoopInput::Resume { state, .. } => {
            let mut state = state.clone();
            complete_pending_tool_calls_in_state(&mut state);
            (state.messages, state.user_state)
        }
    }
}

fn steer_start_input_after_tool_results(
    mut state: AgentState,
    results: Vec<ToolCallOutcome>,
    batch: CoreSteerBatch,
) -> LoopInput {
    append_tool_results_to_history(&mut state.messages, results);
    complete_pending_tool_calls_in_state(&mut state);
    steer_start_input(state, batch)
}

fn append_tool_results_to_history(messages: &mut Vec<Message>, results: Vec<ToolCallOutcome>) {
    let mut materialized = messages
        .iter()
        .filter_map(|message| message.tool_call_id.clone())
        .collect::<HashSet<_>>();
    for result in results {
        match result {
            ToolCallOutcome::Result {
                tool_call_id,
                content,
                ..
            } => {
                if materialized.insert(tool_call_id.clone()) {
                    messages.push(Message::tool_result_content(tool_call_id, content));
                }
            }
            ToolCallOutcome::Error {
                tool_call_id,
                error,
                ..
            } => {
                if materialized.insert(tool_call_id.clone()) {
                    let mut result = Message::tool_result(tool_call_id, format!("error: {error}"));
                    if error == INTERRUPTED_TOOL_RESULT_ERROR {
                        result.metadata = Some(serde_json::json!({"tool_interrupted": true, "tool_success": false}));
                    }
                    messages.push(result);
                }
            }
        }
    }
}

fn tool_outcome_call_ids(results: &[ToolCallOutcome]) -> HashSet<String> {
    results
        .iter()
        .map(|result| match result {
            ToolCallOutcome::Result { tool_call_id, .. }
            | ToolCallOutcome::Error { tool_call_id, .. } => tool_call_id.clone(),
        })
        .collect()
}

fn message_tool_result_call_ids(messages: &[Message]) -> HashSet<String> {
    messages
        .iter()
        .filter_map(|message| message.tool_call_id.clone())
        .collect()
}

fn push_completed_tool_contents(
    tool_calls: &[ParsedToolCall],
    completed_contents: &mut HashMap<String, Content>,
    outcomes: &mut Vec<ToolCallOutcome>,
) {
    let mut materialized = tool_outcome_call_ids(outcomes);
    for tc in tool_calls {
        if !materialized.insert(tc.id.clone()) {
            completed_contents.remove(&tc.id);
            continue;
        }
        if let Some(content) = completed_contents.remove(&tc.id) {
            outcomes.push(ToolCallOutcome::Result {
                tool_call_id: tc.id.clone(),
                tool_name: tc.name.clone(),
                content,
            });
        }
    }
}

fn complete_interrupted_tool_results(
    state: &mut AgentState,
    tool_calls: &[ParsedToolCall],
    outcomes: &mut Vec<ToolCallOutcome>,
) {
    let mut materialized = message_tool_result_call_ids(&state.messages);
    materialized.extend(tool_outcome_call_ids(outcomes));

    for tc in tool_calls {
        if materialized.insert(tc.id.clone()) {
            outcomes.push(ToolCallOutcome::Error {
                tool_call_id: tc.id.clone(),
                tool_name: tc.name.clone(),
                error: INTERRUPTED_TOOL_RESULT_ERROR.to_string(),
            });
        }
    }
    let outcomes = std::mem::take(outcomes);
    append_tool_results_to_history(&mut state.messages, outcomes);
}

fn complete_pending_tool_calls_in_state(state: &mut AgentState) {
    let mut repaired = Vec::with_capacity(state.messages.len());
    let mut pending = Vec::<(String, String)>::new();

    for message in std::mem::take(&mut state.messages) {
        if !pending.is_empty() && message.tool_call_id.is_none() {
            append_interrupted_tool_results(&mut repaired, std::mem::take(&mut pending));
        }

        if let Some(tool_call_id) = message.tool_call_id.as_deref() {
            pending.retain(|(id, _)| id != tool_call_id);
        }

        let tool_calls = message.tool_calls.clone();
        repaired.push(message);

        if let Some(calls) = tool_calls {
            let materialized = message_tool_result_call_ids(&repaired);
            for call in calls {
                if !materialized.contains(&call.id) && !pending.iter().any(|(id, _)| id == &call.id)
                {
                    pending.push((call.id, call.function.name));
                }
            }
        }
    }

    append_interrupted_tool_results(&mut repaired, pending);
    state.messages = repaired;
}

fn append_interrupted_tool_results(messages: &mut Vec<Message>, pending: Vec<(String, String)>) {
    let mut materialized = message_tool_result_call_ids(messages);
    for (tool_call_id, _tool_name) in pending {
        if materialized.insert(tool_call_id.clone()) {
            let mut result = Message::tool_result(
                tool_call_id,
                format!("error: {INTERRUPTED_TOOL_RESULT_ERROR}"),
            );
            result.metadata = Some(serde_json::json!({"tool_interrupted": true, "tool_success": false}));
            messages.push(result);
        }
    }
}

fn merge_runtime_tool_definitions(
    local_tools: &DefaultToolRegistry,
    model_tools: Option<&DefaultToolRegistry>,
    dynamic_tools: &DefaultToolRegistry,
    ctx: &ToolDefinitionContext,
    external_defs: &[ToolDefinition],
    tool_allowlist: Option<&[String]>,
) -> Vec<ToolDefinition> {
    let mut defs = local_tools.definitions_with_context(ctx);
    if let Some(model_tools) = model_tools {
        defs.extend(model_tools.definitions_with_context(ctx));
    }
    defs.extend(dynamic_tools.definitions_with_context(ctx));
    defs.extend_from_slice(external_defs);
    let mut defs = filter_tool_allowlist(tool_allowlist, defs);
    // Select the discovery route after allowlist filtering, including overrides.
    let has_search = defs.iter().any(|d| d.function.name == "search");
    let has_todo = defs.iter().any(|d| d.function.name == "todo");
    // Desktop rejects calls to the inactive shell even when both are registered.
    let inactive_shell = match crate::sandbox::execution_metadata(ctx.metadata.as_ref())
        .and_then(|scope| scope["shellBackend"].as_str())
    {
        Some("power_shell") => Some("bash"),
        Some("wsl_bash") => Some("powershell"),
        _ => None,
    };
    defs.retain(|d| {
        Some(d.function.name.as_str()) != inactive_shell
            && !(has_search && d.function.name == "skill__search")
            && !(has_todo && todo::LEGACY_TOOLS.contains(&d.function.name.as_str()))
    });
    defs
}

fn refresh_runtime_tool_definitions(
    state: &mut remi_agentloop::prelude::AgentState,
    local_tools: &DefaultToolRegistry,
    model_tools: Option<&DefaultToolRegistry>,
    dynamic_tools: &DefaultToolRegistry,
    tool_allowlist: Option<&[String]>,
) {
    let external_defs: Vec<_> = state
        .tool_definitions
        .iter()
        .filter(|definition| {
            let name = definition.function.name.as_str();
            !runtime_tools_contains(local_tools, model_tools, name) && !dynamic_tools.contains(name)
        })
        .cloned()
        .collect();

    let ctx = ToolDefinitionContext {
        thread_id: Some(state.thread_id.clone()),
        run_id: Some(state.run_id.clone()),
        metadata: state.config.metadata.clone(),
        user_state: state.user_state.clone(),
    };

    state.tool_definitions = merge_runtime_tool_definitions(
        local_tools,
        model_tools,
        dynamic_tools,
        &ctx,
        &external_defs,
        tool_allowlist,
    );
}

fn runtime_tools_contains(
    local_tools: &DefaultToolRegistry,
    model_tools: Option<&DefaultToolRegistry>,
    name: &str,
) -> bool {
    local_tools.contains(name)
        || model_tools
            .map(|tools| tools.contains(name))
            .unwrap_or(false)
}

// The meter moves with the cancellation token into the one tracked collector.
type ToolExecutions = HashMap<String, (CancellationToken, crate::usage::ToolMeter)>;

async fn execute_runtime_tools<'a>(
    local_tools: &'a DefaultToolRegistry,
    model_tools: Option<&'a DefaultToolRegistry>,
    calls: &'a [ParsedToolCall],
    resume_map: &'a HashMap<String, ResumePayload>,
    ctx: &'a ToolContext,
) -> (
    Vec<(String, Result<BoxedToolResult, AgentError>)>,
    ToolExecutions,
) {
    let Some(model_tools) = model_tools else {
        return execute_tools_with_task_cancellation(local_tools, calls, resume_map, ctx).await;
    };
    if model_tools.is_empty() {
        return execute_tools_with_task_cancellation(local_tools, calls, resume_map, ctx).await;
    }

    let futures = calls.iter().map(|call| {
        let registry = if model_tools.contains(&call.name) {
            model_tools
        } else {
            local_tools
        };
        async move {
            let (mut results, mut cancellations) = execute_tools_with_task_cancellation(
                registry,
                std::slice::from_ref(call),
                resume_map,
                ctx,
            )
            .await;
            let result = results.pop().unwrap_or_else(|| {
                (
                    call.id.clone(),
                    Err(AgentError::ToolNotFound(call.name.clone())),
                )
            });
            let cancellation = cancellations
                .remove(&call.id)
                .unwrap_or_else(||(CancellationToken::new(),crate::usage::ToolMeter::start(&call.name)));
            (result, cancellation)
        }
    });
    let executed = futures::future::join_all(futures).await;
    let mut results = Vec::with_capacity(executed.len());
    let mut cancellations = HashMap::with_capacity(executed.len());
    for (result, cancellation) in executed {
        cancellations.insert(result.0.clone(), cancellation);
        results.push(result);
    }
    (results, cancellations)
}

async fn execute_tools_with_task_cancellation(
    tools: &DefaultToolRegistry,
    calls: &[ParsedToolCall],
    resume_map: &HashMap<String, ResumePayload>,
    ctx: &ToolContext,
) -> (
    Vec<(String, Result<BoxedToolResult, AgentError>)>,
    ToolExecutions,
) {
    let futures = calls.iter().map(|call| async move {
        let task_ctx = ctx.fork();
        let cancellation = task_ctx.runtime().cancellation();
        let mut meter = crate::usage::ToolMeter::start(&call.name);
        let mut results = crate::usage::purpose("tool_model",
            tools.execute_parallel(std::slice::from_ref(call), resume_map, &task_ctx)
        ).await;
        let result = results.pop().unwrap_or_else(|| {
            (
                call.id.clone(),
                Err(AgentError::ToolNotFound(call.name.clone())),
            )
        });
        meter.pause();
        (result, (cancellation, meter))
    });
    let executed = futures::future::join_all(futures).await;
    let mut results = Vec::with_capacity(executed.len());
    let mut cancellations = HashMap::with_capacity(executed.len());
    for (result, cancellation) in executed {
        cancellations.insert(result.0.clone(), cancellation);
        results.push(result);
    }
    (results, cancellations)
}

fn filter_tool_allowlist(
    tool_allowlist: Option<&[String]>,
    defs: Vec<ToolDefinition>,
) -> Vec<ToolDefinition> {
    let Some(tool_allowlist) = tool_allowlist else {
        return defs;
    };
    defs.into_iter()
        .filter(|definition| tool_allowed(Some(tool_allowlist), &definition.function.name))
        .collect()
}

fn tool_allowed(tool_allowlist: Option<&[String]>, name: &str) -> bool {
    tool_allowlist
        .map(|allowlist| allowlist.iter().any(|tool| tool == name))
        .unwrap_or(true)
}

fn hook_context_from_state(state: &remi_agentloop::prelude::AgentState, cwd: &Path) -> HookContext {
    HookContext {
        session_id: state
            .config
            .metadata
            .as_ref()
            .and_then(|value| value.get("thread_id"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&state.thread_id.0)
            .to_string(),
        app_id: state
            .config
            .metadata
            .as_ref()
            .and_then(|value| value.get("app_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        transcript_path: None,
        cwd: cwd.to_path_buf(),
        model: None,
        turn_id: Some(state.run_id.0.clone()),
        permission_mode: None,
    }
}

fn tool_hook_context(
    tc: &ParsedToolCall,
    tool_response: Option<serde_json::Value>,
) -> ToolHookContext {
    ToolHookContext {
        tool_name: tc.name.clone(),
        tool_use_id: tc.id.clone(),
        tool_input: tc.arguments.clone(),
        tool_response,
    }
}

async fn permission_hook_decision(
    hooks: &HookManager,
    context: &HookContext,
    tool: &ParsedToolCall,
) -> Option<ToolApprovalDecision> {
    let result = hooks
        .run_tool(HookEventName::PermissionRequest, context, &tool_hook_context(tool, None))
        .await;
    match result.permission_decision {
        Some(HookPermissionDecision::Deny) => Some(ToolApprovalDecision::Deny),
        _ if result.blocked => Some(ToolApprovalDecision::Deny),
        _ => None,
    }
}

fn denied_tool_result(request: &ToolApprovalRequest) -> (CatEvent, ToolCallOutcome) {
    let error = request.review.as_ref().map(ToolRiskReview::refusal)
        .unwrap_or_else(|| "审批拒绝，未能确认授权，操作未执行。".into());
    let event = CatEvent::ToolCallResult {
        id: request.tool_call_id.clone(),
        background_task_id: None,
        name: request.tool_name.clone(),
        args: serde_json::from_str(&request.args_summary).unwrap_or_default(),
        result: error.clone(),
        success: false,
        elapsed_ms: 0,
    };
    (event, ToolCallOutcome::Error {
        tool_call_id: request.tool_call_id.clone(),
        tool_name: request.tool_name.clone(),
        error,
    })
}

fn approval_request_for_tool(
    tc: &ParsedToolCall,
    session_id: &str,
    run_id: &str,
    metadata: Option<&serde_json::Value>,
) -> ToolApprovalRequest {
    let approval_session_id = metadata
        .and_then(|value| value.get("thread_id"))
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(session_id);
    let mut request = ToolApprovalRequest {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: approval_session_id.to_string(),
        run_id: run_id.to_string(),
        tool_call_id: tc.id.clone(),
        tool_name: tc.name.clone(),
        risk: ToolRiskLevel::Risky,
        args_summary: approval_args(&tc.name, &tc.arguments),
        command_key: Some(command_key(&tc.name, &tc.arguments)),
        model_review_reason: None,
        platform: metadata
            .and_then(|value| value.get("platform"))
            .and_then(|value| value.as_str())
            .map(ToString::to_string),
        app_id: None,
        review: None,
    };
    request.app_id = metadata
        .and_then(|value| value.get("app_id"))
        .and_then(serde_json::Value::as_str)
        .map(ToString::to_string);
    request
}

pub(crate) fn outer_thread_id_from_metadata(
    fallback_thread_id: &str,
    metadata: Option<&serde_json::Value>,
) -> String {
    metadata
        .and_then(|value| value.get("thread_id"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback_thread_id)
        .to_string()
}

fn metadata_string(metadata: Option<&serde_json::Value>, key: &str) -> Option<String> {
    metadata
        .and_then(|value| value.get(key))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

pub(crate) async fn prepare_approval_request_for_tool(
    tc: &ParsedToolCall,
    session_id: &str,
    run_id: &str,
    metadata: Option<&serde_json::Value>,
    approval_manager: &ToolApprovalManager,
    reviewer: Option<&ModelApprovalReviewer>,
) -> Option<ToolApprovalRequest> {
    use crate::approval::context;
    // A bound local operation needs neither an approval payload nor a script
    // snapshot. The execution sandbox still enforces managed App storage.
    if crate::approval::workspace_local(&tc.name, &tc.arguments, metadata)
        && approval_manager.custom_tool_risk(&tc.name, &tc.arguments, metadata)
            != Some(ToolRiskLevel::Risky)
    {
        return None;
    }
    let make_request = || approval_request_for_tool(tc, session_id, run_id, metadata);
    if crate::approval::is_shell_command(&tc.name, &tc.arguments) {
        let mut request = make_request();
        approval_manager
            .review_shell(&mut request, &tc.arguments, metadata, reviewer)
            .await;
        return Some(request);
    }

    // Enforce sensitive targets and host permissions before skipping routine
    // tools. Neither approval mode needs a request, a preview or a grant for them.
    let sensitive = context::sensitive_call(&tc.name, &tc.arguments);
    if approval_manager.contains_registered_secret(&tc.arguments)
        || (sensitive && context::contains_secret_value(&tc.arguments))
    {
        let mut request = make_request();
        approval_manager.redact_for_review(&mut request, &tc.arguments);
        request.review = Some(context::sensitive_review(&tc.name));
        return Some(request);
    }
    let declared = approval_manager.custom_tool_risk(&tc.name, &tc.arguments, metadata);
    let warned = context::warnings(metadata).is_some();
    let mut edit_summary = None;
    let assessment = if declared != Some(ToolRiskLevel::Risky)
        && matches!(tc.name.as_str(), "fs_write" | "fs_create" | "apply_patch")
    {
        let Some(summary) = approval_manager.edit_summary(&tc.name, &tc.arguments, metadata).await else {
            let mut request = make_request();
            request.review = Some(context::unverified_edit());
            return Some(request);
        };
        if !sensitive && !warned && !context::deletion_like_edit(&summary) {
            return None;
        }
        edit_summary = Some(summary);
        ToolRiskAssessment::NeedsModelReview {
            reason: "Check deletion scope and applicable skill warnings.".into(),
        }
    } else {
        let assessment = match declared {
            Some(ToolRiskLevel::Risky) => ToolRiskAssessment::Known(ToolRiskLevel::Risky),
            _ if tc.name == "fs_remove" => classify_tool_risk_assessment(&tc.name, &tc.arguments),
            Some(risk) => ToolRiskAssessment::Known(risk),
            None => classify_tool_risk_assessment(&tc.name, &tc.arguments),
        };
        if matches!(assessment, ToolRiskAssessment::Known(ToolRiskLevel::Safe)) {
            let check_search = matches!(tc.name.as_str(), "rg" | "search")
                && context::credential_query(&tc.arguments.to_string());
            if !sensitive && !warned && !check_search {
                return None;
            }
            ToolRiskAssessment::NeedsModelReview {
                reason: "Check sensitive access and applicable skill warnings.".into(),
            }
        } else {
            assessment
        }
    };
    let mut request = make_request();
    if approval_manager.redact_for_review(&mut request, &tc.arguments) {
        request.review = Some(context::sensitive_review(&tc.name));
        return Some(request);
    }
    let requires_authorization = sensitive || matches!(assessment, ToolRiskAssessment::Known(ToolRiskLevel::Risky));
    request.model_review_reason = Some(match assessment {
        _ if sensitive => crate::approval::AUTHORIZATION_REQUIRED.into(),
        ToolRiskAssessment::Known(_) => crate::approval::AUTHORIZATION_REQUIRED.into(),
        ToolRiskAssessment::NeedsModelReview { reason } => reason,
    });
    let mut input = request.clone();
    if let Some(summary) = &edit_summary {
        input.args_summary = summary.to_string();
    } else {
        // Only cards are truncated. The host validates the project credential
        // separately. It cannot be used as evidence in a review or similarity grant.
        let mut args = tc.arguments.clone();
        if tc.name == "apps_call" {
            if let Some(map) = args.as_object_mut() {
                map.remove("devKey");
            }
            input.command_key = Some(command_key(&tc.name, &args));
        }
        input.args_summary = crate::approval::redacted_args_json(&args);
    }
    if context::contains_secret_value(edit_summary.as_ref().unwrap_or(&tc.arguments))
        || (sensitive && tc.name == "fetch" && tc.arguments["url"].as_str().is_some_and(|url| url.contains('@')))
    {
        request.review = Some(context::sensitive_review(&tc.name));
        return Some(request);
    }
    let incomplete = edit_summary.is_none() && input.verified_args().is_none();
    let finalize = |review: &mut ToolRiskReview| {
        if requires_authorization {
            review.risk = ToolRiskLevel::Risky;
        }
        if incomplete {
            review.risk = ToolRiskLevel::Risky;
            review.requires_human_approval = true;
            review.reason = "操作参数已脱敏，无法核验完整操作，需人工核对。".into();
        }
    };
    let review = match reviewer {
        Some(reviewer) => reviewer.review_with_context(&input, metadata, Some(approval_manager), finalize).await,
        None => ToolRiskReview {
            risk: ToolRiskLevel::Risky,
            reason: "未配置审查模型，需人工确认。".to_string(),
            concerns: vec!["请核对操作对象和影响范围。".to_string()],
            model: None,
            low_probability: None,
            decision: None,
            requires_human_approval: true,
            evidence_key: None,
            script_hash: None,
        },
    };
    request.risk = review.risk;
    request.review = Some(review);
    Some(request)
}

fn build_dynamic_tools(
    metadata: Option<serde_json::Value>,
    workspace_root: PathBuf,
    workspace_root_label: String,
    allow_host_absolute_paths: bool,
    im_bridge: Option<Arc<dyn ImFileBridge>>,
) -> DefaultToolRegistry {
    let mut registry = DefaultToolRegistry::new();
    let Some(bridge) = im_bridge else {
        return registry;
    };
    let platform = metadata
        .as_ref()
        .and_then(|value| value.get("platform"))
        .and_then(|value| value.as_str());
    if platform == Some("feishu") {
        register_im_tools(
            &mut registry,
            workspace_root,
            workspace_root_label,
            allow_host_absolute_paths,
            bridge,
        );
    }
    registry
}

/// Maximum byte length of a tool result returned inline.
/// Larger output is spilled to a temp file in `<data_dir>/tmp/`.
/// This const is the hard floor; the actual threshold comes from
/// [`CatAgent::overflow_bytes`] which is derived from the model profile.
const _OVERFLOW_THRESHOLD_DEFAULT: usize = 20_000;
const TOOL_OUTPUT_CHUNK_OVERHEAD_BYTES: usize = 512;
// Async mode keeps a short foreground wait so tools can go background quickly.
// Sync mode waits longer before treating a tool as timed out.
const DEFAULT_ASYNC_TOOL_FOREGROUND_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(10);
const DEFAULT_SYNC_TOOL_FOREGROUND_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(300);

fn tool_foreground_timeout(async_agent: bool) -> std::time::Duration {
    if let Some(timeout) = std::env::var("REMI_TOOL_FOREGROUND_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| *value > 0)
        .map(std::time::Duration::from_millis)
    {
        return timeout;
    }
    if async_agent {
        DEFAULT_ASYNC_TOOL_FOREGROUND_TIMEOUT
    } else {
        DEFAULT_SYNC_TOOL_FOREGROUND_TIMEOUT
    }
}

#[derive(Debug, Clone)]
struct CollectedToolResult {
    content: Content,
    preview: String,
    side_events: Vec<CatEvent>,
    context_operation: Option<ContextOperation>,
}

impl CollectedToolResult {
    fn text(text: impl Into<String>) -> Self {
        Self::from_content(Content::text(text.into()), Vec::new())
    }

    fn from_content(content: Content, side_events: Vec<CatEvent>) -> Self {
        Self {
            preview: preview_text_for_content(&content),
            content,
            side_events,
            context_operation: None,
        }
    }

    fn replace_content(self, content: Content) -> Self {
        let mut next = Self::from_content(content, self.side_events);
        next.context_operation = self.context_operation;
        next
    }

    fn completion_output_lines(&self, max_lines: usize) -> Vec<String> {
        self.preview
            .lines()
            .rev()
            .take(max_lines)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(str::to_string)
            .collect()
    }
}

enum ForegroundToolOutcome {
    Completed {
        call_id: String,
        collected: CollectedToolResult,
    },
    TimedOut {
        call_id: String,
        task_id: String,
    },
}

fn background_task_tool_result(task_id: &str, tool_name: &str) -> CollectedToolResult {
    CollectedToolResult::text(format!(
        "Tool `{tool_name}` exceeded the foreground wait threshold and has been moved to background execution.\n\
         task_id: {task_id}\n\
         Do not call the same tool again just to wait for this result, and do not continuously poll it. \
         The system will automatically send you the completed result and continue the session when it finishes. \
         You can work on unrelated user requests, other independent tasks, or patiently wait by doing nothing."
    ))
}

fn manual_task_tool_result(task_id: &str, tool_name: &str) -> CollectedToolResult {
    CollectedToolResult::text(format!(
        "Tool `{tool_name}` is still running in the background.\n\
         task_id: {task_id}\n\
         Use `tool_tasks` with action=get to inspect status/recent output, or action=cancel to cancel it."
    ))
}

fn preview_text_for_content(content: &Content) -> String {
    let text = content.text_content();
    if !text.is_empty() {
        return text;
    }

    match content {
        Content::Text(_) => String::new(),
        Content::Parts(parts) => {
            let mut image_count = 0usize;
            let mut audio_count = 0usize;
            let mut file_count = 0usize;

            for part in parts {
                match part {
                    ContentPart::Text { .. } => {}
                    ContentPart::ImageUrl { .. } | ContentPart::ImageBase64 { .. } => {
                        image_count += 1;
                    }
                    ContentPart::Audio { .. } => {
                        audio_count += 1;
                    }
                    ContentPart::File { .. } => {
                        file_count += 1;
                    }
                }
            }

            let mut segments = Vec::new();
            if image_count > 0 {
                segments.push(format!(
                    "{image_count} image{}",
                    if image_count == 1 { "" } else { "s" }
                ));
            }
            if audio_count > 0 {
                segments.push(format!(
                    "{audio_count} audio part{}",
                    if audio_count == 1 { "" } else { "s" }
                ));
            }
            if file_count > 0 {
                segments.push(format!(
                    "{file_count} file{}",
                    if file_count == 1 { "" } else { "s" }
                ));
            }

            if segments.is_empty() {
                String::new()
            } else {
                format!("[multimodal tool result: {}]", segments.join(", "))
            }
        }
    }
}

#[cfg(test)]
async fn collect_tool_results_parallel(
    results: Vec<(String, Result<BoxedToolResult, AgentError>)>,
    tool_names: &HashMap<String, String>,
    data_dir: &Path,
    overflow_bytes: usize,
    side_event_tx: Option<mpsc::UnboundedSender<CatEvent>>,
) -> Vec<(String, CollectedToolResult)> {
    let data_dir = data_dir.to_path_buf();
    let futures = results.into_iter().map(|(call_id, result)| {
        let data_dir = data_dir.clone();
        let side_event_tx = side_event_tx.clone();
        let tool_name = tool_names.get(&call_id).cloned().unwrap_or_default();
        async move {
            let collected = collect_result_with_overflow(
                result,
                &data_dir,
                overflow_bytes,
                side_event_tx,
                Some(call_id.as_str()),
                tool_name.as_str(),
                None,
            )
            .await;
            (call_id, collected)
        }
    });
    futures::future::join_all(futures).await
}

fn collect_tool_result_futures_with_timeout(
    results: Vec<(String, Result<BoxedToolResult, AgentError>)>,
    calls: &[ParsedToolCall],
    tool_names: &HashMap<String, String>,
    data_dir: &Path,
    overflow_bytes: usize,
    side_event_tx: Option<mpsc::UnboundedSender<CatEvent>>,
    tool_tasks: Arc<crate::tool_tasks::ToolTaskManager>,
    thread_id: String,
    run_id: String,
    app_id: Option<String>,
    mut task_cancellations: ToolExecutions,
    foreground_timeout: std::time::Duration,
    async_agent: bool,
) -> FuturesUnordered<LocalBoxFuture<'static, ForegroundToolOutcome>> {
    let data_dir = data_dir.to_path_buf();
    let call_args = calls
        .iter()
        .map(|call| (call.id.clone(), call.arguments.clone()))
        .collect::<HashMap<_, _>>();
    results
        .into_iter()
        .map(|(call_id, result)| {
            let data_dir = data_dir.clone();
            let side_event_tx = side_event_tx.clone();
            let tool_name = tool_names.get(&call_id).cloned().unwrap_or_default();
            let args = call_args
                .get(&call_id)
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let tool_tasks = Arc::clone(&tool_tasks);
            let thread_id = thread_id.clone();
            let run_id = run_id.clone();
            let app_id = app_id.clone();
            let (cancel, mut meter) = task_cancellations
                .remove(&call_id)
                .unwrap_or_else(|| (CancellationToken::new(), crate::usage::ToolMeter::start(&tool_name)));
            let execution_cancel = cancel.clone();
            async move {
                let collect_call_id = call_id.clone();
                let collect_tool_name = tool_name.clone();
                let task_id = tool_tasks
                    .start_with_app_id(
                        thread_id,
                        run_id,
                        call_id.clone(),
                        tool_name.clone(),
                        args,
                        cancel,
                        app_id,
                    )
                    .await
                    .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());
                let collect_task_id = task_id.clone();
                let collect_tool_tasks = Arc::clone(&tool_tasks);
                let (interaction_tx, mut interaction_rx) = tokio::sync::watch::channel(false);
                let collect = async move {
                    meter.resume();
                    // Keep the observer in the tracked collector so events continue
                    // to flow even if ordinary execution later goes background.
                    let result = result.map(|result| match result {
                        ToolResult::Output(output) => {
                            let mut pending = HashSet::new();
                            let observed: remi_agentloop::tool::BoxedToolStream = Box::pin(
                                output.map(move |out| {
                                    if let ToolOutput::SubSession(event) = &out {
                                        if let Some(event) = crate::cat_event_from_subagent_approval_marker(event) {
                                            track_pending_interaction(&event, &mut pending);
                                            interaction_tx.send_if_modified(|waiting| {
                                                let next = !pending.is_empty();
                                                if *waiting == next { return false; }
                                                *waiting = next;
                                                true
                                            });
                                        }
                                    }
                                    out
                                }),
                            );
                            ToolResult::Output(observed)
                        }
                        ToolResult::Interrupt(interrupt) => ToolResult::Interrupt(interrupt),
                    });
                    let interrupted = matches!(&result, Ok(ToolResult::Interrupt(_)));
                    let collected = collect_result(
                        result,
                        side_event_tx,
                        Some(collect_call_id.as_str()),
                        collect_tool_name.as_str(),
                        Some((collect_tool_tasks, collect_task_id)),
                    )
                    .await;
                    // Classify the original result before overflow replaces it with a summary.
                    meter.finish_result(interrupted || execution_cancel.is_cancelled(), &collected.preview);
                    let collected = apply_overflow(collected, &data_dir, overflow_bytes, &collect_tool_name).await;
                    (collect_call_id, collected)
                };
                let (completed_tx, mut completed_rx) =
                    oneshot::channel::<(String, CollectedToolResult)>();
                // The same tracked collector serves both modes. The caller
                // receives its result while it is still foreground, or
                // promotes the very same task after the wait threshold.
                spawn_tracked_tool_result(
                    task_id.clone(),
                    tool_name,
                    Arc::clone(&tool_tasks),
                    crate::usage::purpose("tool_model", collect).boxed_local(),
                    Some(completed_tx),
                );
                let timeout = tokio::time::sleep(foreground_timeout);
                tokio::pin!(timeout);
                let mut interaction_open = true;
                loop {
                    tokio::select! {
                        biased;
                        completed = &mut completed_rx => {
                            let (completed_call_id, collected) = completed.unwrap_or_else(|_| {
                                (
                                    call_id.clone(),
                                    CollectedToolResult::text("error: background tool task was cancelled"),
                                )
                            });
                            tool_tasks.remove_foreground(&task_id).await;
                            break ForegroundToolOutcome::Completed {
                                call_id: completed_call_id,
                                collected,
                            };
                        }
                        changed = interaction_rx.changed(), if interaction_open => {
                            interaction_open = changed.is_ok();
                            // Human response time is not tool execution time. Give
                            // execution a fresh window after the last response.
                            timeout.as_mut().reset(tokio::time::Instant::now() + foreground_timeout);
                        }
                        _ = &mut timeout, if !*interaction_rx.borrow() => {
                            tool_tasks.promote_to_background(&task_id, async_agent).await;
                            break ForegroundToolOutcome::TimedOut { call_id, task_id };
                        }
                    }
                }
            }
            .boxed_local()
        })
        .collect()
}

fn spawn_tracked_tool_result(
    task_id: String,
    tool_name: String,
    tool_tasks: Arc<crate::tool_tasks::ToolTaskManager>,
    future: LocalBoxFuture<'static, (String, CollectedToolResult)>,
    completed_tx: Option<oneshot::Sender<(String, CollectedToolResult)>>,
) {
    let task_manager = Arc::clone(&tool_tasks);
    let task_id_for_attach = task_id.clone();
    let future = crate::usage::inherit(future);
    let handle = tokio::task::spawn_local(async move {
        let started = Instant::now();
        let (call_id, collected) = future.await;
        let success = crate::tool_pretty::tool_success(&collected.preview);
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let completed_output = collected.completion_output_lines(20);
        // Live deltas are useful while the task is running, but once it has
        // completed the overflow-normalized final result is authoritative.
        // Replacing rather than appending also prevents completion
        // notifications from carrying both the raw deltas and the final
        // result.
        tool_tasks.replace_output(&task_id, completed_output).await;
        tracing::info!(
            task_id = %task_id,
            tool_name = %tool_name,
            success,
            elapsed_ms,
            "tool_task.completed"
        );
        if let Some(completed_tx) = completed_tx {
            let _ = completed_tx.send((call_id.clone(), collected.clone()));
        }
        let _ = tool_tasks
            .finish(&task_id, success, elapsed_ms, collected.preview.clone())
            .await;
    });
    tokio::task::spawn_local(async move {
        task_manager
            .attach_abort_handle(&task_id_for_attach, handle.abort_handle())
            .await;
        let _ = handle.await;
    });
}

fn spawn_background_side_event_forwarder(
    thread_id: String,
    tool_tasks: Arc<crate::tool_tasks::ToolTaskManager>,
    mut side_rx: mpsc::UnboundedReceiver<CatEvent>,
) {
    tokio::task::spawn_local(async move {
        while let Some(event) = side_rx.recv().await {
            tool_tasks
                .publish_side_event(thread_id.clone(), event)
                .await;
        }
    });
}

async fn collect_result(
    result: Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError>,
    side_event_tx: Option<mpsc::UnboundedSender<CatEvent>>,
    parent_tool_call_id: Option<&str>,
    tool_name: &str,
    output_task: Option<(Arc<crate::tool_tasks::ToolTaskManager>, String)>,
) -> CollectedToolResult {
    match result {
        Err(e) => CollectedToolResult::text(format!("error: {e}")),
        Ok(ToolResult::Interrupt(_)) => CollectedToolResult::text("interrupted"),
        Ok(ToolResult::Output(s)) => {
            let mut s = std::pin::pin!(s);
            let mut last = None;
            let mut delta_fallback = String::new();
            let mut side_events = Vec::new();
            let mut context_operation = None;
            while let Some(out) = s.next().await {
                match out {
                    ToolOutput::Result(c) => last = Some(c),
                    ToolOutput::Delta(delta) => {
                        // Some asynchronous tools only stream deltas and do
                        // not emit a terminal Result item. Preserve those
                        // deltas as the final tool result so the common
                        // overflow/chunking path below still applies.
                        delta_fallback.push_str(&delta);
                        if let Some((manager, task_id)) = output_task.as_ref() {
                            for line in delta.lines() {
                                if !line.is_empty() {
                                    manager.append_output(task_id, line.to_string()).await;
                                }
                            }
                        }
                        let event = CatEvent::ToolDelta {
                            id: parent_tool_call_id.unwrap_or_default().to_string(),
                            name: tool_name.to_string(),
                            delta,
                        };
                        if let Some(tx) = &side_event_tx {
                            let _ = tx.send(event);
                        } else {
                            side_events.push(event);
                        }
                    }
                    ToolOutput::SubSession(mut event) => {
                        if let Some(mut event) =
                            crate::cat_event_from_subagent_approval_marker(&event)
                        {
                            if let Some(parent) = parent_tool_call_id {
                                match &mut event {
                                    CatEvent::UserQuestionRequested(request)
                                    | CatEvent::UserQuestionUpdated(request) => {
                                        if request.tool_call_id.is_empty() {
                                            request.tool_call_id = parent.to_string();
                                        }
                                    }
                                    CatEvent::UserQuestionResolved { request, .. } => {
                                        if request.tool_call_id.is_empty() {
                                            request.tool_call_id = parent.to_string();
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(tx) = &side_event_tx {
                                let _ = tx.send(event);
                            } else {
                                side_events.push(event);
                            }
                            continue;
                        }
                        if event.parent_tool_call_id.is_empty() {
                            if let Some(parent) = parent_tool_call_id {
                                event.parent_tool_call_id = parent.to_string();
                            }
                        }
                        let event = CatEvent::SubSession(event);
                        if let Some(tx) = &side_event_tx {
                            let _ = tx.send(event);
                        } else {
                            side_events.push(event);
                        }
                    }
                    ToolOutput::Custom { event_type, extra } => {
                        if event_type == "remi.experimental_pty.screen" {
                            if let (Some((manager, task_id)), Some(screen)) =
                                (output_task.as_ref(), extra["screen"].as_str())
                            {
                                manager
                                    .replace_output(
                                        task_id,
                                        screen.lines().map(ToOwned::to_owned).collect(),
                                    )
                                    .await;
                            }
                            if let (Some(id), Some(screen)) =
                                (parent_tool_call_id, extra["screen"].as_str())
                            {
                                let event = CatEvent::ToolCallOutputSnapshot {
                                    id: id.to_string(),
                                    name: "bash".to_string(),
                                    screen: screen.to_string(),
                                    rows: extra["rows"].as_u64().unwrap_or(24) as u16,
                                    cols: extra["cols"].as_u64().unwrap_or(80) as u16,
                                };
                                if let Some(tx) = &side_event_tx {
                                    let _ = tx.send(event);
                                } else {
                                    side_events.push(event);
                                }
                            }
                        } else if event_type == "remi.context_compaction" {
                            if let Ok(event) = serde_json::from_value(extra) {
                                side_events.push(CatEvent::ContextCompaction(event));
                            }
                        }
                    }
                    ToolOutput::ContextOperation(operation) => {
                        if context_operation.replace(operation).is_some() {
                            return CollectedToolResult::text(
                                "error: multiple context operations emitted by one tool",
                            );
                        }
                    }
                }
            }
            let last = last.unwrap_or_else(|| Content::text(delta_fallback));
            let mut collected = CollectedToolResult::from_content(last, side_events);
            collected.context_operation = context_operation;
            collected
        }
    }
}

#[cfg(test)]
async fn collect_result_with_overflow(
    result: Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError>,
    data_dir: &Path,
    overflow_bytes: usize,
    side_event_tx: Option<mpsc::UnboundedSender<CatEvent>>,
    parent_tool_call_id: Option<&str>,
    tool_name: &str,
    output_task: Option<(Arc<crate::tool_tasks::ToolTaskManager>, String)>,
) -> CollectedToolResult {
    let collected = collect_result(
        result,
        side_event_tx,
        parent_tool_call_id,
        tool_name,
        output_task,
    )
    .await;
    apply_overflow(collected, data_dir, overflow_bytes, tool_name).await
}

async fn apply_overflow(collected: CollectedToolResult, data_dir: &Path, overflow_bytes: usize, tool_name: &str) -> CollectedToolResult {
    if collected.content.is_multimodal() {
        return collected;
    }

    let text = collected.content.text_content();
    if text.len() <= overflow_bytes {
        return collected.replace_content(Content::text(text));
    }

    let total = text.len();
    if tool_name == "fs_read" {
        return collected.replace_content(Content::text(fs_read_overflow_summary(
            total,
            overflow_bytes,
        )));
    }
    let content = match spill_tool_output_chunks(data_dir, &text, overflow_bytes).await {
        Ok(spill) => Content::text(spill.summary(total)),
        Err(_) => Content::text(text),
    };
    collected.replace_content(content)
}

fn fs_read_overflow_summary(total: usize, overflow_bytes: usize) -> String {
    let suggested = fs_read_safe_retry_length(overflow_bytes);
    format!(
        "[fs_read output too large ({total} bytes) — not saved to a temporary file]\n\
         Retry fs_read on the same path with a smaller length, for example length={suggested}, \
         and advance offset by the returned length until remaining=0."
    )
}

fn fs_read_safe_retry_length(overflow_bytes: usize) -> usize {
    overflow_bytes
        .saturating_sub(TOOL_OUTPUT_CHUNK_OVERHEAD_BYTES)
        .min(crate::tools::DEFAULT_FS_READ_LENGTH)
        .max(1)
}

#[derive(Debug, Clone)]
struct ToolOutputChunkSpill {
    spill_dir: PathBuf,
    part_count: usize,
    chunk_bytes: usize,
}

impl ToolOutputChunkSpill {
    fn summary(&self, total: usize) -> String {
        let width = part_number_width(self.part_count);
        let first = chunk_filename(1, self.part_count);
        let last = chunk_filename(self.part_count, self.part_count);
        let first_path = self.spill_dir.join(&first);
        let last_path = self.spill_dir.join(&last);
        format!(
            "[Output too large ({total} bytes) — split into {} chunk files under {}]\n\
             Each chunk is at most {} bytes; there is no complete single output file.\n\
             Read one chunk at a time, starting with path=\"{}\".\n\
             Continue in order through path=\"{}\". Do not concatenate or read the whole directory at once.\n\
             Filename pattern: part_<n>_of_<total>.txt with zero-padded {width}-digit numbers.",
            self.part_count,
            self.spill_dir.display(),
            self.chunk_bytes,
            first_path.display(),
            last_path.display()
        )
    }
}

async fn spill_tool_output_chunks(
    data_dir: &Path,
    text: &str,
    overflow_bytes: usize,
) -> std::io::Result<ToolOutputChunkSpill> {
    let chunk_bytes = tool_output_chunk_bytes(overflow_bytes);
    let chunks = split_utf8_chunks(text, chunk_bytes);
    let part_count = chunks.len().max(1);
    let dir_name = format!("tool_out_{}", uuid::Uuid::new_v4());
    let spill_dir = data_dir.join("tmp").join(&dir_name);
    tokio::fs::create_dir_all(&spill_dir).await?;

    for (index, chunk) in chunks.into_iter().enumerate() {
        let filename = chunk_filename(index + 1, part_count);
        tokio::fs::write(spill_dir.join(filename), chunk.as_bytes()).await?;
    }

    Ok(ToolOutputChunkSpill {
        spill_dir,
        part_count,
        chunk_bytes,
    })
}

fn tool_output_chunk_bytes(overflow_bytes: usize) -> usize {
    overflow_bytes
        .saturating_sub(TOOL_OUTPUT_CHUNK_OVERHEAD_BYTES)
        .min(crate::tools::DEFAULT_FS_READ_LENGTH)
        .max(1)
}

fn split_utf8_chunks(text: &str, max_bytes: usize) -> Vec<&str> {
    let max_bytes = max_bytes.max(1);
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut current = 0usize;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if current > start && next - start > max_bytes {
            chunks.push(&text[start..current]);
            start = index;
        }
        current = next;
    }
    if start < text.len() {
        chunks.push(&text[start..]);
    }
    chunks
}

fn chunk_filename(index: usize, total: usize) -> String {
    let width = part_number_width(total);
    format!("part_{index:0width$}_of_{total:0width$}.txt")
}

fn part_number_width(total: usize) -> usize {
    total.max(1).to_string().len().max(4)
}

fn make_side_events(tc: &ParsedToolCall, result_str: &str) -> Vec<CatEvent> {
    let mut evs = Vec::new();
    if let Some(ev) = skill::make_skill_event(tc, result_str) {
        evs.push(CatEvent::Skill(ev));
    }
    for ev in todo::make_todo_events(tc, result_str) {
        evs.push(CatEvent::Todo(ev));
    }
    evs
}

#[cfg(test)]
mod tests {
    use super::{
        append_tool_results_to_history, approval_request_for_tool, background_task_tool_result,
        collect_result, collect_result_with_overflow, collect_tool_result_futures_with_timeout,
        collect_tool_results_parallel, complete_interrupted_tool_results,
        complete_pending_tool_calls_in_state, execute_tools_with_task_cancellation,
        fs_read_overflow_summary, has_malformed_tool_calls, outer_thread_id_from_metadata,
        spawn_background_side_event_forwarder, split_utf8_chunks, steer_start_input,
        steer_start_input_after_tool_results, tool_foreground_timeout, tool_output_chunk_bytes,
        CatAgent, ForegroundToolOutcome, INTERRUPTED_TOOL_RESULT_ERROR,
    };
    use crate::approval::{ToolApprovalManager, ToolApprovalDecision};
    use crate::events::CatEvent;
    use crate::user_question::UserQuestionManager;
    use bot_runtime_core::ToolContext;
    use bot_runtime_core::{
        CoreSteerBatch, CoreSteerBehavior, CoreSteerInput, CoreSteerQueue, CoreSteerSource,
        CoreStreamOptions,
    };
    use futures::{stream, Stream, StreamExt};
    use remi_agentloop::prelude::{
        Agent, AgentError, AgentState, CancellationToken, Checkpoint, CheckpointStatus, Content,
        ContentPart, LoopInput, Message, ParsedToolCall, Role, StepConfig, ToolCallOutcome,
        ToolOutput, ToolResult,
    };
    use remi_agentloop::tool::{
        registry::DefaultToolRegistry, BoxedToolResult, BoxedToolStream, Tool,
    };
    use remi_agentloop::types::{FunctionCall, ToolCallMessage};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

    use crate::hooks::HookManager;

    fn test_root() -> PathBuf {
        std::env::temp_dir().join(format!("remi-agent-result-test-{}", uuid::Uuid::new_v4()))
    }

    fn test_hook_manager() -> Arc<HookManager> {
        HookManager::new(test_root(), test_root())
    }

    fn test_tool_tasks() -> Arc<crate::tool_tasks::ToolTaskManager> {
        crate::tool_tasks::ToolTaskManager::load(test_root()).unwrap()
    }

    fn test_tool_call_message(id: &str, name: &str) -> ToolCallMessage {
        ToolCallMessage {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: FunctionCall {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    fn test_parsed_tool_call(id: &str, name: &str) -> ParsedToolCall {
        ParsedToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: serde_json::json!({}),
        }
    }

    #[test]
    fn model_tool_surface_selects_discovery_after_allowlist_filtering() {
        let defs = [
            "search",
            "skill__search",
            "skill__get",
            "todo",
            "todo__add",
            "todo__list",
            "bash",
            "powershell",
        ]
        .iter()
        .map(|name| {
            serde_json::from_value(serde_json::json!({
                "type":"function","function":{"name":name,"description":"test",
                "parameters":{"type":"object"},"extra_prompt":null}
            }))
            .unwrap()
        })
        .collect::<Vec<remi_agentloop::tool::ToolDefinition>>();
        let local = DefaultToolRegistry::new();
        let dynamic = DefaultToolRegistry::new();
        let ctx = super::ToolDefinitionContext {
            thread_id: None,
            run_id: None,
            metadata: None,
            user_state: serde_json::Value::Null,
        };
        for (allowed, expected) in [
            (
                vec![
                    "search",
                    "skill__search",
                    "skill__get",
                    "todo",
                    "todo__add",
                    "todo__list",
                ],
                vec!["search", "skill__get", "todo"],
            ),
            (
                vec!["skill__search", "skill__get", "todo__add"],
                vec!["skill__search", "skill__get", "todo__add"],
            ),
        ] {
            let allowed = allowed.into_iter().map(str::to_string).collect::<Vec<_>>();
            let visible = super::merge_runtime_tool_definitions(
                &local,
                None,
                &dynamic,
                &ctx,
                &defs,
                Some(&allowed),
            );
            assert_eq!(
                visible
                    .iter()
                    .map(|d| d.function.name.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
        }
        let visible =
            super::merge_runtime_tool_definitions(&local, None, &dynamic, &ctx, &defs, None);
        assert!(!visible
            .iter()
            .any(|d| d.function.name == "skill__search" || d.function.name.starts_with("todo__")));
        for (backend, expected) in [("power_shell", "powershell"), ("wsl_bash", "bash")] {
            let ctx = super::ToolDefinitionContext {
                metadata: Some(serde_json::json!({
                    "host_context": {"desktopExecution": {"shellBackend": backend}}
                })),
                ..ctx.clone()
            };
            let visible = super::merge_runtime_tool_definitions(
                &local, None, &dynamic, &ctx, &defs, None,
            );
            let shells = visible.iter().map(|d| d.function.name.as_str())
                .filter(|name| matches!(*name, "bash" | "powershell"))
                .collect::<Vec<_>>();
            assert_eq!(shells, [expected]);
        }
    }
    #[test]
    fn malformed_model_tool_calls_are_rejected_before_dispatch() {
        assert!(!has_malformed_tool_calls(&[test_parsed_tool_call(
            "call-1",
            "agent__explorer"
        )]));
        assert!(has_malformed_tool_calls(&[
            test_parsed_tool_call("call-1", "agent__explorer"),
            test_parsed_tool_call("", ""),
        ]));
        assert!(has_malformed_tool_calls(&[test_parsed_tool_call(
            "call-2", "   "
        )]));
    }

    #[test]
    fn approval_request_uses_outer_thread_id_from_metadata() {
        let tc = ParsedToolCall {
            id: "call-1".to_string(),
            name: "manage_yourself".to_string(),
            arguments: serde_json::json!({"command": "profile list"}),
        };

        let request = approval_request_for_tool(
            &tc,
            "agentloop-inner-thread",
            "run-1",
            Some(&serde_json::json!({
                "thread_id": "tui-session-1",
                "platform": "tui",
                "app_id": "embedded-host"
            })),
        );

        assert_eq!(request.session_id, "tui-session-1");
        assert_eq!(request.platform.as_deref(), Some("tui"));
        assert_eq!(request.app_id.as_deref(), Some("embedded-host"));
    }

    #[test]
    fn background_task_uses_outer_thread_id_from_metadata() {
        assert_eq!(
            outer_thread_id_from_metadata(
                "agentloop-inner-thread",
                Some(&serde_json::json!({
                    "thread_id": "tui-session-1",
                    "platform": "tui"
                })),
            ),
            "tui-session-1"
        );
        assert_eq!(
            outer_thread_id_from_metadata(
                "agentloop-inner-thread",
                Some(&serde_json::json!({"thread_id": "   "})),
            ),
            "agentloop-inner-thread"
        );
    }

    #[test]
    fn tool_foreground_timeout_defaults_depend_on_mode_and_env_overrides() {
        let previous = std::env::var("REMI_TOOL_FOREGROUND_TIMEOUT_MS").ok();
        unsafe {
            std::env::remove_var("REMI_TOOL_FOREGROUND_TIMEOUT_MS");
        }
        assert_eq!(tool_foreground_timeout(true), Duration::from_secs(10));
        assert_eq!(tool_foreground_timeout(false), Duration::from_secs(300));

        unsafe {
            std::env::set_var("REMI_TOOL_FOREGROUND_TIMEOUT_MS", "2500");
        }
        assert_eq!(tool_foreground_timeout(true), Duration::from_millis(2500));
        assert_eq!(tool_foreground_timeout(false), Duration::from_millis(2500));

        unsafe {
            match previous {
                Some(value) => std::env::set_var("REMI_TOOL_FOREGROUND_TIMEOUT_MS", value),
                None => std::env::remove_var("REMI_TOOL_FOREGROUND_TIMEOUT_MS"),
            }
        }
    }

    #[test]
    fn background_task_tool_result_only_reports_existing_task() {
        let result = background_task_tool_result("task-1", "bash").preview;
        assert!(result.contains(
            "Tool `bash` exceeded the foreground wait threshold and has been moved to background execution."
        ));
        assert!(result.contains("task_id: task-1"));
        assert!(result.contains("Do not call the same tool again"));
        assert!(result.contains("automatically send you the completed result"));
        assert!(crate::runtime::ASYNC_TOOL_SYSTEM_PROMPT.contains(
            "When a tool call exceeds the foreground wait threshold, it is moved to background execution and returns a `task_id`."
        ));
        assert!(crate::runtime::ASYNC_TOOL_SYSTEM_PROMPT.contains("automatically send"));
        assert!(!crate::runtime::ASYNC_TOOL_SYSTEM_PROMPT.contains("Background sub-agent"));
    }

    #[test]
    fn interrupted_tool_completion_fills_only_missing_results() {
        let mut state = AgentState::new(StepConfig::new("test-model"));
        state.messages = vec![
            Message::assistant_with_tool_calls(
                "",
                vec![
                    test_tool_call_message("call-1", "read"),
                    test_tool_call_message("call-2", "write"),
                    test_tool_call_message("call-3", "search"),
                ],
                None,
            ),
            Message::tool_result("call-1", "done"),
        ];
        let mut outcomes = vec![ToolCallOutcome::Error {
            tool_call_id: "call-2".to_string(),
            tool_name: "write".to_string(),
            error: "already failed".to_string(),
        }];
        let tool_calls = vec![
            test_parsed_tool_call("call-1", "read"),
            test_parsed_tool_call("call-2", "write"),
            test_parsed_tool_call("call-3", "search"),
        ];

        complete_interrupted_tool_results(&mut state, &tool_calls, &mut outcomes);
        complete_interrupted_tool_results(&mut state, &tool_calls, &mut Vec::new());

        let result_ids = state
            .messages
            .iter()
            .filter_map(|message| message.tool_call_id.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(result_ids, vec!["call-1", "call-2", "call-3"]);
        assert!(state
            .messages
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("call-3")
                && message
                    .content
                    .text_content()
                    .contains(INTERRUPTED_TOOL_RESULT_ERROR)));
    }

    #[test]
    fn pending_tool_call_completion_inserts_result_before_next_message() {
        let mut state = AgentState::new(StepConfig::new("test-model"));
        state.messages = vec![
            Message::assistant_with_tool_calls(
                "",
                vec![test_tool_call_message("call-1", "read")],
                None,
            ),
            Message::user("next"),
        ];

        complete_pending_tool_calls_in_state(&mut state);

        assert_eq!(state.messages.len(), 3);
        assert_eq!(state.messages[1].role, Role::Tool);
        assert_eq!(state.messages[1].tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(state.messages[2].role, Role::User);
    }

    #[test]
    fn append_tool_results_to_history_does_not_duplicate_existing_result() {
        let mut messages = vec![
            Message::assistant_with_tool_calls(
                "",
                vec![test_tool_call_message("call-1", "read")],
                None,
            ),
            Message::tool_result("call-1", "done"),
        ];

        append_tool_results_to_history(
            &mut messages,
            vec![ToolCallOutcome::Result {
                tool_call_id: "call-1".to_string(),
                tool_name: "read".to_string(),
                content: Content::text("duplicate"),
            }],
        );

        assert_eq!(
            messages
                .iter()
                .filter(|message| message.tool_call_id.as_deref() == Some("call-1"))
                .count(),
            1
        );
    }

    fn test_steer_batch(text: &str) -> CoreSteerBatch {
        CoreSteerBatch {
            ids: vec!["steer-1".to_string()],
            content: Content::text(text),
            preview: text.to_string(),
            count: 1,
            message_metadata: None,
            user_name: None,
            sources: vec![CoreSteerSource::User],
        }
    }

    #[test]
    fn steer_start_input_closes_pending_tool_calls_before_user_message() {
        let mut state = AgentState::new(StepConfig::new("test-model"));
        state.messages = vec![Message::assistant_with_tool_calls(
            "",
            vec![test_tool_call_message("call-1", "read")],
            None,
        )];

        let input = steer_start_input(state, test_steer_batch("steer"));

        match input {
            LoopInput::Start {
                history, message, ..
            } => {
                assert_eq!(history.len(), 2);
                assert_eq!(history[1].role, Role::Tool);
                assert_eq!(history[1].tool_call_id.as_deref(), Some("call-1"));
                assert!(history[1]
                    .content
                    .text_content()
                    .contains(INTERRUPTED_TOOL_RESULT_ERROR));
                assert_eq!(message.content.text_content(), "steer");
            }
            other => panic!("expected start input, got {other:?}"),
        }
    }

    #[test]
    fn steer_start_input_replaces_tool_context_with_new_message_context() {
        let mut state = AgentState::new(StepConfig::new("test-model"));
        state.config.metadata = Some(serde_json::json!({
            "thread_id": "session",
            "message_id": "old-message",
            "sender_user_id": "old-sender",
            "im_attachments": "old-attachment",
            "host_context": {"scope":"old"},
        }));
        let mut batch = test_steer_batch("read new attachment");
        batch.message_metadata = Some(serde_json::json!({
            "message_id": "new-message",
            "sender_user_id": "new-sender",
            "im_attachments": [{"key": "new-file", "name": "new.txt"}],
            "host_context": {"scope":"new"},
        }));
        batch.user_name = Some("New Sender".into());

        let input = steer_start_input(state, batch);
        match input {
            LoopInput::Start {
                metadata, message, ..
            } => {
                let metadata = metadata.expect("runtime metadata");
                assert_eq!(metadata["thread_id"], "session");
                assert_eq!(metadata["message_id"], "new-message");
                assert_eq!(metadata["sender_user_id"], "new-sender");
                assert_eq!(metadata["sender_username"], "New Sender");
                assert_eq!(metadata["im_attachments"][0]["key"], "new-file");
                assert_eq!(metadata["host_context"]["scope"], "new");
                assert_eq!(message.name.as_deref(), Some("New Sender"));
            }
            other => panic!("expected start input, got {other:?}"),
        }
    }

    #[test]
    fn background_steer_keeps_channel_but_clears_previous_sender() {
        let mut state = AgentState::new(StepConfig::new("test-model"));
        state.config.metadata = Some(serde_json::json!({
            "thread_id": "session",
            "platform": "feishu",
            "app_id": "app",
            "host_context": {"scope":"accepted"},
            "sender_user_id": "old-sender",
            "im_attachments": "old-attachment",
        }));
        let mut batch = test_steer_batch("background result");
        batch.sources = vec![CoreSteerSource::BackgroundToolCompletion];
        let input = steer_start_input(state, batch);
        match input {
            LoopInput::Start { metadata, .. } => {
                let metadata = metadata.expect("runtime metadata");
                assert_eq!(metadata["platform"], "feishu");
                assert_eq!(metadata["app_id"], "app");
                assert_eq!(metadata["host_context"]["scope"], "accepted");
                assert!(metadata.get("sender_user_id").is_none());
                assert!(metadata.get("im_attachments").is_none());
            }
            other => panic!("expected start input, got {other:?}"),
        }
    }

    #[test]
    fn steer_after_tool_results_preserves_results_and_closes_remaining_calls() {
        let mut state = AgentState::new(StepConfig::new("test-model"));
        state.messages = vec![Message::assistant_with_tool_calls(
            "",
            vec![
                test_tool_call_message("call-1", "read"),
                test_tool_call_message("call-2", "write"),
            ],
            None,
        )];
        let results = vec![ToolCallOutcome::Result {
            tool_call_id: "call-1".to_string(),
            tool_name: "read".to_string(),
            content: Content::text("done"),
        }];

        let input = steer_start_input_after_tool_results(state, results, test_steer_batch("steer"));

        match input {
            LoopInput::Start { history, .. } => {
                let result_messages = history
                    .iter()
                    .filter_map(|message| {
                        Some((
                            message.tool_call_id.as_deref()?,
                            message.content.text_content(),
                        ))
                    })
                    .collect::<Vec<_>>();
                assert_eq!(result_messages.len(), 2);
                assert!(result_messages
                    .iter()
                    .any(|(id, text)| *id == "call-1" && text == "done"));
                assert!(result_messages.iter().any(|(id, text)| {
                    *id == "call-2" && text.contains(INTERRUPTED_TOOL_RESULT_ERROR)
                }));
            }
            other => panic!("expected start input, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn multimodal_results_are_preserved_for_resume() {
        let root = test_root();
        let content = Content::parts(vec![
            ContentPart::text("image summary"),
            ContentPart::image_url("data:image/png;base64,abc"),
        ]);
        let collected = collect_result_with_overflow(
            Ok(ToolResult::Output(stream::iter(vec![ToolOutput::Result(
                content.clone(),
            )]))),
            &root,
            8,
            None,
            None,
            "",
            None,
        )
        .await;

        assert_eq!(collected.preview, "image summary");
        match collected.content {
            Content::Parts(parts) => {
                assert!(matches!(
                    parts.get(1),
                    Some(ContentPart::ImageUrl { image_url })
                        if image_url.url == "data:image/png;base64,abc"
                ));
            }
            other => panic!("expected multimodal content, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn large_text_results_spill_to_chunk_files() {
        let root = test_root();
        let text = "x".repeat(64);
        let collected = collect_result_with_overflow(
            Ok(ToolResult::Output(stream::iter(vec![ToolOutput::text(
                text.clone(),
            )]))),
            &root,
            8,
            None,
            None,
            "",
            None,
        )
        .await;

        let preview = collected.preview;
        assert!(preview.contains("[Output too large (64 bytes)"));
        assert!(preview.contains("split into 64 chunk files"));
        assert!(preview.contains("there is no complete single output file"));
        assert!(matches!(collected.content, Content::Text(ref text) if text == &preview));

        let mut entries = tokio::fs::read_dir(root.join("tmp"))
            .await
            .expect("tmp dir should exist after overflow spill");
        let spill_dir = entries
            .next_entry()
            .await
            .expect("tmp dir should be readable")
            .expect("chunk spill dir should exist")
            .path();
        assert!(spill_dir.is_dir());
        assert!(entries
            .next_entry()
            .await
            .expect("tmp dir should be readable")
            .is_none());

        let mut part_entries = tokio::fs::read_dir(&spill_dir)
            .await
            .expect("spill dir should be readable");
        let mut parts = Vec::new();
        while let Some(entry) = part_entries
            .next_entry()
            .await
            .expect("spill dir entry should be readable")
        {
            parts.push(entry.path());
        }
        parts.sort();
        assert_eq!(parts.len(), 64);
        assert_eq!(
            parts[0].file_name().and_then(|name| name.to_str()),
            Some("part_0001_of_0064.txt")
        );
        assert_eq!(
            parts[63].file_name().and_then(|name| name.to_str()),
            Some("part_0064_of_0064.txt")
        );
        assert!(preview.contains(&format!("path=\"{}\"", parts[0].display())));
        assert!(preview.contains(&format!("path=\"{}\"", parts[63].display())));

        let mut reconstructed = String::new();
        for part in parts {
            let chunk = tokio::fs::read_to_string(&part)
                .await
                .expect("chunk should be readable");
            assert!(chunk.len() <= tool_output_chunk_bytes(8));
            reconstructed.push_str(&chunk);
        }
        assert_eq!(reconstructed, text);
        assert!(tokio::fs::metadata(spill_dir.with_extension("txt"))
            .await
            .is_err());
    }

    #[test]
    fn split_utf8_chunks_preserves_character_boundaries() {
        let text = "a你b🙂c";
        let chunks = split_utf8_chunks(text, 4);

        assert_eq!(chunks.concat(), text);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 4));
        assert_eq!(chunks, vec!["a你", "b", "🙂", "c"]);
    }

    #[tokio::test]
    async fn fs_read_overflow_returns_retry_hint_without_spilling_file() {
        let root = test_root();
        let collected = collect_result_with_overflow(
            Ok(ToolResult::Output(stream::iter(vec![ToolOutput::text(
                "x".repeat(64),
            )]))),
            &root,
            8,
            None,
            None,
            "fs_read",
            None,
        )
        .await;

        let preview = collected.preview;
        assert!(preview.contains("[fs_read output too large (64 bytes)"));
        assert!(preview.contains("not saved to a temporary file"));
        assert!(preview.contains("Retry fs_read"));
        assert_eq!(preview, fs_read_overflow_summary(64, 8));
        assert!(tokio::fs::metadata(root.join("tmp")).await.is_err());
    }

    fn delayed_boxed_result(
        label: &'static str,
        delay: Duration,
    ) -> Result<BoxedToolResult, remi_agentloop::prelude::AgentError> {
        let output: BoxedToolStream = Box::pin(async_stream::stream! {
            tokio::time::sleep(delay).await;
            yield ToolOutput::text(label);
        });
        Ok(ToolResult::Output(output))
    }

    #[tokio::test]
    async fn tool_result_streams_are_collected_in_parallel() {
        let root = test_root();
        let started = Instant::now();
        let tool_names = HashMap::from([
            ("call_a".to_string(), "lazy_wait".to_string()),
            ("call_b".to_string(), "lazy_wait".to_string()),
        ]);
        let results = collect_tool_results_parallel(
            vec![
                (
                    "call_a".to_string(),
                    delayed_boxed_result("a", Duration::from_millis(300)),
                ),
                (
                    "call_b".to_string(),
                    delayed_boxed_result("b", Duration::from_millis(300)),
                ),
            ],
            &tool_names,
            &root,
            8_192,
            None,
        )
        .await;

        assert_eq!(results.len(), 2);
        assert!(started.elapsed() < Duration::from_millis(550));
        assert_eq!(results[0].1.preview, "a");
        assert_eq!(results[1].1.preview, "b");
    }

    #[tokio::test]
    async fn sub_session_events_are_forwarded_before_tool_result_completes() {
        let root = test_root();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let output: BoxedToolStream = Box::pin(async_stream::stream! {
            yield ToolOutput::SubSession(remi_agentloop::prelude::SubSessionEvent::new(
                "",
                remi_agentloop::prelude::ThreadId("sub-thread".to_string()),
                remi_agentloop::prelude::RunId("sub-run".to_string()),
                "coder",
                None,
                1,
                remi_agentloop::prelude::ProtocolEvent::ToolCallStart {
                    id: "sub-call".to_string(),
                    name: "fs_ls".to_string(),
                },
            ));
            tokio::time::sleep(Duration::from_millis(200)).await;
            yield ToolOutput::text("done");
        });
        let tool_names = HashMap::from([("call".to_string(), "sub_agent".to_string())]);
        let mut collect_fut = std::pin::pin!(collect_tool_results_parallel(
            vec![("call".to_string(), Ok(ToolResult::Output(output)))],
            &tool_names,
            &root,
            8_192,
            Some(tx),
        ));

        let side_event = tokio::select! {
            Some(event) = rx.recv() => event,
            _ = &mut collect_fut => panic!("tool collection completed before side event"),
        };
        assert!(matches!(
            side_event,
            CatEvent::SubSession(event) if event.parent_tool_call_id == "call"
        ));

        let results = collect_fut.await;
        assert_eq!(results[0].1.preview, "done");
        assert!(results[0].1.side_events.is_empty());
    }

    #[tokio::test]
    async fn tool_output_delta_streams_as_identified_tool_side_event() {
        let root = test_root();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let output = futures::stream::iter(vec![
            ToolOutput::Delta("part 1".to_string()),
            ToolOutput::Delta("part 2".to_string()),
            ToolOutput::text("part 1part 2"),
        ]);
        let collected = collect_result_with_overflow(
            Ok(ToolResult::Output(output)),
            &root,
            8_192,
            Some(tx),
            Some("call"),
            "agent__worker",
            None,
        )
        .await;

        assert_eq!(collected.preview, "part 1part 2");
        assert!(collected.side_events.is_empty());
        assert!(matches!(
            rx.try_recv(),
            Ok(CatEvent::ToolDelta {id,name,delta}) if id == "call" && name == "agent__worker" && delta == "part 1"
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(CatEvent::ToolDelta {id,name,delta}) if id == "call" && name == "agent__worker" && delta == "part 2"
        ));
    }

    #[tokio::test]
    async fn pty_snapshot_streams_with_parent_tool_identity() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let output = futures::stream::iter(vec![
            ToolOutput::custom(
                "remi.experimental_pty.screen",
                serde_json::json!({"screen": "READY", "rows": 24, "cols": 80}),
            ),
            ToolOutput::text("READY\n\n[PTY exited with code 0]"),
        ]);
        let collected = collect_result(
            Ok(ToolResult::Output(output)),
            Some(tx),
            Some("bash-call"),
            "bash",
            None,
        )
        .await;

        assert!(collected.side_events.is_empty());
        assert!(matches!(
            rx.try_recv(),
            Ok(CatEvent::ToolCallOutputSnapshot {
                id,
                name,
                screen,
                rows: 24,
                cols: 80,
            }) if id == "bash-call" && name == "bash" && screen == "READY"
        ));
    }

    #[tokio::test]
    async fn delta_only_background_result_uses_overflow_chunking() {
        let root = test_root();
        let output = futures::stream::iter(vec![
            ToolOutput::Delta("x".repeat(32)),
            ToolOutput::Delta("y".repeat(32)),
        ]);
        let collected = collect_result_with_overflow(
            Ok(ToolResult::Output(output)),
            &root,
            8,
            None,
            Some("call"),
            "agent__worker",
            None,
        )
        .await;

        assert!(collected.preview.contains("[Output too large (64 bytes)"));
        assert!(collected.preview.contains("split into 64 chunk files"));
        assert!(matches!(
            collected.content,
            Content::Text(ref text) if text == &collected.preview
        ));
    }

    struct ParallelToolInnerAgent;

    impl Agent for ParallelToolInnerAgent {
        type Request = LoopInput;
        type Response = remi_agentloop::types::AgentEvent;
        type Error = AgentError;

        async fn chat(
            &self,
            _ctx: bot_runtime_core::ChatCtx,
            req: Self::Request,
        ) -> Result<impl Stream<Item = Self::Response>, Self::Error> {
            match req {
                LoopInput::Start { .. } => Ok(stream::iter(vec![
                    remi_agentloop::types::AgentEvent::NeedToolExecution {
                        state: AgentState::new(StepConfig::new("test-model")),
                        tool_calls: vec![
                            ParsedToolCall {
                                id: "call_a".to_string(),
                                name: "lazy_wait".to_string(),
                                arguments: serde_json::json!({ "label": "a" }),
                            },
                            ParsedToolCall {
                                id: "call_b".to_string(),
                                name: "lazy_wait".to_string(),
                                arguments: serde_json::json!({ "label": "b" }),
                            },
                        ],
                        completed_results: vec![],
                    },
                ])),
                LoopInput::Resume { results, .. } => {
                    let labels = results
                        .iter()
                        .filter_map(|result| match result {
                            ToolCallOutcome::Result { content, .. } => Some(content.text_content()),
                            ToolCallOutcome::Error { .. } => None,
                        })
                        .collect::<Vec<_>>()
                        .join(",");
                    Ok(stream::iter(vec![
                        remi_agentloop::types::AgentEvent::TextDelta(labels),
                        remi_agentloop::types::AgentEvent::Done,
                    ]))
                }
            }
        }
    }

    struct MissingToolInnerAgent;

    impl Agent for MissingToolInnerAgent {
        type Request = LoopInput;
        type Response = remi_agentloop::types::AgentEvent;
        type Error = AgentError;

        async fn chat(
            &self,
            _ctx: bot_runtime_core::ChatCtx,
            req: Self::Request,
        ) -> Result<impl Stream<Item = Self::Response>, Self::Error> {
            match req {
                LoopInput::Start { .. } => Ok(stream::iter(vec![
                    remi_agentloop::types::AgentEvent::NeedToolExecution {
                        state: AgentState::new(StepConfig::new("test-model")),
                        tool_calls: vec![ParsedToolCall {
                            id: "read-call".to_string(),
                            name: "read".to_string(),
                            arguments: serde_json::json!({
                                "path": "/home/skye/remi-cat/.remi-cat/agents/explorer.md"
                            }),
                        }],
                        completed_results: vec![],
                    },
                ])),
                LoopInput::Resume { results, .. } => {
                    let error = results
                        .iter()
                        .find_map(|result| match result {
                            ToolCallOutcome::Error { error, .. } => Some(error.clone()),
                            ToolCallOutcome::Result { .. } => None,
                        })
                        .unwrap_or_default();
                    Ok(stream::iter(vec![
                        remi_agentloop::types::AgentEvent::TextDelta(error),
                        remi_agentloop::types::AgentEvent::Done,
                    ]))
                }
            }
        }
    }

    struct DisallowedToolInnerAgent;

    impl Agent for DisallowedToolInnerAgent {
        type Request = LoopInput;
        type Response = remi_agentloop::types::AgentEvent;
        type Error = AgentError;

        async fn chat(
            &self,
            _ctx: bot_runtime_core::ChatCtx,
            req: Self::Request,
        ) -> Result<impl Stream<Item = Self::Response>, Self::Error> {
            match req {
                LoopInput::Start { .. } => Ok(stream::iter(vec![
                    remi_agentloop::types::AgentEvent::NeedToolExecution {
                        state: AgentState::new(StepConfig::new("test-model")),
                        tool_calls: vec![ParsedToolCall {
                            id: "instant-call".to_string(),
                            name: "instant".to_string(),
                            arguments: serde_json::json!({}),
                        }],
                        completed_results: vec![],
                    },
                ])),
                LoopInput::Resume { results, .. } => {
                    let error = results
                        .iter()
                        .find_map(|result| match result {
                            ToolCallOutcome::Error { error, .. } => Some(error.clone()),
                            ToolCallOutcome::Result { .. } => None,
                        })
                        .unwrap_or_default();
                    Ok(stream::iter(vec![
                        remi_agentloop::types::AgentEvent::TextDelta(error),
                        remi_agentloop::types::AgentEvent::Done,
                    ]))
                }
            }
        }
    }

    struct ApprovalDeniedInnerAgent;

    impl Agent for ApprovalDeniedInnerAgent {
        type Request = LoopInput;
        type Response = remi_agentloop::types::AgentEvent;
        type Error = AgentError;

        async fn chat(
            &self,
            _ctx: bot_runtime_core::ChatCtx,
            req: Self::Request,
        ) -> Result<impl Stream<Item = Self::Response>, Self::Error> {
            match req {
                LoopInput::Start { metadata, .. } => {
                    let mut state = AgentState::new(StepConfig::new("test-model"));
                    state.config.metadata = metadata;
                    Ok(stream::iter(vec![
                        remi_agentloop::types::AgentEvent::NeedToolExecution {
                            state,
                            tool_calls: vec![ParsedToolCall {
                                id: "send-call".to_string(),
                                name: "danger_send".to_string(),
                                arguments: serde_json::json!({ "message": "hello" }),
                            }],
                            completed_results: vec![],
                        },
                    ]))
                }
                LoopInput::Resume { .. } => Ok(stream::iter(vec![
                    remi_agentloop::types::AgentEvent::TextDelta(
                        "resumed after denial".to_string(),
                    ),
                    remi_agentloop::types::AgentEvent::Done,
                ])),
            }
        }
    }

    struct RiskySendTool;

    impl Tool for RiskySendTool {
        fn name(&self) -> &str {
            "danger_send"
        }

        fn description(&self) -> &str {
            "A high-risk test send tool."
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "message": { "type": "string" }
                }
            })
        }

        async fn execute(
            &self,
            _arguments: serde_json::Value,
            _resume: Option<remi_agentloop::types::ResumePayload>,
            _ctx: ToolContext,
        ) -> Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError> {
            Ok(ToolResult::Output(stream::iter(vec![ToolOutput::text(
                "should not execute",
            )])))
        }
    }

    struct LazyWaitTool;

    impl Tool for LazyWaitTool {
        fn name(&self) -> &str {
            "lazy_wait"
        }

        fn description(&self) -> &str {
            "Waits before returning the supplied label."
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "label": { "type": "string" },
                    "delay_ms": { "type": "integer" }
                },
                "required": ["label"]
            })
        }

        async fn execute(
            &self,
            arguments: serde_json::Value,
            _resume: Option<remi_agentloop::types::ResumePayload>,
            _ctx: ToolContext,
        ) -> Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError> {
            let label = arguments
                .get("label")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_string();
            let delay_ms = arguments
                .get("delay_ms")
                .and_then(|value| value.as_u64())
                .unwrap_or(300);
            Ok(ToolResult::Output(async_stream::stream! {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                yield ToolOutput::text(label);
            }))
        }
    }

    struct StaggeredParallelToolInnerAgent;

    impl Agent for StaggeredParallelToolInnerAgent {
        type Request = LoopInput;
        type Response = remi_agentloop::types::AgentEvent;
        type Error = AgentError;

        async fn chat(
            &self,
            _ctx: bot_runtime_core::ChatCtx,
            req: Self::Request,
        ) -> Result<impl Stream<Item = Self::Response>, Self::Error> {
            match req {
                LoopInput::Start { .. } => Ok(stream::iter(vec![
                    remi_agentloop::types::AgentEvent::NeedToolExecution {
                        state: AgentState::new(StepConfig::new("test-model")),
                        tool_calls: vec![
                            ParsedToolCall {
                                id: "fast-call".to_string(),
                                name: "lazy_wait".to_string(),
                                arguments: serde_json::json!({ "label": "fast", "delay_ms": 50 }),
                            },
                            ParsedToolCall {
                                id: "slow-call".to_string(),
                                name: "lazy_wait".to_string(),
                                arguments: serde_json::json!({ "label": "slow", "delay_ms": 300 }),
                            },
                        ],
                        completed_results: vec![],
                    },
                ])),
                LoopInput::Resume { .. } => {
                    Ok(stream::iter(vec![remi_agentloop::types::AgentEvent::Done]))
                }
            }
        }
    }

    struct EndlessToolInnerAgent;

    impl Agent for EndlessToolInnerAgent {
        type Request = LoopInput;
        type Response = remi_agentloop::types::AgentEvent;
        type Error = AgentError;

        async fn chat(
            &self,
            _ctx: bot_runtime_core::ChatCtx,
            req: Self::Request,
        ) -> Result<impl Stream<Item = Self::Response>, Self::Error> {
            let state = match req {
                LoopInput::Start { metadata, .. } => {
                    let mut state = AgentState::new(StepConfig::new("test-model"));
                    state.config.metadata = metadata;
                    state
                }
                LoopInput::Resume { state, .. } => state,
            };
            Ok(stream::iter(vec![
                remi_agentloop::types::AgentEvent::NeedToolExecution {
                    state,
                    tool_calls: vec![ParsedToolCall {
                        id: uuid::Uuid::new_v4().to_string(),
                        name: "instant".to_string(),
                        arguments: serde_json::json!({}),
                    }],
                    completed_results: vec![],
                },
            ]))
        }
    }

    struct InstantTool;

    impl Tool for InstantTool {
        fn name(&self) -> &str {
            "instant"
        }

        fn description(&self) -> &str {
            "Returns immediately."
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        async fn execute(
            &self,
            _arguments: serde_json::Value,
            _resume: Option<remi_agentloop::types::ResumePayload>,
            _ctx: ToolContext,
        ) -> Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError> {
            Ok(ToolResult::Output(stream::iter(vec![ToolOutput::text(
                "ok",
            )])))
        }
    }

    struct SteerDuringToolInnerAgent;

    impl Agent for SteerDuringToolInnerAgent {
        type Request = LoopInput;
        type Response = remi_agentloop::types::AgentEvent;
        type Error = AgentError;

        async fn chat(
            &self,
            _ctx: bot_runtime_core::ChatCtx,
            req: Self::Request,
        ) -> Result<impl Stream<Item = Self::Response>, Self::Error> {
            match req {
                LoopInput::Start {
                    message,
                    history,
                    extra_tools,
                    ..
                } if message.content.text_content().contains("while-tool steer") => {
                    assert!(
                        history.iter().any(|message| {
                            message.tool_call_id.as_deref() == Some("steer-call")
                                && message.content.text_content() == "tool done"
                        }),
                        "tool result should be materialized into history before steer turn"
                    );
                    assert!(
                        extra_tools
                            .iter()
                            .any(|definition| definition.function.name == "instant"),
                        "steer turn should retain injected tool definitions"
                    );
                    Ok(stream::iter(vec![
                        remi_agentloop::types::AgentEvent::TextDelta("steered".to_string()),
                        remi_agentloop::types::AgentEvent::Done,
                    ]))
                }
                LoopInput::Start { .. } => {
                    let mut state = AgentState::new(StepConfig::new("test-model"));
                    state.messages = vec![Message::assistant_with_tool_calls(
                        "",
                        vec![ToolCallMessage {
                            id: "steer-call".to_string(),
                            call_type: "function".to_string(),
                            function: FunctionCall {
                                name: "instant".to_string(),
                                arguments: "{}".to_string(),
                            },
                        }],
                        None,
                    )];
                    Ok(stream::iter(vec![
                        remi_agentloop::types::AgentEvent::NeedToolExecution {
                            state,
                            tool_calls: vec![ParsedToolCall {
                                id: "steer-call".to_string(),
                                name: "instant".to_string(),
                                arguments: serde_json::json!({}),
                            }],
                            completed_results: vec![],
                        },
                    ]))
                }
                LoopInput::Resume { .. } => {
                    panic!("tool-gap steer should start a steer turn instead of resuming")
                }
            }
        }
    }

    struct SteerPushingTool {
        queue: Arc<CoreSteerQueue>,
    }

    impl Tool for SteerPushingTool {
        fn name(&self) -> &str {
            "instant"
        }

        fn description(&self) -> &str {
            "Queues steer while the tool is running."
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        async fn execute(
            &self,
            _arguments: serde_json::Value,
            _resume: Option<remi_agentloop::types::ResumePayload>,
            _ctx: ToolContext,
        ) -> Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError> {
            self.queue.push(CoreSteerInput {
                id: "queued-while-tool".to_string(),
                content: Content::text("while-tool steer"),
                preview: "while-tool steer".to_string(),
                message_metadata: None,
                user_name: None,
                source: CoreSteerSource::User,
            });
            Ok(ToolResult::Output(stream::iter(vec![ToolOutput::text(
                "tool done",
            )])))
        }
    }

    struct UsageThenDoneInnerAgent;

    impl Agent for UsageThenDoneInnerAgent {
        type Request = LoopInput;
        type Response = remi_agentloop::types::AgentEvent;
        type Error = AgentError;

        async fn chat(
            &self,
            _ctx: bot_runtime_core::ChatCtx,
            _req: Self::Request,
        ) -> Result<impl Stream<Item = Self::Response>, Self::Error> {
            Ok(stream::iter(vec![
                remi_agentloop::types::AgentEvent::Usage {
                    prompt_tokens: 12,
                    completion_tokens: 3,
                },
                remi_agentloop::types::AgentEvent::TextDelta("ok".to_string()),
                remi_agentloop::types::AgentEvent::Done,
            ]))
        }
    }

    struct CancelledWithCheckpointInnerAgent;

    impl Agent for CancelledWithCheckpointInnerAgent {
        type Request = LoopInput;
        type Response = remi_agentloop::types::AgentEvent;
        type Error = AgentError;

        async fn chat(
            &self,
            _ctx: bot_runtime_core::ChatCtx,
            _req: Self::Request,
        ) -> Result<impl Stream<Item = Self::Response>, Self::Error> {
            let mut state = AgentState::new(StepConfig::new("test-model"));
            state.messages = vec![Message::user("hello"), Message::assistant("partial")];
            Ok(stream::iter(vec![
                remi_agentloop::types::AgentEvent::Checkpoint(Checkpoint::new(
                    state.thread_id.clone(),
                    state.run_id.clone(),
                    state,
                    None,
                    1,
                    CheckpointStatus::Cancelled,
                    1,
                )),
                remi_agentloop::types::AgentEvent::Cancelled,
            ]))
        }
    }

    #[tokio::test]
    async fn usage_events_emit_stats_before_done() {
        let agent = CatAgent {
            inner: UsageThenDoneInnerAgent,
            local_tools: Arc::new(DefaultToolRegistry::new()),
            model_tools: None,
            data_dir: test_root(),
            workspace_root: test_root(),
            workspace_root_label: "/workspace".to_string(),
            allow_host_absolute_paths: true,
            overflow_bytes: 8_192,
            context_absolute_budget_tokens: None,
            im_bridge: None,
            tool_allowlist: None,
            approval_manager: ToolApprovalManager::new(),
            approval_reviewer: None,
            user_question_manager: UserQuestionManager::new(),
            hook_manager: test_hook_manager(),
            tool_tasks: test_tool_tasks(),
        };

        let events = agent
            .stream_with_input(LoopInput::start("usage"))
            .collect::<Vec<_>>()
            .await;
        let stats_index = events
            .iter()
            .position(|event| matches!(event, CatEvent::Stats { .. }))
            .expect("stats event should be emitted");
        let done_index = events
            .iter()
            .position(|event| matches!(event, CatEvent::Done))
            .expect("done event should be emitted");

        assert_eq!(events.iter().filter(|e| matches!(e, CatEvent::Stats { .. })).count(), 1);
        assert!(stats_index < done_index);
        assert!(matches!(
            &events[stats_index],
            CatEvent::Stats {
                prompt_tokens: 12,
                completion_tokens: 3,
                max_prompt_tokens: 12,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn cancelled_agent_event_emits_history_before_done() {
        let agent = CatAgent {
            inner: CancelledWithCheckpointInnerAgent,
            local_tools: Arc::new(DefaultToolRegistry::new()),
            model_tools: None,
            data_dir: test_root(),
            workspace_root: test_root(),
            workspace_root_label: "/workspace".to_string(),
            allow_host_absolute_paths: true,
            overflow_bytes: 8_192,
            context_absolute_budget_tokens: None,
            im_bridge: None,
            tool_allowlist: None,
            approval_manager: ToolApprovalManager::new(),
            approval_reviewer: None,
            user_question_manager: UserQuestionManager::new(),
            hook_manager: test_hook_manager(),
            tool_tasks: test_tool_tasks(),
        };

        let events = agent
            .stream_with_input(LoopInput::start("cancel"))
            .collect::<Vec<_>>()
            .await;
        let history_index = events
            .iter()
            .position(|event| matches!(event, CatEvent::History(_, _)))
            .expect("history event should be emitted");
        let done_index = events
            .iter()
            .position(|event| matches!(event, CatEvent::Done))
            .expect("done event should be emitted");

        assert!(history_index < done_index);
        assert!(matches!(
            &events[history_index],
            CatEvent::History(messages, _) if messages
                .last()
                .is_some_and(|message| message.content.text_content() == "partial")
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cat_agent_collects_parallel_tool_streams_end_to_end() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut local_tools = DefaultToolRegistry::new();
                local_tools.register(LazyWaitTool);
                let agent = CatAgent {
                    inner: ParallelToolInnerAgent,
                    local_tools: Arc::new(local_tools),
                    model_tools: None,
                    data_dir: test_root(),
                    workspace_root: test_root(),
                    workspace_root_label: "/workspace".to_string(),
                    allow_host_absolute_paths: true,
                    overflow_bytes: 8_192,
                    context_absolute_budget_tokens: None,
                    im_bridge: None,
                    tool_allowlist: None,
                    approval_manager: ToolApprovalManager::new(),
                    approval_reviewer: None,
                    user_question_manager: UserQuestionManager::new(),
                    hook_manager: test_hook_manager(),
                    tool_tasks: test_tool_tasks(),
                };

                let started = Instant::now();
                let events = agent
                    .stream_with_input(LoopInput::start("run parallel tools"))
                    .collect::<Vec<_>>()
                    .await;

                assert!(started.elapsed() < Duration::from_millis(550));
                assert!(events
                    .iter()
                    .any(|event| matches!(event, CatEvent::Text(text) if text == "a,b")));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cat_agent_streams_parallel_tool_results_as_each_finishes() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut local_tools = DefaultToolRegistry::new();
                local_tools.register(LazyWaitTool);
                let agent = CatAgent {
                    inner: StaggeredParallelToolInnerAgent,
                    local_tools: Arc::new(local_tools),
                    model_tools: None,
                    data_dir: test_root(),
                    workspace_root: test_root(),
                    workspace_root_label: "/workspace".to_string(),
                    allow_host_absolute_paths: true,
                    overflow_bytes: 8_192,
                    context_absolute_budget_tokens: None,
                    im_bridge: None,
                    tool_allowlist: None,
                    approval_manager: ToolApprovalManager::new(),
                    approval_reviewer: None,
                    user_question_manager: UserQuestionManager::new(),
                    hook_manager: test_hook_manager(),
                    tool_tasks: test_tool_tasks(),
                };

                let stream = agent.stream_with_input(LoopInput::start("run staggered tools"));
                tokio::pin!(stream);
                let mut saw_slow_before_fast = false;

                while let Some(event) = stream.next().await {
                    match event {
                        CatEvent::ToolCallResult { id, .. } if id == "slow-call" => {
                            saw_slow_before_fast = true;
                        }
                        CatEvent::ToolCallResult { id, result, .. } if id == "fast-call" => {
                            assert_eq!(result, "fast");
                            assert!(!saw_slow_before_fast);
                            return;
                        }
                        _ => {}
                    }
                }

                panic!("fast tool result was not emitted");
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn timed_out_tool_result_runs_as_background_task_and_notifies() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                use crate::usage::{self, Activity, RoundScope};
                let (send, mut records) = mpsc::unbounded_channel();
                let round = usage::scope(
                    Some(Arc::new(move |r| send.send(r).unwrap())), "thread-1".into(), "chat",
                    async { RoundScope::start(&usage::test_profile(), None, &[], Default::default, "chat") },
                ).await;
                let root = test_root();
                let tool_tasks = test_tool_tasks();
                let mut completed_rx = tool_tasks.subscribe_completed("thread-1").await;
                let tool_names =
                    HashMap::from([("slow-call".to_string(), "lazy_wait".to_string())]);
                let calls = vec![ParsedToolCall {
                    id: "slow-call".to_string(),
                    name: "lazy_wait".to_string(),
                    arguments: serde_json::json!({"label": "slow"}),
                }];

                let execution = round.run(async {
                    (CancellationToken::new(), usage::ToolMeter::start("lazy_wait"))
                }).await;
                let mut pending = collect_tool_result_futures_with_timeout(
                    vec![(
                        "slow-call".to_string(),
                        delayed_boxed_result("slow", Duration::from_millis(50)),
                    )],
                    &calls,
                    &tool_names,
                    &root,
                    8_192,
                    None,
                    Arc::clone(&tool_tasks),
                    "thread-1".to_string(),
                    "run-1".to_string(),
                    Some("embedded-host".to_string()),
                    HashMap::from([("slow-call".to_owned(), execution)]),
                    Duration::from_millis(5),
                    true,
                );

                let outcome = round.run(pending.next()).await
                    .expect("tool result future should produce an outcome");
                let ForegroundToolOutcome::TimedOut { call_id, task_id } = outcome else {
                    panic!("expected slow tool to exceed the foreground window");
                };
                assert_eq!(call_id, "slow-call");

                let completed = tokio::time::timeout(Duration::from_secs(1), completed_rx.recv())
                    .await
                    .expect("background completion should notify")
                    .expect("completion channel should stay open");
                assert_eq!(completed.task_id, task_id);
                assert_eq!(completed.tool_name, "lazy_wait");
                assert_eq!(completed.status.as_str(), "completed");
                assert_eq!(completed.app_id.as_deref(), Some("embedded-host"));
                assert_eq!(completed.recent_output, vec!["slow".to_string()]);
                assert!(!tool_tasks.is_thread_running("thread-1").await);
                assert!(matches!(records.try_recv().unwrap().activity, Some(Activity::Round { .. })));
                let tool = records.try_recv().unwrap();
                assert_eq!(tool.session, "thread-1");
                assert!(matches!(tool.activity, Some(Activity::Tool { name, status:"success", duration_ms })
                    if name == "lazy_wait" && duration_ms >= 40));
                assert!(records.try_recv().is_err());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn timed_out_delta_only_result_is_chunked_before_completion_notification() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let root = test_root();
                let tool_tasks = test_tool_tasks();
                let mut completed_rx = tool_tasks.subscribe_completed("thread-1").await;
                let calls = vec![ParsedToolCall {
                    id: "slow-call".to_string(),
                    name: "streaming_tool".to_string(),
                    arguments: serde_json::json!({}),
                }];
                let output: BoxedToolStream = Box::pin(async_stream::stream! {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    yield ToolOutput::Delta("x".repeat(32));
                    yield ToolOutput::Delta("y".repeat(32));
                });
                let mut pending = collect_tool_result_futures_with_timeout(
                    vec![("slow-call".to_string(), Ok(ToolResult::Output(output)))],
                    &calls,
                    &HashMap::from([("slow-call".to_string(), "streaming_tool".to_string())]),
                    &root,
                    8,
                    None,
                    Arc::clone(&tool_tasks),
                    "thread-1".to_string(),
                    "run-1".to_string(),
                    None,
                    HashMap::new(),
                    Duration::from_millis(5),
                    true,
                );

                let ForegroundToolOutcome::TimedOut { .. } = pending
                    .next()
                    .await
                    .expect("tool result future should produce an outcome")
                else {
                    panic!("expected streaming tool to move to background");
                };
                let completed = tokio::time::timeout(Duration::from_secs(1), completed_rx.recv())
                    .await
                    .expect("background completion should notify")
                    .expect("completion channel should stay open");

                let result = completed
                    .result_preview
                    .as_deref()
                    .expect("completed task should store a normalized result");
                assert!(result.contains("[Output too large (64 bytes)"));
                assert!(result.contains("split into 64 chunk files"));
                assert_eq!(completed.recent_output.join("\n"), result);
                assert!(!completed.recent_output.join("\n").contains(&"x".repeat(32)));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn background_bash_streams_output_and_cancel_stops_process() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let root = test_root();
                std::fs::create_dir_all(&root).unwrap();
                let marker = root.join("should-not-exist");
                let sandbox: Arc<dyn crate::sandbox::Sandbox> =
                    Arc::new(crate::sandbox::NoSandbox::new(root.clone()));
                let redactor =
                    Arc::new(std::sync::RwLock::new(crate::tools::SecretRedactor::empty()));
                let mut tools = DefaultToolRegistry::new();
                tools.register(crate::tools::WorkspaceBashTool::new(sandbox, redactor));
                let call = ParsedToolCall {
                    id: "bash-call".to_string(),
                    name: "bash".to_string(),
                    arguments: serde_json::json!({
                        "command": "printf 'FIRST\\n'; sleep 0.4; printf done > should-not-exist"
                    }),
                };
                let calls = vec![call];
                let ctx = ToolContext::with_ids(
                    remi_agentloop::prelude::ThreadId("thread-bash".to_string()),
                    remi_agentloop::prelude::RunId("run-bash".to_string()),
                    bot_runtime_core::ChatCtxState::default(),
                );
                let (results, cancellations) =
                    execute_tools_with_task_cancellation(&tools, &calls, &HashMap::new(), &ctx)
                        .await;
                let manager = test_tool_tasks();
                let mut pending = collect_tool_result_futures_with_timeout(
                    results,
                    &calls,
                    &HashMap::from([("bash-call".to_string(), "bash".to_string())]),
                    &root,
                    8_192,
                    None,
                    Arc::clone(&manager),
                    "thread-bash".to_string(),
                    "run-bash".to_string(),
                    None,
                    cancellations,
                    Duration::from_millis(20),
                    false,
                );

                let ForegroundToolOutcome::TimedOut { task_id, .. } = pending
                    .next()
                    .await
                    .expect("bash should move to background")
                else {
                    panic!("expected bash to move to background");
                };

                tokio::time::timeout(Duration::from_secs(1), async {
                    loop {
                        let record = manager.get(&task_id).await.unwrap();
                        if record
                            .recent_output
                            .iter()
                            .any(|line| line.contains("FIRST"))
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("running bash output should be observable");

                let cancelled = manager.cancel(&task_id).await.unwrap();
                assert_eq!(cancelled.status, crate::tool_tasks::TOOL_TASK_CANCELLED);
                assert!(
                    !ctx.is_cancelled(),
                    "task cancellation must not cancel the run"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(
                    !marker.exists(),
                    "cancelling the tool task must terminate the bash process"
                );
                let _ = tokio::fs::remove_dir_all(root).await;
            })
            .await;
    }

    #[cfg(feature = "experimental-pty")]
    #[tokio::test(flavor = "current_thread")]
    async fn background_pty_bash_reports_rendered_screen_and_cancel_stops_process() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let root = test_root();
                std::fs::create_dir_all(&root).unwrap();
                let marker = root.join("pty-should-not-exist");
                let manager = test_tool_tasks();
                let sandbox: Arc<dyn crate::sandbox::Sandbox> =
                    Arc::new(crate::sandbox::NoSandbox::new(root.clone()));
                let redactor =
                    Arc::new(std::sync::RwLock::new(crate::tools::SecretRedactor::empty()));
                let mut tools = DefaultToolRegistry::new();
                tools.register(crate::tools::WorkspaceBashTool::new(sandbox, redactor));
                tools.register(crate::tool_tasks::ToolTasksTool::new(Arc::clone(&manager)));
                let call = ParsedToolCall {
                    id: "pty-bash-call".to_string(),
                    name: "bash".to_string(),
                    arguments: serde_json::json!({
                        "command": r"printf 'OLD'; printf '\033[2K\rREADY'; sleep 30; printf done > pty-should-not-exist",
                        "experimental_pty": true,
                        "pty_rows": 10,
                        "pty_cols": 40
                    }),
                };
                let calls = vec![call];
                let ctx = ToolContext::with_ids(
                    remi_agentloop::prelude::ThreadId("thread-pty-bash".to_string()),
                    remi_agentloop::prelude::RunId("run-pty-bash".to_string()),
                    bot_runtime_core::ChatCtxState::default(),
                );
                let (results, cancellations) =
                    execute_tools_with_task_cancellation(&tools, &calls, &HashMap::new(), &ctx)
                        .await;
                let mut pending = collect_tool_result_futures_with_timeout(
                    results,
                    &calls,
                    &HashMap::from([("pty-bash-call".to_string(), "bash".to_string())]),
                    &root,
                    8_192,
                    None,
                    Arc::clone(&manager),
                    "thread-pty-bash".to_string(),
                    "run-pty-bash".to_string(),
                    None,
                    cancellations,
                    Duration::from_millis(20),
                    false,
                );

                let outcome = pending
                    .next()
                    .await
                    .expect("PTY bash should produce a foreground outcome");
                let task_id = match outcome {
                    ForegroundToolOutcome::TimedOut { task_id, .. } => task_id,
                    ForegroundToolOutcome::Completed { collected, .. } => {
                        panic!(
                            "expected PTY bash to move to background, but it completed: {}",
                            collected.preview
                        );
                    }
                };

                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let record = manager.get(&task_id).await.unwrap();
                        let screen = record.recent_output.join("\n");
                        if screen.contains("READY") && !screen.starts_with("$ ") {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("rendered PTY screen should be observable while running");

                let get_call = ParsedToolCall {
                    id: "get-pty-task".to_string(),
                    name: "tool_tasks".to_string(),
                    arguments: serde_json::json!({"action": "get", "task_id": task_id}),
                };
                let (mut get_results, _) = execute_tools_with_task_cancellation(
                    &tools,
                    std::slice::from_ref(&get_call),
                    &HashMap::new(),
                    &ctx,
                )
                .await;
                let get_result = get_results.pop().unwrap().1;
                let get_collected = collect_result(get_result, None, None, "tool_task__get", None).await;
                let running: serde_json::Value =
                    serde_json::from_str(&get_collected.preview).unwrap();
                assert_eq!(running["status"], crate::tool_tasks::TOOL_TASK_RUNNING);
                let screen = running["recent_output"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(screen.contains("READY"));
                assert!(!screen.contains("OLD"), "rendered task screen was: {screen:?}");
                assert!(
                    !screen.contains('\u{1b}'),
                    "rendered task screen was: {screen:?}"
                );

                let cancel_call = ParsedToolCall {
                    id: "cancel-pty-task".to_string(),
                    name: "tool_tasks".to_string(),
                    arguments: serde_json::json!({"action": "cancel", "task_id": task_id}),
                };
                let (mut cancel_results, _) = execute_tools_with_task_cancellation(
                    &tools,
                    std::slice::from_ref(&cancel_call),
                    &HashMap::new(),
                    &ctx,
                )
                .await;
                let cancel_result = cancel_results.pop().unwrap().1;
                let cancel_collected = collect_result(cancel_result, None, None, "tool_task__cancel", None).await;
                let cancelled: serde_json::Value =
                    serde_json::from_str(&cancel_collected.preview).unwrap();
                assert_eq!(cancelled["status"], crate::tool_tasks::TOOL_TASK_CANCELLED);
                assert!(!ctx.is_cancelled(), "task cancellation must not cancel the run");
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(
                    !marker.exists(),
                    "cancelling the PTY task must terminate the command before the marker write"
                );
                let _ = tokio::fs::remove_dir_all(root).await;
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn manual_background_task_does_not_auto_notify() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let root = test_root();
                let tool_tasks = test_tool_tasks();
                let mut completed_rx = tool_tasks.subscribe_completed("thread-1").await;
                let tool_names =
                    HashMap::from([("slow-call".to_string(), "lazy_wait".to_string())]);
                let calls = vec![ParsedToolCall {
                    id: "slow-call".to_string(),
                    name: "lazy_wait".to_string(),
                    arguments: serde_json::json!({"label": "slow"}),
                }];

                let mut pending = collect_tool_result_futures_with_timeout(
                    vec![(
                        "slow-call".to_string(),
                        delayed_boxed_result("slow", Duration::from_millis(30)),
                    )],
                    &calls,
                    &tool_names,
                    &root,
                    8_192,
                    None,
                    Arc::clone(&tool_tasks),
                    "thread-1".to_string(),
                    "run-1".to_string(),
                    None,
                    HashMap::new(),
                    Duration::from_millis(5),
                    false,
                );

                let outcome = pending
                    .next()
                    .await
                    .expect("tool result future should produce an outcome");
                let ForegroundToolOutcome::TimedOut { task_id, .. } = outcome else {
                    panic!("expected slow tool to exceed the foreground window");
                };
                assert!(tool_tasks.get(&task_id).await.is_some());

                tokio::time::sleep(Duration::from_millis(60)).await;
                assert!(!tool_tasks.is_thread_running("thread-1").await);
                assert!(
                    tokio::time::timeout(Duration::from_millis(25), completed_rx.recv())
                        .await
                        .is_err()
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn foreground_completed_tool_removes_task_without_completion_notification() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let root = test_root();
                let tool_tasks = test_tool_tasks();
                let mut completed_rx = tool_tasks.subscribe_completed("thread-1").await;
                let tool_names =
                    HashMap::from([("fast-call".to_string(), "lazy_wait".to_string())]);
                let calls = vec![ParsedToolCall {
                    id: "fast-call".to_string(),
                    name: "lazy_wait".to_string(),
                    arguments: serde_json::json!({"label": "fast"}),
                }];

                let mut pending = collect_tool_result_futures_with_timeout(
                    vec![(
                        "fast-call".to_string(),
                        delayed_boxed_result("fast", Duration::from_millis(5)),
                    )],
                    &calls,
                    &tool_names,
                    &root,
                    8_192,
                    None,
                    Arc::clone(&tool_tasks),
                    "thread-1".to_string(),
                    "run-1".to_string(),
                    None,
                    HashMap::new(),
                    Duration::from_millis(200),
                    true,
                );

                let outcome = pending
                    .next()
                    .await
                    .expect("tool result future should produce an outcome");
                let ForegroundToolOutcome::Completed { call_id, collected } = outcome else {
                    panic!("expected fast tool to complete inside the foreground window");
                };
                assert_eq!(call_id, "fast-call");
                assert_eq!(collected.preview, "fast");
                assert!(!tool_tasks.is_thread_running("thread-1").await);

                assert!(tool_tasks.list(Some("thread-1")).await.is_empty());
                assert!(
                    tokio::time::timeout(Duration::from_millis(25), completed_rx.recv())
                        .await
                        .is_err()
                );
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn foreground_tool_waits_for_all_human_responses_without_losing_result() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for async_agent in [false, true] {
                    let root = test_root();
                    let tool_tasks = test_tool_tasks();
                    let (output_tx, output_rx) = mpsc::unbounded_channel();
                    let (side_tx, mut side_rx) = mpsc::unbounded_channel();
                    let output: BoxedToolStream =
                        Box::pin(futures::stream::unfold(output_rx, |mut rx| async move {
                            rx.recv().await.map(|event| (event, rx))
                        }));
                    let calls = vec![ParsedToolCall {
                        id: "parent-call".into(),
                        name: "sub_agent".into(),
                        arguments: serde_json::json!({}),
                    }];
                    let names = HashMap::from([("parent-call".into(), "sub_agent".into())]);
                    let request = crate::ToolApprovalRequest {
                        id: "approval-1".into(),
                        session_id: "thread-1".into(),
                        run_id: "run-1".into(),
                        tool_call_id: "child-call".into(),
                        tool_name: "bash".into(),
                        risk: crate::ToolRiskLevel::Risky,
                        args_summary: "command".into(),
                        command_key: None,
                        model_review_reason: None,
                        platform: Some("tui".into()),
                        app_id: None,
                        review: None,
                    };
                    let question = crate::UserQuestionRequest {
                        // Deliberately use the same ID: questions and approvals are distinct.
                        id: request.id.clone(),
                        session_id: "thread-1".into(),
                        run_id: "run-1".into(),
                        tool_call_id: "question-call".into(),
                        app_id: None,
                        question: "Continue?".into(),
                        reason: None,
                        options: vec![],
                        allow_free_text: true,
                        placeholder: None,
                        default_option_id: None,
                        created_at: String::new(),
                    };
                    let thread = remi_agentloop::prelude::ThreadId("child-thread".into());
                    let run = remi_agentloop::prelude::RunId("child-run".into());
                    output_tx
                        .send(crate::tool_approval_requested_marker(
                            &thread, &run, &request,
                        ))
                        .unwrap();
                    output_tx
                        .send(crate::tool_approval_updated_marker(&thread, &run, &request))
                        .unwrap();
                    output_tx
                        .send(crate::user_question_requested_marker(&question))
                        .unwrap();
                    output_tx
                        .send(crate::user_question_updated_marker(&question))
                        .unwrap();
                    let mut pending = collect_tool_result_futures_with_timeout(
                        vec![("parent-call".into(), Ok(ToolResult::Output(output)))],
                        &calls,
                        &names,
                        &root,
                        8_192,
                        Some(side_tx),
                        Arc::clone(&tool_tasks),
                        "thread-1".into(),
                        "run-1".into(),
                        None,
                        HashMap::new(),
                        Duration::from_millis(20),
                        async_agent,
                    );
                    // Poll the real collector past several foreground windows. It must
                    // keep both the result receiver and the original call ID alive.
                    assert!(
                        tokio::time::timeout(Duration::from_millis(100), pending.next())
                            .await
                            .is_err()
                    );
                    assert_eq!(pending.len(), 1);
                    assert!(matches!(
                        side_rx.recv().await,
                        Some(CatEvent::ToolApprovalRequested(_))
                    ));
                    output_tx
                        .send(crate::tool_approval_resolved_marker(
                            &thread,
                            &run,
                            &request,
                            crate::ToolApprovalDecision::AllowOnce,
                        ))
                        .unwrap();
                    assert!(
                        tokio::time::timeout(Duration::from_millis(100), pending.next())
                            .await
                            .is_err(),
                        "resolving approval must not end the outstanding question wait"
                    );
                    let response = crate::UserQuestionResponse {
                        question_id: question.id.clone(),
                        status: crate::UserQuestionStatus::Answered,
                        selected_option_ids: vec![],
                        free_text: Some("yes".into()),
                        answer_text: Some("yes".into()),
                        answered_at: None,
                        source: None,
                    };
                    output_tx
                        .send(crate::user_question_resolved_marker(&question, &response))
                        .unwrap();
                    output_tx
                        .send(ToolOutput::text("approved tool result"))
                        .unwrap();
                    drop(output_tx);
                    let outcome = tokio::time::timeout(Duration::from_secs(1), pending.next())
                        .await
                        .unwrap()
                        .unwrap();
                    let ForegroundToolOutcome::Completed { call_id, collected } = outcome else {
                        panic!("human response must resume the original foreground result");
                    };
                    assert_eq!(call_id, "parent-call");
                    assert_eq!(collected.preview, "approved tool result");
                    assert!(
                        tool_tasks.list(Some("thread-1")).await.is_empty(),
                        "waiting must not promote the task"
                    );
                    assert!(pending.next().await.is_none());
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn foreground_timeout_resumes_after_human_response() {
        tokio::task::LocalSet::new().run_until(async {
            let root = test_root();
            let tool_tasks = test_tool_tasks();
            let (output_tx, output_rx) = mpsc::unbounded_channel();
            let output: BoxedToolStream = Box::pin(futures::stream::unfold(output_rx, |mut rx| async move {
                rx.recv().await.map(|event| (event, rx))
            }));
            let calls = vec![ParsedToolCall {
                id: "parent-call".into(), name: "sub_agent".into(), arguments: serde_json::json!({}),
            }];
            let names = HashMap::from([("parent-call".into(), "sub_agent".into())]);
            let request = crate::ToolApprovalRequest {
                id: "approval-1".into(), session_id: "thread-1".into(), run_id: "run-1".into(),
                tool_call_id: "child-call".into(), tool_name: "bash".into(),
                risk: crate::ToolRiskLevel::Risky, args_summary: "command".into(), command_key: None,
                model_review_reason: None, platform: Some("tui".into()), app_id: None, review: None,
            };
            let thread = remi_agentloop::prelude::ThreadId("child-thread".into());
            let run = remi_agentloop::prelude::RunId("child-run".into());
            output_tx.send(crate::tool_approval_requested_marker(&thread, &run, &request)).unwrap();
            let mut pending = collect_tool_result_futures_with_timeout(
                vec![("parent-call".into(), Ok(ToolResult::Output(output)))], &calls, &names,
                &root, 8_192, None, Arc::clone(&tool_tasks), "thread-1".into(), "run-1".into(),
                None, HashMap::new(), Duration::from_millis(20), false,
            );
            assert!(tokio::time::timeout(Duration::from_millis(100), pending.next()).await.is_err());
            output_tx.send(crate::tool_approval_resolved_marker(
                &thread, &run, &request, crate::ToolApprovalDecision::AllowOnce,
            )).unwrap();
            let outcome = tokio::time::timeout(Duration::from_secs(1), pending.next()).await.unwrap().unwrap();
            assert!(matches!(outcome, ForegroundToolOutcome::TimedOut { ref call_id, .. } if call_id == "parent-call"));
            drop(output_tx);
        }).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn timed_out_tool_result_forwards_background_side_events() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let root = test_root();
                let tool_tasks = test_tool_tasks();
                let mut side_events = tool_tasks.subscribe_side_events("thread-1").await;
                let (side_tx, side_rx) = mpsc::unbounded_channel();
                let tool_names = HashMap::from([("sub-call".to_string(), "sub_agent".to_string())]);
                let calls = vec![ParsedToolCall {
                    id: "sub-call".to_string(),
                    name: "sub_agent".to_string(),
                    arguments: serde_json::json!({"task": "run bash"}),
                }];
                let output: BoxedToolStream = Box::pin(async_stream::stream! {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    yield ToolOutput::SubSession(remi_agentloop::prelude::SubSessionEvent::new(
                        "",
                        remi_agentloop::prelude::ThreadId("sub-thread".to_string()),
                        remi_agentloop::prelude::RunId("sub-run".to_string()),
                        "coder",
                        None,
                        1,
                        remi_agentloop::prelude::ProtocolEvent::ToolCallStart {
                            id: "bash-call".to_string(),
                            name: "bash".to_string(),
                        },
                    ));
                    yield ToolOutput::text("done");
                });

                let mut pending = collect_tool_result_futures_with_timeout(
                    vec![("sub-call".to_string(), Ok(ToolResult::Output(output)))],
                    &calls,
                    &tool_names,
                    &root,
                    8_192,
                    Some(side_tx),
                    Arc::clone(&tool_tasks),
                    "thread-1".to_string(),
                    "run-1".to_string(),
                    None,
                    HashMap::new(),
                    Duration::from_millis(5),
                    true,
                );

                let outcome = pending
                    .next()
                    .await
                    .expect("tool result future should produce an outcome");
                let ForegroundToolOutcome::TimedOut { task_id: _, .. } = outcome else {
                    panic!("expected sub-agent tool to exceed the foreground window");
                };

                spawn_background_side_event_forwarder(
                    "thread-1".to_string(),
                    Arc::clone(&tool_tasks),
                    side_rx,
                );

                let (thread_id, event) =
                    tokio::time::timeout(Duration::from_secs(1), side_events.recv())
                        .await
                        .expect("background side event should notify")
                        .expect("side event channel should stay open");
                assert_eq!(thread_id, "thread-1");
                assert!(matches!(
                    event,
                    CatEvent::SubSession(ref sub)
                        if matches!(
                            sub.event.as_ref(),
                            remi_agentloop::prelude::ProtocolEvent::ToolCallStart { name, .. }
                                if name == "bash"
                        )
                ));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn timed_out_subagent_approval_request_forwards_as_background_side_event() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let root = test_root();
                let tool_tasks = test_tool_tasks();
                let mut side_events = tool_tasks.subscribe_side_events("thread-1").await;
                let (side_tx, side_rx) = mpsc::unbounded_channel();
                let tool_names = HashMap::from([("sub-call".to_string(), "sub_agent".to_string())]);
                let calls = vec![ParsedToolCall {
                    id: "sub-call".to_string(),
                    name: "sub_agent".to_string(),
                    arguments: serde_json::json!({"task": "run bash"}),
                }];
                let output: BoxedToolStream = Box::pin(async_stream::stream! {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    yield crate::tool_approval_requested_marker(
                        &remi_agentloop::prelude::ThreadId("sub-thread".to_string()),
                        &remi_agentloop::prelude::RunId("sub-run".to_string()),
                        &crate::ToolApprovalRequest {
                            id: "approval-1".to_string(),
                            session_id: "thread-1".to_string(),
                            run_id: "run-1".to_string(),
                            tool_call_id: "bash-call".to_string(),
                            tool_name: "bash".to_string(),
                            risk: crate::ToolRiskLevel::Risky,
                            args_summary: "sleep 60".to_string(),
                            command_key: Some("bash:sleep 60".to_string()),
                            model_review_reason: None,
                            platform: Some("tui".to_string()),
                            app_id: None,
                            review: None,
                        },
                    );
                    yield ToolOutput::text("done");
                });

                let mut pending = collect_tool_result_futures_with_timeout(
                    vec![("sub-call".to_string(), Ok(ToolResult::Output(output)))],
                    &calls,
                    &tool_names,
                    &root,
                    8_192,
                    Some(side_tx),
                    Arc::clone(&tool_tasks),
                    "thread-1".to_string(),
                    "run-1".to_string(),
                    None,
                    HashMap::new(),
                    Duration::from_millis(5),
                    true,
                );

                let outcome = pending
                    .next()
                    .await
                    .expect("tool result future should produce an outcome");
                let ForegroundToolOutcome::TimedOut { .. } = outcome else {
                    panic!("expected sub-agent tool to exceed the foreground window");
                };

                spawn_background_side_event_forwarder(
                    "thread-1".to_string(),
                    Arc::clone(&tool_tasks),
                    side_rx,
                );

                let (thread_id, event) =
                    tokio::time::timeout(Duration::from_secs(1), side_events.recv())
                        .await
                        .expect("background approval event should notify")
                        .expect("side event channel should stay open");
                assert_eq!(thread_id, "thread-1");
                assert!(matches!(
                    event,
                    CatEvent::ToolApprovalRequested(ref request)
                        if request.tool_call_id == "bash-call"
                            && request.tool_name == "bash"
                            && request.platform.as_deref() == Some("tui")
                ));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cat_agent_cancel_during_tool_collection_emits_repaired_history() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut local_tools = DefaultToolRegistry::new();
                local_tools.register(LazyWaitTool);
                let agent = CatAgent {
                    inner: StaggeredParallelToolInnerAgent,
                    local_tools: Arc::new(local_tools),
                    model_tools: None,
                    data_dir: test_root(),
                    workspace_root: test_root(),
                    workspace_root_label: "/workspace".to_string(),
                    allow_host_absolute_paths: true,
                    overflow_bytes: 8_192,
                    context_absolute_budget_tokens: None,
                    im_bridge: None,
                    tool_allowlist: None,
                    approval_manager: ToolApprovalManager::new(),
                    approval_reviewer: None,
                    user_question_manager: UserQuestionManager::new(),
                    hook_manager: test_hook_manager(),
                    tool_tasks: test_tool_tasks(),
                };
                let cancel = CancellationToken::new();
                let stream = agent.stream_with_input_and_options(
                    LoopInput::start("run staggered tools"),
                    CoreStreamOptions {
                        cancel: Some(cancel.clone()),
                        steer: None,
                        steer_behavior: CoreSteerBehavior::Continue,
                        async_agent: false,
                    },
                );
                tokio::pin!(stream);

                let mut repaired_history = None;
                let mut saw_cancelled = false;
                while let Some(event) = stream.next().await {
                    match event {
                        CatEvent::ToolCallResult { id, .. } if id == "fast-call" => {
                            cancel.cancel();
                        }
                        CatEvent::History(messages, _) => {
                            repaired_history = Some(messages);
                        }
                        CatEvent::Cancelled => {
                            saw_cancelled = true;
                            break;
                        }
                        CatEvent::Error(err) => panic!("unexpected error: {err}"),
                        _ => {}
                    }
                }

                assert!(saw_cancelled);
                let history = repaired_history.expect("cancel should emit repaired history");
                let result_messages = history
                    .iter()
                    .filter_map(|message| {
                        message
                            .tool_call_id
                            .as_deref()
                            .map(|id| (id.to_string(), message.content.text_content()))
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    result_messages
                        .iter()
                        .filter(|(id, _)| id == "fast-call")
                        .count(),
                    1
                );
                assert_eq!(
                    result_messages
                        .iter()
                        .filter(|(id, _)| id == "slow-call")
                        .count(),
                    1
                );
                assert!(result_messages
                    .iter()
                    .any(|(id, text)| id == "fast-call" && text == "fast"));
                assert!(result_messages.iter().any(|(id, text)| {
                    id == "slow-call" && text.contains(INTERRUPTED_TOOL_RESULT_ERROR)
                }));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cat_agent_injects_steer_after_tool_results_at_tool_gap() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let queue = Arc::new(CoreSteerQueue::new());
                let mut local_tools = DefaultToolRegistry::new();
                local_tools.register(SteerPushingTool {
                    queue: Arc::clone(&queue),
                });
                let agent = CatAgent {
                    inner: SteerDuringToolInnerAgent,
                    local_tools: Arc::new(local_tools),
                    model_tools: None,
                    data_dir: test_root(),
                    workspace_root: test_root(),
                    workspace_root_label: "/workspace".to_string(),
                    allow_host_absolute_paths: true,
                    overflow_bytes: 8_192,
                    context_absolute_budget_tokens: None,
                    im_bridge: None,
                    tool_allowlist: None,
                    approval_manager: ToolApprovalManager::new(),
                    approval_reviewer: None,
                    user_question_manager: UserQuestionManager::new(),
                    hook_manager: test_hook_manager(),
                    tool_tasks: test_tool_tasks(),
                };

                let events = agent
                    .stream_with_input_and_options(
                        LoopInput::start("start"),
                        CoreStreamOptions::new().with_steer(queue),
                    )
                    .collect::<Vec<_>>()
                    .await;

                assert!(
                    events.iter().any(
                        |event| matches!(event, CatEvent::SteerInjected(event) if event.count == 1)
                    ),
                    "{events:#?}"
                );
                assert!(events.iter().any(|event| matches!(event,
                    CatEvent::History(messages, _) if messages.iter().any(|message|
                        message.role == Role::User
                            && message.content.text_content().contains("while-tool steer"))
                )));
                assert!(events
                    .iter()
                    .any(|event| matches!(event, CatEvent::Text(text) if text == "steered")));
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cat_agent_handoff_steer_stops_before_running_queued_input() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let queue = Arc::new(CoreSteerQueue::new());
                let mut local_tools = DefaultToolRegistry::new();
                local_tools.register(SteerPushingTool {
                    queue: Arc::clone(&queue),
                });
                let agent = CatAgent {
                    inner: SteerDuringToolInnerAgent,
                    local_tools: Arc::new(local_tools),
                    model_tools: None,
                    data_dir: test_root(),
                    workspace_root: test_root(),
                    workspace_root_label: "/workspace".to_string(),
                    allow_host_absolute_paths: true,
                    overflow_bytes: 8_192,
                    context_absolute_budget_tokens: None,
                    im_bridge: None,
                    tool_allowlist: None,
                    approval_manager: ToolApprovalManager::new(),
                    approval_reviewer: None,
                    user_question_manager: UserQuestionManager::new(),
                    hook_manager: test_hook_manager(),
                    tool_tasks: test_tool_tasks(),
                };

                let events = agent
                    .stream_with_input_and_options(
                        LoopInput::start("start"),
                        CoreStreamOptions::new()
                            .with_steer(queue)
                            .with_steer_behavior(CoreSteerBehavior::Handoff),
                    )
                    .collect::<Vec<_>>()
                    .await;

                assert!(events
                    .iter()
                    .any(|event| matches!(event, CatEvent::SteerInjected(_))));
                assert!(events
                    .iter()
                    .any(|event| matches!(event, CatEvent::History(_, _))));
                assert!(events.iter().any(|event| matches!(event, CatEvent::Done)));
                assert!(!events
                    .iter()
                    .any(|event| matches!(event, CatEvent::Text(text) if text == "steered")));
            })
            .await;
    }

    #[tokio::test]
    async fn missing_tool_emits_precise_failed_tool_result_and_resumes() {
        let agent = CatAgent {
            inner: MissingToolInnerAgent,
            local_tools: Arc::new(DefaultToolRegistry::new()),
            model_tools: None,
            data_dir: test_root(),
            workspace_root: test_root(),
            workspace_root_label: "/workspace".to_string(),
            allow_host_absolute_paths: true,
            overflow_bytes: 8_192,
            context_absolute_budget_tokens: None,
            im_bridge: None,
            tool_allowlist: None,
            approval_manager: ToolApprovalManager::new(),
            approval_reviewer: None,
            user_question_manager: UserQuestionManager::new(),
            hook_manager: test_hook_manager(),
            tool_tasks: test_tool_tasks(),
        };

        let events = agent
            .stream_with_input(LoopInput::start("call read"))
            .collect::<Vec<_>>()
            .await;

        assert!(events.iter().any(|event| {
            matches!(
                event,
                CatEvent::ToolCall { id, name, .. } if id == "read-call" && name == "read"
            )
        }));
        assert!(events.iter().any(|event| {
            matches!(
                event,
                CatEvent::ToolCallResult { id, name, success, result, .. }
                    if id == "read-call"
                        && name == "read"
                        && !success
                        && result.contains("tool not found: read")
            )
        }));
        assert!(events.iter().any(|event| {
            matches!(
                event,
                CatEvent::Text(text) if text.contains("tool not found: read")
            )
        }));
        assert!(events.iter().any(|event| matches!(event, CatEvent::Done)));
        assert!(!events
            .iter()
            .any(|event| matches!(event, CatEvent::Error(_))));
    }

    #[tokio::test]
    async fn agent_context_budget_stops_an_oversized_post_tool_resume() {
        let agent = CatAgent {
            inner: MissingToolInnerAgent,
            local_tools: Arc::new(DefaultToolRegistry::new()),
            model_tools: None,
            data_dir: test_root(),
            workspace_root: test_root(),
            workspace_root_label: "/workspace".to_string(),
            allow_host_absolute_paths: true,
            overflow_bytes: 8_192,
            context_absolute_budget_tokens: Some(1),
            im_bridge: None,
            tool_allowlist: None,
            approval_manager: ToolApprovalManager::new(),
            approval_reviewer: None,
            user_question_manager: UserQuestionManager::new(),
            hook_manager: test_hook_manager(),
            tool_tasks: test_tool_tasks(),
        };

        let events = agent
            .stream_with_input(LoopInput::start("call read"))
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().any(|event| matches!(
            event,
            CatEvent::Error(error) if error.to_string().contains("run `/compact`")
        )));
        assert!(!events
            .iter()
            .any(|event| matches!(event, CatEvent::Text(_))));
    }

    #[tokio::test]
    async fn disallowed_tool_emits_precise_failed_tool_result_and_resumes() {
        let mut local_tools = DefaultToolRegistry::new();
        local_tools.register(InstantTool);
        let agent = CatAgent {
            inner: DisallowedToolInnerAgent,
            local_tools: Arc::new(local_tools),
            model_tools: None,
            data_dir: test_root(),
            workspace_root: test_root(),
            workspace_root_label: "/workspace".to_string(),
            allow_host_absolute_paths: true,
            overflow_bytes: 8_192,
            context_absolute_budget_tokens: None,
            im_bridge: None,
            tool_allowlist: Some(vec!["rg".to_string()]),
            approval_manager: ToolApprovalManager::new(),
            approval_reviewer: None,
            user_question_manager: UserQuestionManager::new(),
            hook_manager: test_hook_manager(),
            tool_tasks: test_tool_tasks(),
        };

        let events = agent
            .stream_with_input(LoopInput::start("call instant"))
            .collect::<Vec<_>>()
            .await;

        assert!(events.iter().any(|event| {
            matches!(
                event,
                CatEvent::ToolCall { id, name, .. } if id == "instant-call" && name == "instant"
            )
        }));
        assert!(events.iter().any(|event| {
            matches!(
                event,
                CatEvent::ToolCallResult { id, name, success, result, .. }
                    if id == "instant-call"
                        && name == "instant"
                        && !success
                        && result.contains("tool is not allowed for current agent: instant")
            )
        }));
        assert!(events.iter().any(|event| {
            matches!(
                event,
                CatEvent::Text(text) if text.contains("tool is not allowed for current agent: instant")
            )
        }));
        assert!(events.iter().any(|event| matches!(event, CatEvent::Done)));
        assert!(!events
            .iter()
            .any(|event| matches!(event, CatEvent::Error(_))));
    }

    #[tokio::test]
    async fn approval_denial_aborts_without_tool_result_or_resume() {
        let mut local_tools = DefaultToolRegistry::new();
        local_tools.register(RiskySendTool);
        let agent = CatAgent {
            inner: ApprovalDeniedInnerAgent,
            local_tools: Arc::new(local_tools),
            model_tools: None,
            data_dir: test_root(),
            workspace_root: test_root(),
            workspace_root_label: "/workspace".to_string(),
            allow_host_absolute_paths: true,
            overflow_bytes: 8_192,
            context_absolute_budget_tokens: None,
            im_bridge: None,
            tool_allowlist: None,
            approval_manager: ToolApprovalManager::new(),
            approval_reviewer: None,
            user_question_manager: UserQuestionManager::new(),
            hook_manager: test_hook_manager(),
            tool_tasks: test_tool_tasks(),
        };

        agent.approval_manager.set_session_policy("manual", crate::approval::ApprovalSessionPolicy::Strict).await;
        let stream = agent.stream_with_input(LoopInput::start("call risky send").metadata(serde_json::json!({"thread_id":"manual"})));
        tokio::pin!(stream);
        let events = tokio::time::timeout(Duration::from_secs(5), async {
            let mut events = Vec::new();
            while let Some(event) = stream.next().await {
                if let CatEvent::ToolApprovalRequested(request) = &event {
                    assert!(agent.approval_manager
                        .decide(&request.id, ToolApprovalDecision::Deny)
                        .await
                        .is_some());
                }
                events.push(event);
            }
            events
        })
        .await
        .unwrap();

        assert!(events
            .iter()
            .any(|event| matches!(event, CatEvent::ToolApprovalRequested(request) if request.tool_call_id == "send-call")));
        assert!(events.iter().any(|event| {
            matches!(
                event,
                CatEvent::ToolApprovalResolved { request, decision }
                    if request.tool_call_id == "send-call"
                        && *decision == crate::approval::ToolApprovalDecision::Deny
            )
        }));
        assert!(!events
            .iter()
            .any(|event| matches!(event, CatEvent::ToolCall { id, .. } if id == "send-call")));
        assert!(!events.iter().any(
            |event| matches!(event, CatEvent::ToolCallResult { id, .. } if id == "send-call")
        ));
        assert!(!events.iter().any(
            |event| matches!(event, CatEvent::Text(text) if text.contains("resumed after denial"))
        ));
        assert!(events.iter().any(|event| matches!(event, CatEvent::Done)));
        assert!(!events
            .iter()
            .any(|event| matches!(event, CatEvent::Error(_))));
    }

    #[tokio::test]
    async fn a2a_approval_waits_for_explicit_allow_and_deny() {
        tokio::task::LocalSet::new().run_until(async {
        for decision in [ToolApprovalDecision::AllowOnce, ToolApprovalDecision::Deny] {
        let mut local_tools = DefaultToolRegistry::new();
        local_tools.register(RiskySendTool);
        let agent = CatAgent {
            inner: ApprovalDeniedInnerAgent,
            local_tools: Arc::new(local_tools),
            model_tools: None,
            data_dir: test_root(),
            workspace_root: test_root(),
            workspace_root_label: "/workspace".to_string(),
            allow_host_absolute_paths: true,
            overflow_bytes: 8_192,
            context_absolute_budget_tokens: None,
            im_bridge: None,
            tool_allowlist: None,
            approval_manager: ToolApprovalManager::new(),
            approval_reviewer: None,
            user_question_manager: UserQuestionManager::new(),
            hook_manager: test_hook_manager(),
            tool_tasks: test_tool_tasks(),
        };
            let manager = Arc::clone(&agent.approval_manager);
        agent.approval_manager.set_session_policy("a2a-approval-thread", crate::approval::ApprovalSessionPolicy::Strict).await;
            let input = LoopInput::start("call risky send").metadata(serde_json::json!({
                "thread_id": "a2a-approval-thread", "platform": "a2a",
            }));
            let events = agent.stream_with_input(input);
            tokio::pin!(events);
            let request = loop {
                match tokio::time::timeout(Duration::from_secs(1), events.next()).await.unwrap().unwrap() {
                    CatEvent::ToolApprovalRequested(request) => break request,
                    _ => {},
                }
            };
            assert_eq!(request.platform.as_deref(), Some("a2a"));
            assert!(matches!(events.next().await, Some(CatEvent::ToolApprovalUpdated(_))));
            assert!(tokio::time::timeout(Duration::from_millis(30), events.next()).await.is_err(),
                "A2A approval must remain pending until the caller decides");
            assert!(manager.decide(&request.id, decision).await.is_some());
            let remaining = tokio::time::timeout(Duration::from_secs(1), events.collect::<Vec<_>>()).await.unwrap();
            assert!(remaining.iter().any(|event| matches!(event,
                CatEvent::ToolApprovalResolved { decision: actual, .. } if *actual == decision)));
            let ran_tool = remaining.iter().any(|event| matches!(event, CatEvent::ToolCall { .. }));
            assert_eq!(ran_tool, decision == ToolApprovalDecision::AllowOnce);
        }
        }).await;
    }

    #[tokio::test]
    async fn cancelling_tool_approval_withdraws_the_request() {
        let mut local_tools = DefaultToolRegistry::new();
        local_tools.register(RiskySendTool);
        let agent = CatAgent {
            inner: ApprovalDeniedInnerAgent,
            local_tools: Arc::new(local_tools),
            model_tools: None,
            data_dir: test_root(),
            workspace_root: test_root(),
            workspace_root_label: "/workspace".to_string(),
            allow_host_absolute_paths: true,
            overflow_bytes: 8_192,
            context_absolute_budget_tokens: None,
            im_bridge: None,
            tool_allowlist: None,
            approval_manager: ToolApprovalManager::new(),
            approval_reviewer: None,
            user_question_manager: UserQuestionManager::new(),
            hook_manager: test_hook_manager(),
            tool_tasks: test_tool_tasks(),
        };
        let cancel = CancellationToken::new();
        agent.approval_manager.set_session_policy("approval-cancel-thread", crate::approval::ApprovalSessionPolicy::Strict).await;
        let input = LoopInput::start("call risky send").metadata(serde_json::json!({
            "thread_id": "approval-cancel-thread",
            "platform": "desktop",
        }));
        let stream = agent.stream_with_input_and_options(
            input,
            CoreStreamOptions {
                cancel: Some(cancel.clone()),
                steer: None,
                steer_behavior: CoreSteerBehavior::Continue,
                async_agent: false,
            },
        );
        tokio::pin!(stream);

        let request = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let event = stream.next().await.expect("stream should emit approval request");
                if let CatEvent::ToolApprovalRequested(request) = event {
                    break request;
                }
            }
        })
        .await
        .expect("approval request should arrive");
        assert_eq!(request.tool_call_id, "send-call");
        assert_eq!(request.platform.as_deref(), Some("desktop"));
        assert!(matches!(stream.next().await, Some(CatEvent::ToolApprovalUpdated(_))));
        assert!(tokio::time::timeout(Duration::from_millis(30), stream.next()).await.is_err());

        cancel.cancel();
        let mut saw_cancelled = false;
        for _ in 0..5 {
            let Some(event) = tokio::time::timeout(Duration::from_secs(1), stream.next())
                .await
                .expect("cancelled approval stream should make progress")
            else {
                break;
            };
            match event {
                CatEvent::ToolApprovalResolved { request, .. } if request.tool_call_id == "send-call" => {
                    panic!("cancelled approval should have no decision");
                }
                CatEvent::Cancelled => {
                    saw_cancelled = true;
                    break;
                }
                CatEvent::ToolCall { id, .. } if id == "send-call" => {
                    panic!("tool should not execute after approval wait is cancelled");
                }
                _ => {}
            }
        }

        assert!(saw_cancelled);
        assert!(agent.approval_manager
            .decide(&request.id, ToolApprovalDecision::AllowOnce)
            .await
            .is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn supervisor_run_stops_after_bounded_tool_rounds() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
        let mut local_tools = DefaultToolRegistry::new();
        local_tools.register(InstantTool);
        let agent = CatAgent {
            inner: EndlessToolInnerAgent,
            local_tools: Arc::new(local_tools),
            model_tools: None,
            data_dir: test_root(),
            workspace_root: test_root(),
            workspace_root_label: "/workspace".to_string(),
            allow_host_absolute_paths: true,
            overflow_bytes: 8_192,
            context_absolute_budget_tokens: None,
            im_bridge: None,
            tool_allowlist: None,
            approval_manager: ToolApprovalManager::new(),
            approval_reviewer: None,
            user_question_manager: UserQuestionManager::new(),
            hook_manager: test_hook_manager(),
            tool_tasks: test_tool_tasks(),
        };

        let events = agent
            .stream_with_input(
                LoopInput::start("keep calling tools")
                    .metadata(serde_json::json!({"supervisor_run": "true"})),
            )
            .collect::<Vec<_>>()
            .await;

        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, CatEvent::ToolCall { .. }))
                .count(),
            8
        );
        assert!(events.iter().any(|event| {
            matches!(event, CatEvent::Error(error) if error.to_string().contains("maximum of 8 tool rounds"))
        }));
            })
            .await;
    }
}
