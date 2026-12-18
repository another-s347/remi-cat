use futures::Stream;
use remi_core::agent::Agent;
use remi_core::error::AgentError;
use remi_core::types::{
    ChatCtx, ChatResponseChunk, Content, ContentPart, Message, ModelRequest, Role,
};
use remi_transport::HttpTransport;
use std::future::Future;

use crate::openai::OpenAIClient;

/// MiMo's OpenAI-compatible API client.
///
/// MiMo accepts rich content in user messages, but tool-result messages must
/// contain plain text. This adapter preserves agentloop's canonical rich tool
/// results and lowers them to a MiMo-compatible message sequence immediately
/// before delegating transport, streaming, and retry behavior to
/// [`OpenAIClient`].
#[derive(Clone)]
pub struct MiMoClient<T: HttpTransport> {
    inner: OpenAIClient<T>,
}

#[cfg(feature = "http-client")]
impl MiMoClient<remi_transport::ReqwestTransport> {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_transport(remi_transport::ReqwestTransport::new(), api_key)
    }
}

impl<T: HttpTransport> MiMoClient<T> {
    pub fn with_transport(transport: T, api_key: impl Into<String>) -> Self {
        Self {
            inner: OpenAIClient::with_transport(transport, api_key),
        }
    }

    pub fn with_usage_observer(mut self, observer: crate::openai::UsageObserver) -> Self {
        self.inner = self.inner.with_usage_observer("mimo".into(), observer);
        self
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.inner = self.inner.with_base_url(url);
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.inner = self.inner.with_model(model);
        self
    }
}

impl<T: HttpTransport> Agent for MiMoClient<T> {
    type Request = ModelRequest;
    type Response = ChatResponseChunk;
    type Error = AgentError;

    fn chat(
        &self,
        ctx: ChatCtx,
        mut req: ModelRequest,
    ) -> impl Future<Output = Result<impl Stream<Item = ChatResponseChunk>, AgentError>> {
        req.messages = normalize_messages(req.messages);
        self.inner.chat(ctx, req)
    }
}

fn normalize_messages(messages: Vec<Message>) -> Vec<Message> {
    let mut normalized = Vec::with_capacity(messages.len());
    let mut pending_rich_parts = Vec::new();

    for mut message in messages {
        if message.role != Role::Tool {
            flush_rich_parts(&mut normalized, &mut pending_rich_parts);
        }

        let Content::Parts(parts) = &message.content else {
            normalized.push(message);
            continue;
        };
        if message.role != Role::Tool
            || !parts
                .iter()
                .any(|part| !matches!(part, ContentPart::Text { .. }))
        {
            normalized.push(message);
            continue;
        }

        let tool_call_id = message.tool_call_id.as_deref().unwrap_or("unknown");
        pending_rich_parts.push(ContentPart::text(format!(
            "Rich content returned by tool call `{tool_call_id}`:"
        )));
        pending_rich_parts.extend(
            parts
                .iter()
                .filter(|part| !matches!(part, ContentPart::Text { .. }))
                .cloned(),
        );

        let text = message.content.text_content();
        message.content = Content::text(if text.is_empty() {
            "[multimodal tool result]".to_string()
        } else {
            text
        });
        normalized.push(message);
    }

    flush_rich_parts(&mut normalized, &mut pending_rich_parts);
    normalized
}

fn flush_rich_parts(messages: &mut Vec<Message>, pending: &mut Vec<ContentPart>) {
    if pending.is_empty() {
        return;
    }
    messages.push(Message::user_multimodal(std::mem::take(pending)));
}

#[cfg(test)]
mod tests {
    use super::normalize_messages;
    use remi_core::types::{Content, ContentPart, FunctionCall, Message, Role, ToolCallMessage};

    #[test]
    fn rich_tool_results_follow_the_complete_tool_batch_as_user_content() {
        let messages = vec![
            Message::user("inspect both images"),
            Message::assistant_with_tool_calls(
                "",
                vec![
                    ToolCallMessage {
                        id: "call_1".to_string(),
                        call_type: "function".to_string(),
                        function: FunctionCall {
                            name: "read_image".to_string(),
                            arguments: "{}".to_string(),
                        },
                    },
                    ToolCallMessage {
                        id: "call_2".to_string(),
                        call_type: "function".to_string(),
                        function: FunctionCall {
                            name: "read_image".to_string(),
                            arguments: "{}".to_string(),
                        },
                    },
                ],
                None,
            ),
            Message::tool_result_content(
                "call_1",
                Content::parts(vec![
                    ContentPart::text("first image"),
                    ContentPart::image_base64("image/png", "YWJj"),
                ]),
            ),
            Message::tool_result_content(
                "call_2",
                Content::parts(vec![
                    ContentPart::text("second image"),
                    ContentPart::image_url("https://example.test/second.png"),
                ]),
            ),
        ];

        let normalized = normalize_messages(messages);

        assert_eq!(normalized.len(), 5);
        assert_eq!(normalized[2].role, Role::Tool);
        assert_eq!(normalized[2].content.text_content(), "first image");
        assert_eq!(normalized[3].role, Role::Tool);
        assert_eq!(normalized[3].content.text_content(), "second image");
        assert_eq!(normalized[4].role, Role::User);
        assert!(matches!(
            &normalized[4].content,
            Content::Parts(parts)
                if parts.len() == 4
                    && matches!(parts[0], ContentPart::Text { .. })
                    && matches!(parts[1], ContentPart::ImageBase64 { .. })
                    && matches!(parts[2], ContentPart::Text { .. })
                    && matches!(parts[3], ContentPart::ImageUrl { .. })
        ));
    }

    #[test]
    fn plain_text_tool_results_are_unchanged() {
        let messages = vec![Message::tool_result("call_1", "plain text")];
        let normalized = normalize_messages(messages.clone());

        assert_eq!(normalized.len(), 1);
        assert_eq!(
            normalized[0].content.text_content(),
            messages[0].content.text_content()
        );
    }
}
