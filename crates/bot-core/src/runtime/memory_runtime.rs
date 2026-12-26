use std::collections::HashMap;

use remi_agentloop::prelude::Message;
use remi_agentloop::prelude::MessageId;

use crate::{CatEvent, MemoryStore};

const FORK_BACKGROUND_TASKS_KEY: &str = "fork_background_tasks";

pub(super) fn annotate_fork_boundary(
    history: &mut [Message],
    current_run_message_id: &MessageId,
    background_task_count: usize,
) {
    let skip_count = history
        .iter()
        .position(|message| &message.id == current_run_message_id)
        .unwrap_or(history.len());
    let Some(message) = history.iter_mut().skip(skip_count).rev().find(|message| {
        matches!(message.role, remi_agentloop::prelude::Role::Assistant)
            && !message.content.text_content().trim().is_empty()
            && !message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty())
    }) else {
        return;
    };
    let metadata = message
        .metadata
        .get_or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if let serde_json::Value::Object(map) = metadata {
        map.insert(
            FORK_BACKGROUND_TASKS_KEY.to_string(),
            serde_json::Value::Number(serde_json::Number::from(background_task_count as u64)),
        );
    }
}

pub(super) struct ToolExecution {
    pub output_hidden: bool,
    pub elapsed_ms: u64,
    pub success: bool,
}

/// Save new turn messages and user_state to the memory store.
///
/// Finds the user message that started this run and persists it plus every
/// later message. This remains correct when a tool replaces earlier context.
pub(super) async fn persist_turn(
    memory: &MemoryStore,
    thread_id: &str,
    history: Option<Vec<Message>>,
    user_state: Option<serde_json::Value>,
    current_run_message_id: &MessageId,
    executions: &HashMap<String, ToolExecution>,
) -> Vec<CatEvent> {
    let mut events = Vec::new();
    if let Some(all_msgs) = history {
        let Some(start) = all_msgs
            .iter()
            .position(|message| &message.id == current_run_message_id)
        else {
            tracing::warn!(
                thread_id,
                message_id = %current_run_message_id,
                "persist_turn: current run boundary is missing"
            );
            return events;
        };
        let mut new_msgs: Vec<Message> = all_msgs.into_iter().skip(start).collect();
        annotate_tool_executions(&mut new_msgs, executions);
        tracing::debug!(
            thread_id,
            start,
            total_msgs = new_msgs.len(),
            msgs_with_metadata = new_msgs.iter().filter(|m| m.metadata.is_some()).count(),
            "persist_turn: saving messages"
        );
        for (i, m) in new_msgs.iter().enumerate() {
            tracing::debug!(
                i, role = ?m.role, has_metadata = m.metadata.is_some(), metadata = ?m.metadata,
                "persist_turn: message[{}]", i
            );
        }
        if !new_msgs.is_empty() {
            let mut sink = |event| events.push(CatEvent::ContextCompaction(event));
            if let Err(e) = memory
                .save_turn_with_compaction_events(thread_id, new_msgs, Some(&mut sink))
                .await
            {
                tracing::warn!(thread_id, error = %e, "memory.persist.failed");
            }
        }
    }
    if let Some(us) = user_state {
        if let Err(e) = memory.save_user_state(thread_id, &us).await {
            tracing::warn!(thread_id, error = %e, "memory.user_state.persist.failed");
        }
    }
    events
}

fn annotate_tool_executions(messages: &mut [Message], executions: &HashMap<String, ToolExecution>) {
    for message in messages {
        let Some(call_id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let Some(execution) = executions.get(call_id) else {
            continue;
        };
        let metadata = message
            .metadata
            .get_or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if let serde_json::Value::Object(map) = metadata {
            map.insert(
                "tool_elapsed_ms".to_string(),
                serde_json::Value::from(execution.elapsed_ms),
            );
            map.insert("tool_success".to_string(), execution.success.into());
            if execution.output_hidden {
                map.insert("output_hidden".into(), true.into());
            }
        }
    }
}

pub(super) async fn persist_intermediate_user_state(
    memory: &MemoryStore,
    thread_id: &str,
    user_state: serde_json::Value,
) -> CatEvent {
    if let Err(e) = memory.save_user_state(thread_id, &user_state).await {
        tracing::warn!(
            thread_id,
            intermediate = true,
            error = %e,
            "memory.user_state.persist.failed"
        );
    }
    CatEvent::StateUpdate(user_state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_execution_preserves_reported_failure_even_for_plain_text_results() {
        let mut messages = [Message::tool_result("call", "nothing found")];
        let executions = HashMap::from([(
            "call".into(),
            ToolExecution { elapsed_ms: 6, success: false, output_hidden: true },
        )]);
        annotate_tool_executions(&mut messages, &executions);
        let metadata = messages[0].metadata.as_ref().unwrap();
        assert_eq!(metadata["tool_success"], false);
        assert_eq!(metadata["tool_elapsed_ms"], 6);
        assert_eq!(metadata["output_hidden"], true);
    }

    #[test]
    fn fork_boundary_does_not_mark_previous_turn_when_current_boundary_is_missing() {
        let mut history = vec![Message::user("older request"), Message::assistant("older answer")];
        annotate_fork_boundary(&mut history, &MessageId::new(), 2);
        assert!(history.iter().all(|message| message.metadata.is_none()));
    }

    #[test]
    fn fork_boundary_uses_message_identity_after_context_replacement() {
        let current = Message::user("current request");
        let current_id = current.id.clone();
        let mut history = vec![Message::system("compressed context"), current];
        // A turn that has not produced an answer must leave prior context untouched.
        annotate_fork_boundary(&mut history, &current_id, 1);
        assert!(history.iter().all(|message| message.metadata.is_none()));
        history.push(Message::assistant("current answer"));
        annotate_fork_boundary(&mut history, &current_id, 1);
        assert_eq!(history[2].metadata.as_ref().unwrap()[FORK_BACKGROUND_TASKS_KEY], 1);
    }

    #[test]
    fn fork_boundary_marks_only_the_latest_final_assistant_output() {
        let mut history = vec![
            Message::system("system"),
            Message::user("request"),
            Message::assistant(""),
            Message::assistant("final"),
        ];

        let current_run_message_id = history[1].id.clone();
        annotate_fork_boundary(&mut history, &current_run_message_id, 3);

        assert!(history[2].metadata.is_none());
        assert_eq!(
            history[3].metadata.as_ref().unwrap()[FORK_BACKGROUND_TASKS_KEY],
            3
        );
    }
}
