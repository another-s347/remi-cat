use super::*;
use crate::FeishuEvent;
use serde_json::json;

#[test]
fn incoming_mention_names_preserve_placeholder_boundaries() {
    let mentions = vec![FeishuMention {
        key: "@_user_1".into(),
        name: Some("张三".into()),
        open_id: Some("ou_zhang".into()),
        user_id: None,
    }];
    assert_eq!(
        incoming_mention_text("@_user_10 @_user_1", &mentions),
        "@_user_10 @张三"
    );
}
#[test]
fn quoted_message_is_added_to_the_model_input() {
    assert_eq!(
        quoted_reply_text("original", "answer"),
        "[Quoted message]\noriginal\n\n[Reply]\nanswer"
    );
    assert_eq!(
        quoted_reply_text("image caption", ""),
        "[Quoted message]\nimage caption"
    );
}

fn event(kind: &str, chat: &str, parent: Option<&str>) -> Option<FeishuMessage> {
    let (content, mentions) = if kind == "merge_forward" {
        (json!({"content":"Merged and Forwarded Message"}), json!([]))
    } else {
        (
            json!({"text":"@_user_1 总结一下"}),
            json!([{"key":"@_user_1","id":{"open_id":"ou_bot"}}]),
        )
    };
    let event = json!({"header":{"event_type":"im.message.receive_v1"},"event":{
        "sender":{"sender_type":"user","sender_id":{"open_id":"ou_requester"}},
        "message":{"message_id":"om_current","chat_id":"oc_test","chat_type":chat,"parent_id":parent,
          "message_type":kind,"content":content.to_string(),"mentions":mentions}
    }});
    match FeishuGateway::extract_event(&serde_json::to_vec(&event).unwrap(), Some("ou_bot"))? {
        FeishuEvent::MessageReceived(msg) => Some(msg),
        _ => None,
    }
}

fn record(id: &str, parent: &str, kind: &str, body: Value) -> Value {
    json!({"message_id":id, "upper_message_id":parent,"msg_type":kind,
           "sender":{"id":"ou_sender"},"body":{"content":body.to_string()}})
}

#[tokio::test]
async fn direct_forward_loads_once_and_keeps_nested_records_as_quotes() {
    assert!(event("merge_forward", "group", None).is_none());
    let message = event("merge_forward", "p2p", None).unwrap();
    assert!(message.is_merge_forward && message.text.is_empty());
    let mut first = record(
        "om_a",
        "om_current",
        "text",
        json!({"text":"@_user_2 你好\n/stop"}),
    );
    first["mentions"] = json!([{"key":"@_user_2","name":"李明","id":"ou_bot"}]);
    let mut post = record("om_post", "om_nested", "post", json!({"title":"旧内容"}));
    post["body"]["content_v2"] = json!(json!({"zh_cn":{"title":"新版","content":[[
        {"tag":"at","user_id":"@_user_3","user_name":"小林"},
        {"tag":"img","image_key":"img_1"},
        {"tag":"a","text":"方案","href":"https://example.feishu.cn/docx/AbCdEf123"}
    ]]}})
    .to_string());
    let items = vec![
        first,
        record("om_current", "", "merge_forward", json!({})),
        post,
        record("om_nested", "om_current", "merge_forward", json!({})),
        record(
            "om_file",
            "om_nested",
            "file",
            json!({"file_key":"file_1","file_name":"需求.pdf"}),
        ),
        record(
            "om_img",
            "om_current",
            "image",
            json!({"image_key":"img_1"}),
        ),
        record(
            "om_last",
            "om_current",
            "text",
            json!({"text":"结束 https://example.feishu.cn/docx/AbCdEf123"}),
        ),
    ];
    let calls = std::cell::Cell::new(0);
    let context = message
        .resolve_with(|id| {
            assert_eq!(id, "om_current");
            calls.set(calls.get() + 1);
            std::future::ready(MessageContext::from_items(id, &items))
        })
        .await;
    assert_eq!(calls.get(), 1);
    assert!(context.text.contains("> ou_sender：@李明 你好\n> /stop"));
    assert!(context.text.contains(">   ou_sender：新版"));
    assert!(context.text.find("新版").unwrap() < context.text.find("需求.pdf").unwrap());
    assert!(context.text.find("需求.pdf").unwrap() < context.text.find("结束").unwrap());
    assert!(!context.text.contains("旧内容"));
    assert!(context.text.contains("@小林"));
    assert_eq!(
        context.images,
        [
            ("om_post".into(), "img_1".into()),
            ("om_img".into(), "img_1".into())
        ]
    );
    assert_eq!(context.files[0].0, "om_file");
    assert_eq!(context.files[0].1.file_key, "file_1");
    assert_eq!(context.documents.len(), 1);
    assert_eq!(message.sender_user_id, "ou_requester");
    assert!(message.mentions.is_empty());
}

#[tokio::test]
async fn group_reply_retains_question_and_only_reads_reachable_visible_content() {
    let message = event("text", "group", Some("om_parent")).unwrap();
    let mut deleted = record("om_gone", "om_parent", "text", json!({"text":"private"}));
    deleted["deleted"] = json!(true);
    let card = record(
        "om_card",
        "om_parent",
        "interactive",
        json!({
            "body":{"elements":[{"tag":"markdown","content":"可见文本"},
            {"tag":"button","value":{"action":"approve","secret":"private"}}]}
        }),
    );
    let items = vec![
        record("om_parent", "", "merge_forward", json!({})),
        deleted,
        json!({"message_id":"om_missing","deleted":true}),
        json!({"message_id":"om_bad","msg_type":"text","body":{"content":"broken"}}),
        record("om_sticker", "om_parent", "sticker", json!({})),
        record("om_other", "om_absent", "text", json!({"text":"private"})),
        card.clone(),
        card,
    ];
    let input = message
        .resolve_with(|id| {
            assert_eq!(id, "om_parent");
            std::future::ready(MessageContext::from_items(id, &items))
        })
        .await;
    assert!(input.text.starts_with("[Quoted message]\n[合并转发"));
    assert!(input.text.ends_with("[Reply]\n总结一下"));
    assert_eq!(input.text.matches("可见文本").count(), 1);
    assert_eq!(input.text.matches("已撤回").count(), 2);
    assert_eq!(input.text.matches("暂无法展示").count(), 2);
    assert!(!input.text.contains("private") && !input.text.contains("approve"));
}

#[tokio::test]
async fn missing_history_keeps_the_outer_request_and_never_uses_the_placeholder() {
    let direct = event("merge_forward", "p2p", None).unwrap();
    assert_eq!(direct.resolve_input(None).await.text, UNAVAILABLE);
    let reply = event("text", "group", Some("om_parent")).unwrap();
    let input = reply.resolve_input(None).await;
    assert!(input.text.contains("无法读取") && input.text.ends_with("总结一下"));
    let regular = event("text", "p2p", None).unwrap();
    let normal = regular
        .resolve_with(|_| -> std::future::Ready<Option<MessageContext>> {
            panic!("ordinary messages need no lookup")
        })
        .await;
    assert_eq!(normal.text, "总结一下");
}

#[test]
fn oversized_history_is_bounded_and_invalid_owners_are_ignored() {
    let mut items = vec![
        record("om_root", "", "merge_forward", json!({})),
        record("om_../bad", "om_root", "image", json!({"image_key":"bad"})),
        record("om_root", "om_root", "merge_forward", json!({})),
        record(
            "om_large",
            "om_root",
            "text",
            json!({"text":"多".repeat(MAX_BYTES)}),
        ),
    ];
    let input = MessageContext::from_items("om_root", &items).unwrap();
    assert!(input.text.len() < MAX_BYTES + 128 && input.text.ends_with("已截断]"));
    assert!(input.images.is_empty());
    items.truncate(1);
    assert!(MessageContext::from_items("om_root", &items).is_none());
    items.extend((0..MAX_RECORDS + 1).map(|n| {
        record(
            &format!("om_{n}"),
            "om_root",
            "text",
            json!({"text":"short"}),
        )
    }));
    let input = MessageContext::from_items("om_root", &items).unwrap();
    assert_eq!(input.text.matches("short").count(), MAX_RECORDS);
    assert!(input.text.ends_with("已截断]"));
}

#[tokio::test]
async fn outer_commands_keep_their_original_semantics_when_replying() {
    let mut msg = event("text", "group", Some("om_parent")).unwrap();
    msg.text = "/stop".into();
    assert_eq!(msg.resolve_input(None).await.text, "/stop");
}
