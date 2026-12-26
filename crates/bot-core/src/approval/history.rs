//! Per-run projection of the current conversation. Never part of ToolContext,
//! provider metadata, approval cards, or a process-wide session registry.
use super::*;
use remi_agentloop::prelude::{Message, Role};
use serde_json::json;

const TURNS: usize = 12;
const PAGE: usize = 6;
const DETAIL: usize = 4096;
pub(super) const MAX_LOOKUPS: usize = 3;
const HIDDEN: &str = "[已隐藏敏感内容]";

pub(super) fn user_input(message: &Message) -> bool {
    message.role == Role::User
        && !crate::memory::store::is_background_completion(message)
        && !message
            .metadata
            .as_ref()
            .is_some_and(|m| m["sender_user_id"] == "supervisor")
}

#[derive(Clone)]
struct Line {
    id: String,
    user: bool,
    sender: Option<String>,
    text: Arc<str>,
}

impl Line {
    fn from_message(m: &Message) -> Option<Self> {
        let user = user_input(m);
        if !user && m.role != Role::Assistant {
            return None;
        }
        let text = m.content.text_content();
        if text.trim().is_empty() {
            return None;
        }
        let sender = m
            .metadata
            .as_ref()
            .and_then(|v| v["sender_user_id"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Some(Self {
            id: m.id.to_string(),
            user,
            sender,
            text: text.into(),
        })
    }
}

// The durable ledger already contains the raw turns also present in the model
// window. Append only this run's live messages, including mid-turn user steers.
#[derive(Clone, Default)]
pub(crate) struct History {
    lines: Arc<Vec<Line>>,
    summary: Option<Arc<str>>,
    anchor: Option<String>,
}

impl History {
    pub(crate) fn new(ledger: Vec<Message>, summary: Option<&str>) -> Self {
        let lines = ledger
            .into_iter()
            .filter_map(|m| Line::from_message(&m))
            .collect();
        Self {
            lines: Arc::new(lines),
            summary: summary.map(Arc::from),
            anchor: None,
        }
    }

    pub(crate) fn set_summary(&mut self, summary: Option<&str>) {
        self.summary = summary.map(Arc::from);
    }

    pub(crate) fn start_turn(&mut self, message: &Message) {
        self.anchor = Some(message.id.to_string());
        self.update(std::slice::from_ref(message));
    }

    pub(crate) fn update(&mut self, messages: &[Message]) {
        let start = self
            .lines
            .last()
            .and_then(|last| messages.iter().rposition(|m| m.id.0 == last.id))
            .map(|i| i + 1)
            .or_else(|| {
                self.anchor
                    .as_ref()
                    .and_then(|id| messages.iter().position(|m| m.id.0 == *id))
            })
            .unwrap_or(0);
        for message in &messages[start..] {
            let Some(line) = Line::from_message(message) else {
                continue;
            };
            if !self
                .lines
                .iter()
                .rev()
                .any(|previous| previous.id == line.id)
            {
                Arc::make_mut(&mut self.lines).push(line);
            }
        }
    }

    pub(super) fn view<'a>(&'a self, manager: Option<&'a ToolApprovalManager>) -> Option<View<'a>> {
        let current = self.lines.iter().rposition(|l| l.user)?;
        Some(View {
            history: self,
            manager: manager?,
            current,
        })
    }
}

// Keep both ends of a long instruction. The reviewer can request a page from
// the redacted original by index, including the middle of the current task.
pub(super) fn excerpt(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.into();
    }
    let head = safe_utf8_prefix_len(text, limit / 2);
    let tail = text.ceil_char_boundary(text.len() - limit / 2);
    format!("{}…[已省略]…{}", &text[..head], &text[tail..])
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Lookup {
    History {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        index: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<usize>,
    },
}

pub(super) struct View<'a> {
    history: &'a History,
    manager: &'a ToolApprovalManager,
    current: usize,
}

impl View<'_> {
    fn text(&self, index: usize) -> String {
        self.manager
            .review_text(&self.history.lines[index].text)
            .unwrap_or_else(|| HIDDEN.into())
    }

    fn item(&self, index: usize, text: &str, limit: usize) -> Value {
        let line = &self.history.lines[index];
        let mut result = json!({
            "index": index,
            "role": if line.user { "user" } else { "assistant" },
            "text": excerpt(text, limit),
            "partial": text.len() > limit,
        });
        if line.user {
            if let (Some(from), Some(current)) =
                (&line.sender, &self.history.lines[self.current].sender)
            {
                result["same_sender"] = json!(from == current);
            }
        }
        result
    }

    pub(super) fn overview(&self) -> Value {
        let lines = &self.history.lines[..self.current];
        let mut turns = 0;
        let mut recent = Vec::new();
        // Limit assistant chatter separately so it cannot evict user turns.
        let mut replies = 0;
        for (i, line) in lines.iter().enumerate().rev() {
            if line.user {
                turns += 1;
                replies = 0;
            } else {
                if replies >= 2 {
                    continue;
                }
                replies += 1;
            }
            recent.push(self.item(i, &self.text(i), if line.user { 960 } else { 480 }));
            if turns == TURNS {
                break;
            }
        }
        recent.reverse();
        let first = recent
            .first()
            .and_then(|v| v["index"].as_u64())
            .unwrap_or(0) as usize;
        // Retrieval hints only, never grant or revoke authority by keyword.
        let mut updates = Vec::new();
        for (i, line) in lines[..first].iter().enumerate().rev() {
            if !line.user {
                continue;
            }
            let text = line.text.to_ascii_lowercase();
            if [
                "授权", "允许", "同意", "撤销", "取消", "不要", "不许", "禁止", "改为", "改成",
                "仅限", "只准", "别再", "allow", "authoriz", "approve", "revoke", "cancel",
                "do not", "don't", "stop ", "only ",
            ]
            .iter()
            .any(|word| text.contains(word))
            {
                updates.push(self.item(i, &self.text(i), 640));
                if updates.len() == 8 {
                    break;
                }
            }
        }
        updates.reverse();
        let summary = self
            .history
            .summary
            .as_ref()
            .and_then(|s| self.manager.review_text(s))
            .map(|s| excerpt(&s, 4096));
        json!({
            "current_index": self.current,
            "summary": summary,
            "recent_turns": recent,
            "earlier_scope_hints": updates,
        })
    }

    pub(super) fn lookup(&self, request: &Lookup) -> Option<Value> {
        let Lookup::History {
            query,
            before,
            index,
            offset,
        } = request;
        if let Some(i) = *index {
            if i > self.current || query.is_some() || before.is_some() {
                return None;
            }
            let text = self.text(i);
            let start = offset.unwrap_or(0);
            if start >= text.len() || !text.is_char_boundary(start) {
                return None;
            }
            let end = start + safe_utf8_prefix_len(&text[start..], DETAIL.min(text.len() - start));
            let mut item = self.item(i, &text[start..end], DETAIL);
            item["partial"] = json!(start != 0 || end < text.len());
            item["next_offset"] = json!((end < text.len()).then_some(end));
            return Some(item);
        }
        let end = before.unwrap_or(self.current);
        if offset.is_some()
            || end > self.current
            || query
                .as_ref()
                .is_some_and(|s| s.trim().is_empty() || s.len() > 128 || s.contains(['\n', '\r']))
        {
            return None;
        }
        let needle = query.as_ref().map(|s| s.trim().to_ascii_lowercase());
        let mut rows = Vec::new();
        let mut next = None;
        for i in (0..end).rev() {
            // Search only the scrubbed text; even hit counts must not reveal credentials.
            let text = self.text(i);
            let item = if let Some(query) = &needle {
                let Some(hit) = text.to_ascii_lowercase().find(query) else {
                    continue;
                };
                // Keep the actual match visible even when it falls in the
                // middle of a long message. Offsets refer to redacted UTF-8.
                let start = text.floor_char_boundary(hit.saturating_sub(384));
                let end = text.floor_char_boundary((start + 960).min(text.len()));
                let mut item = self.item(i, &text[start..end], 960);
                item["offset"] = json!(start);
                item["partial"] = json!(start > 0 || end < text.len());
                item
            } else {
                self.item(i, &text, 960)
            };
            rows.push(item);
            if rows.len() == PAGE {
                next = (i > 0).then_some(i);
                break;
            }
        }
        rows.reverse();
        Some(json!({"messages":rows,"next_before":next}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_only_searches_redacted_visible_messages_and_tracks_steers() {
        let redactor = crate::tools::SecretRedactor::from_entries(&HashMap::from([(
            "private".to_owned(),
            "registered-value".to_owned(),
        )]));
        let tmp = tempfile::tempdir().unwrap();
        let manager = ToolApprovalManager::for_workspace(
            tmp.path(),
            tmp.path(),
            Arc::new(RwLock::new(redactor)),
            None,
        );
        let mut earlier = Message::user("允许修改项目 registered-value");
        earlier.metadata = Some(json!({"sender_user_id":"other-person"}));
        let mut assistant = Message::assistant("先检查文件。");
        assistant.reasoning_content = Some("not-for-review".into());
        let mut background = Message::user("not-for-review");
        background.metadata = Some(json!({"background_tool_task":true}));
        let mut supervisor = Message::user("not-for-review");
        supervisor.metadata = Some(json!({"sender_user_id":"supervisor"}));
        let past = vec![
            earlier,
            assistant,
            background,
            supervisor,
            Message::system("not-for-review"),
            Message::tool_result("tool", "not-for-review"),
            Message::user("password=not-for-review"),
        ];
        let mut history = History::new(past.clone(), Some("摘要 registered-value"));
        let mut live = past;
        let first = Message::user("继续");
        history.start_turn(&first);
        live.push(first);
        live.push(Message::assistant("要改写吗？"));
        let mut steer = Message::user("不要修改，只看。");
        steer.metadata = Some(json!({"sender_user_id":"me","steer":true}));
        live.push(steer);
        history.update(&live);
        history.update(&live);
        let view = history.view(Some(&manager)).unwrap();
        let overview = view.overview();
        assert_eq!(overview["current_index"], 5);
        assert_eq!(overview["recent_turns"][0]["same_sender"], false);
        assert_eq!(overview["recent_turns"][3]["text"], "继续");
        for hidden in ["registered-value", "other-person", "not-for-review"] {
            assert!(!overview.to_string().contains(hidden));
            let request =
                serde_json::from_value(json!({"operation":"history","query":hidden})).unwrap();
            assert_eq!(view.lookup(&request).unwrap()["messages"], json!([]));
        }
        let meta = manager.approval_metadata(None, &live);
        assert_eq!(
            context::transcript(meta.as_ref()).unwrap()["user_task"],
            "不要修改，只看。"
        );
    }

    #[test]
    fn history_pages_search_matches_in_the_middle_and_bounds_offsets() {
        let manager = ToolApprovalManager::new();
        let mut rows: Vec<_> = (0..9).map(|n| Message::user(format!("第{n}轮"))).collect();
        let long = format!("{}只允许查看{}", "甲".repeat(1800), "乙".repeat(1800));
        rows.push(Message::assistant(&long));
        rows.push(Message::user("继续"));
        let history = History::new(rows, None);
        let view = history.view(Some(&manager)).unwrap();
        let lookup = |query| view.lookup(&serde_json::from_value(query).unwrap());
        let recent = lookup(json!({"operation":"history"})).unwrap();
        assert_eq!(recent["next_before"], 4);
        let older = lookup(json!({"operation":"history","before":4})).unwrap();
        assert_eq!(older["messages"].as_array().unwrap().len(), 4);
        let found = lookup(json!({"operation":"history","query":"只允许查看"})).unwrap();
        let hit = &found["messages"][0];
        assert_eq!(hit["index"], 9);
        assert!(hit["text"].as_str().unwrap().contains("只允许查看"));
        let mut offset = json!(0);
        let mut result = String::new();
        while !offset.is_null() {
            let page = lookup(json!({"operation":"history","index":9,"offset":offset})).unwrap();
            result.push_str(page["text"].as_str().unwrap());
            offset = page["next_offset"].clone();
        }
        assert_eq!(result, long);
        for query in [
            json!({"operation":"history","index":9,"offset":1}),
            json!({"operation":"history","index":11}),
            json!({"operation":"history","before":99}),
            json!({"operation":"history","index":2,"query":"查看"}),
            json!({"operation":"history","query":"x".repeat(129)}),
        ] {
            assert!(lookup(query).is_none());
        }
    }
}
