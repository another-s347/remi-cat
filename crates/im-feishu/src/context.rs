use super::{
    extract_card_resources, extract_doc_links_from_text, extract_from_post, extract_text_from_card,
    merge_documents, unique_documents, FeishuDocument, FeishuFile, FeishuGateway, FeishuMention,
    FeishuMessage, FileContent, ImageContent, TextContent,
};
use anyhow::Result;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

#[cfg(test)]
mod tests;

const UNAVAILABLE: &str = "[合并转发记录暂时无法读取，请检查消息读取权限或重新转发]";
const MAX_RECORDS: usize = 100;
const MAX_BYTES: usize = 24 * 1024;

fn incoming_mention_text(text: &str, mentions: &[FeishuMention]) -> String {
    let mut replacements = Vec::new();
    for mention in mentions {
        let Some(name) = mention
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        if mention.key.is_empty() {
            continue;
        }
        for (start, _) in text.match_indices(&mention.key) {
            let end = start + mention.key.len();
            if text[end..]
                .chars()
                .next()
                .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
            {
                continue;
            }
            replacements.push((start, end, format!("@{name}")));
        }
    }
    replacements.sort_by_key(|(start, _, _)| *start);
    replacements.dedup_by_key(|(start, _, _)| *start);
    let mut rendered = text.to_string();
    for (start, end, replacement) in replacements.into_iter().rev() {
        rendered.replace_range(start..end, &replacement);
    }
    rendered
}

fn quoted_reply_text(quoted: &str, reply: &str) -> String {
    let quoted = quoted.trim();
    let reply = reply.trim();
    match (quoted.is_empty(), reply.is_empty()) {
        (true, _) => reply.to_string(),
        (false, true) => format!("[Quoted message]\n{quoted}"),
        (false, false) => format!("[Quoted message]\n{quoted}\n\n[Reply]\n{reply}"),
    }
}

/// Resources are addressed by (owning message ID, resource), including in nested forwards.
#[derive(Default, Debug)]
pub struct MessageContext {
    pub text: String,
    pub images: Vec<(String, String)>,
    pub files: Vec<(String, FeishuFile)>,
    pub documents: Vec<FeishuDocument>,
}

type Body = (String, Vec<String>, Vec<FeishuFile>, Vec<FeishuDocument>);

/// Events and individual records returned by the message API use the same body format.
pub(super) fn decode_body(kind: &str, content: &str, quoted: bool) -> Option<Body> {
    Some(match kind {
        "merge_forward" => Body::default(), // The event body is only a localized placeholder.
        "text" => {
            let text: TextContent = serde_json::from_str(content).ok()?;
            (text.text.trim().to_owned(), vec![], vec![], vec![])
        }
        "image" => {
            let image: ImageContent = serde_json::from_str(content).ok()?;
            (String::new(), vec![image.image_key], vec![], vec![])
        }
        "file" | "folder" | "audio" | "media" => {
            let file: FileContent = serde_json::from_str(content).ok()?;
            let file = FeishuFile {
                file_key: file.file_key,
                file_name: file.file_name,
                mime_type: file.mime_type,
                size_bytes: file.file_size,
                file_type: kind.to_string(),
            };
            (String::new(), vec![], vec![file], vec![])
        }
        "post" => extract_from_post(content, quoted),
        "interactive" => {
            let (images, files) = extract_card_resources(content);
            (extract_text_from_card(content), images, files, vec![])
        }
        _ => return None,
    })
}

pub(super) fn valid_id(id: &str) -> bool {
    id.starts_with("om_")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub(super) fn root_item<'a>(id: &str, items: &'a [Value]) -> Option<&'a Value> {
    items
        .iter()
        .find(|item| item["message_id"] == id)
        .filter(|item| item["deleted"] != true)
}

pub(super) fn body_content(item: &Value) -> Option<&str> {
    item["body"]["content_v2"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| item["body"]["content"].as_str())
}

impl MessageContext {
    fn owned_by(owner: &str, (text, images, files, documents): Body) -> Self {
        Self {
            text,
            images: images
                .into_iter()
                .map(|key| (owner.to_owned(), key))
                .collect(),
            files: files
                .into_iter()
                .map(|file| (owner.to_owned(), file))
                .collect(),
            documents,
        }
    }

    fn append_resources(&mut self, other: Self) {
        self.images.extend(other.images);
        self.files.extend(other.files);
        self.documents.extend(other.documents);
    }

    fn from_item(id: &str, item: &Value) -> Option<Self> {
        let mut body = decode_body(item["msg_type"].as_str()?, body_content(item)?, true)?;
        let mentions: Vec<_> = item["mentions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                Some(FeishuMention {
                    key: m["key"].as_str()?.into(),
                    name: Some(m["name"].as_str()?.into()),
                    ..Default::default()
                })
            })
            .collect();
        body.0 = incoming_mention_text(&body.0, &mentions);
        body.3 = merge_documents(body.3, extract_doc_links_from_text(&body.0));
        Some(Self::owned_by(id, body))
    }

    fn from_items(id: &str, items: &[Value]) -> Option<Self> {
        let root = root_item(id, items)?;
        if root["msg_type"] != "merge_forward" {
            return Self::from_item(id, root);
        }

        // One GET includes the entire tree. Index first so a child can precede its parent.
        let mut children = HashMap::<&str, Vec<&Value>>::new();
        for item in items {
            if item["message_id"] == id {
                continue;
            }
            let parent = item["upper_message_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            children.entry(parent).or_default().push(item);
        }
        let mut context = Self::default();
        let mut stack = Vec::new();
        let mut seen = HashSet::from([id]);
        let mut truncated = false;
        stack.extend(
            children
                .remove(id)?
                .into_iter()
                .rev()
                .map(|item| (item, 0usize)),
        );
        while let Some((item, depth)) = stack.pop() {
            let Some(child) = item["message_id"].as_str().filter(|s| valid_id(s)) else {
                continue;
            };
            if !seen.insert(child) {
                continue;
            }
            if seen.len() > MAX_RECORDS + 1 || context.text.len() >= MAX_BYTES {
                truncated = true;
                break;
            }
            let sender = &item["sender"];
            let label = ["name", "id", "sender_type"]
                .iter()
                .find_map(|key| sender[*key].as_str().filter(|s| !s.trim().is_empty()))
                .unwrap_or("未知发送者");
            let mut row = String::new();
            if item["deleted"] == true {
                row.push_str("[消息已撤回或删除]");
            } else if item["msg_type"] == "merge_forward" {
                if let Some(nested) = children.remove(child) {
                    row.push_str("[合并转发]");
                    stack.extend(nested.into_iter().rev().map(|item| (item, depth + 1)));
                } else {
                    row.push_str(UNAVAILABLE);
                }
            } else if let Some(mut part) = Self::from_item(child, item) {
                row = std::mem::take(&mut part.text);
                for _ in &part.images {
                    row.push_str(" [图片]");
                }
                for (_, file) in &part.files {
                    row.push_str(&format!(" [附件 {} {}]", file.file_type, file.file_name));
                }
                context.append_resources(part);
            }
            if row.trim().is_empty() {
                row.push_str("[此消息暂无法展示]");
            }
            let indent = "  ".repeat(depth.min(8));
            for line in format!("{label}：{}", row.trim()).lines() {
                context.text.push_str(&format!("\n> {indent}{line}"));
                if context.text.len() > MAX_BYTES {
                    let mut end = MAX_BYTES;
                    while !context.text.is_char_boundary(end) {
                        end -= 1;
                    }
                    context.text.truncate(end);
                    truncated = true;
                    break;
                }
            }
            if truncated {
                break;
            }
        }
        if context.text.is_empty() {
            return None;
        }
        if truncated {
            context.text.push_str("\n> [转发记录过长，已截断]");
        }
        context.text.insert_str(0, "[合并转发聊天记录，仅作引用]");
        context.documents = unique_documents(context.documents);
        Some(context)
    }
}

impl FeishuGateway {
    pub async fn fetch_parent_content(&self, id: &str) -> Result<Option<MessageContext>> {
        let items = tokio::time::timeout(Duration::from_secs(5), self.client.get_message_items(id))
            .await??;
        Ok(MessageContext::from_items(id, &items))
    }

    pub async fn fetch_message_text(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .fetch_parent_content(id)
            .await?
            .map(|ctx| ctx.text)
            .filter(|s| !s.is_empty()))
    }
}

async fn lookup(gateway: Option<&FeishuGateway>, id: &str) -> Option<MessageContext> {
    match gateway?.fetch_parent_content(id).await {
        Ok(content) => content,
        Err(error) => {
            tracing::warn!(message_id = id, "failed to load Feishu message: {error}");
            None
        }
    }
}

impl FeishuMessage {
    /// Resolve only after routing and deduplication. Quoted senders, mentions and
    /// card actions never participate in routing, commands or approval checks.
    pub async fn resolve_input(&self, gateway: Option<&FeishuGateway>) -> MessageContext {
        self.resolve_with(|id| lookup(gateway, id)).await
    }

    async fn resolve_with<'a, F>(&'a self, load: impl Fn(&'a str) -> F) -> MessageContext
    where
        F: std::future::Future<Output = Option<MessageContext>>,
    {
        let mut current = if self.is_merge_forward {
            load(&self.message_id)
                .await
                .unwrap_or_else(|| MessageContext {
                    text: UNAVAILABLE.into(),
                    ..Default::default()
                })
        } else {
            MessageContext::owned_by(
                &self.message_id,
                (
                    incoming_mention_text(&self.text, &self.mentions),
                    self.images.clone(),
                    self.files.clone(),
                    self.documents.clone(),
                ),
            )
        };
        let Some(id) = self.parent_id.as_deref().filter(|s| !s.is_empty()) else {
            return current;
        };
        if self.text.trim_start().starts_with('/')
            || (self.is_merge_forward && id == self.message_id)
        {
            return current;
        }
        let quoted = load(id).await.unwrap_or_else(|| MessageContext {
            text: "[引用消息暂时无法读取，可能已撤回或缺少消息读取权限]".into(),
            ..Default::default()
        });
        current.text = quoted_reply_text(&quoted.text, &current.text);
        // Keep the user's new attachments first when download budgets are tight.
        current.append_resources(quoted);
        current.documents = unique_documents(current.documents);
        current
    }
}
