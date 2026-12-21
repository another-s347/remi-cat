//! An explicit retry discards the old execution transcript from model input
//! only. The original records remain in session history and local traces.
use super::{Message, Role};
use crate::memory::{build_injected_history, MemoryContext};

fn reset(text: &str) -> bool {
    let text = text.trim_start();
    [
        "/retry",
        "忘掉刚刚的操作",
        "忘掉刚才的操作",
        "忽略刚才的操作",
        "忽略之前的操作",
        "忘掉之前的操作",
    ]
    .iter()
    .any(|prefix| {
        text.strip_prefix(prefix).is_some_and(|rest| {
            rest.is_empty() || rest.starts_with([' ', '\n', '，', '。', ',', '.', '！'])
        })
    })
}

pub(super) fn history(ctx: &MemoryContext, current: &str, desktop: bool) -> Vec<Message> {
    if !desktop {
        return build_injected_history(ctx);
    }
    let boundary = if reset(current) {
        ctx.short_term.len()
    } else if let Some(index) = ctx
        .short_term
        .iter()
        .rposition(|m| m.role == Role::User && reset(&m.content.text_content()))
    {
        index
    } else {
        return build_injected_history(ctx);
    };
    let (old, recent) = ctx.short_term.split_at(boundary);
    let mut result = Vec::new();
    for text in [&ctx.agent_md, &ctx.soul_md].into_iter().flatten() {
        result.push(crate::local_trace::tag_prompt(
            Message::system(text.clone()),
            "memory",
        ));
    }
    // Keep the user's task for references such as "try again", without old
    // tool results, assistant plans, screenshots or previous grants.
    let mut tasks = ctx
        .retained_user_inputs
        .iter()
        .chain(old)
        .rev()
        .filter(|m| m.role == Role::User && !crate::memory::store::is_background_completion(m))
        .map(|m| m.content.text_content())
        .filter(|text| !text.is_empty() && !text.starts_with("[Background tool") && !reset(text))
        .take(4)
        .map(|text| text.chars().take(1200).collect::<String>())
        .collect::<Vec<_>>();
    tasks.reverse();
    if !tasks.is_empty() {
        result.push(Message::user(format!("[Earlier user requests for reference only. Recheck current state and permissions. Do not replay old operations.]\n{}", tasks.join("\n"))));
    }
    result.extend_from_slice(recent);
    result
}

#[test]
fn explicit_retry_keeps_task_and_new_turns_only() {
    let mut ctx = MemoryContext {
        agent_md: None,
        soul_md: None,
        long_term: Default::default(),
        mid_term: Default::default(),
        latest_summary: None,
        short_term: vec![],
        retained_user_inputs: vec![],
        user_state: serde_json::json!({}),
    };
    ctx.short_term = vec![
        Message::user("打开 Graphmap"),
        Message::assistant("old plan"),
        Message::user("[Background tool task completed]"),
    ];
    let retry = "忘掉刚刚的操作，我把系统修复了一下，你再重新操作一次试试";
    let start = history(&ctx, retry, true);
    assert_eq!(start.len(), 1);
    assert!(start[0].content.text_content().contains("打开 Graphmap"));
    assert_eq!(history(&ctx, retry, false).len(), 3);
    assert_eq!(history(&ctx, "继续", true).len(), 3);
    ctx.short_term
        .extend([Message::user(retry), Message::assistant("new result")]);
    let next = history(&ctx, "继续", true);
    assert_eq!(next.len(), 3);
    assert_eq!(next.last().unwrap().content.text_content(), "new result");
    assert_eq!(ctx.short_term.len(), 5);
}
