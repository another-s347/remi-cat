use remi_agentloop::{
    prelude::{Message, MessageId, Role},
    types::{FunctionCall, ToolCallMessage},
};
use serde_json::{json, Value};

#[derive(Debug, Clone)]
struct PartialToolActivity {
    output_hidden: bool,
    id: String,
    name: String,
    arguments_delta: String,
    output: String,
    arguments: Option<Value>,
    result: Option<(String, bool, u64)>,
}

#[derive(Debug, Clone, Default)]
struct Round {
    text: String,
    reasoning: String,
    provider_state: Option<Value>,
    tools: Vec<PartialToolActivity>,
}

#[derive(Debug, Clone)]
pub(crate) struct PartialTurnRecorder {
    base_messages: Vec<Message>,
    input_id: Option<MessageId>,
    rounds: Vec<Round>,
}

impl PartialTurnRecorder {
    pub(crate) fn new(base_messages: Vec<Message>) -> Self {
        Self {
            input_id: base_messages.last().map(|m| m.id.clone()),
            base_messages,
            rounds: vec![Round::default()],
        }
    }

    pub(super) fn input_id(&self) -> Option<&MessageId> {
        self.base_messages.last().map(|message| &message.id)
    }

    // Cancellation repairs outstanding calls with a synthetic error. Include
    // their last output before the checkpoint retires the corresponding round.
    pub(super) fn enrich_checkpoint(&self, messages: &mut [Message]) {
        if let (Some(reply), Some(round)) = (messages.last_mut(), self.rounds.last()) {
            if reply.role == Role::Assistant
                && reply.reasoning_content.is_none()
                && !round.reasoning.is_empty()
                && reply.content.text_content() == round.text
            {
                reply.reasoning_content = Some(round.reasoning.clone());
            }
        }
        let tools = self
            .rounds
            .iter()
            .flat_map(|round| &round.tools)
            .map(|tool| (tool.id.as_str(), tool))
            .collect::<std::collections::HashMap<_, _>>();
        for message in messages {
            let Some(tool) = message.tool_call_id.as_deref().and_then(|id| tools.get(id)) else {
                continue;
            };
            let metadata = message.metadata.get_or_insert_with(|| json!({}));
            let Some(map) = metadata.as_object_mut() else {
                continue;
            };
            if tool.output_hidden {
                map.insert("output_hidden".into(), json!(true));
            }
            if let Some((_, success, elapsed)) = &tool.result {
                map.insert("tool_success".into(), json!(success));
                map.insert("tool_elapsed_ms".into(), json!(elapsed));
            } else if !tool.output.is_empty()
                && map.get("tool_interrupted").and_then(Value::as_bool) == Some(true)
            {
                message.content = remi_agentloop::prelude::Content::text(format!(
                    "{}\n{}",
                    tool.output,
                    message.content.text_content()
                ));
            }
        }
    }

    // A steer supplies a new user boundary. A cancellation may instead supply
    // the last checkpoint from *before* a partially streamed response.
    pub(crate) fn checkpoint(&mut self, messages: &[Message]) {
        let input = messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.id.clone());
        if input != self.input_id {
            self.input_id = input;
            self.rounds.clear();
        } else if let Some(message) = messages.last() {
            if message.role == Role::Assistant {
                // The provider's cancel checkpoint contains the text but can
                // omit tool arguments that were still arriving. Keep this
                // round so synthesis can attach the calls to that same text.
                if message.tool_calls.is_none()
                    && self.rounds.last().is_some_and(|round| {
                        !round.tools.is_empty()
                            && round.tools.iter().all(|t| t.result.is_none())
                            && round.text == message.content.text_content()
                    })
                {
                    self.rounds.drain(..self.rounds.len() - 1);
                } else {
                    self.rounds.clear();
                }
            } else if let Some(id) = message.tool_call_id.as_ref() {
                if let Some(last) = self
                    .rounds
                    .iter()
                    .rposition(|r| r.tools.iter().any(|t| &t.id == id))
                {
                    self.rounds.drain(..=last);
                }
            }
        }
        if self.rounds.is_empty() {
            self.rounds.push(Round::default());
        }
    }

    fn round(&mut self) -> &mut Round {
        // A model can go straight to another tool batch without prose.
        if self
            .rounds
            .last()
            .unwrap()
            .tools
            .iter()
            .any(|tool| tool.result.is_some())
        {
            self.rounds.push(Round::default());
        }
        self.rounds.last_mut().unwrap()
    }

    pub(crate) fn on_text(&mut self, text: &str) {
        if !text.is_empty() {
            self.round().text.push_str(text);
        }
    }

    pub(crate) fn on_thinking(&mut self, delta: &str) {
        if !delta.is_empty() {
            self.round().reasoning.push_str(delta);
        }
    }

    fn tool(&mut self, id: String, name: String) -> &mut PartialToolActivity {
        // Parallel results can complete in any order. Keep dispatch order.
        if let Some((round, index)) = self.rounds.iter().enumerate().rev().find_map(|(i, round)| {
            round
                .tools
                .iter()
                .position(|tool| tool.id == id)
                .map(|j| (i, j))
        }) {
            let tool = &mut self.rounds[round].tools[index];
            if !name.is_empty() {
                tool.name = name;
            }
            return tool;
        }
        let tools = &mut self.round().tools;
        tools.push(PartialToolActivity {
            output_hidden: false,
            id,
            name,
            arguments_delta: String::new(),
            output: String::new(),
            arguments: None,
            result: None,
        });
        tools.last_mut().unwrap()
    }

    pub(super) fn on_provider_state(&mut self, value: Value) {
        if let Some(round) = self.rounds.last_mut().filter(|r| !r.tools.is_empty()) {
            round.provider_state = Some(value);
        }
    }

    pub(crate) fn on_tool_start(&mut self, id: String, name: String) {
        self.tool(id, name);
    }

    pub(crate) fn on_tool_arguments_delta(&mut self, id: &str, delta: &str) {
        if let Some(tool) = self
            .rounds
            .last_mut()
            .unwrap()
            .tools
            .iter_mut()
            .find(|tool| tool.id == id)
        {
            tool.arguments_delta.push_str(delta);
        }
    }

    pub(super) fn on_hidden_tool_call(&mut self, id: String, name: String, args: Value) {
        let tool = self.tool(id, name);
        tool.arguments = Some(args);
        tool.output_hidden = true;
    }

    pub(crate) fn on_tool_call(&mut self, id: String, name: String, args: Value) {
        self.tool(id, name).arguments = Some(args);
    }

    pub(super) fn on_tool_output(&mut self, id: &str, text: &str, snapshot: bool) {
        let Some(tool) = self
            .rounds
            .last_mut()
            .and_then(|round| round.tools.iter_mut().find(|t| t.id == id))
        else {
            return;
        };
        if tool.result.is_some() {
            return;
        }
        if snapshot {
            tool.output.clear();
        }
        tool.output.push_str(text);
        if tool.output.len() > 65536 {
            let mut from = tool.output.len() - 65536;
            while !tool.output.is_char_boundary(from) {
                from += 1;
            }
            tool.output.drain(..from);
        }
    }

    pub(crate) fn on_tool_result(
        &mut self,
        id: String,
        name: String,
        args: Value,
        result: String,
        success: bool,
        elapsed_ms: u64,
    ) {
        let tool = self.tool(id, name);
        tool.arguments = Some(args);
        tool.output = String::new();
        tool.result = Some((result, success, elapsed_ms));
    }

    pub(crate) fn synthesize_cancelled_history(
        &mut self,
        checkpoint: Option<Vec<Message>>,
    ) -> Option<Vec<Message>> {
        self.synthesize_history(checkpoint, "cancelled")
    }

    pub(crate) fn synthesize_error_history(
        &mut self,
        checkpoint: Option<Vec<Message>>,
    ) -> Option<Vec<Message>> {
        self.synthesize_history(checkpoint, "error")
    }

    pub(super) fn synthesize_history(
        &mut self,
        checkpoint: Option<Vec<Message>>,
        interruption: &str,
    ) -> Option<Vec<Message>> {
        let mut messages = checkpoint.unwrap_or_else(|| std::mem::take(&mut self.base_messages));
        for round in self.rounds.drain(..) {
            if round.text.is_empty() && round.reasoning.is_empty() && round.tools.is_empty() {
                continue;
            }
            let mut assistant = if !round.tools.is_empty()
                && messages.last().is_some_and(|m| {
                    m.role == Role::Assistant
                        && m.tool_calls.is_none()
                        && m.content.text_content() == round.text
                }) {
                messages.pop().unwrap()
            } else {
                Message::assistant(round.text)
            };
            if !round.reasoning.is_empty() {
                assistant.reasoning_content = Some(round.reasoning);
            }
            let mut calls = Vec::new();
            let mut results = Vec::new();
            for tool in round.tools {
                // Never send malformed JSON or an unmatched call to a provider.
                // Preserve a truncated argument stream separately for inspection.
                let arguments = tool
                    .arguments
                    .or_else(|| serde_json::from_str(&tool.arguments_delta).ok());
                let mut metadata = json!({});
                if tool.output_hidden {
                    metadata["output_hidden"] = json!(true);
                }
                if arguments.is_none() && !tool.arguments_delta.is_empty() {
                    metadata["partial_arguments"] = json!(tool.arguments_delta);
                }
                calls.push(ToolCallMessage {
                    id: tool.id.clone(),
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: tool.name,
                        arguments: arguments.unwrap_or_else(|| json!({})).to_string(),
                    },
                });
                let output = if let Some((result, success, elapsed)) = tool.result {
                    metadata["tool_elapsed_ms"] = json!(elapsed);
                    metadata["tool_success"] = json!(success);
                    result
                } else {
                    metadata["tool_success"] = json!(false);
                    let reason = match interruption {
                        "cancelled" => "error: cancelled before completion",
                        "disconnected" => "error: interrupted before completion",
                        _ => "error: interrupted by model error",
                    };
                    if tool.output.is_empty() {
                        reason.to_owned()
                    } else {
                        format!("{}\n{reason}", tool.output)
                    }
                };
                let mut result = Message::tool_result(tool.id, output);
                result.metadata = Some(metadata);
                results.push(result);
            }
            if !calls.is_empty() {
                assistant.tool_calls = Some(calls);
                if let Some(state) = round.provider_state {
                    if let Some(meta) = assistant.metadata.get_or_insert_with(|| json!({})).as_object_mut() {
                        meta.insert("provider_state".into(), state);
                    }
                }
            }
            messages.push(assistant);
            messages.extend(results);
        }
        // A status-only assistant entry preserves an interruption before the
        // first token. protocol_safe_history omits it from future requests.
        if messages.last().is_some_and(|m| m.role == Role::User) {
            messages.push(Message::assistant(""));
        }
        if let Some(last) = messages
            .iter_mut()
            .rev()
            .take_while(|m| m.role != Role::User)
            .find(|m| m.role == Role::Assistant)
        {
            if let Some(metadata) = last
                .metadata
                .get_or_insert_with(|| json!({}))
                .as_object_mut()
            {
                metadata.insert("interruption".into(), json!(interruption));
                metadata.insert("timestamp".into(), json!(chrono::Utc::now().to_rfc3339()));
            }
        }
        (!messages.is_empty()).then_some(messages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_turn_cancel_while_streaming_tool_arguments_preserves_one_reply() {
        let input = Message::user("check");
        let mut recorder = PartialTurnRecorder::new(vec![input.clone()]);
        recorder.on_text("starting");
        recorder.on_tool_start("c".into(), "read".into());
        recorder.on_tool_arguments_delta("c", r#"{"path":"src"#);
        let history = vec![input, Message::assistant("starting")];
        recorder.checkpoint(&history);
        let saved = recorder
            .synthesize_cancelled_history(Some(history))
            .unwrap();
        assert_eq!(saved.len(), 3);
        assert_eq!(saved[1].content.text_content(), "starting");
        assert_eq!(
            saved[1].tool_calls.as_ref().unwrap()[0].function.arguments,
            "{}"
        );
        assert_eq!(
            saved[2].metadata.as_ref().unwrap()["partial_arguments"],
            r#"{"path":"src"#
        );
    }

    #[test]
    fn partial_turn_keeps_terminal_screen_when_cancel_repairs_tool_results() {
        let input = Message::user("build");
        let mut recorder = PartialTurnRecorder::new(vec![input.clone()]);
        recorder.on_tool_call("c".into(), "bash".into(), json!({}));
        recorder.on_tool_output("c", "superseded", false);
        recorder.on_tool_output("c", "最新画面", true);
        recorder.on_tool_output("c", " 50%", false);
        let mut result = Message::tool_result("c", "error: interrupted");
        result.metadata = Some(json!({"tool_interrupted":true, "tool_success":false}));
        let mut history = vec![input, Message::assistant("running"), result];
        recorder.enrich_checkpoint(&mut history);
        recorder.checkpoint(&history);
        let saved = recorder
            .synthesize_cancelled_history(Some(history))
            .unwrap();
        assert_eq!(saved.len(), 3);
        assert_eq!(
            saved[2].content.text_content(),
            "最新画面 50%\nerror: interrupted"
        );
    }

    #[test]
    fn partial_turn_keeps_parallel_dispatch_order_and_model_rounds() {
        let mut recorder = PartialTurnRecorder::new(vec![Message::user("check")]);
        recorder.on_thinking("first");
        recorder.on_thinking(" step");
        recorder.on_thinking("");
        recorder.on_text("checking");
        for id in ["a", "b"] {
            recorder.on_tool_call(id.into(), "read".into(), json!({}));
        }
        for id in ["b", "a"] {
            recorder.on_tool_result(
                id.into(),
                "read".into(),
                json!({"id":id}),
                "unchanged".into(),
                id == "b",
                4,
            );
        }
        recorder.on_thinking("next");
        recorder.on_text("partial");
        let messages = recorder.synthesize_error_history(None).unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[1].reasoning_content.as_deref(), Some("first step"));
        assert_eq!(messages[1].content.text_content(), "checking");
        assert_eq!(messages[1].tool_calls.as_ref().unwrap().len(), 2);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("a"));
        assert_eq!(
            messages[2].metadata.as_ref().unwrap()["tool_success"],
            false
        );
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("b"));
        assert_eq!(messages[4].reasoning_content.as_deref(), Some("next"));
        assert_eq!(messages[4].content.text_content(), "partial");
        assert_eq!(
            messages[4].metadata.as_ref().unwrap()["interruption"],
            "error"
        );
    }

    #[test]
    fn partial_turn_keeps_text_after_the_last_checkpoint_on_cancellation() {
        let checkpoint = vec![Message::user("start")];
        let mut recorder = PartialTurnRecorder::new(checkpoint.clone());
        recorder.on_text("partial");
        recorder.checkpoint(&checkpoint);
        let messages = recorder
            .synthesize_cancelled_history(Some(checkpoint))
            .unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content.text_content(), "partial");
        assert_eq!(
            messages[1].metadata.as_ref().unwrap()["interruption"],
            "cancelled"
        );
    }

    #[test]
    fn partial_turn_resumes_after_steer_checkpoint() {
        let mut recorder = PartialTurnRecorder::new(vec![Message::user("check")]);
        recorder.on_text("before");
        let checkpoint = vec![
            Message::user("check"),
            Message::assistant("before"),
            Message::user("steer"),
        ];
        recorder.checkpoint(&checkpoint);
        recorder.on_text("after");
        let messages = recorder.synthesize_error_history(Some(checkpoint)).unwrap();
        assert_eq!(
            messages
                .iter()
                .map(|m| m.content.text_content())
                .collect::<Vec<_>>(),
            ["check", "before", "steer", "after"]
        );
    }
}
