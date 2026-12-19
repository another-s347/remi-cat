use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use bot_core::{
    ToolApprovalDecision, ToolApprovalRequest, UserQuestionRequest, UserQuestionResponse,
    UserQuestionStatus,
};
use im_feishu::client::{
    build_tool_approval_card, build_tool_approval_resolved_card, build_user_question_card,
    build_user_question_resolved_card, is_retryable_cot_error,
};
use im_feishu::{CotEvent, CotMessage, FeishuGateway};
use serde_json::{json, Value};
use tracing::warn;

const COT_FLUSH_INTERVAL: Duration = Duration::from_millis(350);
const COT_FLUSH_EVENT_LIMIT: usize = 12;
const COT_TEXT_MAX_CHARS: usize = 100;
// Feishu does not publish a numeric limit for one event's JSON-string content.
// Keep each serialized content conservatively small despite that unknown limit.
const COT_EVENT_CONTENT_MAX_BYTES: usize = 3_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FeishuReplyKind {
    Text,
    Thinking,
    ToolCall,
    ToolResult,
    SupervisorThinking,
    SupervisorMessage,
    Supervisor,
    Stats,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NarrativeKind {
    Text,
    Reasoning,
}

impl NarrativeKind {
    fn for_reply(kind: FeishuReplyKind) -> Self {
        match kind {
            FeishuReplyKind::Thinking | FeishuReplyKind::SupervisorThinking => Self::Reasoning,
            _ => Self::Text,
        }
    }
}

struct ActiveNarrative {
    id: String,
    kind: NarrativeKind,
    title: String,
    content: String,
}

/// Maps one assistant run to one native Feishu COT message. The final answer
/// deliberately remains an ordinary reply card so it is visible independently
/// from the collapsed process view.
pub(super) struct FeishuReplyStream {
    gateway: FeishuGateway,
    chat_id: String,
    parent_message_id: String,
    thread_id: String,
    run_id: String,
    pending_final_text: String,
    final_output_committed: bool,
    final_response_id: Option<String>,
    delivered_response_ids: HashSet<String>,
    final_delivery_error: Option<String>,
    cot: Option<CotMessage>,
    cot_create_failed: bool,
    cot_completed: bool,
    pending_events: Vec<CotEvent>,
    last_cot_flush: Instant,
    active_narrative: Option<ActiveNarrative>,
    sequence: u64,
    last_event_timestamp: u64,
    activities: HashSet<String>,
    completed_tools: HashSet<String>,
    approval_cards: HashMap<String, String>,
    question_cards: HashMap<String, String>,
}

impl FeishuReplyStream {
    pub(super) fn new(gateway: FeishuGateway, chat_id: String, parent_message_id: String) -> Self {
        Self {
            gateway,
            chat_id: chat_id.clone(),
            thread_id: chat_id,
            parent_message_id,
            run_id: format!("run-{}", uuid::Uuid::new_v4()),
            pending_final_text: String::new(),
            final_output_committed: false,
            final_response_id: None,
            delivered_response_ids: HashSet::new(),
            final_delivery_error: None,
            cot: None,
            cot_create_failed: false,
            cot_completed: false,
            pending_events: Vec::new(),
            last_cot_flush: Instant::now() - COT_FLUSH_INTERVAL,
            active_narrative: None,
            sequence: 0,
            last_event_timestamp: 0,
            activities: HashSet::new(),
            completed_tools: HashSet::new(),
            approval_cards: HashMap::new(),
            question_cards: HashMap::new(),
        }
    }

    pub(super) async fn start(&mut self) {
        self.ensure_cot().await;
    }

    pub(super) async fn push(&mut self, kind: FeishuReplyKind, chunk: &str) {
        if kind == FeishuReplyKind::Text {
            self.close_active_narrative().await;
            self.pending_final_text.push_str(chunk);
            return;
        }
        if kind == FeishuReplyKind::Error {
            if self.final_delivery_error.is_some() {
                return;
            }
            // An error after a delivered foreground answer is a distinct
            // message too; never reuse that answer's idempotency key.
            self.final_response_id = Some(format!("error-{}", uuid::Uuid::new_v4()));
            self.final_output_committed = false;
            self.flush_pending_as_process().await;
            self.fail_run("AGENT_ERROR", chunk).await;
            self.pending_final_text = chunk.to_string();
            let result = self.send_final(chunk).await;
            self.record_delivery_result(result);
            return;
        }
        self.flush_pending_as_process().await;
        self.append_narrative(kind, chunk).await;
    }

    pub(super) async fn replace(&mut self, kind: FeishuReplyKind, content: &str) {
        self.flush_pending_as_process().await;
        self.close_active_narrative().await;
        self.append_narrative(kind, content).await;
    }

    pub(super) async fn push_auxiliary(&mut self, kind: FeishuReplyKind, chunk: &str) {
        self.close_active_narrative().await;
        self.append_narrative(kind, chunk).await;
        self.close_active_narrative().await;
    }

    pub(super) async fn start_new_cell(&mut self) {
        self.flush_pending_as_process().await;
        self.close_active_narrative().await;
    }

    pub(super) async fn finish(&mut self) {
        if self.cot_completed || self.final_delivery_error.is_some() {
            return;
        }
        self.flush_pending_as_process().await;
        if self.cot.is_some() {
            self.fail_run("STREAM_ENDED", "运行未收到完成事件").await;
        }
    }

    pub(super) async fn commit_final_output(&mut self) -> anyhow::Result<()> {
        self.commit_response_output().await?;
        self.finish_run("done").await;
        Ok(())
    }

    // A completed foreground response is deliverable while background tools
    // keep this COT run alive. Only terminal Done completes the process view.
    pub(super) async fn commit_response_output(&mut self) -> anyhow::Result<()> {
        if self.final_output_committed || self.final_delivery_error.is_some() {
            return self.delivery_result();
        }
        self.close_active_narrative().await;
        let result = self.send_final(&self.pending_final_text).await;
        let delivered = result.is_ok();
        self.record_delivery_result(result);
        if !delivered {
            self.fail_run(
                "DELIVERY_FAILED",
                "最终回复发送失败，回复内容已保留。请重试。",
            )
            .await;
        }
        self.delivery_result()
    }

    fn record_delivery_result(&mut self, result: anyhow::Result<()>) {
        match result {
            Ok(()) => {
                self.final_output_committed = true;
                if let Some(id) = &self.final_response_id {
                    self.delivered_response_ids.insert(id.clone());
                }
                self.pending_final_text.clear();
                self.final_delivery_error = None;
            }
            Err(error) => {
                warn!("Feishu final delivery failed: {error:#}");
                self.final_delivery_error =
                    Some(format!("Feishu final delivery failed: {error:#}"));
            }
        }
    }

    pub(super) fn delivery_result(&self) -> anyhow::Result<()> {
        match &self.final_delivery_error {
            Some(error) => Err(anyhow::anyhow!(error.clone())),
            None => Ok(()),
        }
    }

    pub(super) fn set_pending_final_text(&mut self, text: String) {
        if !self.final_output_committed && self.final_delivery_error.is_none() {
            self.pending_final_text = text;
        }
    }

    pub(super) fn accepts_response(&self, id: &str) -> bool {
        self.final_delivery_error.is_none() && !self.delivered_response_ids.contains(id)
    }

    pub(super) fn set_pending_response(&mut self, id: String, text: String) -> bool {
        if !self.accepts_response(&id) {
            return false;
        }
        self.final_response_id = Some(id);
        self.final_output_committed = false;
        self.pending_final_text = text;
        true
    }

    /// End the current process view and start a new one anchored to the
    /// message that supplied the injected steer. The final reply follows the
    /// same anchor rather than the message that started the original run.
    pub(super) async fn switch_to_steer(&mut self, parent_message_id: &str) {
        if parent_message_id.is_empty() || self.parent_message_id == parent_message_id {
            return;
        }
        self.flush_pending_as_process().await;
        self.close_active_narrative().await;
        self.finish_run("done").await;

        self.reset_for_steer(parent_message_id);
        self.ensure_cot().await;
    }

    fn reset_for_steer(&mut self, parent_message_id: &str) {
        self.parent_message_id = parent_message_id.to_string();
        self.run_id = format!("run-{}", uuid::Uuid::new_v4());
        self.pending_final_text.clear();
        self.final_output_committed = false;
        self.final_response_id = None;
        self.delivered_response_ids.clear();
        self.final_delivery_error = None;
        self.cot = None;
        self.cot_create_failed = false;
        self.cot_completed = false;
        self.pending_events.clear();
        self.last_cot_flush = Instant::now() - COT_FLUSH_INTERVAL;
        self.active_narrative = None;
        self.sequence = 0;
        self.last_event_timestamp = 0;
        self.activities.clear();
        self.completed_tools.clear();
    }

    pub(super) async fn interrupt_run(&mut self, reason: &str) {
        self.flush_pending_as_process().await;
        self.close_active_narrative().await;
        if self.cot.is_none() || self.cot_completed {
            return;
        }
        self.queue_event(
            "RUN_FINISHED",
            json!({
                "threadId": self.thread_id,
                "runId": self.run_id,
                "status": "interrupted",
                "reason": reason,
                "input": {"statusText": {"interrupted": {
                    "zh_cn": "任务已中断", "en_us": "Interrupted"
                }}}
            }),
        )
        .await;
        self.complete_run("error").await;
    }

    async fn ensure_cot(&mut self) -> bool {
        if self.cot.is_some() {
            return true;
        }
        if self.cot_create_failed || self.cot_completed {
            return false;
        }
        match self
            .gateway
            .create_cot(&self.chat_id, &self.parent_message_id)
            .await
        {
            Ok(cot) => {
                self.cot = Some(cot);
                let timestamp = self.next_event_timestamp();
                self.pending_events.push(CotEvent::at(
                    "RUN_STARTED",
                    json!({
                        "threadId": self.thread_id,
                        "runId": self.run_id,
                        "input": {"statusText": {
                            "running": {"zh_cn": "任务进行中", "en_us": "Working on it"},
                            "thinking": {"zh_cn": "正在思考", "en_us": "Thinking"},
                            "done": {"zh_cn": "任务已完成", "en_us": "Done"},
                            "error": {"zh_cn": "任务失败", "en_us": "Failed"},
                            "paused": {"zh_cn": "任务已暂停", "en_us": "Paused"},
                            "interrupted": {"zh_cn": "任务已中断", "en_us": "Interrupted"}
                        }}
                    }),
                    timestamp,
                ));
                true
            }
            Err(err) => {
                self.cot_create_failed = true;
                warn!("create Feishu COT failed: {err:#}");
                false
            }
        }
    }

    async fn queue_event(&mut self, event_type: &str, content: serde_json::Value) {
        if !self.enqueue_event(event_type, content).await {
            return;
        }
        self.flush_events_if_due().await;
    }

    async fn enqueue_event(&mut self, event_type: &str, content: serde_json::Value) -> bool {
        if !self.ensure_cot().await {
            return false;
        }
        let Some(payload) = bounded_cot_payload(content) else {
            warn!(
                event_type,
                "Feishu COT event cannot fit the content limit; skipping it"
            );
            return false;
        };
        let timestamp = self.next_event_timestamp();
        self.pending_events
            .push(CotEvent::at(event_type, payload, timestamp));
        if self.pending_events.len() >= COT_FLUSH_EVENT_LIMIT {
            self.flush_events().await;
        }
        true
    }

    async fn flush_events_if_due(&mut self) {
        let force = self.pending_events.len() >= COT_FLUSH_EVENT_LIMIT
            || self.last_cot_flush.elapsed() >= COT_FLUSH_INTERVAL;
        if force {
            self.flush_events().await;
        }
    }

    fn next_event_timestamp(&mut self) -> u64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let timestamp = now.max(self.last_event_timestamp.saturating_add(1));
        self.last_event_timestamp = timestamp;
        timestamp
    }

    async fn flush_events(&mut self) {
        let Some(cot) = self.cot.clone() else {
            return;
        };
        while !self.pending_events.is_empty() {
            let count = self.pending_events.len().min(COT_FLUSH_EVENT_LIMIT);
            let events: Vec<_> = self.pending_events.drain(..count).collect();
            match self.gateway.append_cot_events(&cot, &events).await {
                Ok(()) => self.last_cot_flush = Instant::now(),
                Err(err) => {
                    warn!("append Feishu COT events failed: {err:#}");
                    if is_retryable_cot_error(&err) {
                        let mut retry = events;
                        retry.append(&mut self.pending_events);
                        self.pending_events = retry;
                        break;
                    }
                    // Retrying an invalid payload forever only prevents later events
                    // (including RUN_FINISHED) from being delivered.
                    warn!(
                        discarded_events = events.len(),
                        "discarding invalid Feishu COT batch"
                    );
                }
            }
        }
    }

    async fn append_narrative(&mut self, reply_kind: FeishuReplyKind, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let kind = NarrativeKind::for_reply(reply_kind);
        if self.active_narrative.as_ref().map(|active| active.kind) != Some(kind) {
            self.close_active_narrative().await;
            self.sequence += 1;
            self.active_narrative = Some(ActiveNarrative {
                id: format!("narrative-{}", self.sequence),
                kind,
                title: match reply_kind {
                    FeishuReplyKind::Thinking => "Thinking".to_string(),
                    FeishuReplyKind::SupervisorThinking => "Supervisor thinking".to_string(),
                    _ => process_title(delta),
                },
                content: String::new(),
            });
        }
        let Some(active) = self.active_narrative.as_mut() else {
            return;
        };
        active.content.push_str(delta);
    }

    async fn close_active_narrative(&mut self) {
        let Some(active) = self.active_narrative.take() else {
            return;
        };
        if active.content.is_empty() {
            return;
        }
        match active.kind {
            NarrativeKind::Text => {
                self.enqueue_event(
                    "TEXT_MESSAGE_START",
                    json!({"messageId": active.id, "role": "assistant"}),
                )
                .await;
                self.enqueue_event(
                    "TEXT_MESSAGE_CONTENT",
                    json!({"messageId": active.id, "delta": active.content}),
                )
                .await;
                self.enqueue_event("TEXT_MESSAGE_END", json!({"messageId": active.id}))
                    .await;
            }
            NarrativeKind::Reasoning => {
                self.enqueue_process_title(&active.id, &active.title).await;
                self.enqueue_event("REASONING_START", json!({"messageId": active.id}))
                    .await;
                self.enqueue_event(
                    "REASONING_MESSAGE_START",
                    json!({"messageId": active.id, "role": "reasoning"}),
                )
                .await;
                self.enqueue_event(
                    "REASONING_MESSAGE_CONTENT",
                    json!({"messageId": active.id, "delta": active.content}),
                )
                .await;
                self.enqueue_event("REASONING_MESSAGE_END", json!({"messageId": active.id}))
                    .await;
                self.enqueue_event("REASONING_END", json!({"messageId": active.id}))
                    .await;
            }
        }
        self.flush_events().await;
    }

    async fn enqueue_process_title(&mut self, cell_id: &str, title: &str) {
        if title.trim().is_empty() {
            return;
        }
        self.enqueue_event(
            "TEXT_MESSAGE_CHUNK",
            json!({
                "messageId": format!("title-{cell_id}"),
                "role": "assistant",
                "delta": title
            }),
        )
        .await;
    }

    async fn flush_pending_as_process(&mut self) {
        if self.pending_final_text.is_empty() {
            return;
        }
        let content = std::mem::take(&mut self.pending_final_text);
        self.close_active_narrative().await;
        self.append_narrative(FeishuReplyKind::SupervisorMessage, &content)
            .await;
        self.close_active_narrative().await;
    }

    async fn finish_run(&mut self, status: &str) {
        if self.cot.is_none() || self.cot_completed {
            return;
        }
        self.queue_event(
            "RUN_FINISHED",
            json!({
                "threadId": self.thread_id,
                "runId": self.run_id,
                "status": status,
                "input": {"statusText": {"done": {
                    "zh_cn": "任务已完成", "en_us": "Done"
                }}}
            }),
        )
        .await;
        self.complete_run("done").await;
    }

    async fn fail_run(&mut self, code: &str, message: &str) {
        self.close_active_narrative().await;
        if self.cot.is_none() || self.cot_completed {
            return;
        }
        self.queue_event(
            "RUN_ERROR",
            json!({
                "threadId": self.thread_id,
                "runId": self.run_id,
                "message": message,
                "code": code,
                "input": {"statusText": {"error": {
                    "zh_cn": "任务失败", "en_us": "Failed"
                }}}
            }),
        )
        .await;
        self.complete_run("error").await;
    }

    async fn complete_run(&mut self, reason: &str) {
        self.flush_events().await;
        let Some(cot) = self.cot.as_ref() else {
            return;
        };
        match self.gateway.complete_cot(cot, reason).await {
            Ok(()) => self.cot_completed = true,
            Err(err) => warn!("complete Feishu COT failed: {err:#}"),
        }
    }

    async fn send_final(&self, content: &str) -> anyhow::Result<()> {
        let card_gateway = self.gateway.clone();
        let text_gateway = self.gateway.clone();
        let card_parent = self.parent_message_id.clone();
        let text_parent = card_parent.clone();
        deliver_final_with(
            content,
            self.final_response_id.as_deref().unwrap_or(&self.run_id),
            move |text, id| {
                let gateway = card_gateway.clone();
                let parent = card_parent.clone();
                async move { gateway.reply_final_card(&parent, &text, &id).await }
            },
            move |text, id| {
                let gateway = text_gateway.clone();
                let parent = text_parent.clone();
                async move { gateway.reply_final_text(&parent, &text, &id).await }
            },
        )
        .await
    }

    pub(super) async fn update_tool(&mut self, call_id: &str, line: &str, done: bool) -> bool {
        self.update_activity(call_id, "tool", "bash", line, done)
            .await
    }

    pub(super) async fn update_context_compaction(
        &mut self,
        id: &str,
        line: &str,
        done: bool,
    ) -> bool {
        self.update_activity(
            &format!("compaction-{id}"),
            "context_compaction",
            "read",
            line,
            done,
        )
        .await
    }

    pub(super) async fn update_sub_session(&mut self, id: &str, line: &str, done: bool) -> bool {
        self.update_activity(
            &format!("sub-session-{id}"),
            "sub_session",
            "task",
            line,
            done,
        )
        .await
    }

    pub(super) async fn update_status(&mut self, id: &str, line: &str) -> bool {
        self.update_activity(&format!("status-{id}"), "status", "task", line, false)
            .await
    }

    pub(super) async fn finish_status(&mut self, id: &str, line: &str) -> bool {
        let key = format!("status-{id}");
        if !self.activities.contains(&key) {
            return false;
        }
        self.update_activity(&key, "status", "task", line, true)
            .await;
        true
    }

    async fn update_activity(
        &mut self,
        id: &str,
        name: &str,
        icon: &str,
        line: &str,
        done: bool,
    ) -> bool {
        let (created, events) = self.activity_events(id, name, icon, line, done);
        if events.is_empty() {
            return false;
        }
        self.flush_pending_as_process().await;
        self.close_active_narrative().await;
        for (event_type, content) in events {
            self.enqueue_event(event_type, content).await;
        }
        self.flush_events().await;
        created
    }

    fn activity_events(
        &mut self,
        id: &str,
        name: &str,
        icon: &str,
        line: &str,
        done: bool,
    ) -> (bool, Vec<(&'static str, Value)>) {
        if name == "tool" && self.completed_tools.contains(id) {
            return (false, Vec::new());
        }
        let mut events = Vec::new();
        let created = self.activities.insert(id.to_string());
        if created {
            events.push((
                "TOOL_CALL_START",
                json!({
                    "toolCallId": id,
                    "toolCallName": name,
                    "title": line,
                    "icon": icon,
                    "status": "running"
                }),
            ));
            events.push(("TOOL_CALL_END", json!({"toolCallId": id})));
        }
        if done {
            if name == "tool" {
                self.completed_tools.insert(id.to_string());
            }
            events.push((
                "TOOL_CALL_RESULT",
                json!({
                    "messageId": format!("result-{id}"),
                    "toolCallId": id,
                    "content": line,
                    "role": "tool",
                    "status": "completed"
                }),
            ));
        }
        (created, events)
    }

    async fn send_interactive_card(&self, card: serde_json::Value) -> anyhow::Result<String> {
        self.gateway
            .reply_card_raw(&self.parent_message_id, card)
            .await
    }

    pub(super) async fn approval_requested(&mut self, request: &ToolApprovalRequest) {
        self.flush_pending_as_process().await;
        self.close_active_narrative().await;
        let card = build_tool_approval_card(
            &request.id,
            &request.tool_name,
            tool_risk_value(request.risk),
            &request.args_summary,
            approval_review_text(request).as_deref(),
        );
        match self.send_interactive_card(card).await {
            Ok(message_id) => {
                self.approval_cards.insert(request.id.clone(), message_id);
            }
            Err(err) => warn!("send approval card failed: {err:#}"),
        }
    }

    pub(super) async fn approval_updated(&mut self, request: &ToolApprovalRequest) {
        let Some(message_id) = self.approval_cards.get(&request.id) else {
            return;
        };
        let card = build_tool_approval_card(
            &request.id,
            &request.tool_name,
            tool_risk_value(request.risk),
            &request.args_summary,
            approval_review_text(request).as_deref(),
        );
        if let Err(err) = self.gateway.update_card_raw(message_id, card).await {
            warn!("update approval card failed: {err:#}");
        }
    }

    pub(super) async fn approval_resolved(
        &mut self,
        request: &ToolApprovalRequest,
        decision: ToolApprovalDecision,
    ) {
        let Some(message_id) = self.approval_cards.remove(&request.id) else {
            return;
        };
        let card = build_tool_approval_resolved_card(
            tool_approval_decision_value(decision),
            tool_risk_value(request.risk),
        );
        if let Err(err) = self.gateway.update_card_raw(&message_id, card).await {
            warn!("resolve approval card failed: {err:#}");
        }
    }

    pub(super) async fn user_question_requested(&mut self, request: &UserQuestionRequest) {
        self.flush_pending_as_process().await;
        self.close_active_narrative().await;
        let options = request
            .options
            .iter()
            .map(|option| serde_json::to_value(option).unwrap_or(serde_json::Value::Null))
            .collect::<Vec<_>>();
        let card = build_user_question_card(
            &request.id,
            &request.question,
            request.reason.as_deref(),
            &options,
            request.allow_free_text,
            request.placeholder.as_deref(),
        );
        match self.send_interactive_card(card).await {
            Ok(message_id) => {
                self.question_cards.insert(request.id.clone(), message_id);
            }
            Err(err) => warn!("send user question card failed: {err:#}"),
        }
    }

    pub(super) async fn user_question_updated(&mut self, request: &UserQuestionRequest) {
        let Some(message_id) = self.question_cards.get(&request.id) else {
            return;
        };
        let options = request
            .options
            .iter()
            .map(|option| serde_json::to_value(option).unwrap_or(serde_json::Value::Null))
            .collect::<Vec<_>>();
        let card = build_user_question_card(
            &request.id,
            &request.question,
            request.reason.as_deref(),
            &options,
            request.allow_free_text,
            request.placeholder.as_deref(),
        );
        if let Err(err) = self.gateway.update_card_raw(message_id, card).await {
            warn!("update user question card failed: {err:#}");
        }
    }

    pub(super) async fn user_question_resolved(
        &mut self,
        request: &UserQuestionRequest,
        response: &UserQuestionResponse,
    ) {
        let Some(message_id) = self.question_cards.remove(&request.id) else {
            return;
        };
        let card = build_user_question_resolved_card(
            &request.question,
            user_question_status_value(response.status),
            response.answer_text.as_deref(),
        );
        if let Err(err) = self.gateway.update_card_raw(&message_id, card).await {
            warn!("resolve user question card failed: {err:#}");
        }
    }
}

fn process_title(content: &str) -> String {
    const MAX_CHARS: usize = 96;
    let title = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .trim_start_matches('#')
        .trim();
    let plain = title
        .chars()
        .filter(|character| !matches!(character, '*' | '`'))
        .collect::<String>();
    let mut chars = plain.trim().chars();
    let mut compact = chars.by_ref().take(MAX_CHARS).collect::<String>();
    if chars.next().is_some() {
        compact.push('…');
    }
    compact
}

fn tool_approval_decision_value(decision: ToolApprovalDecision) -> &'static str {
    match decision {
        ToolApprovalDecision::Deny => "deny",
        ToolApprovalDecision::AllowOnce => "allow_once",
        ToolApprovalDecision::AllowSameCommandSession => "allow_same_command_session",
        ToolApprovalDecision::AllowRiskLevelSession => "allow_risk_level_session",
        ToolApprovalDecision::AlwaysAllowSameCommand => "always_allow_same_command",
    }
}

fn user_question_status_value(status: UserQuestionStatus) -> &'static str {
    match status {
        UserQuestionStatus::Answered => "answered",
        UserQuestionStatus::Cancelled => "cancelled",
    }
}

fn tool_risk_value(risk: bot_core::approval::ToolRiskLevel) -> &'static str {
    match risk {
        bot_core::approval::ToolRiskLevel::Low => "low",
        bot_core::approval::ToolRiskLevel::Medium => "medium",
        bot_core::approval::ToolRiskLevel::High => "high",
    }
}

fn approval_review_text(request: &ToolApprovalRequest) -> Option<String> {
    let review = request.review.as_ref()?;
    let mut text = review.reason.trim().to_string();
    if !review.concerns.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str("Concerns:");
        for concern in &review.concerns {
            text.push_str("\n- ");
            text.push_str(concern);
        }
    }
    (!text.trim().is_empty()).then_some(text)
}

fn bounded_cot_payload(mut content: Value) -> Option<Value> {
    // Only shorten display text. IDs and structural AG-UI fields must remain
    // unchanged so the START / CONTENT / END sequence still refers to one cell.
    for key in ["content", "title", "message", "reason", "delta"] {
        let Some(original) = content.get(key).and_then(Value::as_str) else {
            continue;
        };
        let mut chars = original.chars();
        let preview: String = chars.by_ref().take(COT_TEXT_MAX_CHARS).collect();
        if chars.next().is_some() {
            let shortened: String = preview
                .chars()
                .take(COT_TEXT_MAX_CHARS - 1)
                .chain(std::iter::once('…'))
                .collect();
            content[key] = json!(shortened);
        }
    }
    (content.to_string().len() <= COT_EVENT_CONTENT_MAX_BYTES).then_some(content)
}

// Keep uncertain transport failures on the same idempotency key. Only an
// explicit card-content rejection is safe to replace with a different message.
async fn deliver_final_with<C, CF, T, TF>(
    content: &str,
    run_id: &str,
    mut card: C,
    mut text: T,
) -> anyhow::Result<()>
where
    C: FnMut(String, String) -> CF,
    CF: std::future::Future<Output = anyhow::Result<String>>,
    T: FnMut(String, String) -> TF,
    TF: std::future::Future<Output = anyhow::Result<String>>,
{
    if content.trim().is_empty() {
        return Ok(());
    }
    match card(content.into(), run_id.into()).await {
        Ok(id) => {
            anyhow::ensure!(!id.is_empty(), "final card response missing message_id");
            Ok(())
        }
        Err(error) => {
            let reason = format!("{error:#}").to_ascii_lowercase();
            let invalid_card = [
                "error 230001",
                "error 230099",
                "invalid card",
                "card content invalid",
            ]
            .iter()
            .any(|value| reason.contains(value));
            if !invalid_card || is_retryable_cot_error(&error) {
                return Err(error);
            }
            warn!("Feishu rejected final card; delivering a plain-text fallback: {error:#}");
            let card_value: Value = serde_json::from_str(&im_feishu::client::card_content(
                &crate::render_structured_fallbacks(content),
            ))?;
            let mut plain = String::from("[回复卡片无法展示，以下为文字和数据内容]\n\n");
            for element in card_value["body"]["elements"].as_array().unwrap() {
                if element["tag"] == "img" {
                    plain.push_str(&format!(
                        "\n[图片：{}]\n",
                        element["alt"]["content"].as_str().unwrap_or("图片")
                    ));
                } else if let Some(value) = element["content"].as_str() {
                    plain.push_str(value);
                }
            }
            let plain = super::mentions::card_mentions_for_text(&plain);
            let mut remaining = plain.as_str();
            let mut index = 0;
            while !remaining.is_empty() {
                let end = super::mentions::text_chunk_end(remaining, 8000);
                let id = text(remaining[..end].to_string(), format!("{run_id}-t{index}")).await?;
                anyhow::ensure!(!id.is_empty(), "fallback text response missing message_id");
                remaining = &remaining[end..];
                index += 1;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        bounded_cot_payload, process_title, FeishuReplyKind, FeishuReplyStream, NarrativeKind,
        COT_EVENT_CONTENT_MAX_BYTES, COT_TEXT_MAX_CHARS,
    };
    use im_feishu::FeishuGateway;
    use serde_json::json;

    #[tokio::test]
    async fn delivered_foreground_response_allows_distinct_background_response() {
        let mut reply = FeishuReplyStream::new(
            FeishuGateway::new("unused", "unused"),
            "oc_test".into(),
            "om_test".into(),
        );
        assert!(reply.set_pending_response("foreground-id".into(), "started".into()));
        reply.record_delivery_result(Ok(()));
        assert!(reply.final_output_committed);
        assert!(
            !reply.cot_completed,
            "foreground delivery must not end the background process view"
        );
        assert!(!reply.set_pending_response("foreground-id".into(), "duplicate".into()));
        assert!(reply.set_pending_response("background-id".into(), "finished".into()));
        assert!(!reply.final_output_committed);
        assert_eq!(reply.final_response_id.as_deref(), Some("background-id"));
        assert_eq!(reply.pending_final_text, "finished");
        reply.record_delivery_result(Ok(()));
        reply.commit_final_output().await.unwrap();
        assert_eq!(reply.delivered_response_ids.len(), 2);
        assert!(!reply.set_pending_response("background-id".into(), "duplicate".into()));
    }

    #[tokio::test]
    async fn failed_delivery_keeps_the_final_for_recovery_and_exposes_the_error() {
        let mut reply = FeishuReplyStream::new(
            FeishuGateway::new("unused", "unused"),
            "oc_test".into(),
            "om_test".into(),
        );
        reply.pending_final_text = "valuable final".into();
        reply.record_delivery_result(Err(anyhow::anyhow!("network unavailable")));
        assert!(!reply.final_output_committed);
        assert_eq!(reply.pending_final_text, "valuable final");
        assert!(reply.delivery_result().is_err());
        assert!(reply
            .commit_final_output()
            .await
            .unwrap_err()
            .to_string()
            .contains("network unavailable"));
        reply.finish().await;
        assert_eq!(reply.pending_final_text, "valuable final");
        reply.record_delivery_result(Ok(()));
        assert!(reply.final_output_committed);
        assert!(reply.pending_final_text.is_empty());
        assert!(reply.delivery_result().is_ok());
    }

    #[tokio::test]
    async fn rejected_cards_fall_back_to_bounded_utf8_text_with_distinct_stable_ids() {
        let sent = std::cell::RefCell::new(Vec::new());
        let content = format!("{}\n![plot](img_v3_test)\n\n```remi-chart\n{{\"kind\":\"bar\",\"points\":[{{\"label\":\"observed\",\"value\":17}}]}}\n```", "数据".repeat(3000));
        super::deliver_final_with(
            &content,
            "run-fixed",
            |_, id| {
                assert_eq!(id, "run-fixed");
                std::future::ready(Err(anyhow::anyhow!(
                    "reply_card error 230001: invalid card"
                )))
            },
            |body, id| {
                assert!(body.len() <= 8000);
                sent.borrow_mut().push((body, id));
                std::future::ready(Ok("om_text".into()))
            },
        )
        .await
        .unwrap();
        let sent = sent.into_inner();
        assert!(sent.len() > 1);
        assert_eq!(sent[0].1, "run-fixed-t0");
        assert_eq!(sent[1].1, "run-fixed-t1");
        let combined = sent
            .iter()
            .map(|(body, _)| body.as_str())
            .collect::<String>();
        assert!(combined.contains(&"数据".repeat(3000)));
        assert!(combined.contains("[图片：plot]"));
        assert!(combined.contains("observed |  | 17"));
        assert!(!combined.contains("remi-chart"));
    }

    #[tokio::test]
    async fn uncertain_failures_do_not_send_a_second_message_and_fallback_failure_surfaces() {
        let result = super::deliver_final_with(
            "final",
            "run-test",
            |_, _| std::future::ready(Err(anyhow::anyhow!("service unavailable"))),
            |_, _| async { panic!("must not create a duplicate message") },
        )
        .await;
        assert!(result.is_err());
        let result = super::deliver_final_with(
            "final",
            "run-test",
            |_, _| std::future::ready(Err(anyhow::anyhow!("error 230001: invalid card"))),
            |_, _| std::future::ready(Err(anyhow::anyhow!("permission denied"))),
        )
        .await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("permission denied"));
    }

    #[test]
    fn steer_resets_cot_and_final_reply_anchor() {
        let gateway = FeishuGateway::new("app", "secret");
        let mut replies = FeishuReplyStream::new(gateway, "oc_chat".into(), "om_first".into());
        let first_run_id = replies.run_id.clone();
        replies.pending_final_text = "old final".into();
        replies.cot_completed = true;
        replies.cot_create_failed = true;
        replies.final_output_committed = true;
        replies.activities.insert("status-old".into());
        replies.completed_tools.insert("tool-old".into());

        replies.reset_for_steer("om_steer");

        assert_eq!(replies.parent_message_id, "om_steer");
        assert_ne!(replies.run_id, first_run_id);
        assert!(replies.pending_final_text.is_empty());
        assert!(!replies.cot_completed);
        assert!(!replies.cot_create_failed);
        assert!(!replies.final_output_committed);
        assert!(replies.activities.is_empty());
        assert!(replies.completed_tools.is_empty());

        let steer_run_id = replies.run_id.clone();
        replies.reset_for_steer("om_second_steer");
        assert_eq!(replies.parent_message_id, "om_second_steer");
        assert_ne!(replies.run_id, steer_run_id);
    }

    #[test]
    fn tool_lifecycle_has_one_start_and_result_without_extra_text_cells() {
        let gateway = FeishuGateway::new("app", "secret");
        let mut replies = FeishuReplyStream::new(gateway, "oc_chat".into(), "om_msg".into());
        let (created, mut events) =
            replies.activity_events("call-1", "tool", "bash", "Running bash", false);
        assert!(created);
        // Argument deltas and the complete ToolCall describe the same invocation.
        for line in ["Running bash: sleep 20", "Running bash: sleep 20"] {
            let (created, updates) = replies.activity_events("call-1", "tool", "bash", line, false);
            assert!(!created);
            events.extend(updates);
        }
        events.extend(
            replies
                .activity_events("call-1", "tool", "bash", "Done bash", true)
                .1,
        );
        // A repeated result or a late start must not render another cell.
        events.extend(
            replies
                .activity_events("call-1", "tool", "bash", "Done bash", true)
                .1,
        );
        events.extend(
            replies
                .activity_events("call-1", "tool", "bash", "Running bash", false)
                .1,
        );
        assert_eq!(
            events.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            vec!["TOOL_CALL_START", "TOOL_CALL_END", "TOOL_CALL_RESULT"]
        );
        assert!(events
            .iter()
            .all(|(_, content)| content["toolCallId"] == "call-1"));
        assert_eq!(events[2].1["messageId"], "result-call-1");
        // Identical tool text with a different ID is a separate invocation.
        assert!(
            replies
                .activity_events("call-2", "tool", "bash", "Running bash", false)
                .0
        );
        replies.reset_for_steer("om_steer");
        assert!(
            replies
                .activity_events("call-1", "tool", "bash", "Running bash", false)
                .0
        );
    }

    #[test]
    fn result_without_start_creates_one_complete_tool_lifecycle() {
        let gateway = FeishuGateway::new("app", "secret");
        let mut replies = FeishuReplyStream::new(gateway, "oc_chat".into(), "om_msg".into());
        let (created, events) =
            replies.activity_events("call-1", "tool", "bash", "Done bash", true);
        assert!(created);
        assert_eq!(
            events.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            vec!["TOOL_CALL_START", "TOOL_CALL_END", "TOOL_CALL_RESULT"]
        );
        assert!(replies
            .activity_events("call-1", "tool", "bash", "Done bash", true)
            .1
            .is_empty());
    }

    #[test]
    fn reasoning_is_hidden_inside_expanded_cot() {
        assert_eq!(
            NarrativeKind::for_reply(FeishuReplyKind::Thinking),
            NarrativeKind::Reasoning
        );
        assert_eq!(
            NarrativeKind::for_reply(FeishuReplyKind::SupervisorThinking),
            NarrativeKind::Reasoning
        );
    }

    #[test]
    fn progress_copy_uses_cot_text_events() {
        assert_eq!(
            NarrativeKind::for_reply(FeishuReplyKind::SupervisorMessage),
            NarrativeKind::Text
        );
        assert_eq!(
            NarrativeKind::for_reply(FeishuReplyKind::Stats),
            NarrativeKind::Text
        );
    }

    #[test]
    fn process_copy_uses_the_first_non_empty_cell_title() {
        assert_eq!(
            process_title("\n**Running bash** — cargo test\nmore details"),
            "Running bash — cargo test"
        );
    }

    #[test]
    fn long_reasoning_keeps_a_hundred_unicode_characters() {
        let original = "思考\n\"下一步\"\\".repeat(1_000);
        let payload =
            bounded_cot_payload(json!({"messageId": "narrative-1", "delta": original})).unwrap();
        let preview = payload["delta"].as_str().unwrap();
        assert_eq!(preview.chars().count(), COT_TEXT_MAX_CHARS);
        assert!(preview.ends_with('…'));
        assert!(original.starts_with(preview.trim_end_matches('…')));
        assert!(payload.to_string().len() <= COT_EVENT_CONTENT_MAX_BYTES);
        assert_eq!(payload["messageId"], "narrative-1");
    }

    #[test]
    fn long_tool_result_is_truncated_but_keeps_valid_event_fields() {
        let payload = bounded_cot_payload(
            json!({"messageId": "result-1", "toolCallId": "1", "content": "输出".repeat(2_000), "role": "tool"}),
        ).unwrap();
        assert!(payload.to_string().len() <= COT_EVENT_CONTENT_MAX_BYTES);
        assert_eq!(
            payload["content"].as_str().unwrap().chars().count(),
            COT_TEXT_MAX_CHARS
        );
        assert!(payload["content"].as_str().unwrap().ends_with('…'));
        assert_eq!(payload["toolCallId"], "1");
    }

    #[test]
    fn short_cot_event_is_unchanged() {
        let content = json!({"messageId": "narrative-1", "delta": "hello"});
        assert_eq!(bounded_cot_payload(content.clone()), Some(content));
    }
}
