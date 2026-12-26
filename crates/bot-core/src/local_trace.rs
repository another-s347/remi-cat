//! Local, per-turn trace capture. Raw model inputs stay in the profile data dir.
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use remi_agentloop::{
    prelude::{SpanNode, Tracer},
    tracing::{
        ExternalToolResultTrace, InterruptTrace, ModelEndTrace, ModelStartTrace, ResumeTrace,
        RunEndTrace, RunStartTrace, SentryTracer, ToolEndTrace, ToolExecutionHandoffTrace,
        ToolStartTrace, TurnStartTrace,
    },
};
use serde_json::{json, Value};

fn private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut current = Some(path);
        while let Some(dir) = current {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            if dir.file_name().is_some_and(|name| name == "local-traces") {
                break;
            }
            current = dir.parent();
        }
    }
    Ok(())
}

fn private_file(path: &Path, append: bool) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

static WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static DEFINITIONS: OnceLock<Mutex<HashMap<String, Vec<Value>>>> = OnceLock::new();
static CONTEXT: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();
static RUN_MESSAGES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
static RUN_USERS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
static ROOT_MESSAGES: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();
static MODEL_SPANS: OnceLock<Mutex<HashMap<String, SpanNode>>> = OnceLock::new();

pub fn tag_prompt(
    mut message: remi_agentloop::prelude::Message,
    origin: &str,
) -> remi_agentloop::prelude::Message {
    let mut metadata = message.metadata.take().unwrap_or_else(|| json!({}));
    if let Some(object) = metadata.as_object_mut() {
        object.insert("trace_prompt_origin".into(), json!(origin));
    }
    message.metadata = Some(metadata);
    message
}

pub fn record_tool_definitions_for_input(input: &remi_agentloop::prelude::LoopInput) {
    let (key, definitions, context) = match input {
        remi_agentloop::prelude::LoopInput::Start {
            message,
            metadata,
            user_state,
            extra_tools,
            ..
        } => (
            metadata
                .as_ref()
                .and_then(|m| m.get("message_id"))
                .and_then(Value::as_str)
                .or(Some(message.id.0.as_str())),
            extra_tools,
            json!({"metadata":metadata,"user_state":user_state}),
        ),
        remi_agentloop::prelude::LoopInput::Resume { state, .. } => (
            Some(state.run_id.0.as_str()),
            &state.tool_definitions,
            json!({"metadata":state.config.metadata,"user_state":state.user_state}),
        ),
    };
    if let Some(key) = key {
        let values = definitions
            .iter()
            .filter_map(|definition| serde_json::to_value(definition).ok())
            .collect();
        DEFINITIONS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .insert(key.to_string(), values);
        CONTEXT
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .insert(key.to_string(), context);
    }
}

#[derive(Clone)]
pub struct LocalTraceRecorder {
    data_dir: PathBuf,
    totals: Arc<Mutex<HashMap<String, RunTotals>>>,
}

// A single user run may cross many external tool handoffs. AgentLoop
// restarts its counters on Resume, but each model_end is incremental.
struct RunTotals {
    start: chrono::DateTime<chrono::Utc>,
    input: u64,
    output: u64,
}

pub struct LocalTraceAndSentry {
    pub local: LocalTraceRecorder,
    pub sentry: Option<SentryTracer>,
}

macro_rules! forward_trace {
    ($name:ident, $ty:ty) => {
        async fn $name(&self, event: &$ty) {
            Tracer::$name(&self.local, event).await;
            if let Some(sentry) = &self.sentry {
                Tracer::$name(sentry, event).await;
            }
        }
    };
}

impl Tracer for LocalTraceAndSentry {
    forward_trace!(on_run_start, RunStartTrace);
    forward_trace!(on_run_end, RunEndTrace);
    forward_trace!(on_model_start, ModelStartTrace);
    forward_trace!(on_model_end, ModelEndTrace);
    forward_trace!(on_tool_start, ToolStartTrace);
    forward_trace!(on_tool_end, ToolEndTrace);
    forward_trace!(on_tool_execution_handoff, ToolExecutionHandoffTrace);
    forward_trace!(on_external_tool_result, ExternalToolResultTrace);
    forward_trace!(on_interrupt, InterruptTrace);
    forward_trace!(on_resume, ResumeTrace);
    forward_trace!(on_turn_start, TurnStartTrace);
    async fn on_custom(&self, name: &str, data: &Value) {
        if let Some(sentry) = &self.sentry {
            Tracer::on_custom(sentry, name, data).await;
        }
    }
    async fn on_flush(&self) {
        if let Some(sentry) = &self.sentry {
            Tracer::on_flush(sentry).await;
        }
    }
}

impl LocalTraceRecorder {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            totals: Default::default(),
        }
    }

    pub fn record_actual_request(
        &self,
        run_id: &str,
        request: &remi_agentloop::prelude::ModelRequest,
    ) {
        let span = MODEL_SPANS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .get(run_id)
            .cloned();
        let Some(span) = span else { return };
        let mut payload = serde_json::to_value(request).unwrap_or(Value::Null);
        for message in payload.get_mut("messages").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(metadata) = message.get_mut("metadata").and_then(Value::as_object_mut) {
                metadata.remove("provider_state");
            }
        }
        if let Some(object) = payload.as_object_mut() {
            let input_id = RUN_USERS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .get(run_id)
                .cloned();
            if let Some(user_id) = &input_id {
                object.insert("current_user_message_id".into(), json!(user_id));
            }
            let message_id = RUN_MESSAGES
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .get(run_id)
                .cloned();
            let context = CONTEXT
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap();
            if let Some(value) = context
                .get(run_id)
                .or_else(|| message_id.as_ref().and_then(|id| context.get(id)))
                .or_else(|| input_id.as_ref().and_then(|id| context.get(id)))
            {
                object.insert("request_context".into(), value.clone());
            }
        }
        self.record("model_request", &span, payload);
    }

    fn root(span: &SpanNode) -> &SpanNode {
        let mut node = span;
        while let Some(parent) = node.parent.as_deref() {
            node = parent;
        }
        node
    }

    fn trace_path(&self, span: &SpanNode) -> PathBuf {
        self.data_dir
            .join("local-traces")
            .join(format!("{}.jsonl", safe(&Self::root(span).span_id.0)))
    }

    fn record(&self, kind: &str, span: &SpanNode, payload: Value) {
        let result = (|| -> std::io::Result<()> {
            let _guard = WRITE_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap();
            let path = self.trace_path(span);
            private_dir(path.parent().unwrap())?;
            let mut file = private_file(&path, true)?;
            serde_json::to_writer(
                &mut file,
                &json!({"kind":kind,"span":span,"payload":payload}),
            )?;
            file.write_all(b"\n")?;
            Ok(())
        })();
        if let Err(error) = result {
            tracing::warn!(%error, "could not persist local trace");
        }
    }

    fn index(&self, session_id: &str, message_id: &str, span: &SpanNode) {
        let result = (|| -> std::io::Result<()> {
            let dir = self
                .data_dir
                .join("local-traces")
                .join("index")
                .join(safe(session_id));
            private_dir(&dir)?;
            let path = dir.join(format!("{}.json", safe(message_id)));
            private_file(&path, false)?.write_all(&serde_json::to_vec(&json!({"session_id":session_id,"message_id":message_id,"root_span_id":Self::root(span).span_id.0}))?)
        })();
        if let Err(error) = result {
            tracing::warn!(%error, "could not index local trace");
        }
    }
}

impl Tracer for LocalTraceRecorder {
    async fn on_run_start(&self, event: &RunStartTrace) {
        self.totals.lock().unwrap().insert(
            event.span.span_id.0.clone(),
            RunTotals {
                start: event.timestamp,
                input: 0,
                output: 0,
            },
        );
        if let Some(user) = event
            .input_messages
            .iter()
            .rev()
            .find(|m| m.role == remi_agentloop::prelude::Role::User)
        {
            RUN_USERS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .insert(event.run_id.0.clone(), user.id.0.clone());
        }
        if let Some(message_id) = event
            .metadata
            .as_ref()
            .and_then(|m| m.get("message_id"))
            .and_then(Value::as_str)
        {
            RUN_MESSAGES
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .insert(event.run_id.0.clone(), message_id.to_string());
        }
        if event.span.parent.is_none() {
            if let (Some(session_id), Some(message_id)) = (
                event
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("thread_id"))
                    .and_then(Value::as_str)
                    .or_else(|| event.thread_id.as_ref().map(|id| id.0.as_str())),
                event
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("message_id"))
                    .and_then(Value::as_str),
            ) {
                ROOT_MESSAGES
                    .get_or_init(|| Mutex::new(HashMap::new()))
                    .lock()
                    .unwrap()
                    .insert(
                        event.span.span_id.0.clone(),
                        (session_id.to_string(), message_id.to_string()),
                    );
            }
        }
        let mut payload = serde_json::to_value(event).unwrap_or(Value::Null);
        if crate::usage::active() {
            payload["metered"] = json!(true);
        }
        self.record("run_start", &event.span, payload);
    }
    async fn on_run_end(&self, event: &RunEndTrace) {
        let mut payload = serde_json::to_value(event).unwrap_or(Value::Null);
        if let Some(totals) = self.totals.lock().unwrap().remove(&event.span.span_id.0) {
            if let Ok(duration) = (event.timestamp - totals.start).to_std() {
                payload["duration"] = json!(duration);
            }
            // Resume may count the final call twice. Keep the provider total
            // only if the per-call usage was unavailable.
            if totals.input > 0 {
                payload["total_prompt_tokens"] = json!(totals.input);
            }
            if totals.output > 0 {
                payload["total_completion_tokens"] = json!(totals.output);
            }
        }
        self.record("run_end", &event.span, payload);
        MODEL_SPANS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .remove(&event.run_id.0);
        if event.span.parent.is_none() {
            let turn = ROOT_MESSAGES
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .remove(&event.span.span_id.0);
            if let Some((session_id, message_id)) = turn {
                if trace_root(&self.data_dir, &session_id, &message_id).is_none() {
                    let _ = fs::remove_file(self.trace_path(&event.span));
                    let _ = fs::remove_file(
                        self.data_dir
                            .join("local-traces")
                            .join("inputs")
                            .join(safe(&session_id))
                            .join(format!("{}.json", safe(&message_id))),
                    );
                }
            }
        }
        if let Some(message_id) = RUN_MESSAGES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .remove(&event.run_id.0)
        {
            DEFINITIONS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .remove(&message_id);
            CONTEXT
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .remove(&message_id);
        }
        DEFINITIONS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .remove(&event.run_id.0);
        CONTEXT
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .remove(&event.run_id.0);
        if let Some(input_id) = RUN_USERS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .remove(&event.run_id.0)
        {
            DEFINITIONS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .remove(&input_id);
            CONTEXT
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .remove(&input_id);
        }
    }
    async fn on_model_start(&self, event: &ModelStartTrace) {
        MODEL_SPANS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .insert(event.run_id.0.clone(), event.span.clone());
        let root = Self::root(&event.span);
        if let Some((session_id, message_id)) = ROOT_MESSAGES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .get(&root.span_id.0)
            .cloned()
        {
            self.index(&session_id, &message_id, &event.span);
        }
        let mut payload = serde_json::to_value(event).unwrap_or(Value::Null);
        let definitions = DEFINITIONS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        let message_id = RUN_MESSAGES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .get(&event.run_id.0)
            .cloned();
        let input_id = RUN_USERS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .get(&event.run_id.0)
            .cloned();
        let available = definitions
            .get(&event.run_id.0)
            .or_else(|| message_id.as_ref().and_then(|id| definitions.get(id)))
            .or_else(|| input_id.as_ref().and_then(|id| definitions.get(id)));
        if let (Some(object), Some(available)) = (payload.as_object_mut(), available) {
            let selected = available
                .iter()
                .filter(|definition| {
                    definition
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| event.tools.iter().any(|tool| tool == name))
                })
                .cloned()
                .collect::<Vec<_>>();
            object.insert("tool_definitions".into(), Value::Array(selected));
        }
        if let (Some(object), Some(user_id)) = (payload.as_object_mut(), input_id.as_ref()) {
            object.insert("current_user_message_id".into(), json!(user_id));
        }
        let context = CONTEXT
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        if let (Some(object), Some(value)) = (
            payload.as_object_mut(),
            context
                .get(&event.run_id.0)
                .or_else(|| message_id.as_ref().and_then(|id| context.get(id)))
                .or_else(|| input_id.as_ref().and_then(|id| context.get(id))),
        ) {
            object.insert("request_context".into(), value.clone());
        }
        self.record("model_start", &event.span, payload);
    }
    async fn on_model_end(&self, event: &ModelEndTrace) {
        if let Some(parent) = &event.span.parent {
            if let Some(totals) = self.totals.lock().unwrap().get_mut(&parent.span_id.0) {
                totals.input += u64::from(event.prompt_tokens);
                totals.output += u64::from(event.completion_tokens);
            }
        }
        self.record(
            "model_end",
            &event.span,
            serde_json::to_value(event).unwrap_or(Value::Null),
        );
    }
    async fn on_tool_start(&self, event: &ToolStartTrace) {
        self.record(
            "tool_start",
            &event.span,
            serde_json::to_value(event).unwrap_or(Value::Null),
        );
    }
    async fn on_tool_end(&self, event: &ToolEndTrace) {
        self.record(
            "tool_end",
            &event.span,
            serde_json::to_value(event).unwrap_or(Value::Null),
        );
    }
    async fn on_interrupt(&self, event: &InterruptTrace) {
        self.record(
            "interrupt",
            &event.span,
            serde_json::to_value(event).unwrap_or(Value::Null),
        );
    }
    async fn on_resume(&self, event: &ResumeTrace) {
        self.record(
            "resume",
            &event.span,
            serde_json::to_value(event).unwrap_or(Value::Null),
        );
    }
    async fn on_turn_start(&self, event: &TurnStartTrace) {
        self.record(
            "turn_start",
            &event.span,
            serde_json::to_value(event).unwrap_or(Value::Null),
        );
    }
}

pub fn safe(value: &str) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                (*byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

pub fn trace_root(data_dir: &Path, session_id: &str, message_id: &str) -> Option<String> {
    let path = data_dir
        .join("local-traces")
        .join("index")
        .join(safe(session_id))
        .join(format!("{}.json", safe(message_id)));
    let value: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    value.get("root_span_id")?.as_str().map(ToOwned::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use remi_agentloop::{
        prelude::{Message, ModelRequest, RunId, SpanKind, ThreadId},
        tracing::{ModelStartTrace, RunEndTrace, RunStartTrace, RunStatus},
    };

    #[tokio::test]
    async fn indexes_only_runs_with_a_message_id() {
        let temp = tempfile::tempdir().unwrap();
        let recorder = LocalTraceRecorder::new(temp.path());
        let span = SpanNode::new(SpanKind::Run);
        let event = RunStartTrace {
            span: span.clone(),
            thread_id: Some(ThreadId("agentloop-thread".into())),
            run_id: RunId("run".into()),
            model: "model".into(),
            system_prompt: None,
            input_messages: vec![Message::user("hello")],
            metadata: Some(json!({"thread_id":"session","message_id":"new-message"})),
            timestamp: chrono::Utc::now(),
        };
        Tracer::on_run_start(&recorder, &event).await;
        assert!(trace_root(temp.path(), "session", "new-message").is_none());
        Tracer::on_model_start(
            &recorder,
            &ModelStartTrace {
                span: span.child(SpanKind::Model),
                run_id: RunId("run".into()),
                turn: 1,
                call_index: 0,
                model: "model".into(),
                messages: vec![Message::user("hello")],
                tools: vec![],
                timestamp: chrono::Utc::now(),
            },
        )
        .await;
        assert_eq!(
            trace_root(temp.path(), "session", "new-message"),
            Some(span.span_id.0.clone())
        );
        assert!(trace_root(temp.path(), "agentloop-thread", "new-message").is_none());
        assert!(trace_root(temp.path(), "session", "old-message").is_none());
        let mut message = Message::user("actual request");
        message.metadata = Some(json!({"provider_state":{"openai_responses":"private-continuation"}}));
        recorder.record_actual_request(
            "run",
            &ModelRequest {
                model: "model".into(),
                messages: vec![message],
                tools: None,
                temperature: None,
                max_tokens: None,
                stream: true,
                stream_options: None,
                metadata: None,
                rate_limit_retry: None,
                extra_body: serde_json::Map::new(),
            },
        );
        let lines = fs::read_to_string(recorder.trace_path(&span)).unwrap();
        assert!(lines.contains("model_request"));
        assert!(lines.contains("actual request"));
        assert!(!lines.contains("private-continuation"));
        // A resumed run may underreport output and repeat the last prompt.
        for (call_index, prompt_tokens) in [(0, 11), (1, 13)] {
            Tracer::on_model_end(&recorder, &ModelEndTrace {
                span: span.child(SpanKind::Model),
                run_id: event.run_id.clone(),
                turn: 1,
                call_index,
                response_text: None,
                tool_calls: vec![],
                prompt_tokens,
                completion_tokens: 3,
                duration: std::time::Duration::ZERO,
                timestamp: event.timestamp,
            }).await;
        }
        Tracer::on_run_end(&recorder, &RunEndTrace {
            span: span.clone(),
            run_id: event.run_id,
            status: RunStatus::Completed,
            output_messages: vec![],
            total_turns: 1,
            total_prompt_tokens: 26,
            total_completion_tokens: 3,
            duration: std::time::Duration::ZERO,
            error: None,
            timestamp: event.timestamp + chrono::Duration::seconds(5),
        }).await;
        let lines = fs::read_to_string(recorder.trace_path(&span)).unwrap();
        let end: Value = serde_json::from_str(lines.lines().last().unwrap()).unwrap();
        assert_eq!(end["payload"]["total_prompt_tokens"], 24);
        assert_eq!(end["payload"]["total_completion_tokens"], 6);
        assert_eq!(end["payload"]["duration"]["secs"], 5);
    }

    #[tokio::test]
    async fn run_without_a_model_does_not_leave_a_trace() {
        let temp = tempfile::tempdir().unwrap();
        let recorder = LocalTraceRecorder::new(temp.path());
        let span = SpanNode::new(SpanKind::Run);
        Tracer::on_run_start(
            &recorder,
            &RunStartTrace {
                span: span.clone(),
                thread_id: Some(ThreadId("session".into())),
                run_id: RunId("no-model".into()),
                model: "model".into(),
                system_prompt: None,
                input_messages: vec![Message::user("hello")],
                metadata: Some(json!({"message_id":"no-model-message"})),
                timestamp: chrono::Utc::now(),
            },
        )
        .await;
        Tracer::on_run_end(
            &recorder,
            &RunEndTrace {
                span: span.clone(),
                run_id: RunId("no-model".into()),
                status: RunStatus::Cancelled,
                output_messages: vec![],
                total_turns: 0,
                total_prompt_tokens: 0,
                total_completion_tokens: 0,
                duration: std::time::Duration::ZERO,
                error: None,
                timestamp: chrono::Utc::now(),
            },
        )
        .await;
        assert!(trace_root(temp.path(), "session", "no-model-message").is_none());
        assert!(!recorder.trace_path(&span).exists());
    }
}
