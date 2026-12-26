//! Sentry Agent Tracing backend.
//!
//! This adapter translates the agent-loop lifecycle into Sentry's GenAI span
//! conventions. It intentionally relies on an already-configured Sentry hub;
//! applications remain responsible for DSNs, sampling, transports, and consent.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sentry::protocol::{SpanStatus, Value};
use sentry::{TransactionContext, TransactionOrSpan};

use crate::tracing::{
    ExternalToolResultTrace, InterruptTrace, ModelEndTrace, ModelStartTrace, ResumeTrace,
    RunEndTrace, RunStartTrace, RunStatus, ToolEndTrace, ToolExecutionHandoffTrace, ToolStartTrace,
    Tracer, TurnStartTrace,
};
use crate::types::{SpanKind, SpanNode};

const MAX_CONTENT_BYTES: usize = 32 * 1024;
const ORIGIN: &str = "manual.ai.remi-agentloop";

/// Optional content sanitizer applied to every string before it is attached to
/// a Sentry span.
pub type ContentRedactor = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// Configuration for [`SentryTracer`].
#[derive(Clone)]
pub struct SentryTraceOptions {
    pub agent_name: String,
    pub provider_name: Option<String>,
    pub capture_content: bool,
    pub content_redactor: Option<ContentRedactor>,
}

impl SentryTraceOptions {
    pub fn new(agent_name: impl Into<String>) -> Self {
        Self {
            agent_name: agent_name.into(),
            provider_name: None,
            capture_content: false,
            content_redactor: None,
        }
    }

    pub fn with_provider_name(mut self, provider_name: impl Into<String>) -> Self {
        let provider_name = provider_name.into();
        self.provider_name = (!provider_name.trim().is_empty()).then_some(provider_name);
        self
    }

    pub fn with_content_capture(mut self, enabled: bool) -> Self {
        self.capture_content = enabled;
        self
    }

    pub fn with_content_redactor(mut self, redactor: ContentRedactor) -> Self {
        self.content_redactor = Some(redactor);
        self
    }
}

impl Default for SentryTraceOptions {
    fn default() -> Self {
        Self::new("agent")
    }
}

struct ActiveSpan {
    handle: TransactionOrSpan,
    parent_id: Option<String>,
    run_id: String,
    kind: SpanKind,
}

/// Converts agent lifecycle notifications into Sentry GenAI transactions and
/// spans. All state is local and synchronized so parallel tools and sub-agents
/// can share one tracer safely.
pub struct SentryTracer {
    options: SentryTraceOptions,
    active: Mutex<HashMap<String, ActiveSpan>>,
}

impl SentryTracer {
    pub fn new(options: SentryTraceOptions) -> Self {
        Self {
            options,
            active: Mutex::new(HashMap::new()),
        }
    }

    fn active(&self) -> std::sync::MutexGuard<'_, HashMap<String, ActiveSpan>> {
        self.active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn parent_id(span: &SpanNode) -> Option<String> {
        span.parent
            .as_deref()
            .map(|parent| parent.span_id.0.clone())
    }

    fn timestamp(value: chrono::DateTime<chrono::Utc>) -> SystemTime {
        let seconds = value.timestamp();
        let nanos = value.timestamp_subsec_nanos();
        if seconds >= 0 {
            UNIX_EPOCH + Duration::new(seconds as u64, nanos)
        } else {
            UNIX_EPOCH
                .checked_sub(Duration::new(seconds.unsigned_abs(), nanos))
                .unwrap_or(UNIX_EPOCH)
        }
    }

    fn run_status(status: &RunStatus) -> SpanStatus {
        match status {
            RunStatus::Completed => SpanStatus::Ok,
            RunStatus::Cancelled | RunStatus::Interrupted => SpanStatus::Cancelled,
            RunStatus::Error => SpanStatus::InternalError,
            RunStatus::MaxTurnsExceeded => SpanStatus::ResourceExhausted,
        }
    }

    fn set_common(&self, span: &TransactionOrSpan, operation: &str) {
        span.set_data("gen_ai.operation.name", Value::String(operation.into()));
        span.set_data(
            "gen_ai.agent.name",
            Value::String(self.options.agent_name.clone()),
        );
        if let Some(provider_name) = &self.options.provider_name {
            span.set_data("gen_ai.provider.name", Value::String(provider_name.clone()));
        }
        match span {
            TransactionOrSpan::Transaction(transaction) => transaction.set_origin(ORIGIN),
            TransactionOrSpan::Span(_) => {
                span.set_data("sentry.origin", Value::String(ORIGIN.into()))
            }
        }
    }

    fn insert_span(
        &self,
        node: &SpanNode,
        run_id: &str,
        operation: &str,
        name: &str,
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> TransactionOrSpan {
        let parent_id = Self::parent_id(node);
        let parent = parent_id
            .as_ref()
            .and_then(|id| self.active().get(id).map(|span| span.handle.clone()));
        let handle = match parent {
            Some(parent) => parent
                .start_child_with_details(
                    operation,
                    name,
                    sentry::protocol::SpanId::default(),
                    Self::timestamp(timestamp),
                )
                .into(),
            None => sentry::start_transaction_with_timestamp(
                TransactionContext::new(name, operation),
                Self::timestamp(timestamp),
            )
            .into(),
        };
        self.set_common(&handle, operation.trim_start_matches("gen_ai."));
        handle.set_data("remi.run_id", Value::String(run_id.to_string()));
        self.active().insert(
            node.span_id.0.clone(),
            ActiveSpan {
                handle: handle.clone(),
                parent_id,
                run_id: run_id.to_string(),
                kind: node.kind.clone(),
            },
        );
        handle
    }

    fn update_span(&self, span_id: &str, update: impl FnOnce(&TransactionOrSpan)) {
        if let Some(span) = self.active().get(span_id) {
            update(&span.handle);
        }
    }

    fn finish_span(
        &self,
        span_id: &str,
        timestamp: chrono::DateTime<chrono::Utc>,
        update: impl FnOnce(&TransactionOrSpan),
    ) {
        let span = self.active().remove(span_id);
        if let Some(span) = span {
            update(&span.handle);
            span.handle
                .finish_with_timestamp(Self::timestamp(timestamp));
        }
    }

    fn is_descendant(
        active: &HashMap<String, ActiveSpan>,
        candidate: &str,
        ancestor: &str,
    ) -> bool {
        let mut current = active
            .get(candidate)
            .and_then(|span| span.parent_id.as_deref());
        while let Some(parent) = current {
            if parent == ancestor {
                return true;
            }
            current = active
                .get(parent)
                .and_then(|span| span.parent_id.as_deref());
        }
        false
    }

    fn finish_descendants(&self, root_id: &str, timestamp: chrono::DateTime<chrono::Utc>) {
        loop {
            let next = {
                let active = self.active();
                active
                    .keys()
                    .find(|candidate| Self::is_descendant(&active, candidate, root_id))
                    .cloned()
            };
            let Some(next) = next else {
                break;
            };
            self.finish_span(&next, timestamp, |span| {
                if span.get_status().is_none() {
                    span.set_status(SpanStatus::Cancelled);
                }
            });
        }
    }

    fn redact_value(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                if let Some(redactor) = &self.options.content_redactor {
                    *text = redactor(text);
                }
            }
            Value::Array(values) => {
                for value in values {
                    self.redact_value(value);
                }
            }
            Value::Object(values) => {
                for value in values.values_mut() {
                    self.redact_value(value);
                }
            }
            _ => {}
        }
    }

    fn content_value<T: serde::Serialize>(&self, value: &T) -> Option<(Value, bool)> {
        if !self.options.capture_content {
            return None;
        }
        let mut value = serde_json::to_value(value).ok()?;
        self.redact_value(&mut value);
        let mut serialized = serde_json::to_string(&value).ok()?;
        let truncated = serialized.len() > MAX_CONTENT_BYTES;
        if truncated {
            let mut end = MAX_CONTENT_BYTES;
            while !serialized.is_char_boundary(end) {
                end -= 1;
            }
            serialized.truncate(end);
        }
        Some((Value::String(serialized), truncated))
    }

    fn set_content<T: serde::Serialize>(&self, span: &TransactionOrSpan, key: &str, value: &T) {
        if let Some((value, truncated)) = self.content_value(value) {
            span.set_data(key, value);
            if truncated {
                span.set_data("remi.content_truncated", Value::Bool(true));
            }
        }
    }

    fn update_run(&self, run_id: &str, update: impl FnOnce(&TransactionOrSpan)) {
        let active = self.active();
        if let Some(span) = active
            .values()
            .find(|span| span.run_id == run_id && matches!(span.kind, SpanKind::Run))
        {
            update(&span.handle);
        }
    }

    fn external_tool_span_id(run_id: &str, tool_call_id: &str) -> String {
        format!("external-tool:{run_id}:{tool_call_id}")
    }

    fn insert_external_tool_span(
        &self,
        run_id: &str,
        turn: usize,
        call_index: usize,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &serde_json::Value,
        timestamp: chrono::DateTime<chrono::Utc>,
    ) {
        let span_id = Self::external_tool_span_id(run_id, tool_call_id);
        let (parent_id, parent) = {
            let active = self.active();
            if active.contains_key(&span_id) {
                return;
            }
            let Some((parent_id, parent)) = active
                .iter()
                .find(|(_, span)| span.run_id == run_id && matches!(span.kind, SpanKind::Run))
            else {
                return;
            };
            (parent_id.clone(), parent.handle.clone())
        };
        let handle: TransactionOrSpan = parent
            .start_child_with_details(
                "gen_ai.execute_tool",
                &format!("execute_tool {tool_name}"),
                sentry::protocol::SpanId::default(),
                Self::timestamp(timestamp),
            )
            .into();
        self.set_common(&handle, "execute_tool");
        handle.set_data("remi.run_id", Value::String(run_id.to_string()));
        handle.set_data("remi.turn", Value::Number((turn as u64).into()));
        handle.set_data("remi.call_index", Value::Number((call_index as u64).into()));
        handle.set_data("gen_ai.tool.name", Value::String(tool_name.to_string()));
        handle.set_data("gen_ai.tool.type", Value::String("function".into()));
        handle.set_data(
            "gen_ai.tool.call.id",
            Value::String(tool_call_id.to_string()),
        );
        self.set_content(&handle, "gen_ai.tool.call.arguments", arguments);
        self.active().insert(
            span_id,
            ActiveSpan {
                handle,
                parent_id: Some(parent_id),
                run_id: run_id.to_string(),
                kind: SpanKind::Tool,
            },
        );
    }

    #[cfg(test)]
    fn active_span_count(&self) -> usize {
        self.active().len()
    }
}

impl Tracer for SentryTracer {
    async fn on_run_start(&self, event: &RunStartTrace) {
        let span = self.insert_span(
            &event.span,
            &event.run_id.0,
            "gen_ai.invoke_agent",
            &format!("invoke_agent {}", self.options.agent_name),
            event.timestamp,
        );
        span.set_data("gen_ai.request.model", Value::String(event.model.clone()));
        if let Some(thread_id) = &event.thread_id {
            span.set_data("gen_ai.conversation.id", Value::String(thread_id.0.clone()));
        }
        if let Some(system_prompt) = &event.system_prompt {
            self.set_content(&span, "gen_ai.system_instructions", system_prompt);
        }
        self.set_content(&span, "gen_ai.input.messages", &event.input_messages);
    }

    async fn on_run_end(&self, event: &RunEndTrace) {
        let span_id = &event.span.span_id.0;
        self.finish_descendants(span_id, event.timestamp);
        self.finish_span(span_id, event.timestamp, |span| {
            let total_tokens = event
                .total_prompt_tokens
                .saturating_add(event.total_completion_tokens);
            span.set_data(
                "gen_ai.usage.input_tokens",
                Value::Number(event.total_prompt_tokens.into()),
            );
            span.set_data(
                "gen_ai.usage.output_tokens",
                Value::Number(event.total_completion_tokens.into()),
            );
            span.set_data(
                "gen_ai.usage.total_tokens",
                Value::Number(total_tokens.into()),
            );
            span.set_data(
                "remi.total_turns",
                Value::Number((event.total_turns as u64).into()),
            );
            span.set_status(Self::run_status(&event.status));
            if event.error.is_some() {
                span.set_data("error.type", Value::String("agent_error".into()));
            }
            self.set_content(span, "gen_ai.output.messages", &event.output_messages);
        });
    }

    async fn on_model_start(&self, event: &ModelStartTrace) {
        let span = self.insert_span(
            &event.span,
            &event.run_id.0,
            "gen_ai.chat",
            &format!("chat {}", event.model),
            event.timestamp,
        );
        span.set_data("gen_ai.request.model", Value::String(event.model.clone()));
        span.set_data("remi.turn", Value::Number((event.turn as u64).into()));
        span.set_data(
            "remi.call_index",
            Value::Number((event.call_index as u64).into()),
        );
        self.set_content(&span, "gen_ai.input.messages", &event.messages);
    }

    async fn on_model_end(&self, event: &ModelEndTrace) {
        self.finish_span(&event.span.span_id.0, event.timestamp, |span| {
            let total_tokens = event.prompt_tokens.saturating_add(event.completion_tokens);
            span.set_data(
                "gen_ai.usage.input_tokens",
                Value::Number(event.prompt_tokens.into()),
            );
            span.set_data(
                "gen_ai.usage.output_tokens",
                Value::Number(event.completion_tokens.into()),
            );
            span.set_data(
                "gen_ai.usage.total_tokens",
                Value::Number(total_tokens.into()),
            );
            span.set_status(SpanStatus::Ok);
            self.set_content(
                span,
                "gen_ai.output.messages",
                &(event.response_text.as_ref(), &event.tool_calls),
            );
        });
    }

    async fn on_tool_start(&self, event: &ToolStartTrace) {
        let span = self.insert_span(
            &event.span,
            &event.run_id.0,
            "gen_ai.execute_tool",
            &format!("execute_tool {}", event.tool_name),
            event.timestamp,
        );
        span.set_data("gen_ai.tool.name", Value::String(event.tool_name.clone()));
        span.set_data("gen_ai.tool.type", Value::String("function".into()));
        span.set_data(
            "gen_ai.tool.call.id",
            Value::String(event.tool_call_id.clone()),
        );
        span.set_data("remi.turn", Value::Number((event.turn as u64).into()));
        self.set_content(&span, "gen_ai.tool.call.arguments", &event.arguments);
    }

    async fn on_tool_end(&self, event: &ToolEndTrace) {
        self.finish_span(&event.span.span_id.0, event.timestamp, |span| {
            if event.interrupted {
                span.set_status(SpanStatus::Cancelled);
            } else if event.error.is_some() {
                span.set_status(SpanStatus::InternalError);
                span.set_data("error.type", Value::String("tool_error".into()));
            } else {
                span.set_status(SpanStatus::Ok);
            }
            if let Some(result) = &event.result {
                self.set_content(span, "gen_ai.tool.call.result", result);
            }
        });
    }

    async fn on_tool_execution_handoff(&self, event: &ToolExecutionHandoffTrace) {
        for (call_index, tool_call) in event.tool_calls.iter().enumerate() {
            self.insert_external_tool_span(
                &event.run_id.0,
                event.turn,
                call_index,
                &tool_call.id,
                &tool_call.name,
                &tool_call.arguments,
                event.timestamp,
            );
        }
    }

    async fn on_external_tool_result(&self, event: &ExternalToolResultTrace) {
        let span_id = Self::external_tool_span_id(&event.run_id.0, &event.tool_call_id);
        self.finish_span(&span_id, event.timestamp, |span| {
            if event.error.is_some() {
                span.set_status(SpanStatus::InternalError);
                span.set_data("error.type", Value::String("tool_error".into()));
            } else {
                span.set_status(SpanStatus::Ok);
            }
            if let Some(result) = &event.result {
                self.set_content(span, "gen_ai.tool.call.result", result);
            }
        });
    }

    async fn on_interrupt(&self, event: &InterruptTrace) {
        self.update_span(&event.span.span_id.0, |span| {
            span.set_data(
                "remi.interrupt.count",
                Value::Number((event.interrupts.len() as u64).into()),
            );
        });
    }

    async fn on_resume(&self, event: &ResumeTrace) {
        self.update_span(&event.span.span_id.0, |span| {
            span.set_data(
                "remi.resume.payloads_count",
                Value::Number((event.payloads_count as u64).into()),
            );
        });
    }

    async fn on_turn_start(&self, event: &TurnStartTrace) {
        self.update_run(&event.run_id.0, |span| {
            span.set_data(
                "remi.current_turn",
                Value::Number((event.turn as u64).into()),
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use sentry::protocol::{EnvelopeItem, SpanStatus, Value};

    use super::{SentryTraceOptions, SentryTracer};
    use crate::tracing::{
        ExternalToolResultTrace, ModelEndTrace, ModelStartTrace, RunEndTrace, RunStartTrace,
        RunStatus, ToolCallTrace, ToolEndTrace, ToolExecutionHandoffTrace, ToolStartTrace, Tracer,
    };
    use crate::types::{Message, RunId, SpanKind, SpanNode, ThreadId};

    #[derive(Default)]
    struct CaptureTransport {
        transactions: Mutex<Vec<serde_json::Value>>,
    }

    impl sentry::Transport for CaptureTransport {
        fn send_envelope(&self, envelope: sentry::Envelope) {
            for item in envelope.into_items() {
                if let EnvelopeItem::Transaction(transaction) = item {
                    self.transactions
                        .lock()
                        .unwrap()
                        .push(serde_json::to_value(transaction).unwrap());
                }
            }
        }
    }

    fn run_with_capture(
        options: SentryTraceOptions,
        scenario: impl FnOnce(&SentryTracer),
    ) -> serde_json::Value {
        let transport = Arc::new(CaptureTransport::default());
        let transport_factory = transport.clone();
        let client = Arc::new(sentry::Client::from_config(sentry::ClientOptions {
            dsn: "http://public@example.com/1".parse().ok(),
            traces_sample_rate: 1.0,
            transport: Some(Arc::new(
                move |_: &sentry::ClientOptions| -> Arc<dyn sentry::Transport> {
                    transport_factory.clone()
                },
            )),
            ..Default::default()
        }));
        let hub = Arc::new(sentry::Hub::new(
            Some(client),
            Arc::new(sentry::Scope::default()),
        ));
        sentry::Hub::run(hub, || {
            let tracer = SentryTracer::new(options);
            scenario(&tracer);
            assert_eq!(tracer.active_span_count(), 0);
        });
        let mut transactions = transport.transactions.lock().unwrap();
        assert_eq!(transactions.len(), 1);
        transactions.pop().unwrap()
    }

    fn run_start(run: &SpanNode) -> RunStartTrace {
        RunStartTrace {
            span: run.clone(),
            thread_id: Some(ThreadId("thread-1".into())),
            run_id: RunId("run-1".into()),
            model: "model-1".into(),
            system_prompt: Some("system secret".into()),
            input_messages: vec![Message::user("input secret")],
            metadata: None,
            timestamp: chrono::Utc::now(),
        }
    }

    fn run_end(run: &SpanNode) -> RunEndTrace {
        RunEndTrace {
            span: run.clone(),
            run_id: RunId("run-1".into()),
            status: RunStatus::Completed,
            output_messages: vec![Message::assistant("output secret")],
            total_turns: 1,
            total_prompt_tokens: 11,
            total_completion_tokens: 7,
            duration: Duration::from_millis(25),
            error: None,
            timestamp: chrono::Utc::now(),
        }
    }

    #[test]
    fn metadata_only_trace_has_genai_hierarchy_without_content() {
        let transaction = run_with_capture(
            SentryTraceOptions::new("remi").with_provider_name("test-provider"),
            |tracer| {
                let run = SpanNode::new(SpanKind::Run);
                let model = run.derived_child(SpanKind::Model, "turn:1");
                let tool = run.derived_child(SpanKind::Tool, "search:call-1");
                futures::executor::block_on(async {
                    tracer.on_run_start(&run_start(&run)).await;
                    tracer
                        .on_model_start(&ModelStartTrace {
                            span: model.clone(),
                            run_id: RunId("run-1".into()),
                            turn: 1,
                            call_index: 0,
                            model: "model-1".into(),
                            messages: vec![Message::user("model input secret")],
                            tools: vec!["search".into()],
                            timestamp: chrono::Utc::now(),
                        })
                        .await;
                    tracer
                        .on_model_end(&ModelEndTrace {
                            span: model,
                            run_id: RunId("run-1".into()),
                            turn: 1,
                            call_index: 0,
                            response_text: Some("model output secret".into()),
                            tool_calls: vec![],
                            prompt_tokens: 11,
                            completion_tokens: 7,
                            duration: Duration::from_millis(10),
                            timestamp: chrono::Utc::now(),
                        })
                        .await;
                    tracer
                        .on_tool_start(&ToolStartTrace {
                            span: tool.clone(),
                            run_id: RunId("run-1".into()),
                            turn: 1,
                            tool_call_id: "call-1".into(),
                            tool_name: "search".into(),
                            arguments: serde_json::json!({"query": "tool input secret"}),
                            timestamp: chrono::Utc::now(),
                        })
                        .await;
                    tracer
                        .on_tool_end(&ToolEndTrace {
                            span: tool,
                            run_id: RunId("run-1".into()),
                            turn: 1,
                            tool_call_id: "call-1".into(),
                            tool_name: "search".into(),
                            result: Some("tool output secret".into()),
                            interrupted: false,
                            error: None,
                            duration: Duration::from_millis(5),
                            timestamp: chrono::Utc::now(),
                        })
                        .await;
                    tracer.on_run_end(&run_end(&run)).await;
                });
            },
        );

        let serialized = transaction.to_string();
        assert!(serialized.contains("gen_ai.invoke_agent"));
        assert!(serialized.contains("gen_ai.chat"));
        assert!(serialized.contains("gen_ai.execute_tool"));
        assert!(serialized.contains("gen_ai.conversation.id"));
        assert!(serialized.contains("gen_ai.usage.input_tokens"));
        assert!(!serialized.contains("system secret"));
        assert!(!serialized.contains("input secret"));
        assert!(!serialized.contains("output secret"));
        assert!(!serialized.contains("gen_ai.tool.call.arguments"));
        assert!(!serialized.contains("gen_ai.tool.call.result"));
    }

    #[test]
    fn content_capture_redacts_and_truncates_values() {
        let transaction = run_with_capture(
            SentryTraceOptions::new("remi")
                .with_content_capture(true)
                .with_content_redactor(Arc::new(|text| text.replace("secret", "[REDACTED]"))),
            |tracer| {
                let run = SpanNode::new(SpanKind::Run);
                let tool = run.derived_child(SpanKind::Tool, "bash:call-1");
                futures::executor::block_on(async {
                    tracer.on_run_start(&run_start(&run)).await;
                    tracer
                        .on_tool_start(&ToolStartTrace {
                            span: tool.clone(),
                            run_id: RunId("run-1".into()),
                            turn: 1,
                            tool_call_id: "call-1".into(),
                            tool_name: "bash".into(),
                            arguments: serde_json::json!({"command": "print secret"}),
                            timestamp: chrono::Utc::now(),
                        })
                        .await;
                    tracer
                        .on_tool_end(&ToolEndTrace {
                            span: tool,
                            run_id: RunId("run-1".into()),
                            turn: 1,
                            tool_call_id: "call-1".into(),
                            tool_name: "bash".into(),
                            result: Some(format!("secret{}", "x".repeat(40 * 1024))),
                            interrupted: false,
                            error: None,
                            duration: Duration::from_millis(5),
                            timestamp: chrono::Utc::now(),
                        })
                        .await;
                    tracer.on_run_end(&run_end(&run)).await;
                });
            },
        );

        let serialized = transaction.to_string();
        assert!(serialized.contains("[REDACTED]"));
        assert!(!serialized.contains("system secret"));
        assert!(serialized.contains("remi.content_truncated"));
        assert!(serialized.contains("gen_ai.tool.call.arguments"));
        assert!(serialized.contains("gen_ai.tool.call.result"));
    }

    #[test]
    fn run_end_cleans_up_unfinished_children() {
        let transaction = run_with_capture(SentryTraceOptions::new("remi"), |tracer| {
            let run = SpanNode::new(SpanKind::Run);
            let model = run.derived_child(SpanKind::Model, "turn:1");
            futures::executor::block_on(async {
                tracer.on_run_start(&run_start(&run)).await;
                tracer
                    .on_model_start(&ModelStartTrace {
                        span: model,
                        run_id: RunId("run-1".into()),
                        turn: 1,
                        call_index: 0,
                        model: "model-1".into(),
                        messages: vec![],
                        tools: vec![],
                        timestamp: chrono::Utc::now(),
                    })
                    .await;
                tracer.on_run_end(&run_end(&run)).await;
            });
        });

        assert_eq!(
            transaction["spans"][0]["status"],
            Value::String("cancelled".into())
        );
    }

    #[test]
    fn external_tool_handoff_and_result_create_tool_span() {
        let transaction = run_with_capture(SentryTraceOptions::new("remi"), |tracer| {
            let run = SpanNode::new(SpanKind::Run);
            futures::executor::block_on(async {
                tracer.on_run_start(&run_start(&run)).await;
                tracer
                    .on_tool_execution_handoff(&ToolExecutionHandoffTrace {
                        run_id: RunId("run-1".into()),
                        turn: 1,
                        tool_calls: vec![ToolCallTrace {
                            id: "external-1".into(),
                            name: "now".into(),
                            arguments: serde_json::json!({}),
                            result: None,
                            interrupted: false,
                            duration: Duration::ZERO,
                        }],
                        completed_results: vec![],
                        timestamp: chrono::Utc::now(),
                    })
                    .await;
                tracer
                    .on_external_tool_result(&ExternalToolResultTrace {
                        run_id: RunId("run-1".into()),
                        tool_call_id: "external-1".into(),
                        tool_name: "now".into(),
                        result: Some("2026-07-31".into()),
                        error: None,
                        timestamp: chrono::Utc::now(),
                    })
                    .await;
                tracer.on_run_end(&run_end(&run)).await;
            });
        });

        let serialized = transaction.to_string();
        assert!(serialized.contains("gen_ai.execute_tool"));
        assert!(serialized.contains("external-1"));
        assert!(serialized.contains("\"now\""));
        assert!(!serialized.contains("2026-07-31"));
    }

    #[test]
    fn run_status_mapping_is_stable() {
        assert_eq!(
            SentryTracer::run_status(&RunStatus::Completed),
            SpanStatus::Ok
        );
        assert_eq!(
            SentryTracer::run_status(&RunStatus::Cancelled),
            SpanStatus::Cancelled
        );
        assert_eq!(
            SentryTracer::run_status(&RunStatus::Interrupted),
            SpanStatus::Cancelled
        );
        assert_eq!(
            SentryTracer::run_status(&RunStatus::Error),
            SpanStatus::InternalError
        );
        assert_eq!(
            SentryTracer::run_status(&RunStatus::MaxTurnsExceeded),
            SpanStatus::ResourceExhausted
        );
    }
}
