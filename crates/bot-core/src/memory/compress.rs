//! LLM-based memory compressor.
//!
//! `LlmCompressor` spins up a single-turn `AgentLoop` (same API credentials,
//! no tools) and uses it to summarise a slice of `Message`s into a compact
//! text block suitable for long- or mid-term memory storage.

use futures::StreamExt;

use remi_agentloop::agent_loop::AgentLoop;
use remi_agentloop::prelude::{
    Agent, AgentBuilder, AgentConfig, AgentError, Content, ContentPart, LoopInput, Message,
    OpenAIClient,
};
use remi_agentloop::types::AgentEvent;

const COMPRESSION_SYSTEM: &str = "\
You are a memory compression assistant. Preserve the conversation's primary language. \
Never translate code, commands, paths, identifiers, exact values, or error text. \
Resolve knowledge updates chronologically: label older values as superseded and state only the \
latest confirmed value in Current state. Never collapse distinct old and new exact values into a range. \
Prefer completeness over brevity. Preserve concrete facts even when mentioned incidentally. Represent \
facts as losslessly as possible with their entity, attribute, exact value, timestamp, provenance, and \
state transition when present. Preserve dependencies required to reproduce a stated or implied result, \
not only the result itself. Do not replace an exact fact with a vague category or omit it merely because \
it appears unrelated to the latest goal. \
Return a concise, information-dense summary. Choose whatever structure best preserves the source. \
Retain the latest user intent, constraints, confirmed facts and decisions, completed work and evidence, \
current state, pending work, failures and uncertainties, and exact references whenever present. \
For images retain the visible content, labels, relationships, and details relevant to the conversation; never invent unreadable details. For tool activity retain the tool name, concise arguments, success status, duration, key result, \
errors, paths, IDs, and exact values. Output only the summary.";

// ── LlmCompressor ────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct LlmCompressor {
    api_key: String,
    base_url: Option<String>,
    model: String,
    context_tokens: u32,
    max_output_tokens: u32,
    extra_options: serde_json::Map<String, serde_json::Value>,
    provider: Option<(crate::ModelProfileConfig, std::path::PathBuf)>,
}

impl LlmCompressor {
    pub fn new(
        api_key: String,
        base_url: Option<String>,
        model: String,
        context_tokens: u32,
        max_output_tokens: u32,
        extra_options: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        Self {
            api_key,
            base_url,
            model,
            context_tokens,
            max_output_tokens,
            extra_options,
            provider: None,
        }
    }

    pub(crate) fn with_provider(
        mut self,
        profile: crate::ModelProfileConfig,
        data_dir: std::path::PathBuf,
    ) -> Self {
        self.provider = Some((profile, data_dir));
        self
    }

    fn build_loop(
        &self,
        output_tokens: u32,
    ) -> AgentLoop<crate::runtime::model_provider::ProviderClient> {
        let model = if let Some((profile, dir)) = &self.provider {
            crate::runtime::model_provider::build_provider_client_with_auth(
                &self.api_key,
                profile,
                self.base_url.clone(),
                dir,
            )
        } else {
            let mut oai = OpenAIClient::new(self.api_key.clone())
                .with_usage_observer("compatible".into(), crate::usage::observe_openai)
                .with_model(self.model.clone());
            if let Some(url) = self.base_url.clone() {
                oai = oai.with_base_url(url);
            }
            crate::runtime::model_provider::ProviderClient::OpenAI {
                client: oai,
                supports_multimodal: false,
                trace: None,
            }
        };
        let agent_config = AgentConfig::default()
            .with_model(&self.model)
            .with_max_tokens(output_tokens);
        let mut builder = AgentBuilder::new()
            .model(model)
            .config(agent_config)
            .system(COMPRESSION_SYSTEM)
            .max_turns(1);
        let extra_options = self.compression_extra_options();
        if !extra_options.is_empty() {
            builder = builder.extra_options(extra_options);
        }
        builder.build_loop()
    }

    fn compression_extra_options(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut options = self.extra_options.clone();
        let model = self.model.trim().to_ascii_lowercase();

        // Compression needs visible summary text. Providers that expose the
        // thinking.type switch count hidden reasoning against the same output
        // budget; disable it for this one-shot call across all such profiles.
        // MiMo also needs an explicit switch because it reasons by default.
        if options.contains_key("thinking")
            || matches!(model.as_str(), "mimo-v2.5" | "mimo-v2.5-pro")
        {
            options.insert(
                "thinking".to_string(),
                serde_json::json!({ "type": "disabled" }),
            );
        }
        options.remove("reasoning_effort");

        options
    }

    fn output_budget(&self, source_tokens: u32) -> u32 {
        let safety = self.context_tokens.saturating_mul(5).div_ceil(100);
        let available = self
            .context_tokens
            .saturating_sub(safety)
            .saturating_sub(crate::estimate_model_input_tokens(COMPRESSION_SYSTEM))
            .saturating_sub(source_tokens)
            .saturating_sub(512);
        available.min(self.max_output_tokens)
    }

    pub fn input_fits(&self, messages: &[Message]) -> bool {
        self.input_content_fits(&self.input_content(messages))
    }

    pub(crate) fn input_text_fits(&self, text: &str) -> bool {
        self.input_content_fits(&Content::text(text))
    }

    pub(crate) fn input_content_fits(&self, content: &Content) -> bool {
        let source = crate::token_usage::estimate_content_tokens(content);
        let output = self.output_budget(source);
        if output < self.max_output_tokens.min(4_096) {
            return false;
        }
        let safety = self.context_tokens.saturating_mul(5).div_ceil(100);
        let system = crate::estimate_model_input_tokens(COMPRESSION_SYSTEM);
        system
            .saturating_add(source)
            .saturating_add(output)
            .saturating_add(safety)
            .saturating_add(512)
            <= self.context_tokens
    }

    /// Compress a slice of messages into a summary string.
    ///
    pub async fn compress(&self, messages: &[Message]) -> Result<String, AgentError> {
        if messages.is_empty() {
            return Ok(String::new());
        }

        self.compress_content(self.input_content(messages)).await
    }

    pub(crate) fn input_content(&self, messages: &[Message]) -> Content {
        let supports_images = self
            .provider
            .as_ref()
            .is_some_and(|(profile, _)| profile.supports_images);
        let mut parts = Vec::new();
        for message in messages {
            parts.push(ContentPart::text(compression_input_text(
                std::slice::from_ref(message),
            )));
            if let Content::Parts(source) = &message.content {
                for part in source {
                    if matches!(
                        part,
                        ContentPart::ImageUrl { .. } | ContentPart::ImageBase64 { .. }
                    ) {
                        if supports_images {
                            parts.push(part.clone());
                        } else {
                            parts.push(ContentPart::text("[Visual content unavailable to this text-only compression model; do not infer image details.]"));
                        }
                    }
                }
            }
        }
        if parts
            .iter()
            .all(|part| matches!(part, ContentPart::Text { .. }))
        {
            return Content::text(
                parts
                    .iter()
                    .filter_map(|part| match part {
                        ContentPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            );
        }
        Content::parts(parts)
    }

    pub(crate) async fn compress_text(&self, text: &str) -> Result<String, AgentError> {
        self.compress_content(Content::text(text)).await
    }

    pub(crate) async fn compress_content(&self, content: Content) -> Result<String, AgentError> {
        let source_tokens = crate::token_usage::estimate_content_tokens(&content);
        if !self.input_content_fits(&content) {
            return Err(AgentError::other(format!(
                "LlmCompressor: compression input does not fit model context (estimated {source_tokens} source tokens)"
            )));
        }
        let input = LoopInput::start_content(content);
        let inner = self.build_loop(self.output_budget(source_tokens));
        let stream = inner
            .chat(bot_runtime_core::chat_ctx_from_input(&input, None), input)
            .await?;
        crate::usage::purpose("compression", collect_compression_output(stream)).await
    }
}

async fn collect_compression_output(
    stream: impl futures::Stream<Item = AgentEvent>,
) -> Result<String, AgentError> {
    let mut stream = std::pin::pin!(stream);
    let mut result = String::new();
    let mut saw_done = false;
    let mut saw_reasoning = false;

    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::TextDelta(delta) => result.push_str(&delta),
            AgentEvent::ThinkingStart => {}
            AgentEvent::ThinkingDelta(delta) => {
                saw_reasoning |= !delta.is_empty();
            }
            AgentEvent::ThinkingEnd { content } => {
                saw_reasoning |= !content.is_empty();
            }
            // Preserve the original error variant and message. Turning this
            // into an "empty summary" hides transport, provider, and parsing
            // failures that callers need in order to diagnose the request.
            AgentEvent::Error(error) => return Err(error),
            AgentEvent::Cancelled => {
                return Err(AgentError::other(
                    "LlmCompressor: compression request was cancelled before completion",
                ));
            }
            AgentEvent::Done => {
                saw_done = true;
                break;
            }
            AgentEvent::ToolCallStart { id, name } => {
                return Err(AgentError::other(format!(
                    "LlmCompressor: model unexpectedly requested tool `{name}` (call id `{id}`); compression runs without tools"
                )));
            }
            AgentEvent::ToolCallArgumentsDelta { id, .. } => {
                return Err(AgentError::other(format!(
                    "LlmCompressor: received tool arguments for unexpected call `{id}`; compression runs without tools"
                )));
            }
            AgentEvent::ToolDelta { id, name, .. } | AgentEvent::ToolResult { id, name, .. } => {
                return Err(AgentError::other(format!(
                    "LlmCompressor: received unexpected tool event for `{name}` (call id `{id}`); compression runs without tools"
                )));
            }
            AgentEvent::NeedToolExecution { tool_calls, .. } => {
                let names = tool_calls
                    .iter()
                    .map(|call| call.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(AgentError::other(format!(
                    "LlmCompressor: model requested unexpected tool execution ({names}); compression runs without tools"
                )));
            }
            AgentEvent::Interrupt { interrupts } => {
                return Err(AgentError::other(format!(
                    "LlmCompressor: compression was interrupted with {} pending interrupt(s)",
                    interrupts.len()
                )));
            }
            AgentEvent::SubSession(_) => {
                return Err(AgentError::other(
                    "LlmCompressor: received an unexpected sub-session event",
                ));
            }
            // Lifecycle, accounting, checkpoint, and extension events do not
            // contain summary text and are valid alongside TextDelta/Done.
            AgentEvent::RunStart { .. }
            | AgentEvent::TurnStart { .. }
            | AgentEvent::Usage { .. }
            | AgentEvent::Custom { .. }
            | AgentEvent::Checkpoint(_) => {}
        }
    }

    if !saw_done {
        return Err(AgentError::other(format!(
            "LlmCompressor: model event stream ended without a Done event (received {} summary character(s))",
            result.chars().count()
        )));
    }
    if result.trim().is_empty() {
        let detail = if saw_reasoning {
            "model completed with reasoning output but no final summary text"
        } else if result.is_empty() {
            "model completed with a Done event but produced no summary text"
        } else {
            "model completed with only whitespace in the summary text"
        };
        return Err(AgentError::other(format!("LlmCompressor: {detail}")));
    }
    Ok(result)
}

pub(crate) fn compression_input_text(messages: &[Message]) -> String {
    messages
        .iter()
        .map(|m| {
            let role = format!("{:?}", m.role);
            let raw = crate::token_usage::content_accounting_text(&m.content);
            let body = truncate_tool_body(&role, &raw, 12_000);
            if body.is_empty() {
                return String::new();
            }
            let calls = m.tool_calls.as_ref().map(|calls| {
                calls
                    .iter()
                    .map(|call| {
                        format!(
                            "{}({}) id={}",
                            call.function.name, call.function.arguments, call.id
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            });
            format!(
                "[{role}] id={}{}\n{body}",
                m.id,
                calls
                    .map(|v| format!(" tool_calls={v}"))
                    .unwrap_or_default()
            )
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn truncate_tool_body(role: &str, text: &str, max_chars: usize) -> String {
    if role != "Tool" || text.chars().count() <= max_chars {
        return text.to_string();
    }
    let half = max_chars / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(half)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head}\n...[tool result elided for summary input only]...\n{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;

    #[test]
    fn compression_prompt_allows_free_form_output() {
        assert!(COMPRESSION_SYSTEM.contains("whatever structure"));
        assert!(!COMPRESSION_SYSTEM.contains("exactly these non-empty headings"));
    }

    #[test]
    fn compression_output_budget_is_dynamic_and_bounded() {
        let compressor = LlmCompressor::new(
            "key".to_string(),
            None,
            "model".to_string(),
            128_000,
            32_000,
            serde_json::Map::new(),
        );
        assert_eq!(compressor.output_budget(100), 32_000);
        assert_eq!(compressor.output_budget(20_000), 32_000);
        assert!(compressor.output_budget(100_000) > 16_384);
        assert!(compressor.output_budget(100_000) < 32_000);
    }

    #[test]
    fn mimo_compression_disables_default_thinking() {
        let mut options = serde_json::Map::new();
        options.insert(
            "thinking".to_string(),
            serde_json::json!({ "type": "enabled" }),
        );
        options.insert("reasoning_effort".to_string(), serde_json::json!("high"));
        options.insert(
            "response_format".to_string(),
            serde_json::json!({ "type": "text" }),
        );
        let compressor = LlmCompressor::new(
            "key".to_string(),
            Some("https://api.xiaomimimo.com/v1".to_string()),
            "mimo-v2.5".to_string(),
            1_000_000,
            32_768,
            options,
        );

        let options = compressor.compression_extra_options();
        assert_eq!(
            options.get("thinking"),
            Some(&serde_json::json!({ "type": "disabled" }))
        );
        assert!(!options.contains_key("reasoning_effort"));
        assert_eq!(
            options.get("response_format"),
            Some(&serde_json::json!({ "type": "text" }))
        );
    }

    #[test]
    fn non_mimo_compression_disables_explicit_thinking() {
        let mut options = serde_json::Map::new();
        options.insert(
            "thinking".to_string(),
            serde_json::json!({ "type": "enabled" }),
        );
        let compressor = LlmCompressor::new(
            "key".to_string(),
            None,
            "deepseek-v4-flash".to_string(),
            1_000_000,
            32_768,
            options.clone(),
        );

        assert_eq!(
            compressor.compression_extra_options().get("thinking"),
            Some(&serde_json::json!({ "type": "disabled" }))
        );
    }

    #[test]
    fn compressor_preflight_rejects_source_that_cannot_fit() {
        let compressor = LlmCompressor::new(
            "key".to_string(),
            None,
            "model".to_string(),
            4_096,
            2_048,
            serde_json::Map::new(),
        );
        assert!(!compressor.input_fits(&[Message::user("x".repeat(40_000))]));
    }

    #[tokio::test]
    async fn compression_output_propagates_the_original_model_error() {
        let error = collect_compression_output(stream::iter(vec![AgentEvent::Error(
            AgentError::model("provider rejected the request"),
        )]))
        .await
        .unwrap_err();

        assert!(matches!(error, AgentError::Model(_)));
        assert_eq!(
            error.to_string(),
            "Model error: provider rejected the request"
        );
    }

    #[tokio::test]
    async fn compression_output_reports_cancellation_explicitly() {
        let error = collect_compression_output(stream::iter(vec![AgentEvent::Cancelled]))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("cancelled before completion"));
        assert!(!error.to_string().contains("empty"));
    }

    #[tokio::test]
    async fn compression_output_rejects_reasoning_without_final_text() {
        let error = collect_compression_output(stream::iter(vec![
            AgentEvent::ThinkingStart,
            AgentEvent::ThinkingDelta("internal reasoning".to_string()),
            AgentEvent::ThinkingEnd {
                content: "internal reasoning".to_string(),
            },
            AgentEvent::Done,
        ]))
        .await
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("reasoning output but no final summary text"));
    }

    #[tokio::test]
    async fn compression_output_rejects_done_without_text() {
        let error = collect_compression_output(stream::iter(vec![
            AgentEvent::Usage {
                prompt_tokens: 42,
                completion_tokens: 0,
            },
            AgentEvent::Done,
        ]))
        .await
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("Done event but produced no summary text"));
    }

    #[tokio::test]
    async fn compression_output_rejects_truncated_stream_with_partial_text() {
        let error = collect_compression_output(stream::iter(vec![AgentEvent::TextDelta(
            "partial summary".to_string(),
        )]))
        .await
        .unwrap_err();

        assert!(error.to_string().contains("ended without a Done event"));
        assert!(error.to_string().contains("15 summary character(s)"));
    }

    #[tokio::test]
    async fn compression_output_accepts_text_followed_by_done() {
        let output = collect_compression_output(stream::iter(vec![
            AgentEvent::TextDelta("compact ".to_string()),
            AgentEvent::TextDelta("summary".to_string()),
            AgentEvent::Done,
        ]))
        .await
        .unwrap();

        assert_eq!(output, "compact summary");
    }

    #[tokio::test]
    #[ignore = "requires MIMO_API_KEY and calls the live Xiaomi MiMo API"]
    async fn live_mimo_compression_returns_visible_summary_text() {
        let api_key = std::env::var("MIMO_API_KEY").expect("MIMO_API_KEY must be set");
        let compressor = LlmCompressor::new(
            api_key,
            Some("https://api.xiaomimimo.com/v1".to_string()),
            "mimo-v2.5".to_string(),
            100_000,
            16_384,
            serde_json::Map::new(),
        );
        let messages = vec![
            Message::user("The deployment target is staging and the release is blocked."),
            Message::assistant(
                "Recorded: deploy to staging only; do not release until verification passes.",
            ),
        ];

        let summary = compressor.compress(&messages).await.unwrap();

        assert!(!summary.trim().is_empty());
        assert!(summary.to_ascii_lowercase().contains("staging"));
    }

    #[tokio::test]
    #[ignore = "requires KIMI_API_KEY, REMI_TEST_IMAGE_PATH and REMI_TEST_IMAGE_MARKER; calls the live Moonshot API"]
    async fn live_image_compression_preserves_visible_marker() {
        use base64::Engine;
        let api_key = std::env::var("KIMI_API_KEY").expect("KIMI_API_KEY must be set");
        let path = std::env::var("REMI_TEST_IMAGE_PATH").expect("test PNG path must be set");
        let expected =
            std::env::var("REMI_TEST_IMAGE_MARKER").expect("visible test marker must be set");
        let profile: crate::ModelProfileConfig =
            serde_yaml::from_str(include_str!("../../../../.remi-cat/models/kimi-k2.6.yaml"))
                .unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let compressor = LlmCompressor::new(
            api_key,
            profile.base_url.clone(),
            profile.model.clone(),
            100_000,
            4_096,
            serde_json::Map::new(),
        )
        .with_provider(profile, data_dir.path().to_path_buf());
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(std::fs::read(path).unwrap());
        let input = vec![Message::user_content(Content::parts(vec![
            ContentPart::text("Record the exact alphanumeric code and the left-to-right block colors visible in this image so a future assistant can recall them without the image."),
            ContentPart::image_url(format!("data:image/png;base64,{encoded}")),
        ]))];
        assert!(compressor.input_fits(&input));
        let summary = compressor.compress(&input).await.unwrap();
        assert!(
            summary.contains(&expected),
            "summary lost visible marker: {summary}"
        );
        let lower = summary.to_ascii_lowercase();
        for color in ["red", "green", "blue"] {
            assert!(
                lower.contains(color),
                "summary lost color {color}: {summary}"
            );
        }
        assert!(!summary.contains(&encoded));
        println!("Live image compression preserved marker and colors: {summary}");
    }

    #[tokio::test]
    #[ignore = "requires KIMI_API_KEY and calls the live Moonshot API"]
    async fn live_kimi_compression_returns_visible_summary_text() {
        let api_key = std::env::var("KIMI_API_KEY").expect("KIMI_API_KEY must be set");
        let compressor = LlmCompressor::new(
            api_key,
            Some("https://api.moonshot.cn/v1".to_string()),
            "kimi-k2.6".to_string(),
            100_000,
            16_384,
            serde_json::Map::new(),
        );
        let messages = vec![
            Message::user("The deployment target is staging and the release is blocked."),
            Message::assistant("Recorded: deploy to staging only until verification passes."),
        ];
        let summary = compressor.compress(&messages).await.unwrap();
        assert!(summary.to_ascii_lowercase().contains("staging"));
    }
}
