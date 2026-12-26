use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::sync::Notify;

use remi_agentloop::prelude::{
    AgentConfig, AgentState, CancellationToken, ChatCtx, ChatCtxState, Content, ContentPart,
    LoopInput, Message, Role, ToolDefinition, ToolDefinitionContext,
};

use crate::profile::AgentProfile;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CoreSteerBehavior {
    #[default]
    Continue,
    Handoff,
}

#[derive(Debug, Clone, Default)]
pub struct CoreStreamOptions {
    pub cancel: Option<CancellationToken>,
    pub steer: Option<Arc<CoreSteerQueue>>,
    pub steer_behavior: CoreSteerBehavior,
    pub async_agent: bool,
}

impl CoreStreamOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn with_steer(mut self, steer: Arc<CoreSteerQueue>) -> Self {
        self.steer = Some(steer);
        self
    }

    pub fn with_steer_behavior(mut self, behavior: CoreSteerBehavior) -> Self {
        self.steer_behavior = behavior;
        self
    }

    pub fn with_async_agent(mut self, enabled: bool) -> Self {
        self.async_agent = enabled;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreSteerSource {
    User,
    UserNextTurn,
    BackgroundToolCompletion,
}

#[derive(Debug, Clone)]
pub struct CoreSteerInput {
    pub id: String,
    pub content: Content,
    pub preview: String,
    pub message_metadata: Option<serde_json::Value>,
    pub user_name: Option<String>,
    pub source: CoreSteerSource,
}

#[derive(Debug, Clone)]
pub struct CoreSteerBatch {
    /// Source and original text, before adding model-only steer prefixes.
    pub user_input: Option<(String, String)>,
    pub ids: Vec<String>,
    pub content: Content,
    pub preview: String,
    pub count: usize,
    pub message_metadata: Option<serde_json::Value>,
    pub user_name: Option<String>,
    pub sources: Vec<CoreSteerSource>,
}

impl CoreSteerBatch {
    pub fn is_background_only(&self) -> bool {
        !self.sources.is_empty()
            && self
                .sources
                .iter()
                .all(|source| *source == CoreSteerSource::BackgroundToolCompletion)
    }

    pub fn has_user_next_turn(&self) -> bool {
        self.sources
            .iter()
            .any(|source| *source == CoreSteerSource::UserNextTurn)
    }
}

#[derive(Debug, Default)]
pub struct CoreSteerQueue {
    pending: Mutex<VecDeque<CoreSteerInput>>,
    notify: Notify,
}

impl CoreSteerQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, input: CoreSteerInput) {
        self.pending
            .lock()
            .expect("steer queue lock poisoned")
            .push_back(input);
        self.notify.notify_one();
    }

    /// Serialize an update with both normal injection and end-of-run recovery.
    /// The callback returns true to remove the entry without disturbing its neighbors.
    pub fn update_user<T>(&self, id: &str, update: impl FnOnce(&mut CoreSteerInput) -> (T, bool)) -> Option<T> {
        let mut pending = self.pending.lock().expect("steer queue lock poisoned");
        let index = pending.iter().position(|input| input.id == id
            && input.source != CoreSteerSource::BackgroundToolCompletion)?;
        let (result, remove) = update(&mut pending[index]);
        if remove {
            pending.remove(index);
        }
        Some(result)
    }

    pub async fn notified(&self) {
        self.notify.notified().await;
    }

    pub fn drain_batch(&self) -> Option<CoreSteerBatch> {
        let mut pending = self.pending.lock().expect("steer queue lock poisoned");
        if pending.is_empty() {
            return None;
        }
        // Keep user messages as separate turns so each retains its own sender,
        // message ID and downloadable attachment context.
        let count = if pending
            .front()
            .is_some_and(|input| input.source == CoreSteerSource::BackgroundToolCompletion)
        {
            pending
                .iter()
                .take_while(|input| input.source == CoreSteerSource::BackgroundToolCompletion)
                .count()
        } else {
            1
        };
        let drained = pending.drain(..count).collect::<Vec<_>>();
        drop(pending);
        Some(merge_steer_inputs(drained))
    }

    /// Recover inputs that were accepted but never consumed when a run ends
    /// unexpectedly. The caller must first stop new submissions to this queue.
    pub fn drain_pending(&self) -> Vec<CoreSteerInput> {
        self.pending
            .lock()
            .expect("steer queue lock poisoned")
            .drain(..)
            .collect()
    }
}

fn merge_steer_inputs(inputs: Vec<CoreSteerInput>) -> CoreSteerBatch {
    let count = inputs.len();
    let ids = inputs
        .iter()
        .map(|input| input.id.clone())
        .collect::<Vec<_>>();
    let preview = inputs
        .iter()
        .map(|input| input.preview.trim())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join(" / ");
    let content = if inputs.len() == 1 {
        if matches!(inputs[0].source, CoreSteerSource::UserNextTurn) {
            inputs[0].content.clone()
        } else {
            prefixed_steer_content(steer_prefix(&inputs[0]), inputs[0].content.clone())
        }
    } else {
        let mut parts = vec![ContentPart::text(steer_batch_prefix(&inputs))];
        for (idx, input) in inputs.iter().enumerate() {
            parts.push(ContentPart::text(format!(
                "\n{}. {}",
                idx + 1,
                steer_item_label(input)
            )));
            parts.extend(content_into_parts(input.content.clone()));
        }
        Content::parts(parts)
    };
    let user_input = inputs
        .iter()
        .rev()
        .find(|input| input.source == CoreSteerSource::UserNextTurn);
    let message_metadata = user_input
        .and_then(|input| input.message_metadata.clone())
        .or_else(|| {
            inputs
                .last()
                .and_then(|input| input.message_metadata.clone())
        });
    let user_name = user_input
        .and_then(|input| input.user_name.clone())
        .or_else(|| inputs.last().and_then(|input| input.user_name.clone()));
    let sources = inputs.iter().map(|input| input.source).collect();
    let user_input = match inputs.as_slice() {
        [input] if input.source != CoreSteerSource::BackgroundToolCompletion =>
            message_metadata.as_ref().and_then(|metadata| {
                Some((metadata["platform"].as_str()?.into(), input.content.text_content()))
            }),
        _ => None,
    };
    CoreSteerBatch {
        user_input,
        ids,
        content,
        preview,
        count,
        message_metadata,
        user_name,
        sources,
    }
}

fn steer_prefix(input: &CoreSteerInput) -> &'static str {
    match input.source {
        CoreSteerSource::User => "[User steer received while this run was active]\n",
        CoreSteerSource::UserNextTurn => "",
        CoreSteerSource::BackgroundToolCompletion => {
            "[Background tool task completed while this run was active]\n"
        }
    }
}

fn steer_batch_prefix(inputs: &[CoreSteerInput]) -> String {
    let all_background = inputs
        .iter()
        .all(|input| matches!(input.source, CoreSteerSource::BackgroundToolCompletion));
    let all_next_turn = inputs
        .iter()
        .all(|input| matches!(input.source, CoreSteerSource::UserNextTurn));
    if all_background {
        "[Background tool tasks completed while this run was active]\nMultiple queued inputs arrived in order:\n".to_string()
    } else if all_next_turn {
        "[Queued user messages]\nMultiple user messages arrived in order:\n".to_string()
    } else {
        "[Queued inputs received while this run was active]\nMultiple queued inputs arrived in order:\n".to_string()
    }
}

fn steer_item_label(input: &CoreSteerInput) -> &'static str {
    match input.source {
        CoreSteerSource::User => "User steer: ",
        CoreSteerSource::UserNextTurn => "User message: ",
        CoreSteerSource::BackgroundToolCompletion => "Background tool task completion: ",
    }
}

fn prefixed_steer_content(prefix: &str, content: Content) -> Content {
    match content {
        Content::Text(text) => Content::text(format!("{prefix}{}", text.trim())),
        Content::Parts(parts) => {
            let mut prefixed = Vec::with_capacity(parts.len() + 1);
            prefixed.push(ContentPart::text(prefix.to_string()));
            prefixed.extend(parts);
            Content::parts(prefixed)
        }
    }
}

fn content_into_parts(content: Content) -> Vec<ContentPart> {
    match content {
        Content::Text(text) => vec![ContentPart::text(text.trim().to_string())],
        Content::Parts(parts) => parts,
    }
}

pub fn effective_agent_config(base: &AgentConfig, profile: &AgentProfile) -> AgentConfig {
    let mut config = base.clone();
    if config.model.is_none() {
        config.model = profile
            .model
            .clone()
            .or_else(|| profile.models.primary.clone());
    }
    if config.base_url.is_none() {
        config.base_url = profile.base_url.clone();
    }
    config
}

pub fn filter_tool_definitions(
    definitions: Vec<ToolDefinition>,
    allowed_tools: &[String],
) -> Vec<ToolDefinition> {
    if allowed_tools.is_empty() {
        return definitions;
    }
    definitions
        .into_iter()
        .filter(|definition| tool_allowed(allowed_tools, &definition.function.name))
        .collect()
}

pub fn tool_allowed(allowed_tools: &[String], name: &str) -> bool {
    allowed_tools.is_empty() || allowed_tools.iter().any(|tool| tool == name)
}

pub fn inject_extra_tools(input: LoopInput, extra: Vec<ToolDefinition>) -> LoopInput {
    match input {
        LoopInput::Start {
            message,
            history,
            protected_message_ids,
            mut extra_tools,
            model,
            temperature,
            max_tokens,
            metadata,
            user_state,
        } => {
            extra_tools.extend(extra);
            LoopInput::Start {
                message,
                history,
                protected_message_ids,
                extra_tools,
                model,
                temperature,
                max_tokens,
                metadata,
                user_state,
            }
        }
        other => other,
    }
}

pub fn apply_profile_to_input(
    input: LoopInput,
    profile: &AgentProfile,
    effective_config: &AgentConfig,
) -> LoopInput {
    match input {
        LoopInput::Start {
            message,
            mut history,
            mut protected_message_ids,
            extra_tools,
            model,
            temperature,
            max_tokens,
            metadata,
            user_state,
        } => {
            if !profile.system_prompt.trim().is_empty()
                && !history_contains_system_prompt(&history, &profile.system_prompt)
            {
                let message = Message::system(profile.system_prompt.clone());
                protected_message_ids.push(message.id.clone());
                history.insert(0, message);
            }
            let model = model.or_else(|| effective_config.model.clone());
            LoopInput::Start {
                message,
                history,
                protected_message_ids,
                extra_tools,
                model,
                temperature,
                max_tokens,
                metadata,
                user_state,
            }
        }
        other => other,
    }
}

fn history_contains_system_prompt(history: &[Message], system_prompt: &str) -> bool {
    history.iter().any(|message| {
        message.role == Role::System
            && matches!(&message.content, Content::Text(text) if text == system_prompt)
    })
}

pub fn tool_ctx_from_state(state: &AgentState) -> ChatCtx {
    tool_ctx_from_state_with_cancel(state, None)
}

pub fn tool_ctx_from_state_with_cancel(
    state: &AgentState,
    cancel: Option<CancellationToken>,
) -> ChatCtx {
    let ctx = ChatCtx::with_ids(
        state.thread_id.clone(),
        state.run_id.clone(),
        ChatCtxState {
            user_state: state.user_state.clone(),
            metadata: state.config.metadata.clone(),
            ..ChatCtxState::default()
        },
    );
    if let Some(cancel) = cancel {
        let token = ctx.runtime().cancellation();
        tokio::spawn(async move {
            cancel.cancelled().await;
            token.cancel();
        });
    }
    ctx
}

pub fn chat_ctx_from_input(input: &LoopInput, cancel: Option<CancellationToken>) -> ChatCtx {
    let ctx = match input {
        LoopInput::Start {
            metadata,
            user_state,
            ..
        } => ChatCtx::new(ChatCtxState {
            user_state: user_state.clone().unwrap_or(serde_json::Value::Null),
            metadata: metadata.clone(),
            ..ChatCtxState::default()
        }),
        LoopInput::Resume { state, .. } => ChatCtx::with_ids(
            state.thread_id.clone(),
            state.run_id.clone(),
            ChatCtxState {
                user_state: state.user_state.clone(),
                metadata: state.config.metadata.clone(),
                ..ChatCtxState::default()
            },
        ),
    };
    if let Some(cancel) = cancel {
        let token = ctx.runtime().cancellation();
        tokio::spawn(async move {
            cancel.cancelled().await;
            token.cancel();
        });
    }
    ctx
}

pub fn tool_definition_ctx_from_chat_ctx(ctx: &ChatCtx) -> ToolDefinitionContext {
    ToolDefinitionContext {
        thread_id: Some(ctx.thread_id()),
        run_id: Some(ctx.run_id()),
        metadata: ctx.metadata(),
        user_state: ctx.user_state(),
    }
}

pub fn tool_definition_ctx_from_state(state: &AgentState) -> ToolDefinitionContext {
    ToolDefinitionContext {
        thread_id: Some(state.thread_id.clone()),
        run_id: Some(state.run_id.clone()),
        metadata: state.config.metadata.clone(),
        user_state: state.user_state.clone(),
    }
}

pub fn build_tool_definition_ctx(input: &LoopInput) -> ToolDefinitionContext {
    match input {
        LoopInput::Start {
            metadata,
            user_state,
            ..
        } => ToolDefinitionContext {
            metadata: metadata.clone(),
            user_state: user_state.clone().unwrap_or(serde_json::Value::Null),
            ..ToolDefinitionContext::default()
        },
        LoopInput::Resume { state, .. } => tool_definition_ctx_from_state(state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_prompt_is_not_duplicated() {
        let profile = AgentProfile::from_markdown(
            r#"---
id: markdown
name: Markdown Agent
---
You are a markdown agent.
"#,
        )
        .unwrap();
        let input =
            LoopInput::start("hello").history(vec![Message::system("You are a markdown agent.")]);

        let effective_config = effective_agent_config(&AgentConfig::default(), &profile);
        let LoopInput::Start { history, .. } =
            apply_profile_to_input(input, &profile, &effective_config)
        else {
            panic!("expected start input");
        };

        let count = history
            .iter()
            .filter(|message| {
                message.role == Role::System
                    && matches!(&message.content, Content::Text(text) if text == "You are a markdown agent.")
            })
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn effective_agent_config_uses_profile_defaults_without_overriding_explicit_config() {
        let profile = AgentProfile::from_markdown(
            r#"---
id: markdown
name: Markdown Agent
model: profile-model
base_url: https://profile.example/v1
---
You are a markdown agent.
"#,
        )
        .unwrap();

        let defaulted = effective_agent_config(&AgentConfig::default(), &profile);
        assert_eq!(defaulted.model.as_deref(), Some("profile-model"));
        assert_eq!(
            defaulted.base_url.as_deref(),
            Some("https://profile.example/v1")
        );

        let explicit = effective_agent_config(
            &AgentConfig::default()
                .with_model("explicit-model")
                .with_base_url("https://explicit.example/v1"),
            &profile,
        );
        assert_eq!(explicit.model.as_deref(), Some("explicit-model"));
        assert_eq!(
            explicit.base_url.as_deref(),
            Some("https://explicit.example/v1")
        );
    }

    #[test]
    fn cancelling_a_queued_user_message_and_draining_it_are_mutually_exclusive() {
        for _ in 0..32 {
            let queue = CoreSteerQueue::new();
            queue.push(CoreSteerInput {
                id: "race".into(),
                content: Content::text("original"),
                preview: "original".into(),
                message_metadata: None,
                user_name: None,
                source: CoreSteerSource::User,
            });
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let consumer = scope.spawn(|| {
                    start.wait();
                    queue.drain_batch()
                });
                start.wait();
                let cancelled = queue.update_user("race", |_| ((), true)).is_some();
                assert_ne!(cancelled, consumer.join().unwrap().is_some());
                assert!(queue.drain_pending().is_empty());
            });
        }
    }

    #[test]
    fn queued_user_update_preserves_order() {
        let queue = CoreSteerQueue::new();
        for (id, source) in [
            ("first", CoreSteerSource::User),
            ("next", CoreSteerSource::UserNextTurn),
            ("remove", CoreSteerSource::User),
            ("task", CoreSteerSource::BackgroundToolCompletion),
        ] {
            queue.push(CoreSteerInput {
                id: id.into(),
                content: Content::text(id),
                preview: id.into(),
                message_metadata: Some(serde_json::json!({"platform":"desktop"})),
                user_name: None,
                source,
            });
        }
        assert_eq!(queue.update_user("task", |_| ((), true)), None);
        assert_eq!(queue.update_user("remove", |_| ((), true)), Some(()));
        queue.update_user("next", |input| {
            input.content = Content::text("edited");
            input.preview = "edited".into();
            ((), false)
        }).unwrap();
        assert_eq!(queue.drain_batch().unwrap().ids, ["first"]);
        let next = queue.drain_batch().unwrap();
        assert_eq!(next.ids, ["next"]);
        assert_eq!(next.user_input.unwrap().1, "edited");
        assert_eq!(next.content.text_content(), "edited");
        assert_eq!(queue.update_user("next", |_| ((), true)), None);
        assert!(queue.drain_batch().unwrap().is_background_only());
        assert!(queue.drain_pending().is_empty());
    }

    #[test]
    fn steer_queue_drains_user_inputs_as_distinct_ordered_turns() {
        let queue = CoreSteerQueue::new();
        queue.push(CoreSteerInput {
            id: "one".to_string(),
            content: Content::text("first"),
            preview: "first".to_string(),
            message_metadata: None,
            user_name: None,
            source: CoreSteerSource::User,
        });
        queue.push(CoreSteerInput {
            id: "two".to_string(),
            content: Content::text("second"),
            preview: "second".to_string(),
            message_metadata: None,
            user_name: Some("alice".to_string()),
            source: CoreSteerSource::User,
        });

        let first = queue.drain_batch().expect("first turn should be present");
        assert_eq!(first.ids, vec!["one"]);
        assert_eq!(first.count, 1);
        assert!(first.content.text_content().contains("first"));
        let second = queue.drain_batch().expect("second turn should be present");
        assert_eq!(second.ids, vec!["two"]);
        assert_eq!(second.user_name.as_deref(), Some("alice"));
        assert!(second.content.text_content().contains("second"));
        assert!(queue.drain_batch().is_none());
    }

    #[test]
    fn steer_queue_keeps_user_metadata_separate_from_background() {
        let queue = CoreSteerQueue::new();
        queue.push(CoreSteerInput {
            id: "user".to_string(),
            content: Content::text("next question"),
            preview: "next question".to_string(),
            message_metadata: Some(serde_json::json!({"message_id": "message-2"})),
            user_name: Some("alice".to_string()),
            source: CoreSteerSource::UserNextTurn,
        });
        queue.push(CoreSteerInput {
            id: "background".to_string(),
            content: Content::text("tool finished"),
            preview: "tool finished".to_string(),
            message_metadata: Some(serde_json::json!({"background_tool_task": true})),
            user_name: None,
            source: CoreSteerSource::BackgroundToolCompletion,
        });

        let batch = queue.drain_batch().expect("user turn should be present");

        assert!(batch.has_user_next_turn());
        assert!(!batch.is_background_only());
        assert_eq!(batch.user_name.as_deref(), Some("alice"));
        assert_eq!(
            batch
                .message_metadata
                .as_ref()
                .and_then(|metadata| metadata.get("message_id"))
                .and_then(serde_json::Value::as_str),
            Some("message-2")
        );
        let background = queue
            .drain_batch()
            .expect("background turn should be present");
        assert!(background.is_background_only());
    }

    #[tokio::test]
    async fn steer_queue_notifies_background_waiters() {
        let queue = Arc::new(CoreSteerQueue::new());
        let waiter = {
            let queue = Arc::clone(&queue);
            tokio::spawn(async move { queue.notified().await })
        };
        queue.push(CoreSteerInput {
            id: "next".to_string(),
            content: Content::text("continue now"),
            preview: "continue now".to_string(),
            message_metadata: None,
            user_name: None,
            source: CoreSteerSource::User,
        });

        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("waiter should wake")
            .expect("waiter task should succeed");
    }

    #[test]
    fn next_turn_input_is_not_prefixed_as_a_steer() {
        let queue = CoreSteerQueue::new();
        queue.push(CoreSteerInput {
            id: "next".to_string(),
            content: Content::text("normal user message"),
            preview: "normal user message".to_string(),
            message_metadata: None,
            user_name: None,
            source: CoreSteerSource::UserNextTurn,
        });

        let batch = queue.drain_batch().expect("batch should be present");
        assert_eq!(batch.content.text_content(), "normal user message");
    }

    #[test]
    fn steer_queue_preserves_multimodal_content_parts() {
        let queue = CoreSteerQueue::new();
        queue.push(CoreSteerInput {
            id: "image".to_string(),
            content: Content::parts(vec![
                ContentPart::text("describe "),
                ContentPart::image_base64("image/png", "YWJj"),
                ContentPart::text(" please"),
            ]),
            preview: "describe image".to_string(),
            message_metadata: None,
            user_name: None,
            source: CoreSteerSource::User,
        });

        let batch = queue.drain_batch().expect("batch should be present");

        match batch.content {
            Content::Parts(parts) => {
                assert!(matches!(
                    parts.first(),
                    Some(ContentPart::Text { text })
                        if text == "[User steer received while this run was active]\n"
                ));
                assert!(matches!(
                    parts.get(1),
                    Some(ContentPart::Text { text }) if text == "describe "
                ));
                assert!(matches!(
                    parts.get(2),
                    Some(ContentPart::ImageBase64 { media_type, data })
                        if media_type == "image/png" && data == "YWJj"
                ));
                assert!(matches!(
                    parts.get(3),
                    Some(ContentPart::Text { text }) if text == " please"
                ));
            }
            other => panic!("expected parts content, got {other:?}"),
        }
    }
}
