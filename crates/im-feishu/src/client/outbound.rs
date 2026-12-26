//! Final output shared by the desktop outbox, proactive sends and live replies.
use super::{card_content, decode_message_response, ensure_ok};
use crate::FeishuGateway;
use anyhow::{ensure, Context, Result};
use pulldown_cmark::{Event, Options, Parser};
use serde_json::{json, Value};

#[derive(Clone, Copy)]
pub enum MessageTarget<'a> {
    Chat(&'a str),
    Reply(&'a str),
    Thread(&'a str),
}

impl MessageTarget<'_> {
    fn request(self, kind: &str, content: String, uuid: &str) -> (String, Value) {
        let mut body = json!({"msg_type": kind, "content": content, "uuid": uuid});
        let path = match self {
            Self::Chat(id) => {
                body["receive_id"] = json!(id);
                "messages?receive_id_type=chat_id".to_owned()
            }
            Self::Reply(id) | Self::Thread(id) => {
                body["reply_in_thread"] = json!(matches!(self, Self::Thread(_)));
                format!("messages/{id}/reply")
            }
        };
        (path, body)
    }

    fn rich_request(self, text: &str, uuid: &str) -> (String, Value) {
        // Preserve validated charts and paginated data tables as components.
        if !remi_output_protocol::structured_spans(text).is_empty() {
            return self.request("interactive", card_content(text), uuid);
        }
        let content = json!({"zh_cn":{"content":[[{
            "tag":"md", "text":card_mentions_for_text(text)
        }]]}});
        self.request("post", content.to_string(), uuid)
    }
}

impl FeishuGateway {
    pub async fn deliver_markdown(
        &self,
        target: MessageTarget<'_>,
        text: &str,
        uuid: &str,
    ) -> Result<String> {
        deliver_with(target, text, uuid, |path, body| async move {
            self.client
                .retry_cot_request("deliver_markdown", || async {
                    let response = self
                        .client
                        .http
                        .post(format!("{}/im/v1/{path}", self.client.message_api()))
                        .bearer_auth(self.client.token().await)
                        .json(&body)
                        .send()
                        .await
                        .context("deliver Feishu message")?;
                    let response = decode_message_response(response).await?;
                    // Only explicit content rejections permit a different payload.
                    if body["msg_type"] != "text"
                        && matches!(response.code, 230001 | 230025 | 230099)
                    {
                        return Ok(None);
                    }
                    ensure_ok(response.code, &response.msg, "deliver_markdown")?;
                    let id = response
                        .data
                        .map(|data| data.message_id)
                        .filter(|id| !id.is_empty())
                        .context("missing Feishu message_id")?;
                    Ok(Some(id))
                })
                .await
        })
        .await
    }
}

async fn deliver_with<F, Fut>(
    target: MessageTarget<'_>,
    text: &str,
    uuid: &str,
    mut send: F,
) -> Result<String>
where
    F: FnMut(String, Value) -> Fut,
    Fut: std::future::Future<Output = Result<Option<String>>>,
{
    ensure!(!text.trim().is_empty(), "empty Feishu message");
    let (path, body) = target.rich_request(text, uuid);
    // The limit applies to the entire request including the escaped JSON string.
    if serde_json::to_vec(&body)?.len() <= 29_000 {
        if let Some(id) = send(path, body).await? {
            return Ok(id);
        }
    }
    let plain = plain_fallback(text)?;
    let mut remaining = plain.as_str();
    let mut index = 0;
    let mut last = None;
    while !remaining.is_empty() {
        let end = text_chunk_end(remaining, 8000);
        let content = json!({"text": &remaining[..end]}).to_string();
        let (path, body) = target.request("text", content, &format!("{uuid}-t{index}"));
        last = Some(
            send(path, body)
                .await?
                .context("Feishu rejected fallback text")?,
        );
        remaining = &remaining[end..];
        index += 1;
    }
    last.context("empty Feishu fallback")
}

fn plain_fallback(text: &str) -> Result<String> {
    let rendered = remi_output_protocol::render_structured_fallbacks(text);
    let card: Value = serde_json::from_str(&card_content(&rendered))?;
    let mut plain = String::new();
    for element in card["body"]["elements"]
        .as_array()
        .context("missing rendered elements")?
    {
        if element["tag"] == "img" {
            plain.push_str(&format!(
                "\n[图片：{}]\n",
                element["alt"]["content"].as_str().unwrap_or("图片")
            ));
        } else if let Some(value) = element["content"].as_str() {
            plain.push_str(value);
        }
    }
    Ok(card_mentions_for_text(&plain))
}

/// Text messages use user_id, unlike the id attribute in card Markdown.
/// Convert only complete native tags outside Markdown code.
pub fn card_mentions_for_text(text: &str) -> String {
    let mut edits = Vec::new();
    for (event, range) in Parser::new_ext(text, Options::all()).into_offset_iter() {
        if !matches!(event, Event::InlineHtml(_) | Event::Html(_)) {
            continue;
        }
        for (offset, _) in text[range.clone()].match_indices("<at id=") {
            let start = range.start + offset;
            let rest = &text[start + "<at id=".len()..];
            let Some((id, _)) = rest.split_once("></at>") else {
                continue;
            };
            let id = id.trim_matches(['\'', '"']);
            if id.is_empty()
                || !id
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
            {
                continue;
            }
            let opening_end = start + text[start..].find('>').unwrap() + 1;
            edits.push((start, opening_end, format!("<at user_id=\"{id}\">")));
        }
    }
    let mut rendered = text.to_string();
    for (start, end, value) in edits.into_iter().rev() {
        rendered.replace_range(start..end, &value);
    }
    rendered
}

fn text_chunk_end(text: &str, max_bytes: usize) -> usize {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    for (start, _) in text.match_indices("<at user_id=\"") {
        if start >= end {
            break;
        }
        if let Some(close) = text[start..].find("</at>") {
            // Valid provider IDs produce short tags. Never split one across
            // two messages; keep malformed oversized input making progress.
            if start > 0 && start + close + "</at>".len() > end {
                return start;
            }
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_fallback_preserves_native_tags_and_chunk_boundaries() {
        assert_eq!(
            card_mentions_for_text("<at id=ou_alice></at> `<at id=ou_code></at>`"),
            "<at user_id=\"ou_alice\"></at> `<at id=ou_code></at>`"
        );
        let prefix = "x".repeat(7_990);
        let tag = "<at user_id=\"ou_alice\"></at>";
        let input = format!("{prefix}{tag} end");
        assert_eq!(text_chunk_end(&input, 8_000), prefix.len());
        assert_eq!(text_chunk_end(&input[prefix.len()..], 8_000), tag.len() + 4);
    }

    #[test]
    fn native_posts_keep_markdown_images_mentions_and_destinations() {
        let source = "说明\n**结果** ![plot](img_v3_test) <at id=ou_user></at>";
        let (path, body) = MessageTarget::Chat("oc_chat").rich_request(source, "delivery");
        assert_eq!(path, "messages?receive_id_type=chat_id");
        assert_eq!(body["receive_id"], "oc_chat");
        assert_eq!(body["uuid"], "delivery");
        assert_eq!(body["msg_type"], "post");
        let post: Value = serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
        assert_eq!(post["zh_cn"]["content"][0][0]["tag"], "md");
        assert_eq!(
            post["zh_cn"]["content"][0][0]["text"],
            "说明\n**结果** ![plot](img_v3_test) <at user_id=\"ou_user\"></at>"
        );
        for (target, thread) in [
            (MessageTarget::Thread("om_x"), true),
            (MessageTarget::Reply("om_x"), false),
        ] {
            let (path, body) = target.rich_request(source, "delivery");
            assert_eq!(path, "messages/om_x/reply");
            assert_eq!(body["reply_in_thread"], thread);
            assert!(body.get("receive_id").is_none());
        }
    }

    #[tokio::test]
    async fn rejected_components_fall_back_to_bounded_utf8_text_in_the_same_topic() {
        let mut sent = Vec::new();
        let content = format!("{}\n![plot](img_v3_test)\n\n```remi-chart\n{{\"kind\":\"bar\",\"points\":[{{\"label\":\"observed\",\"value\":17}}]}}\n```", "数据".repeat(3000));
        deliver_with(
            MessageTarget::Thread("om_anchor"),
            &content,
            "run-fixed",
            |path, body| {
                assert_eq!(path, "messages/om_anchor/reply");
                assert_eq!(body["reply_in_thread"], true);
                if body["msg_type"] == "interactive" {
                    assert_eq!(body["uuid"], "run-fixed");
                    return std::future::ready(Ok(None));
                }
                assert_eq!(body["msg_type"], "text");
                assert_eq!(body["uuid"], format!("run-fixed-t{}", sent.len()));
                let text: Value = serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
                let text = text["text"].as_str().unwrap();
                assert!(text.len() <= 8000);
                sent.push(text.to_owned());
                std::future::ready(Ok(Some("om_text".into())))
            },
        )
        .await
        .unwrap();
        assert!(sent.len() > 1);
        let combined = sent.concat();
        assert!(combined.contains(&"数据".repeat(3000)));
        assert!(combined.contains("[图片：plot]"));
        assert!(combined.contains("observed |  | 17"));
        assert!(!combined.contains("remi-chart"));
    }

    #[tokio::test]
    async fn no_fallback_on_uncertain_sends_and_errors_propagate() {
        for rejected in [false, true] {
            let mut attempts = 0;
            let result = deliver_with(MessageTarget::Chat("oc_chat"), "final", "id", |_, body| {
                attempts += 1;
                if rejected && body["msg_type"] == "post" {
                    return std::future::ready(Ok(None));
                }
                std::future::ready(Err(anyhow::anyhow!("failed")))
            })
            .await;
            assert!(result.is_err());
            assert_eq!(attempts, if rejected { 2 } else { 1 });
        }
    }
    #[tokio::test]
    async fn escape_expansion_counts_towards_body_limit() {
        let text = "\"".repeat(10000);
        let mut sent = String::new();
        deliver_with(MessageTarget::Chat("oc_chat"), &text, "key", |_, body| {
            assert_eq!(body["msg_type"], "text");
            let parsed: Value = serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
            sent.push_str(parsed["text"].as_str().unwrap());
            std::future::ready(Ok(Some("om_result".into())))
        })
        .await
        .unwrap();
        assert_eq!(sent, text);
    }
}
