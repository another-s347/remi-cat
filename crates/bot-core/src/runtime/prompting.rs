use remi_agentloop::prelude::{Content, ContentPart, LoopInput, Message, Role};

use crate::{
    context_budget_tokens, estimate_model_input_tokens, skill, ModelInputSegment,
    ModelInputSegmentCategory, ModelInputSnapshot, ModelInputTotals, SkillDocument, SkillSummary,
};

const PINNED_SKILL_PROMPT_CONTEXT_PERCENT: usize = 2;
const PINNED_SKILLS_HEADER: &str = "## Pinned Skills";
const PINNED_SKILLS_SEARCH_AND_GET_HINT: &str =
    "More skills may be available; use `skill__search`, then `skill__get`.";
const PINNED_SKILLS_SEARCH_HINT: &str = "More skills may be available; use `skill__search`.";
const PINNED_SKILLS_GET_HINT: &str =
    "Use `skill__get` with an exact skill name to read full skill instructions.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SkillPromptToolAvailability {
    pub(crate) search: bool,
    pub(crate) skill_search: bool,
    pub(crate) skill_get: bool,
    pub(crate) fs_read: bool,
    collaboration: bool,
}

impl SkillPromptToolAvailability {
    pub(crate) const fn new(skill_search: bool, skill_get: bool, fs_read: bool) -> Self {
        Self {
            search: false,
            skill_search,
            skill_get,
            fs_read,
            collaboration: false,
        }
    }

    pub(crate) const fn with_search(mut self, available: bool) -> Self {
        self.search = available;
        self
    }

    pub(crate) const fn with_collaboration(mut self, available: bool) -> Self {
        self.collaboration = available;
        self
    }

    const fn without_skill_discovery(self) -> Self {
        Self {
            search: false,
            skill_search: false,
            skill_get: false,
            ..self
        }
    }

    #[cfg(test)]
    const fn all() -> Self {
        Self::new(true, true, true)
    }
}

/// Construct the stable part of a turn once. A compaction replaces only the
/// memory window, never appends the prompts to an already assembled request.
pub(super) struct TurnPrompts {
    header: Vec<Message>,
    instructions: Vec<Message>,
}

impl TurnPrompts {
    pub(super) fn new(system: &str, environment: String) -> Self {
        let mut header = vec![crate::local_trace::tag_prompt(
            Message::system(system),
            "system_prompt",
        )];
        super::insert_environment_context_prompt(&mut header, 1, environment);
        Self {
            header,
            instructions: Vec::new(),
        }
    }

    pub(super) fn with_turn(
        mut self,
        output: Option<&str>,
        sender: Option<String>,
        async_tasks: Option<bool>,
    ) -> Self {
        let index = if let Some(protocol) = output.filter(|p| !p.trim().is_empty()) {
            self.instructions.insert(
                0,
                crate::local_trace::tag_prompt(Message::system(protocol), "output_protocol"),
            );
            1
        } else {
            0
        };
        insert_single_chat_sender_system_prompt(&mut self.instructions, index, sender);
        if let Some(can_manage) = async_tasks {
            let index = self.instructions.len();
            super::insert_async_tool_system_prompt(&mut self.instructions, index, can_manage);
        }
        self
    }

    pub(super) fn with_skills(
        mut self,
        loaded: &[SkillDocument],
        summaries: &[SkillSummary],
        context_tokens: u32,
        tools: SkillPromptToolAvailability,
    ) -> Self {
        let mut seen = std::collections::HashSet::new();
        let unique = summaries
            .iter()
            .filter(|skill| skill.pin && !loaded.iter().any(|doc| doc.id == skill.id))
            .filter(|skill| seen.insert(&skill.id))
            .cloned()
            .collect::<Vec<_>>();
        let mut skills = Vec::new();
        insert_pinned_skill_prompt(&mut skills, 0, &unique, context_tokens, tools);
        let index = skills.len();
        insert_skill_injection_prompts(&mut skills, index, loaded, tools);
        self.instructions.extend(skills);
        self
    }

    pub(super) fn history(
        &self,
        ctx: &crate::memory::MemoryContext,
        current: &str,
        desktop: bool,
    ) -> Vec<Message> {
        let mut history = super::retry_context::history(ctx, current, desktop);
        let after_identity =
            usize::from(ctx.agent_md.is_some()) + usize::from(ctx.soul_md.is_some());
        history.splice(
            after_identity..after_identity,
            self.instructions.iter().cloned(),
        );
        history.splice(0..0, self.header.iter().cloned());
        history
    }
}

pub(crate) fn truncate_user_name(name: Option<&str>, max_chars: usize) -> Option<String> {
    let trimmed = name?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max_chars).collect())
}

pub(crate) fn insert_single_chat_sender_system_prompt(
    history: &mut Vec<Message>,
    insertion_index: usize,
    prompt: Option<String>,
) {
    let Some(prompt) = prompt else {
        return;
    };
    history.insert(
        insertion_index.min(history.len()),
        crate::local_trace::tag_prompt(Message::system(prompt), "system_prompt"),
    );
}

pub(crate) fn insert_skill_injection_prompts(
    history: &mut Vec<Message>,
    insertion_index: usize,
    skills: &[SkillDocument],
    tool_availability: SkillPromptToolAvailability,
) {
    if skills.is_empty() {
        return;
    }
    let mut seen = std::collections::HashSet::new();
    for (offset, skill) in skills.iter().filter(|s| seen.insert(&s.id)).enumerate() {
        let resource_hint = skill_resource_hint(skill, tool_availability);
        let prompt = format!(
            "Skill `{}` loaded for this turn from {}. {}\n\n{}",
            skill.name,
            skill.source,
            resource_hint,
            skill.content.trim_end()
        );
        history.insert(
            (insertion_index + offset).min(history.len()),
            crate::local_trace::tag_prompt(Message::system(prompt), "skill_injection"),
        );
    }
}

pub(crate) fn insert_pinned_skill_prompt(
    history: &mut Vec<Message>,
    insertion_index: usize,
    skills: &[SkillSummary],
    context_tokens: u32,
    tool_availability: SkillPromptToolAvailability,
) -> bool {
    let Some(prompt) = pinned_skill_prompt(skills, context_tokens, tool_availability) else {
        return false;
    };
    history.insert(
        insertion_index.min(history.len()),
        crate::local_trace::tag_prompt(Message::system(prompt), "skill_injection"),
    );
    true
}

pub(crate) fn pinned_skill_prompt(
    skills: &[SkillSummary],
    context_tokens: u32,
    tool_availability: SkillPromptToolAvailability,
) -> Option<String> {
    let mut pinned = skills
        .iter()
        .filter(|skill| skill.pin)
        .filter(|skill| {
            tool_availability.collaboration
                || skill.source != "builtin"
                || skill.name != super::native_agents::SKILL_NAME
        })
        .cloned()
        .collect::<Vec<_>>();
    if pinned.is_empty() {
        return None;
    }
    pinned.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.source.cmp(&b.source)));
    let budget = context_budget_tokens(context_tokens, PINNED_SKILL_PROMPT_CONTEXT_PERCENT) as u32;
    let prompt = render_pinned_skill_prompt(&pinned, None, tool_availability);
    if estimate_model_input_tokens(&prompt) <= budget {
        return Some(prompt);
    }
    let prompt = truncated_pinned_skill_prompt(&pinned, budget, tool_availability);
    if estimate_model_input_tokens(&prompt) <= budget
        || pinned_skills_discovery_hint(tool_availability).is_none()
    {
        return Some(prompt);
    }
    let compact_availability = tool_availability.without_skill_discovery();
    let prompt = render_pinned_skill_prompt(&pinned, None, compact_availability);
    if estimate_model_input_tokens(&prompt) <= budget {
        return Some(prompt);
    }
    Some(truncated_pinned_skill_prompt(
        &pinned,
        budget,
        compact_availability,
    ))
}

fn render_pinned_skill_prompt(
    skills: &[SkillSummary],
    per_skill_budget: Option<u32>,
    tool_availability: SkillPromptToolAvailability,
) -> String {
    let mut lines = vec![PINNED_SKILLS_HEADER.to_string(), String::new()];
    for skill in skills {
        let description = per_skill_budget
            .map(|budget| truncate_pinned_description(&skill.name, &skill.description, budget))
            .unwrap_or_else(|| skill.description.clone());
        if description.trim().is_empty() {
            lines.push(format!("- `{}`", skill.name));
        } else {
            lines.push(format!("- `{}` - {}", skill.name, description));
        }
    }
    if let Some(hint) = pinned_skills_discovery_hint(tool_availability) {
        lines.push(String::new());
        lines.push(hint.to_string());
    }
    lines.join("\n")
}

fn truncated_pinned_skill_prompt(
    skills: &[SkillSummary],
    budget: u32,
    tool_availability: SkillPromptToolAvailability,
) -> String {
    let fixed_tokens =
        estimate_model_input_tokens(&render_pinned_skill_prompt(&[], None, tool_availability));
    let per_skill_budget = budget.saturating_sub(fixed_tokens) / skills.len().max(1) as u32;
    render_pinned_skill_prompt(skills, Some(per_skill_budget.max(1)), tool_availability)
}

fn skill_resource_hint(
    skill: &SkillDocument,
    tool_availability: SkillPromptToolAvailability,
) -> String {
    match (&skill.skill_file_path, &skill.resource_root_path) {
        (Some(skill_file), Some(resource_root)) if tool_availability.fs_read => format!(
            "Use fs_read with skill_file_path={skill_file}; resource_root_path={resource_root} for supporting files."
        ),
        (Some(skill_file), Some(resource_root)) => format!(
            "Supporting file paths: skill_file_path={skill_file}; resource_root_path={resource_root}."
        ),
        _ if tool_availability.fs_read => {
            "Supporting files for this skill are not readable through fs_read because the skill is outside the workspace root.".to_string()
        }
        _ => "Supporting file paths are unavailable for this skill.".to_string(),
    }
}

fn pinned_skills_discovery_hint(
    tool_availability: SkillPromptToolAvailability,
) -> Option<&'static str> {
    if tool_availability.search {
        return Some(if tool_availability.skill_get {
            "Discover more skills with `search` using scope=\"skills\", then load instructions with `skill__get`."
        } else {
            "Discover more skills with `search` using scope=\"skills\"."
        });
    }
    match (tool_availability.skill_search, tool_availability.skill_get) {
        (true, true) => Some(PINNED_SKILLS_SEARCH_AND_GET_HINT),
        (true, false) => Some(PINNED_SKILLS_SEARCH_HINT),
        (false, true) => Some(PINNED_SKILLS_GET_HINT),
        (false, false) => None,
    }
}

fn truncate_pinned_description(name: &str, description: &str, token_budget: u32) -> String {
    let prefix_tokens = estimate_model_input_tokens(&format!("- `{name}` - "));
    if prefix_tokens >= token_budget {
        return String::new();
    }
    let description_budget = token_budget - prefix_tokens;
    if estimate_model_input_tokens(description) <= description_budget {
        return description.to_string();
    }
    let mut out = String::new();
    for ch in description.chars() {
        let mut candidate = out.clone();
        candidate.push(ch);
        candidate.push_str("...");
        if estimate_model_input_tokens(&candidate) > description_budget {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        String::new()
    } else {
        out.push_str("...");
        out
    }
}

pub(crate) fn apply_skill_injections(user_state: &mut serde_json::Value, skills: &[SkillDocument]) {
    if skills.is_empty() {
        return;
    }
    if !user_state.is_object() {
        *user_state = serde_json::json!({});
    }
    let Some(map) = user_state.as_object_mut() else {
        return;
    };
    let entry = map
        .entry(skill::tools::READ_SKILLS_STATE_KEY.to_string())
        .or_insert_with(|| serde_json::json!([]));
    if !entry.is_array() {
        *entry = serde_json::json!([]);
    }
    let Some(items) = entry.as_array_mut() else {
        return;
    };
    for skill in skills {
        if !items
            .iter()
            .any(|item| item.as_str().is_some_and(|value| value == skill.id))
        {
            items.push(serde_json::Value::String(skill.id.clone()));
        }
    }
}

pub(crate) fn model_input_snapshot_from_loop_input(
    input: &LoopInput,
    tool_definitions: &[remi_agentloop::prelude::ToolDefinition],
    thread_id: &str,
    run_id: Option<&str>,
    model_profile_id: &str,
    model: &str,
) -> Option<ModelInputSnapshot> {
    let mut segments = Vec::new();
    // Local tool state (including historical Todo cards) is not model input.
    match input {
        LoopInput::Start {
            message,
            history,
            metadata,
            ..
        } => {
            for (index, message) in history.iter().enumerate() {
                append_message_model_input_segments(&mut segments, index, message);
            }
            append_content_segment(
                &mut segments,
                ModelInputSegmentCategory::CurrentUser,
                Some("user".to_string()),
                "Current user input".to_string(),
                &message.content,
            );
            if let Some(metadata) = metadata
                .as_ref()
                .and_then(super::model_provider::model_visible_metadata)
            {
                append_json_segment(
                    &mut segments,
                    ModelInputSegmentCategory::Metadata,
                    "Request metadata",
                    &metadata,
                );
            }
            if let Some(message_metadata) = message
                .metadata
                .as_ref()
                .and_then(super::model_provider::model_visible_metadata)
            {
                append_json_segment(
                    &mut segments,
                    ModelInputSegmentCategory::Metadata,
                    "Message metadata",
                    &message_metadata,
                );
            }
        }
        LoopInput::Resume { state, results, .. } => {
            for (index, message) in state.messages.iter().enumerate() {
                append_message_model_input_segments(&mut segments, index, message);
            }
            for result in results {
                let tool_call_id = match result {
                    remi_agentloop::prelude::ToolCallOutcome::Result { tool_call_id, .. }
                    | remi_agentloop::prelude::ToolCallOutcome::Error { tool_call_id, .. } => {
                        tool_call_id
                    }
                };
                append_segment(
                    &mut segments,
                    ModelInputSegmentCategory::ToolOutput,
                    Some("tool".to_string()),
                    format!("Pending tool result: {tool_call_id}"),
                    serde_json::to_string(result).unwrap_or_else(|_| format!("{result:?}")),
                );
            }
        }
    }
    for definition in tool_definitions {
        append_segment(
            &mut segments,
            ModelInputSegmentCategory::ToolDefinition,
            None,
            format!("Tool definition: {}", definition.function.name),
            serde_json::to_string(definition).unwrap_or_else(|_| format!("{definition:?}")),
        );
    }
    // Account for role markers, message envelopes, tool-call framing and the
    // request wrapper that are not present in segment content.
    let protocol_tokens = 512_u32.saturating_add((segments.len() as u32).saturating_mul(12));
    segments.push(ModelInputSegment {
        id: format!("seg_{}", segments.len() + 1),
        category: ModelInputSegmentCategory::ProtocolOverhead,
        role: None,
        title: "Protocol overhead".to_string(),
        content: String::new(),
        token_estimate: protocol_tokens,
    });

    let estimated_tokens = segments.iter().fold(0_u32, |sum, segment| {
        sum.saturating_add(segment.token_estimate)
    });
    Some(ModelInputSnapshot {
        run_id: run_id
            .filter(|value| !value.trim().is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        thread_id: thread_id.to_string(),
        model_profile_id: model_profile_id.to_string(),
        model: model.to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        segments,
        totals: ModelInputTotals {
            estimated_tokens,
            ..ModelInputTotals::default()
        },
    })
}

fn append_message_model_input_segments(
    segments: &mut Vec<ModelInputSegment>,
    index: usize,
    message: &Message,
) {
    if let Some(tool_calls) = message.tool_calls.as_ref() {
        for (tool_index, call) in tool_calls.iter().enumerate() {
            append_segment(
                segments,
                ModelInputSegmentCategory::ToolInput,
                Some(role_name(&message.role)),
                format!("Tool input {}.{}", index + 1, tool_index + 1),
                serde_json::to_string_pretty(call).unwrap_or_else(|_| format!("{call:?}")),
            );
        }
    }

    let origin = message
        .metadata
        .as_ref()
        .and_then(|value| value.get("trace_prompt_origin"))
        .and_then(serde_json::Value::as_str);
    let category = if message.tool_call_id.is_some() {
        ModelInputSegmentCategory::ToolOutput
    } else if origin == Some("environment") {
        ModelInputSegmentCategory::Environment
    } else if origin == Some("memory") {
        ModelInputSegmentCategory::Memory
    } else if origin == Some("hook") {
        ModelInputSegmentCategory::Hook
    } else if origin == Some("output_protocol") {
        ModelInputSegmentCategory::OutputProtocol
    } else if origin == Some("skill_injection") {
        ModelInputSegmentCategory::SkillInjection
    } else if message.role == Role::System {
        let text = content_to_model_input_text(&message.content);
        if text.starts_with("Skill `") && text.contains(" loaded for this turn from ") {
            ModelInputSegmentCategory::SkillInjection
        } else {
            ModelInputSegmentCategory::SystemPrompt
        }
    } else {
        ModelInputSegmentCategory::History
    };

    append_content_segment(
        segments,
        category,
        Some(role_name(&message.role)),
        message_segment_title(index, message),
        &message.content,
    );
    if let Some(reasoning) = &message.reasoning_content {
        append_segment(
            segments,
            ModelInputSegmentCategory::History,
            Some(role_name(&message.role)),
            format!("Reasoning {}", index + 1),
            reasoning.clone(),
        );
    }
    if let Some(metadata) = message
        .metadata
        .as_ref()
        .and_then(super::model_provider::model_visible_metadata)
    {
        append_json_segment(
            segments,
            ModelInputSegmentCategory::Metadata,
            &format!("Message metadata {}", index + 1),
            &metadata,
        );
    }
}

fn message_segment_title(index: usize, message: &Message) -> String {
    if let Some(tool_call_id) = &message.tool_call_id {
        return format!("Tool output {} ({tool_call_id})", index + 1);
    }
    format!("{} {}", role_name(&message.role), index + 1)
}

fn role_name(role: &Role) -> String {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
    .to_string()
}

fn append_json_segment(
    segments: &mut Vec<ModelInputSegment>,
    category: ModelInputSegmentCategory,
    title: &str,
    value: &serde_json::Value,
) {
    append_segment(
        segments,
        category,
        None,
        title.to_string(),
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
    );
}

fn append_segment(
    segments: &mut Vec<ModelInputSegment>,
    category: ModelInputSegmentCategory,
    role: Option<String>,
    title: String,
    content: String,
) {
    let id = format!("seg_{}", segments.len() + 1);
    let token_estimate = estimate_model_input_tokens(&content);
    segments.push(ModelInputSegment {
        id,
        category,
        role,
        title,
        content,
        token_estimate,
    });
}

fn append_content_segment(
    segments: &mut Vec<ModelInputSegment>,
    category: ModelInputSegmentCategory,
    role: Option<String>,
    title: String,
    content: &Content,
) {
    append_segment(
        segments,
        category,
        role,
        title,
        content_to_model_input_text(content),
    );
    segments
        .last_mut()
        .expect("segment just appended")
        .token_estimate = crate::token_usage::estimate_content_tokens(content);
}

fn content_to_model_input_text(content: &Content) -> String {
    crate::token_usage::content_accounting_text(content)
}

pub(crate) fn single_chat_sender_system_prompt(
    chat_type: Option<&str>,
    sender_username: Option<&str>,
    sender_user_id: Option<&str>,
) -> Option<String> {
    if !is_direct_chat(chat_type) {
        return None;
    }

    let username = sender_username
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let sender_user_id = sender_user_id
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match (username, sender_user_id) {
        (Some(username), Some(sender_user_id)) => Some(format!(
            "当前是单聊场景。当前正在与你对话的用户是 {username}（内部ID: {sender_user_id}）。"
        )),
        (Some(username), None) => Some(format!(
            "当前是单聊场景。当前正在与你对话的用户是 {username}。"
        )),
        (None, Some(sender_user_id)) => Some(format!(
            "当前是单聊场景。当前正在与你对话的用户内部ID是 {sender_user_id}。"
        )),
        (None, None) => None,
    }
}

pub(crate) fn prepend_group_sender_username(
    content: Content,
    chat_type: Option<&str>,
    sender_username: Option<&str>,
) -> Content {
    let Some(prefix) = group_sender_prefix(chat_type, sender_username) else {
        return content;
    };

    match content {
        Content::Text(text) => Content::Text(format!("{prefix}{text}")),
        Content::Parts(mut parts) => {
            if let Some(ContentPart::Text { text }) = parts.first_mut() {
                let original = std::mem::take(text);
                *text = format!("{prefix}{original}");
            } else {
                parts.insert(0, ContentPart::text(prefix));
            }
            Content::Parts(parts)
        }
    }
}

fn group_sender_prefix(chat_type: Option<&str>, sender_username: Option<&str>) -> Option<String> {
    if !is_group_chat(chat_type) {
        return None;
    }

    let username = sender_username?.trim();
    if username.is_empty() {
        return None;
    }

    Some(format!("{username}:\n"))
}

fn is_group_chat(chat_type: Option<&str>) -> bool {
    chat_type
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case("group"))
}

pub(crate) fn is_direct_chat(chat_type: Option<&str>) -> bool {
    chat_type
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case("p2p"))
}

#[cfg(test)]
mod tests {
    use super::{
        insert_skill_injection_prompts, pinned_skill_prompt, SkillPromptToolAvailability,
        PINNED_SKILLS_HEADER, PINNED_SKILLS_SEARCH_AND_GET_HINT,
    };
    use crate::{estimate_model_input_tokens, SkillDocument, SkillSummary};
    use remi_agentloop::prelude::Message;

    #[test]
    fn model_input_snapshot_excludes_host_scope_from_request_and_messages() {
        use remi_agentloop::prelude::LoopInput;
        let input = LoopInput::start("hello")
            .metadata(serde_json::json!({"host_context":{"target":"PRIVATE_REQUEST"},"thread_id":"test"}))
            .message_metadata(serde_json::json!({"host_context":{"target":"PRIVATE_MESSAGE"},"sender_user_id":"visible-sender"}));
        let snapshot = super::model_input_snapshot_from_loop_input(
            &input,
            &[],
            "test",
            None,
            "model",
            "model",
        )
        .unwrap();
        let text = serde_json::to_string(&snapshot).unwrap();
        assert!(!text.contains("PRIVATE_REQUEST") && !text.contains("PRIVATE_MESSAGE"));
        assert!(text.contains("visible-sender"));
        if let LoopInput::Start {
            metadata, message, ..
        } = input
        {
            assert_eq!(
                metadata.unwrap()["host_context"]["target"],
                "PRIVATE_REQUEST"
            );
            assert_eq!(
                message.metadata.unwrap()["host_context"]["target"],
                "PRIVATE_MESSAGE"
            );
        } else {
            panic!("unexpected input");
        }
    }

    fn skill(name: &str, description: &str, pin: bool) -> SkillSummary {
        SkillSummary {
            association: None,
            id: name.to_string(),
            name: name.to_string(),
            description: description.to_string(),
            parent_id: None,
            has_children: false,
            source: ".remi-cat/skills".to_string(),
            skill_file_path: None,
            resource_root_path: None,
            pin,
        }
    }

    fn skill_document() -> SkillDocument {
        SkillDocument {
            association: None,
            id: "docs".to_string(),
            name: "docs".to_string(),
            description: "Docs workflow".to_string(),
            pin: false,
            content: "Use references.".to_string(),
            source: ".remi-cat/skills/docs".to_string(),
            root: None,
            skill_file_path: Some(".remi-cat/skills/docs/SKILL.md".to_string()),
            resource_root_path: Some(".remi-cat/skills/docs".to_string()),
            parent_id: None,
            children: Vec::new(),
        }
    }

    #[test]
    fn collaboration_summary_requires_tools_but_not_skill_get() {
        let builtin = super::super::native_agents::skill();
        let mut summary = skill(builtin.name, builtin.description, true);
        summary.source = "builtin".into();
        let skills = [summary];
        let tools = SkillPromptToolAvailability::new(false, false, false);
        assert!(pinned_skill_prompt(&skills, 128_000, tools).is_none());
        let prompt = pinned_skill_prompt(&skills, 128_000, tools.with_collaboration(true)).unwrap();
        for name in [
            "agent__discover",
            "agent__inspect",
            "agent__chat",
            "agent__start",
            "scope=project",
            "scope=recent",
            "new session",
            "follow-ups",
            "in parallel",
            "without polling",
            "verify and combine",
        ] {
            assert!(prompt.contains(name));
        }
        assert!(!prompt.contains("skill__get"));
    }

    #[test]
    fn pinned_skill_prompt_only_lists_pinned_summaries() {
        let prompt = pinned_skill_prompt(
            &[
                skill("alpha", "Pinned workflow", true),
                skill("beta", "Unpinned workflow", false),
            ],
            128_000,
            SkillPromptToolAvailability::all(),
        )
        .expect("pinned skill should create prompt");

        assert!(prompt.contains(PINNED_SKILLS_HEADER));
        assert!(prompt.contains("alpha"));
        assert!(prompt.contains("Pinned workflow"));
        assert!(!prompt.contains("beta"));
        assert!(!prompt.contains("Unpinned workflow"));
        assert!(prompt.ends_with(PINNED_SKILLS_SEARCH_AND_GET_HINT));
        assert!(!prompt.contains("scope=skills"));
    }

    #[test]
    fn pinned_skill_prompt_returns_none_without_pinned_summaries() {
        assert!(pinned_skill_prompt(
            &[skill("beta", "Unpinned workflow", false)],
            128_000,
            SkillPromptToolAvailability::all()
        )
        .is_none());
    }

    #[test]
    fn pinned_skill_prompt_truncates_each_skill_to_context_budget() {
        let prompt = pinned_skill_prompt(
            &[
                skill("alpha", &"a".repeat(1000), true),
                skill("beta", &"b".repeat(1000), true),
            ],
            2_000,
            SkillPromptToolAvailability::all(),
        )
        .expect("pinned skills should create prompt");

        assert!(prompt.contains("alpha"));
        assert!(prompt.contains("beta"));
        assert!(prompt.contains("..."));
        assert!(estimate_model_input_tokens(&prompt) <= 40);
    }

    #[test]
    fn pinned_skill_prompt_prefers_unified_search_when_both_routes_exist() {
        let prompt = pinned_skill_prompt(
            &[skill("alpha", "Pinned", true)],
            128000,
            SkillPromptToolAvailability::new(true, true, true).with_search(true),
        )
        .unwrap();
        assert!(prompt.contains("`search`"));
        assert!(prompt.contains("scope=\"skills\""));
        assert!(prompt.contains("`skill__get`"));
        assert!(!prompt.contains("`skill__search`"));
    }

    #[test]
    fn pinned_skill_prompt_only_mentions_available_discovery_tools() {
        let prompt = pinned_skill_prompt(
            &[skill("alpha", "Pinned workflow", true)],
            128_000,
            SkillPromptToolAvailability::new(true, false, true),
        )
        .expect("pinned skill should create prompt");
        assert!(prompt.contains("`skill__search`"));
        assert!(!prompt.contains("`skill__get`"));
        assert!(!prompt.contains("scope=skills"));

        let prompt = pinned_skill_prompt(
            &[skill("alpha", "Pinned workflow", true)],
            128_000,
            SkillPromptToolAvailability::new(false, true, true),
        )
        .expect("pinned skill should create prompt");
        assert!(!prompt.contains("`skill__search`"));
        assert!(prompt.contains("`skill__get`"));
        assert!(!prompt.contains("scope=skills"));
    }

    #[test]
    fn pinned_skill_prompt_omits_discovery_hint_when_tools_unavailable() {
        let prompt = pinned_skill_prompt(
            &[skill("alpha", "Pinned workflow", true)],
            128_000,
            SkillPromptToolAvailability::new(false, false, true),
        )
        .expect("pinned skill should create prompt");
        assert!(prompt.contains("alpha"));
        assert!(!prompt.contains("More skills may be available"));
        assert!(!prompt.contains("`skill__search`"));
        assert!(!prompt.contains("`skill__get`"));
    }

    #[test]
    fn turn_prompts_include_each_skill_once_across_compaction() {
        let docs = [skill_document(), skill_document()];
        let pinned = [
            skill("docs", "summary for loaded skill", true),
            skill("other", "one summary", true),
            skill("other", "one summary", true),
        ];
        let prompts = super::TurnPrompts::new("identity", "environment".into())
            .with_turn(Some("protocol"), Some("sender".into()), Some(true))
            .with_skills(&docs, &pinned, 8192, SkillPromptToolAvailability::all());
        let mut ctx = crate::memory::MemoryContext {
            agent_md: None,
            soul_md: Some("persona".into()),
            long_term: Default::default(),
            mid_term: Default::default(),
            latest_summary: None,
            short_term: vec![],
            retained_user_inputs: vec![],
            user_state: serde_json::json!({}),
        };
        for summary in [None, Some("checkpoint".into())] {
            ctx.latest_summary = summary;
            let messages = prompts.history(&ctx, "", false);
            let text = messages
                .iter()
                .map(|m| m.content.text_content())
                .collect::<Vec<_>>()
                .join("\n");
            for marker in [
                "Use references.",
                "one summary",
                "Async tool execution:",
                "protocol",
                "persona",
            ] {
                assert_eq!(text.matches(marker).count(), 1, "{marker}");
            }
            assert!(!text.contains("summary for loaded skill"));
        }
    }

    #[test]
    fn skill_injection_prompt_only_mentions_fs_read_when_available() {
        let skills = vec![skill_document()];
        let mut history = vec![Message::user("hello")];
        insert_skill_injection_prompts(
            &mut history,
            0,
            &skills,
            SkillPromptToolAvailability::new(true, true, false),
        );
        let prompt = history[0].content.text_content();
        assert!(prompt.contains("skill_file_path=.remi-cat/skills/docs/SKILL.md"));
        assert!(prompt.contains("resource_root_path=.remi-cat/skills/docs"));
        assert!(!prompt.contains("fs_read"));

        let mut history = vec![Message::user("hello")];
        insert_skill_injection_prompts(
            &mut history,
            0,
            &skills,
            SkillPromptToolAvailability::all(),
        );
        let prompt = history[0].content.text_content();
        assert!(prompt.contains("Use fs_read"));
    }
}
