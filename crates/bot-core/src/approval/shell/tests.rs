use super::*;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

async fn reviewer(risk: &str) -> (ModelApprovalReviewer, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let risk = risk.to_owned();
    let app = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
            seen.fetch_add(1, Ordering::SeqCst);
            let system = body["messages"][0]["content"].as_str().unwrap();
            let prompt: Value =
                serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
            if system.contains("reference_index") {
                assert!(system.contains("same purpose AND the same impact scope"));
                assert_eq!(prompt["authorized"], json!([{"command":"touch report"}]));
                let cmd = prompt["proposed"]["command"].as_str().unwrap();
                let content = if cmd == "malformed" {
                    "yes".to_owned()
                } else {
                    json!({
                        "reference_index": if cmd == "bad-index" {1} else {0},
                        "same_purpose":cmd != "rm report",
                        "same_scope":cmd != "touch other",
                        "certain":cmd != "ambiguous",
                    })
                    .to_string()
                };
                return axum::Json(json!({"choices":[{"message":{"content":content}}]}));
            }
            assert!(system.contains("简体中文"));
            let reason = match prompt["arguments"]["command"].as_str() {
                Some("sudo -n true") => "检查能否非交互式使用 sudo。",
                Some("rm -rf ./build") => "递归删除 build 目录及其中的文件。",
                _ => "mock review",
            };
            let content = json!({"risk": risk, "reason":reason}).to_string();
            axum::Json(json!({"choices":[{"message":{"content":content}}]}))
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut profile: crate::ModelProfileConfig = serde_yaml::from_str(
        "id: mock\nname: Mock\nmodel: test-reviewer\ncontext_tokens: 32768\nmax_output_tokens: 4096\nsupports_images: false\noverflow_bytes: 32768\ncontext_compaction: hard\n",
    ).unwrap();
    profile.base_url = Some(format!("http://{}", socket.local_addr().unwrap()));
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    (ModelApprovalReviewer::new(profile, "test".into()), calls)
}

async fn assess(
    manager: &ToolApprovalManager,
    reviewer: Option<&ModelApprovalReviewer>,
    tool: &str,
    cmd: &str,
) -> ToolApprovalRequest {
    let tc = remi_agentloop::prelude::ParsedToolCall {
        id: "call".into(),
        name: tool.into(),
        arguments: json!({"command":cmd}),
    };
    crate::agent::prepare_approval_request_for_tool(&tc, "test", "run", None, manager, reviewer)
        .await
}

#[tokio::test]
async fn shell_routes_misses_and_high_risk_before_grants() {
    let manager = ToolApprovalManager::new();
    let (model, calls) = reviewer("safe").await;
    let read = assess(&manager, Some(&model), "bash", "git status --short | head").await;
    assert!(read.model_review_reason.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    for (tool, cmd) in [
        ("bash", "whoami; id; sudo -n true 2>&1 | head -2"),
        ("workspace_bash", "cargo --version"),
        ("powershell", "Get-Location"),
        ("ssh", "unknown-tool --help"),
        ("acp_bash", "unknown-tool --version"),
    ] {
        let request = assess(&manager, Some(&model), tool, cmd).await;
        assert_eq!(request.risk, ToolRiskLevel::Safe);
        assert!(request.review.unwrap().model.is_some());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    for cmd in ["rm -rf ./build", "sudo -n true; rm -rf ./build"] {
        let request = assess(&manager, Some(&model), "bash", cmd).await;
        assert_eq!(request.risk, ToolRiskLevel::Safe);
        assert!(manager.automatically_approves(&request).await);
    }
    let truncated = assess(&manager, Some(&model), "bash", &"x".repeat(2100)).await;
    assert_eq!(truncated.risk, ToolRiskLevel::Risky);
    assert!(!manager.automatically_approves(&truncated).await);
    assert_eq!(truncated.supported_decisions().count(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 8);
    let (high, _) = reviewer("risky").await;
    let still_high = assess(&manager, Some(&high), "bash", "rm -rf ./build").await;
    assert!(!manager.automatically_approves(&still_high).await);
    let missing = assess(&manager, None, "bash", "unrecognized").await;
    assert!(missing.review.unwrap().requires_human_approval);
    let (invalid, _) = reviewer("unrecognized").await;
    let failed = assess(&manager, Some(&invalid), "bash", "unknown").await;
    assert!(!manager.automatically_approves(&failed).await);
    assert!(failed.review.unwrap().requires_human_approval);
}

#[tokio::test]
async fn learns_only_repeated_exact_low_misses_and_persists_across_restarts() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let redactor = Arc::new(RwLock::new(crate::tools::SecretRedactor::empty()));
    let load =
        || ToolApprovalManager::for_workspace(dir, Path::new("/workspace"), redactor.clone());
    let path = dir.join("shell-approval.yaml");
    fs::write(&path, "learn_after: 2").unwrap();
    let manager = load();
    let (low, calls) = reviewer("safe").await;
    let (medium, _) = reviewer("risky").await;
    let cmd = "cargo --version";
    assess(&manager, Some(&low), "bash", cmd).await;
    assess(&manager, Some(&medium), "bash", cmd).await;
    for _ in 0..2 {
        assert!(assess(&manager, Some(&low), "bash", cmd)
            .await
            .model_review_reason
            .is_some());
    }
    for current in [&manager, &load()] {
        let learned = assess(current, Some(&low), "bash", cmd).await;
        assert!(learned.model_review_reason.is_none());
        assert_eq!(learned.risk, ToolRiskLevel::Safe);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let report = fs::read_to_string(dir.join("shell-approval-learned.json")).unwrap();
    assert!(!report.contains("cargo"));
    let json: Value = serde_json::from_str(&report).unwrap();
    let counts = json.as_object().unwrap().values().next().unwrap();
    assert_eq!(counts["active"], true);
    assert_eq!(counts["seen"], 4);
    assert_eq!(counts["risky"], 1);
    let other = ToolApprovalManager::for_workspace(dir, Path::new("/other"), redactor.clone());
    for (current, tool, command) in [
        (&other, "bash", cmd),
        (&manager, "workspace_bash", cmd),
        (&manager, "bash", "cargo --version extra"),
    ] {
        assert!(assess(current, Some(&low), tool, command)
            .await
            .model_review_reason
            .is_some());
    }
    for _ in 0..3 {
        assert!(assess(&manager, Some(&low), "bash", "sudo -n true")
            .await
            .model_review_reason
            .is_some());
    }
    fs::write(&path, "learn_after: 0").unwrap();
    assert!(assess(&load(), Some(&low), "bash", cmd)
        .await
        .model_review_reason
        .is_some());
}

#[tokio::test]
async fn workspace_config_and_masked_arguments_take_precedence() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let redactor = Arc::new(RwLock::new(crate::tools::SecretRedactor::empty()));
    fs::write(
        dir.join("shell-approval.yaml"),
        r#"rules:
  - {tool: bash, workspace: /workspace, command: 'cargo --version', action: allow}
  - {tool: bash, workspace: /workspace, command: pwd, action: review}
  - {tool: bash, workspace: /workspace, command: 'sudo -n true', action: allow}
"#,
    )
    .unwrap();
    let manager =
        ToolApprovalManager::for_workspace(dir, Path::new("/workspace"), redactor.clone());
    let (model, calls) = reviewer("safe").await;
    assert_eq!(
        assess(&manager, None, "bash", "cargo --version").await.risk,
        ToolRiskLevel::Safe
    );
    for cmd in ["pwd", "sudo -n true"] {
        assert!(assess(&manager, Some(&model), "bash", cmd)
            .await
            .model_review_reason
            .is_some());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    redactor.write().unwrap().extend_entries(&HashMap::from([(
        "test".to_string(),
        "private-value".to_string(),
    )]));
    let masked = assess(
        &manager,
        Some(&model),
        "bash",
        "query --token private-value",
    )
    .await;
    assert!(!masked.args_summary.contains("private-value"));
    assert!(masked.review.unwrap().requires_human_approval);
    assert!(!dir.join("shell-approval-learned.json").exists());
}

#[test]
fn static_routing_keeps_high_estimates_and_requests_review_for_misses() {
    for command in [
        "sudo -n true",
        "cargo test",
        "git branch topic",
        "pwd\nunknown",
    ] {
        assert!(matches!(
            classify_tool_risk_assessment("bash", &json!({"command":command})),
            ToolRiskAssessment::NeedsModelReview { .. }
        ));
    }
    assert_eq!(
        classify_tool_risk("bash", &json!({"command":"sudo -n true"})),
        ToolRiskLevel::Risky
    );
    assert_eq!(
        classify_tool_risk_assessment("bash", &json!({"command":"pwd"})),
        ToolRiskAssessment::Known(ToolRiskLevel::Safe)
    );
}

#[tokio::test]
async fn approval_cards_receive_command_specific_reviews_for_the_same_risk() {
    let manager = ToolApprovalManager::new();
    let (model, calls) = reviewer("risky").await;
    for (cmd, expected) in [
        ("sudo -n true", "检查能否非交互式使用 sudo。"),
        ("rm -rf ./build", "递归删除 build 目录及其中的文件。"),
    ] {
        let request = assess(&manager, Some(&model), "bash", cmd).await;
        let (wait, events) = manager.start_request(request).await;
        assert!(matches!(wait, ApprovalWait::Pending(_)));
        let ApprovalEvent::Requested(card) = &events[0] else {
            panic!("missing approval")
        };
        assert_eq!(card.review.as_ref().unwrap().reason, expected);
        assert_ne!(card.model_review_reason.as_deref(), Some(expected));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn smart_grants_require_explicit_consent_and_a_certain_model_match() {
    use ToolApprovalDecision::*;
    let manager = ToolApprovalManager::new();
    let (model, calls) = reviewer("risky").await;
    let start = |request| manager.start_reviewed_request(request, Some(&model), None);
    for decision in [AllowOnce, Deny, AllowSimilarSession] {
        let request = assess(&manager, Some(&model), "bash", "touch report").await;
        let (wait, events) = start(request.clone()).await;
        let ApprovalWait::Pending(rx) = wait else {
            panic!("should ask")
        };
        let ApprovalEvent::Requested(card) = &events[0] else {
            panic!("missing card")
        };
        assert_eq!(
            card.supported_decisions().collect::<Vec<_>>(),
            [Deny, AllowOnce, AllowSimilarSession]
        );
        manager.decide(&request.id, decision).await.unwrap();
        assert_eq!(rx.await.unwrap(), decision);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let similar = assess(&manager, Some(&model), "bash", "touch ./report").await;
    let (wait, events) = start(similar.clone()).await;
    assert!(matches!(
        wait,
        ApprovalWait::Immediate(ApprovalResolution::Approved)
    ));
    assert!(events.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    for cmd in [
        "rm report",
        "touch other",
        "ambiguous",
        "malformed",
        "bad-index",
    ] {
        let request = assess(&manager, Some(&model), "bash", cmd).await;
        assert!(
            matches!(start(request).await.0, ApprovalWait::Pending(_)),
            "{cmd}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 15);
    let mut other = similar.clone();
    other.session_id = "different".into();
    assert!(matches!(start(other).await.0, ApprovalWait::Pending(_)));
    manager
        .set_session_policy("test", ApprovalSessionPolicy::Strict)
        .await;
    let (wait, events) = start(similar.clone()).await;
    assert!(matches!(wait, ApprovalWait::Pending(_)));
    assert!(
        matches!(&events[0],ApprovalEvent::Requested(card) if card.supported_decisions().count() == 2)
    );
    assert!(manager
        .decide(&similar.id, AllowSimilarSession)
        .await
        .is_none());
    assert!(manager.decide(&similar.id, AllowOnce).await.is_some());
    let safe = assess(&manager, Some(&model), "bash", "pwd").await;
    assert!(matches!(
        start(safe).await.0,
        ApprovalWait::Immediate(ApprovalResolution::Approved)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 15);
}

#[tokio::test]
async fn strict_mode_rejects_a_stale_smart_card_without_consuming_it() {
    let manager = ToolApprovalManager::new();
    let (model, _) = reviewer("risky").await;
    let request = assess(&manager, Some(&model), "bash", "touch report").await;
    let (wait, _) = manager
        .start_reviewed_request(request.clone(), Some(&model), None)
        .await;
    let ApprovalWait::Pending(rx) = wait else {
        panic!("expected prompt")
    };
    manager
        .set_session_policy("test", ApprovalSessionPolicy::Strict)
        .await;
    assert!(manager
        .decide(&request.id, ToolApprovalDecision::AllowSimilarSession)
        .await
        .is_none());
    manager
        .decide(&request.id, ToolApprovalDecision::Deny)
        .await
        .unwrap();
    assert_eq!(rx.await.unwrap(), ToolApprovalDecision::Deny);
}
