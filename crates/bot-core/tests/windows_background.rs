#![cfg(windows)]

use bot_core::background_process::{std_command, tokio_command};
use bot_core::hooks::{HookContext, HookEventName, HookManager, HookSource, HookTextFormat};
use serde_json::json;

const PROBE: &str = r#"Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public class Probe { [DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow(); }'; [Console]::Write([Probe]::GetConsoleWindow().ToInt64()); [Console]::Error.Write('stderr-ok'); exit 7"#;

fn verify(output: std::process::Output) {
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "0");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "stderr-ok");
}

#[test]
fn std_child_preserves_output_and_exit_code_without_console() {
    verify(
        std_command("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", PROBE])
            .output()
            .unwrap(),
    );
}

#[tokio::test]
async fn tokio_child_preserves_output_and_exit_code_without_console() {
    verify(
        tokio_command("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", PROBE])
            .output()
            .await
            .unwrap(),
    );
}

#[test]
fn cmd_descendant_preserves_pipes_without_allocating_console() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("nested console probe.ps1");
    std::fs::write(&script, PROBE).unwrap();
    let mut command = std_command("cmd.exe");
    use std::os::windows::process::CommandExt;
    command.args(["/D", "/S", "/C"]).raw_arg(format!(
        "\"powershell.exe -NoProfile -NonInteractive -File \"{}\"\"",
        script.display()
    ));
    verify(command.output().unwrap());
}

#[tokio::test]
async fn real_hooks_remain_trust_gated_and_repeated_turns_have_no_console() {
    let temp = tempfile::tempdir().unwrap();
    let script = temp.path().join("hook console probe.ps1");
    let record = temp.path().join("console-handles.txt");
    // Use only generated test data; never discover user hooks or credentials.
    let command = PROBE.split("[Console]::Write").next().unwrap();
    std::fs::write(&script, format!(
        "{command} Add-Content -LiteralPath '{}' -Value ([Probe]::GetConsoleWindow().ToInt64()); exit 0",
        record.display().to_string().replace('\'', "''")
    )).unwrap();
    let handler = json!([{"hooks": [{"type": "command", "commandWindows": format!(
        "powershell.exe -NoProfile -NonInteractive -File \"{}\"", script.display()
    )}]}]);
    let manager = HookManager::with_sources(
        temp.path().into(),
        temp.path().join("data"),
        false,
        vec![HookSource::Text {
            id: "isolated-console-test".into(),
            format: HookTextFormat::Json,
            text:
                json!({"SessionStart": handler, "UserPromptSubmit": handler, "PreToolUse": handler})
                    .to_string(),
        }],
    )
    .unwrap();
    let context = HookContext {
        session_id: "isolated".into(),
        app_id: None,
        transcript_path: None,
        cwd: temp.path().into(),
        model: None,
        turn_id: None,
        permission_mode: None,
    };
    manager
        .run(HookEventName::UserPromptSubmit, None, &context, json!({}))
        .await;
    assert!(!record.exists(), "untrusted test hook must not execute");
    let statuses = manager.statuses().await;
    assert_eq!(statuses.len(), 3);
    for status in statuses {
        assert!(manager.trust(&status.hash).await.unwrap());
    }
    for event in [
        HookEventName::SessionStart,
        HookEventName::UserPromptSubmit,
        HookEventName::PreToolUse,
    ] {
        let outcome = manager.run(event, None, &context, json!({})).await;
        assert!(!outcome.failed, "{:?}", outcome.reason);
    }
    let handles = std::fs::read_to_string(record).unwrap();
    assert_eq!(handles.lines().collect::<Vec<_>>(), ["0", "0", "0"]);
}
