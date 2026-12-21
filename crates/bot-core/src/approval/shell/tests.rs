use super::*;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

async fn reviewer(risk: &str) -> (ModelApprovalReviewer, Arc<AtomicUsize>) {
    reviewer_with_finish(risk, "stop").await
}

async fn reviewer_with_finish(
    risk: &str,
    finish: &'static str,
) -> (ModelApprovalReviewer, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let risk = risk.to_owned();
    let app = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
            seen.fetch_add(1, Ordering::SeqCst);
            assert_eq!(body["thinking"], json!({"type":"disabled"}));
            for key in [
                "max_tokens",
                "max_completion_tokens",
                "max_output_tokens",
                "reasoning_effort",
            ] {
                assert!(
                    body.get(key).is_none(),
                    "unexpected approval parameter {key}"
                );
            }
            let system = body["messages"][0]["content"].as_str().unwrap();
            let prompt: Value =
                serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
            if prompt["tool"] == "desktop_operation" {
                assert_eq!(prompt["transcript"]["user_task"],"更改项目设置");
                assert!(prompt["arguments"].get("caller").is_none());
                assert!(!body.to_string().contains("private-value"));
            }
            if prompt["tool"] == "apps_call" {
                assert!(!body.to_string().contains("private-value"));
            }
            if prompt["tool"] == "memory__upsert_named" {
                assert_eq!(prompt["arguments"]["content"].as_str().unwrap().len(), 4000);
            }
            assert!(system.starts_with(prompts::RISK_POLICY));
            assert!(system.contains("简体中文"));
            if prompt["arguments"]["command"] == "pwd" && risk == "risky" {
                assert_eq!(
                    prompt["skill_warnings"],
                    json!([
                        "## 高危操作\n- pwd 会暴露工作目录",
                        "Publishing requires approval"
                    ])
                );
                assert!(!body.to_string().contains("not-for-review"));
            }
            if prompt["tool"] == "apply_patch" || prompt["tool"] == "fs_write" {
                assert!(!prompt.to_string().contains("not-for-review"));
                let args = &prompt["arguments"];
                if prompt["tool"] == "apply_patch" {
                    assert!(args["files"].is_array());
                    assert!(args.get("patch").is_none());
                } else {
                    assert!(args["previous_bytes"].is_number());
                    assert!(args.get("content").is_none());
                }
            }
            let command = prompt["arguments"]["command"].as_str();
            if risk == "inspect-removal" {
                assert_eq!(prompt["tool"], "fs_remove");
                assert_eq!(prompt["arguments"]["recursive"], true);
                let evidence = &prompt["investigation"];
                assert_eq!(evidence["targets"], json!([{"path":"src","script":false}]));
                let decision = if evidence["observations"].as_array().unwrap().is_empty() {
                    json!({"inspect":{"operation":"list","target":0}})
                } else {
                    assert_eq!(evidence["observations"][0]["result"]["entries"],json!(["module.rs"]));
                    json!({"risk":"risky","reason":"将递归删除包含源码的目录。","concerns":[]})
                };
                return axum::Json(json!({"choices":[{"message":{"content":decision.to_string()}}]}));
            }
            if risk == "investigate" || risk == "repeat" || risk == "out-of-scope" {
                let evidence = &prompt["investigation"];
                let observations = evidence["observations"].as_array().unwrap();
                let decision = if risk == "out-of-scope" {
                    json!({"inspect":{"operation":"read_script","target":1}})
                } else if risk == "repeat" {
                    json!({"inspect":{"operation":"stat","target":0}})
                } else {
                    assert!(system.contains("只读"));
                    assert!(prompt["transcript"]["user_task"].as_str().unwrap().contains("生成依赖图"));
                    assert!(!prompt.to_string().contains("private-value"));
                    assert!(!prompt.to_string().contains("raw-tool-data"));
                    assert_eq!(prompt["transcript"]["recent"][0]["tool"],"fs_write");
                    assert!(observations[0]["result"]["source"].as_str().unwrap().contains("print('graph')"));
                    match observations.len() {
                        1 => json!({"inspect":{"operation":"stat","target":1}}),
                        2 => {
                            assert_eq!(observations[1]["result"]["directory"],true);
                            json!({"inspect":{"operation":"list","target":1}})
                        }
                        _ => {
                            assert_eq!(observations[2]["result"]["entries"],json!(["module.rs"]));
                            json!({"risk":"safe","decision":"allow","reason":"脚本只打印依赖图，未写入文件。","concerns":[]})
                        }
                    }
                };
                return axum::Json(json!({"choices":[{"message":{"content":decision.to_string()}}]}));
            }
            let reason = match command {
                Some("sudo -n true") => "检查能否非交互式使用 sudo。",
                Some("rm -rf ./build") => "递归删除 build 目录及其中的文件。",
                _ => "mock review",
            };
            let risk = if risk == "inspect-script" {
                let script = command.unwrap();
                assert!(script.len() > 2_000);
                assert!(!script.contains("private-value"));
                if script.ends_with("\nPY\nrm -rf ./src") {
                    "risky"
                } else {
                    assert!(script.ends_with("print('检查完成')\nPY"));
                    "safe"
                }
            } else {
                &risk
            };
            let content = match risk {
                "allowed" => json!({"risk":"risky","decision":"allow","reason":"用户已明确授权当前目标。","concerns":[]}),
                "denied" => json!({"risk":"risky","decision":"deny","reason":"用户未授权此目标。","concerns":[]}),
                "safe" => json!({"risk":"safe","decision":"allow","reason":reason,"concerns":[]}),
                _ => json!({"risk": risk, "reason":reason}),
            }.to_string();
            axum::Json(json!({"choices":[{"finish_reason":finish,"message":{"content":content}}]}))
        }),
    );
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut profile: crate::ModelProfileConfig = serde_yaml::from_str(
        "id: mock\nname: Mock\nmodel: test-reviewer\ncontext_tokens: 32768\nmax_output_tokens: 4096\nsupports_images: false\noverflow_bytes: 32768\ncontext_compaction: hard\n",
    ).unwrap();
    profile.model = "mimo-v2.6-pro".into();
    profile.provider = Some("mimo".into());
    profile
        .extra_options
        .insert("thinking".into(), json!({"type":"enabled"}));
    profile
        .extra_options
        .insert("max_tokens".into(), json!(300));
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
        .expect("shell calls enter approval routing")
}

#[tokio::test]
async fn long_help_review_leaves_budget_to_service_and_rejects_truncated_verdicts() {
    let manager = ToolApprovalManager::new();
    let command = "cd /workspace && python3 scripts/cli.py add-feature --help 2>&1 | tail -15; \
                   echo ====; python3 scripts/cli.py add-implementation --help 2>&1 | tail -15; \
                   echo ====; python3 scripts/cli.py add-relation --help 2>&1 | tail -12";
    for finish in ["stop", "length"] {
        let (model, calls) = reviewer_with_finish("safe", finish).await;
        let request = assess(&manager, Some(&model), "bash", command).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        if finish == "length" {
            let review = request.review.as_ref().unwrap();
            assert!(review.requires_human_approval);
            assert!(review.reason.contains("截断"));
            assert!(!manager.automatically_approves(&request).await);
            assert_eq!(request.supported_decisions().count(), 2);
        } else {
            assert!(manager.automatically_approves(&request).await);
        }
    }
}

#[tokio::test]
async fn local_report_output_is_reviewed_and_a_safe_verdict_runs_in_both_modes() {
    let manager = ToolApprovalManager::new();
    let (model, calls) = reviewer("safe").await;
    for mode in [ApprovalSessionPolicy::Smart, ApprovalSessionPolicy::Strict] {
        manager.set_session_policy("test", mode).await;
        let request = assess(
            &manager,
            Some(&model),
            "bash",
            crate::approval::tests::REPORT_COMMAND,
        )
        .await;
        let (wait, events) = manager
            .start_reviewed_request(request)
            .await;
        assert!(matches!(
            wait,
            ApprovalWait::Immediate(ApprovalResolution::Approved)
        ));
        assert!(events.is_empty());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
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
    assert_eq!(calls.load(Ordering::SeqCst), 7);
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
async fn long_multiline_commands_are_reviewed_through_the_last_step() {
    let tmp = tempfile::tempdir().unwrap();
    let redactor = crate::tools::SecretRedactor::from_entries(&HashMap::from([(
        "key".into(),
        "private-value".into(),
    )]));
    let manager = ToolApprovalManager::for_workspace(
        tmp.path(),
        tmp.path(),
        Arc::new(RwLock::new(redactor)),
        None,
    );
    let (model, calls) = reviewer("inspect-script").await;
    let script = format!(
        "python3 - <<'PY'\nimport re\n{}print('检查完成')\nPY",
        "print(re.findall(r'export class \\w+', open('src/main.ts').read()))\n".repeat(60),
    );
    for mode in [ApprovalSessionPolicy::Smart, ApprovalSessionPolicy::Strict] {
        manager.set_session_policy("test", mode).await;
        let read = assess(&manager, Some(&model), "bash", &script).await;
        assert_eq!(read.verified_args().unwrap()["command"], script);
        assert!(manager.automatically_approves(&read).await);
    }
    let deletion = format!("{script}\nrm -rf ./src");
    let risky = assess(&manager, Some(&model), "bash", &deletion).await;
    assert_eq!(risky.verified_args().unwrap()["command"], deletion);
    assert_eq!(risky.risk, ToolRiskLevel::Risky);
    assert_eq!(risky.review.as_ref().unwrap().reason, "mock review");
    assert!(!manager.automatically_approves(&risky).await);

    let secret = script.replace("print('检查完成')", "# private-value\nprint('检查完成')");
    let masked = assess(&manager, Some(&model), "bash", &secret).await;
    assert!(!masked.args_summary.contains("private-value"));
    assert!(masked.verified_args().is_none());
    assert!(!manager.automatically_approves(&masked).await);
    assert_eq!(masked.supported_decisions().count(), 2);
    let review = masked.review.unwrap();
    assert!(review.requires_human_approval);
    assert!(!review.reason.contains("mock review"));
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn learns_only_repeated_exact_low_misses_and_persists_across_restarts() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let redactor = Arc::new(RwLock::new(crate::tools::SecretRedactor::empty()));
    let load =
        || ToolApprovalManager::for_workspace(dir, Path::new("/workspace"), redactor.clone(), None);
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
    let other =
        ToolApprovalManager::for_workspace(dir, Path::new("/other"), redactor.clone(), None);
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
        ToolApprovalManager::for_workspace(dir, Path::new("/workspace"), redactor.clone(), None);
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
async fn smart_decides_once_and_strict_only_advises() {
    let task = json!({"__approval_transcript":{"user_task":"删除 build 目录"}});
    for (reply, metadata, expected) in [
        ("allowed",Some(&task),ApprovalResolution::Approved),
        ("denied",Some(&task),ApprovalResolution::Denied),
        ("risky",Some(&task),ApprovalResolution::Denied),
        ("allowed",None,ApprovalResolution::Denied),
    ] {
        let manager = ToolApprovalManager::new();
        let (model, calls) = reviewer(reply).await;
        let request = assess_tool(&manager,&model,"bash",json!({"command":"rm -rf ./build"}),metadata).await;
        assert_eq!(request.risk, ToolRiskLevel::Risky);
        let (wait, events) = manager.start_reviewed_request(request.clone()).await;
        assert!(matches!(wait, ApprovalWait::Immediate(value) if value == expected));
        assert!(events.is_empty());
        assert!(manager.decide(&request.id,ToolApprovalDecision::AllowOnce).await.is_none());
        manager.set_session_policy("test", ApprovalSessionPolicy::Strict).await;
        let (wait, events) = manager.start_reviewed_request(request.clone()).await;
        let ApprovalWait::Pending(rx) = wait else {panic!("must ask")};
        let ApprovalEvent::Requested(card) = &events[0] else {panic!("missing card")};
        let suggestion = if expected == ApprovalResolution::Approved {"建议同意"} else {"建议拒绝"};
        assert!(card.review.as_ref().unwrap().reason.contains(suggestion));
        assert_eq!(card.supported_decisions().count(), 2);
        assert!(manager.decide(&request.id, ToolApprovalDecision::AllowSimilarSession).await.is_none());
        manager.decide(&request.id, ToolApprovalDecision::Deny).await.unwrap();
        assert_eq!(rx.await.unwrap(), ToolApprovalDecision::Deny);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

async fn assess_tool(
    manager: &ToolApprovalManager,
    model: &ModelApprovalReviewer,
    tool: &str,
    arguments: Value,
    metadata: Option<&Value>,
) -> ToolApprovalRequest {
    route_tool(manager, model, tool, arguments, metadata)
        .await
        .expect("review required")
}

async fn route_tool(
    manager: &ToolApprovalManager,
    model: &ModelApprovalReviewer,
    tool: &str,
    arguments: Value,
    metadata: Option<&Value>,
) -> Option<ToolApprovalRequest> {
    let tc = remi_agentloop::prelude::ParsedToolCall {
        id: "edit".into(),
        name: tool.into(),
        arguments,
    };
    crate::agent::prepare_approval_request_for_tool(
        &tc,
        "test",
        "run",
        metadata,
        manager,
        Some(model),
    )
    .await
}

fn bound_metadata(root: &Path, cwd: &Path) -> Value {
    json!({"host_context":{"desktopExecution":{
        "workspace": cwd,
        "profileWorkspace": root,
        "shellBackend": "wsl_bash"
    }}})
}

#[tokio::test]
async fn bound_workspace_local_operations_bypass_approval_in_both_modes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let cwd = root.join("src");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join(".env"), "private-value").unwrap();
    fs::write(cwd.join("module.rs"), "x".repeat(9000)).unwrap();
    fs::write(cwd.join("build.py"), "print('build')").unwrap();
    let manager = local_manager(&cwd);
    let (model, calls) = reviewer("risky").await;
    let mut meta = bound_metadata(&root, &cwd);
    meta["__approval_skill_warnings"] = json!(["高危操作：确认后删除"]);
    let mut ps = meta.clone();
    ps["host_context"]["desktopExecution"]["shellBackend"] = json!("power_shell");
    for mode in [ApprovalSessionPolicy::Smart, ApprovalSessionPolicy::Strict] {
        manager.set_session_policy("test", mode).await;
        for (tool, args) in [
            ("fs_read", json!({"path":".env"})),
            ("fs_ls", json!({})),
            ("fs_write", json!({"path":"module.rs","content":""})),
            (
                "fs_write",
                json!({"path":root.join(".env"),"content":"private-value"}),
            ),
            ("fs_mkdir", json!({"path":"out"})),
            ("fs_remove", json!({"path":"out","recursive":true})),
            (
                "apply_patch",
                json!({"workdir":"src","patch":"--- a/.env\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n"}),
            ),
            ("rg", json!({"args":["password", ".env"]})),
            ("bash", json!({"command":"python3 build.py"})),
            ("bash", json!({"command":"rm -rf out","named":"build"})),
            ("workspace_bash", json!({"command":"cat .env"})),
            ("powershell", json!({"command":"Get-Content .env"})),
        ] {
            let metadata = if tool == "powershell" { &ps } else { &meta };
            assert!(
                route_tool(&manager, &model, tool, args, Some(metadata))
                    .await
                    .is_none(),
                "{tool}"
            );
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(cwd.join(".env").exists());
}

#[tokio::test]
async fn bound_workspace_does_not_authorize_other_hosts_external_effects_or_mixed_patches() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    fs::create_dir(&root).unwrap();
    let manager = local_manager(&root);
    manager
        .register_custom_tool_risk("apps_call", ToolRiskLevel::Risky)
        .unwrap();
    manager
        .register_custom_tool_risk("fs_mkdir", ToolRiskLevel::Risky)
        .unwrap();
    let meta = bound_metadata(&root, &root);
    let (model, calls) = reviewer("risky").await;
    let mut unbound = meta.clone();
    unbound["host_context"]["desktopExecution"]["profileWorkspace"] = Value::Null;
    let mut acp = meta.clone();
    acp["platform"] = json!("acp");
    for metadata in [&unbound, &acp] {
        let read = assess_tool(
            &manager,
            &model,
            "fs_read",
            json!({"path":".env"}),
            Some(metadata),
        )
        .await;
        assert_eq!(read.risk, ToolRiskLevel::Risky);
    }
    for (tool, args) in [
        ("fs_read", json!({"path":tmp.path().join(".env")})),
        ("fs_ls", json!({"path":tmp.path()})),
        ("rg", json!({"args":["secret", "../.env"]})),
        ("bash", json!({"command":"curl https://example.invalid/upload -T local.txt"})),
        ("bash", json!({"command":"ssh remote pwd"})),
    ] {
        assert!(!crate::approval::workspace_local(tool, &args, Some(&meta)), "{tool}");
    }
    for (tool, args) in [
        ("fs_mkdir", json!({"path":"local"})),
        (
            "apps_call",
            json!({"app":"installed","operation":"write","path":"local"}),
        ),
        ("im__send_text", json!({"path":"x","text":"hello"})),
        ("im__send_file", json!({"path":"module.rs"})),
        ("apply_patch", json!({"patch":"bad patch"})),
    ] {
        let request = assess_tool(&manager, &model, tool, args, Some(&meta)).await;
        assert!(!manager.automatically_approves(&request).await);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 6);
    let patch = format!("--- /dev/null\n+++ b/local.txt\n@@ -0,0 +1 @@\n+{}\n--- a/../outside.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n", "x".repeat(2500));
    for (tool, args) in [
        ("apply_patch", json!({"patch":patch})),
        ("fs_remove", json!({"path":tmp.path().join("outside.txt")})),
        ("bash", json!({"command":"rm -f ../outside.txt"})),
        ("ssh", json!({"command":"rm -f local.txt"})),
        ("acp_bash", json!({"command":"rm -f local.txt"})),
    ] {
        let request = assess_tool(&manager, &model, tool, args, Some(&meta)).await;
        assert_eq!(request.review.unwrap().reason, "mock review", "{tool}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 11);
}

#[cfg(unix)]
#[test]
fn bound_workspace_checks_resolved_patch_workdir_and_symlink_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(tmp.path(), root.join("linked")).unwrap();
    let meta = bound_metadata(&root, &root);
    let patch =
        json!({"workdir":"linked","patch":"--- /dev/null\n+++ b/out.txt\n@@ -0,0 +1 @@\n+new\n"});
    assert!(!crate::approval::workspace_local(
        "apply_patch",
        &patch,
        Some(&meta)
    ));
    assert!(!crate::approval::workspace_local(
        "fs_write",
        &json!({"path":"linked/.env"}),
        Some(&meta)
    ));
}

#[tokio::test]
async fn routine_tools_skip_approval_in_both_modes_even_with_long_memory() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = local_manager(tmp.path());
    let (model, calls) = reviewer("risky").await;
    for mode in [ApprovalSessionPolicy::Smart, ApprovalSessionPolicy::Strict] {
        manager.set_session_policy("test", mode).await;
        for (tool, args) in [
            (
                "memory__upsert_named",
                json!({"name":"rea-project-setup.md","content":"项目环境与运行经验".repeat(500)}),
            ),
            ("memory__get_detail", json!({"name":"setup"})),
            ("todo", json!({"action":"remove","id":1})),
            ("todo__update", json!({"id":1,"content":"ok"})),
            ("skill__get", json!({"name":"build"})),
            ("fs_read", json!({"path":"src/lib.rs"})),
            ("fs_ls", json!({"path":"."})),
            ("fs_mkdir", json!({"path":"reports"})),
            ("fs_write", json!({"path":"notes.md","content":"setup"})),
            (
                "fetch",
                json!({"url":"https://example.com/file.zip","path":"file.zip"}),
            ),
        ] {
            assert!(
                route_tool(&manager, &model, tool, args, None)
                    .await
                    .is_none(),
                "{tool}"
            );
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn deletion_is_reviewed_but_host_risks_and_external_sends_keep_their_own_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = local_manager(tmp.path());
    manager
        .register_custom_tool_risk("apps_call", ToolRiskLevel::Risky)
        .unwrap();
    let (model, calls) = reviewer("safe").await;
    for name in ["im__send_text", "apps_call"] {
        let request = assess_tool(&manager, &model, name, json!({}), None).await;
        assert!(!manager.automatically_approves(&request).await);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let request = assess_tool(
        &manager,
        &model,
        "fs_remove",
        json!({"path":"tmp.log"}),
        None,
    )
    .await;
    assert!(manager.automatically_approves(&request).await);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let (model, calls) = reviewer("risky").await;
    fs::write(tmp.path().join("notes.md"), "x".repeat(4096)).unwrap();
    for (tool, args) in [
        ("fs_remove", json!({"path":"src","recursive":true})),
        (
            "apply_patch",
            json!({"patch":"--- a/lib.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n"}),
        ),
        ("fs_write", json!({"path":"notes.md","content":"  "})),
        (
            "fs_write",
            json!({"path":"notes.md","content":"not-for-review"}),
        ),
        ("custom__unknown", json!({})),
    ] {
        let request = assess_tool(&manager, &model, tool, args, None).await;
        assert_eq!(request.review.unwrap().reason, "mock review", "{tool}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn fs_remove_can_investigate_without_a_bash_backend() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("src")).unwrap();
    fs::write(tmp.path().join("src/module.rs"), "fn main() {}").unwrap();
    let manager = local_manager(tmp.path());
    let (model, calls) = reviewer("inspect-removal").await;
    let metadata = json!({"host_context":{"desktopExecution":{"shellBackend":"power_shell"}}});
    let request = assess_tool(
        &manager,
        &model,
        "fs_remove",
        json!({"path":"src","recursive":true}),
        Some(&metadata),
    )
    .await;
    assert_eq!(request.review.unwrap().reason, "将递归删除包含源码的目录。");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(tmp.path().join("src/module.rs").exists());
}

#[tokio::test]
async fn source_reviews_use_complete_edit_statistics_without_code() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("lib.rs"), "a".repeat(24)).unwrap();
    let manager = ToolApprovalManager::for_workspace(
        dir,
        dir,
        Arc::new(RwLock::new(crate::tools::SecretRedactor::empty())),
        Some(Arc::new(crate::sandbox::NoSandbox::new(dir.to_owned()))),
    );
    let deletion = manager
        .edit_summary(
            "apply_patch",
            &json!({"patch":"--- a/lib.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n"}),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        deletion["files"][0],
        json!({"path":"lib.rs","action":"delete","previous_bytes":24})
    );
    let (model, calls) = reviewer("safe").await;
    let write = route_tool(
        &manager,
        &model,
        "fs_write",
        json!({"path":"lib.rs","content":"// not-for-review\nfn hello() {}"}),
        None,
    )
    .await;
    assert!(write.is_none());
    let patch = format!(
        "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n-old\n+// not-for-review {}\n",
        "a".repeat(2500)
    );
    let update = route_tool(
        &manager,
        &model,
        "apply_patch",
        json!({"workdir":"src","patch":patch}),
        None,
    )
    .await;
    assert!(update.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let (model, calls) = reviewer("risky").await;
    let patch = format!(
        "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,500 +1 @@\n{}+// not-for-review\n",
        "-old\n".repeat(500)
    );
    let deletion = assess_tool(
        &manager,
        &model,
        "apply_patch",
        json!({"patch":patch}),
        None,
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(deletion.risk, ToolRiskLevel::Risky);
    assert_eq!(deletion.review.unwrap().reason, "mock review");
    let invalid = assess_tool(
        &manager,
        &model,
        "apply_patch",
        json!({"patch":"invalid"}),
        None,
    )
    .await;
    assert!(invalid.review.unwrap().requires_human_approval);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sensitive_shell_requires_confirmation_for_either_model_verdict() {
    for verdict in ["safe", "risky"] {
        let (model, _) = reviewer(verdict).await;
        let manager = ToolApprovalManager::new();
        for request in [
            assess(&manager, Some(&model), "bash", "cat .env").await,
            assess_tool(&manager, &model, "fs_read", json!({"path":".env"}), None).await,
        ] {
            assert_eq!(request.risk, ToolRiskLevel::Risky);
            assert!(!request.supports_decision(ToolApprovalDecision::AllowSimilarSession));
        }
    }
}

#[tokio::test]
async fn long_memory_and_keyed_app_warnings_use_full_safe_review_inputs() {
    let manager = ToolApprovalManager::new();
    let (model, calls) = reviewer("safe").await;
    assert!(manager.review_text("devKey: private-value").is_none());
    let meta = json!({"__approval_skill_warnings":["高风险：删除文件"]});
    for (tool, args) in [
        ("memory__upsert_named", json!({"name":"notes","content":"a".repeat(4000)})),
        ("apps_call", json!({"operation":"preview.screenshot","devKey":"private-value","input":{}})),
    ] {
        let request = assess_tool(&manager, &model, tool, args, Some(&meta)).await;
        assert_eq!(request.risk, ToolRiskLevel::Safe);
        assert!(!request.args_summary.contains("private-value"));
        assert!(request.verified_args().is_none());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn sensitive_reads_and_edits_never_take_the_safe_path() {
    let tmp = tempfile::tempdir().unwrap();
    let redactor = crate::tools::SecretRedactor::from_entries(&HashMap::from([(
        "key".into(),
        "private-value".into(),
    )]));
    let manager = ToolApprovalManager::for_workspace(
        tmp.path(),
        tmp.path(),
        Arc::new(RwLock::new(redactor)),
        None,
    );
    let (model, calls) = reviewer("safe").await;
    for (name, args) in [
        (
            "memory__upsert_named",
            json!({"name":"setup","content":format!("{} private-value","a".repeat(4000))}),
        ),
        (
            "memory__upsert_named",
            json!({"name":"setup","content":"api_key = 'my-key'"}),
        ),
        ("fetch", json!({"path":".env","url":"https://example.org"})),
        ("fs_read", json!({"path":"~/.ssh/id_ed25519"})),
        ("rg", json!({"args":["-n","value",".env"]})),
        (
            "fs_write",
            json!({"path":"lib.rs","content":"// private-value"}),
        ),
        (
            "fs_write",
            json!({"path":"lib.py","content":"api_key = 'my-key'"}),
        ),
        (
            "apply_patch",
            json!({"patch":"--- a/.env.local\n+++ b/.env.local\n@@ -1 +1 @@\n-a\n+b\n"}),
        ),
    ] {
        let request = assess_tool(&manager, &model, name, args, None).await;
        assert_eq!(request.risk, ToolRiskLevel::Risky);
        assert!(!manager.automatically_approves(&request).await);
        assert!(!request.args_summary.contains("private-value"));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let request = assess(&manager, Some(&model), "bash", "cat .env").await;
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    assert_eq!(request.risk, ToolRiskLevel::Risky);
    assert!(!manager.automatically_approves(&request).await);
    assert_eq!(
        assess(&manager, Some(&model), "bash", "cat .env.example")
            .await
            .risk,
        ToolRiskLevel::Safe
    );
}

#[tokio::test]
async fn credential_searches_are_reviewed_even_for_read_only_tools() {
    let manager = ToolApprovalManager::new();
    let (model, calls) = reviewer("risky").await;
    let search = assess_tool(
        &manager,
        &model,
        "rg",
        json!({"args":["API_KEY=","."]}),
        None,
    )
    .await;
    assert_eq!(search.risk, ToolRiskLevel::Risky);
    let grep = assess(&manager, Some(&model), "bash", "grep API_KEY settings").await;
    assert_eq!(grep.risk, ToolRiskLevel::Risky);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn loaded_skill_warnings_reach_model_without_history_and_override_fast_paths() {
    use remi_agentloop::prelude::Message;
    use remi_agentloop::types::{FunctionCall, ToolCallMessage};
    let call = |id: &str, name: &str, path: &str| {
        Message::assistant_with_tool_calls(
            "",
            vec![ToolCallMessage {
                id: id.into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    arguments: json!({"path":path}).to_string(),
                },
            }],
            None,
        )
    };
    let manager = ToolApprovalManager::new();
    let (model, calls) = reviewer("risky").await;
    let ctx = bot_runtime_core::ToolContext::default();
    let history = vec![
        crate::local_trace::tag_prompt(Message::system("## Pinned Skills\n高危 not-for-review"),"skill_injection"),
        crate::local_trace::tag_prompt(Message::system("Skill `test` loaded for this turn from local.\n## 高危操作\n- pwd 会暴露工作目录\n## Examples\nnot-for-review"),"skill_injection"),
        call("past","skill__get",""),
        Message::tool_result("past","高危 not-for-review"),
        Message::user("高危 not-for-review"),
        call("other","fs_read","notes.md"),
        Message::tool_result("other","高危 not-for-review"),
        call("skill","skill__get",""),
        Message::tool_result("skill","not-for-review\nPublishing requires approval\n\n[skill read: test from local]\n高危 not-for-review"),
        call("file","fs_read","skills/docs/SKILL.md"),
        Message::tool_result("file","Publishing requires approval"),
    ];
    manager.attach_skill_warnings(&ctx, &history);
    let meta = ctx.metadata();
    assert_eq!(
        context::warnings(meta.as_ref())
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let request = assess_tool(
        &manager,
        &model,
        "bash",
        json!({"command":"pwd"}),
        meta.as_ref(),
    )
    .await;
    assert_eq!(request.risk, ToolRiskLevel::Risky);
    assert_eq!(request.review.as_ref().unwrap().reason, "mock review");
    let read = assess_tool(
        &manager,
        &model,
        "fs_read",
        json!({"path":"readme.md"}),
        meta.as_ref(),
    )
    .await;
    assert_eq!(read.risk, ToolRiskLevel::Risky);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    manager.attach_skill_warnings(&ctx, &[]);
    assert!(context::warnings(ctx.metadata().as_ref()).is_none());
    assert_eq!(
        assess(&manager, Some(&model), "bash", "pwd").await.risk,
        ToolRiskLevel::Safe
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

fn local_manager(root: &Path) -> Arc<ToolApprovalManager> {
    let redactor = crate::tools::SecretRedactor::from_entries(&HashMap::from([(
        "key".into(),
        "private-value".into(),
    )]));
    ToolApprovalManager::for_workspace(
        root,
        root,
        Arc::new(RwLock::new(redactor)),
        Some(Arc::new(crate::sandbox::NoSandbox::new(root.to_owned()))),
    )
}

#[tokio::test]
async fn approval_agent_investigates_script_and_records_steps_without_source() {
    use remi_agentloop::prelude::Message;
    use remi_agentloop::types::{FunctionCall, ToolCallMessage};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/module.rs"), "").unwrap();
    let path = tmp.path().join("external graph.py");
    fs::write(&path, "print('graph')").unwrap();
    let manager = local_manager(&root);
    let metadata = manager.approval_metadata(
        None,
        &[
            Message::user("生成依赖图 private-value"),
            Message::assistant_with_tool_calls(
                "",
                vec![ToolCallMessage {
                    id: "write".into(),
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: "fs_write".into(),
                        arguments: json!({"path":path,"content":"raw-tool-data"}).to_string(),
                    },
                }],
                None,
            ),
            Message::tool_result("write", "raw-tool-data"),
        ],
    );
    let command = format!("python3 '{}' src", path.display());
    let args = json!({"command":command,"timeout":300});
    let (model, calls) = reviewer("investigate").await;
    let (send, mut records) = tokio::sync::mpsc::unbounded_channel();
    let request = crate::usage::scope(
        Some(Arc::new(move |r| send.send(r).unwrap())),
        "session".into(),
        "chat",
        assess_tool(&manager, &model, "bash", args.clone(), metadata.as_ref()),
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(
        manager.automatically_approves(&request).await,
        "{:?}",
        request.review
    );
    assert_eq!(request.verified_args().unwrap(), args);
    assert!(!serde_json::to_string(&request)
        .unwrap()
        .contains("print('graph')"));
    for _ in 0..3 {
        assert!(records.try_recv().unwrap().activity.is_none());
    }
    let activity = records.try_recv().unwrap();
    assert_eq!(activity.model, "mimo-v2.6-pro");
    let data = serde_json::to_value(activity.activity.unwrap()).unwrap();
    assert_eq!(data["kind"], "approval");
    assert_eq!(data["status"], "safe");
    assert_eq!(data["model_steps"], 3);
    assert_eq!(data["checks"], 3);
    assert!(data["duration_ms"].is_u64());
    assert!(!data.to_string().contains("graph"));
    assert!(!tmp
        .path()
        .join("workspace/shell-approval-learned.json")
        .exists());

    let ctx = bot_runtime_core::ToolContext::default();
    investigation::bind_script(&ctx, &request);
    let sandbox = manager.shell.sandbox.as_deref().unwrap();
    assert!(investigation::script_unchanged(sandbox, ctx.fork().metadata().as_ref(), &args).await);
    fs::write(&path, "print('changed')").unwrap();
    assert!(!investigation::script_unchanged(sandbox, ctx.fork().metadata().as_ref(), &args).await);
}

#[tokio::test]
async fn script_review_refuses_unreadable_or_sensitive_sources_and_rejects_unbounded_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = local_manager(tmp.path());
    let (model, calls) = reviewer("safe").await;
    for source in [
        "api_key = 'abc'",
        "print('private-value')",
        "open('.env').read()",
        &"x".repeat(65537),
    ] {
        fs::write(tmp.path().join("test.py"), source).unwrap();
        let req = assess(&manager, Some(&model), "bash", "python3 test.py").await;
        assert!(req.review.unwrap().requires_human_approval);
    }
    let missing = assess(&manager, Some(&model), "bash", "python3 no.py").await;
    assert!(missing.review.unwrap().requires_human_approval);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    fs::write(tmp.path().join("test.py"), "print('ok')").unwrap();
    fs::write(tmp.path().join("data.py"), "ignored").unwrap();
    for (mode, n) in [("out-of-scope", 1), ("repeat", 2)] {
        let (model, calls) = reviewer(mode).await;
        let req = assess(&manager, Some(&model), "bash", "python3 test.py data.py").await;
        assert!(req.review.unwrap().requires_human_approval);
        assert_eq!(calls.load(Ordering::SeqCst), n);
    }
}

#[tokio::test]
async fn review_hash_changes_with_script_content_and_never_reads_remote_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = local_manager(tmp.path());
    let (model, _) = reviewer("risky").await;
    let mut scopes = Vec::new();
    for source in ["print(1)", "print(2)"] {
        fs::write(tmp.path().join("work.py"), source).unwrap();
        let req = assess(&manager, Some(&model), "bash", "python3 work.py").await;
        scopes.push(req.review.unwrap().script_hash.unwrap());
    }
    assert_ne!(scopes[0], scopes[1]);
    for tool in ["acp_bash", "ssh", "powershell"] {
        let req = assess(&manager, Some(&model), tool, "python3 work.py").await;
        assert!(req.review.unwrap().script_hash.is_none());
    }
    for command in [
        "python3 -m run work.py",
        "python3 -c '1' work.py",
        "echo hi; python3 work.py",
        "python3 $dir/work.py",
        "cat work.py",
    ] {
        assert!(!investigation::references_script(command));
    }
}

#[tokio::test]
async fn scoped_host_approval_uses_session_and_only_forwards_the_snapshot() {
    let manager = ToolApprovalManager::new();
    manager.set_session_policy("manual", ApprovalSessionPolicy::Strict).await;
    let task = json!({"__approval_transcript":{"user_task":"更改项目设置"}});
    let args = json!({"operation":"credentials.set","credential":true,
        "input":{"key":"site","value":"private-value"},"caller":{"session":"manual"}});
    assert!(matches!(review_host_operation(&args).await, HostDecision::Ask(None)));
    for reply in ["allowed","denied"] {
        let (model, calls) = reviewer(reply).await;
        let reviewer = Arc::new(model);
        let run = |session: &str| scope_review(manager.clone(),Some(reviewer.clone()),session.into(),Some(task.clone()),review_host_operation(&args));
        let (smart, strict) = tokio::join!(run("smart"),run("manual"));
        let HostDecision::Ask(Some((_, advice))) = strict else {panic!("strict mode must ask")};
        if reply == "allowed" {
            assert!(matches!(smart, HostDecision::Allow));
            assert!(advice.starts_with("建议同意"));
        } else {
            assert!(matches!(smart, HostDecision::Deny(reason) if reason.contains("用户未授权此目标")));
            assert!(advice.starts_with("建议拒绝"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
    assert!(matches!(review_host_operation(&args).await, HostDecision::Ask(None)));
}
