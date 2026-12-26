//! Streaming output for hosts that persist final messages in their own outbox.
use super::{CatEvent, FeishuForwarderState, FeishuGateway, FeishuProgress, FeishuReplyStream};
use crate::ChatCompletion;

pub struct FeishuRun {
    state: FeishuForwarderState,
    replies: FeishuReplyStream,
}

impl FeishuRun {
    pub async fn start(
        gateway: FeishuGateway,
        chat: String,
        anchor: String,
        in_thread: bool,
    ) -> Self {
        let mut replies = FeishuReplyStream::new(gateway, chat, anchor.clone());
        replies.in_thread = in_thread;
        replies.start().await;
        Self {
            state: FeishuForwarderState::new(anchor),
            replies,
        }
    }

    /// Active (kind, request ID, Feishu card message ID) for callback routing.
    pub fn controls(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.replies.controls()
    }

    pub async fn steer(&mut self, anchor: &str, next_turn: bool) {
        FeishuProgress {
            state: &mut self.state,
            replies: &mut Some(&mut self.replies),
        }
        .steer(anchor, next_turn)
        .await;
    }

    pub async fn forward(&mut self, event: CatEvent) {
        // A host owns error reporting and final delivery. Never mirror internal
        // error strings or issue an independent final message here.
        if matches!(event, CatEvent::Error(_)) {
            return;
        }
        FeishuProgress {
            state: &mut self.state,
            replies: &mut Some(&mut self.replies),
        }
        .forward_cat_event(event, serde_json::Value::Null)
        .await;
        // The host persists its own transcript.
        self.state.output.clear();
    }

    pub async fn response_queued(&mut self) {
        self.replies.external_response().await;
    }

    pub async fn finish(mut self, completion: Option<ChatCompletion>) {
        self.replies.expire_controls().await;
        if !matches!(completion, Some(ChatCompletion::Completed)) {
            FeishuProgress {
                state: &mut self.state,
                replies: &mut Some(&mut self.replies),
            }
            .finish_streaming_tools(if completion.is_some() {
                "cancelled"
            } else {
                "error"
            })
            .await;
        }
        match completion {
            Some(ChatCompletion::Completed) => self.replies.finish_run("done").await,
            Some(ChatCompletion::Cancelled | ChatCompletion::Interrupted { .. }) => {
                self.replies.interrupt_run("cancelled").await;
            }
            None => {
                self.replies
                    .fail_run("AGENT_ERROR", "运行失败，请在桌面端查看详情")
                    .await
            }
        }
    }
}
