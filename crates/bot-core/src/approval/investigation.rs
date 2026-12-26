//! The reviewer may request facts by index. It has no terminal, file-writing
//! API, network client or ability to supply an arbitrary path.
use super::*;
use crate::{sandbox::Sandbox, usage::ApprovalMeter};
use serde_json::json;
use std::{path::Path, time::Duration};
use tokio::io::AsyncReadExt;

const MAX_CHECKS: u32 = 3;
const MAX_SCRIPT_BYTES: u64 = 64 * 1024;
const CHECK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Deserialize, Copy, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Stat,
    List,
    ReadScript,
}

#[derive(Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct Check {
    target: usize,
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckRequest {
    inspect: Inspection,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Inspection {
    File(Check),
    History(history::Lookup),
}

#[derive(Serialize)]
struct Target {
    path: String,
    script: bool,
}

// A Windows desktop runs Bash via its WSL shim. Do not accidentally
// resolve /mnt/e/... as <current Windows drive>:\mnt\e\... .
fn wsl_drive_path(path: &str) -> Option<String> {
    let (drive, tail) = path.strip_prefix("/mnt/")?.split_once('/')?;
    if drive.len() != 1
        || !drive.as_bytes()[0].is_ascii_lowercase()
        || tail
            .split('/')
            .any(|p| p == ".." || p.ends_with(['.', ' ']))
        || tail.contains([':', '\\'])
    {
        return None;
    }
    Some(format!("{}:/{}", drive.to_ascii_uppercase(), tail))
}

async fn resolve(sandbox: &dyn Sandbox, target: &Target, wsl: bool) -> Option<PathBuf> {
    let translated;
    let path = if cfg!(windows) && sandbox.kind() == "no_sandbox" && target.path.starts_with('/') {
        if !wsl {
            return None;
        }
        translated = wsl_drive_path(&target.path)?;
        &translated
    } else {
        &target.path
    };
    sandbox.inspection_path(path, target.script).await.ok()
}

fn wsl_backend(metadata: Option<&Value>) -> bool {
    crate::sandbox::execution_metadata(metadata).is_some_and(|s| s["shellBackend"] == "wsl_bash")
}

fn script_extension(path: &str) -> bool {
    matches!(
        Path::new(path).extension().and_then(|s| s.to_str()),
        Some(
            "py" | "pyw"
                | "sh"
                | "bash"
                | "zsh"
                | "js"
                | "mjs"
                | "cjs"
                | "ts"
                | "rb"
                | "pl"
                | "php"
                | "ps1"
        )
    )
}

fn literal(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with(['-', '~'])
        && !path.starts_with("//")
        && !path.contains(['$', '`', '*', '?', '[', ']', '{', '}', '\\', ':', '\0'])
        && !context::sensitive_target(path)
}

// Only the actual script operand qualifies for content access. In particular
// python -c, python -m, heredocs, shell expansions and data arguments do not.
fn operands(command: &str) -> Vec<Target> {
    if command_has_non_readonly_shell_syntax(command)
        || split_readonly_shell_segments(command).len() != 1
    {
        return vec![];
    }
    let Some(words) = shlex::split(command) else {
        return vec![];
    };
    let Some((exe, args)) = words.split_first() else {
        return vec![];
    };
    let name = Path::new(exe)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let python = name == "python"
        || name == "python3"
        || name
            .strip_prefix("python3.")
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
    let interpreter = python
        || matches!(
            name,
            "node" | "nodejs" | "bash" | "sh" | "zsh" | "ruby" | "perl" | "php" | "pwsh" | "tsx"
        );
    let mut targets = vec![];
    if interpreter {
        let mut rest = args;
        if python {
            while rest.first().is_some_and(|flag| {
                matches!(
                    flag.as_str(),
                    "-u" | "-B" | "-I" | "-E" | "-s" | "-S" | "-O" | "-OO"
                )
            }) {
                rest = &rest[1..];
            }
        }
        if rest.first().is_some_and(|a| a == "--") {
            rest = &rest[1..];
        }
        let Some(path) = rest.first() else {
            return vec![];
        };
        if !literal(path) || !script_extension(path) {
            return vec![];
        }
        targets.push(Target {
            path: path.clone(),
            script: true,
        });
    } else if exe.contains('/') && script_extension(exe) && literal(exe) {
        targets.push(Target {
            path: exe.clone(),
            script: true,
        });
    }
    for arg in args {
        if targets.len() >= 12 {
            break;
        }
        if literal(arg) && !targets.iter().any(|t| t.path == *arg) {
            targets.push(Target {
                path: arg.clone(),
                script: false,
            });
        }
    }
    targets
}

pub(super) fn references_script(command: &str) -> bool {
    operands(command).iter().any(|t| t.script)
}

#[derive(Default)]
pub(super) struct Investigation<'a> {
    manager: Option<&'a ToolApprovalManager>,
    wsl: bool,
    sandbox: Option<Arc<dyn Sandbox>>,
    targets: Vec<Target>,
    observations: Vec<Value>,
    checks: Vec<Check>,
    history: Option<Value>,
    lookups: Vec<history::Lookup>,
    script_hash: Option<String>,
}

impl<'a> Investigation<'a> {
    pub fn new(
        manager: Option<&'a ToolApprovalManager>,
        request: &ToolApprovalRequest,
        metadata: Option<&Value>,
    ) -> Self {
        let Some(manager) = manager else {
            return Self::default();
        };
        let Some(base) = &manager.shell.sandbox else {
            return Self::default();
        };
        let Some(args) = request.verified_args() else {
            return Self::default();
        };
        if !args["named"].is_null()
            || !args["cwd"].is_null()
            || !args["host"].is_null()
            || (is_shell_command(&request.tool_name, &args)
                && crate::sandbox::execution_metadata(metadata)
                    .is_some_and(|s| s["shellBackend"] == "power_shell"))
        {
            return Self::default();
        }
        let targets = match request.tool_name.as_str() {
            "bash" | "workspace_bash" => operands(shell_command_arg(&args).unwrap_or_default()),
            "fs_read" | "fs_ls" | "fs_remove" | "fs_mkdir" => args["path"]
                .as_str()
                .filter(|p| literal(p))
                .map(|path| {
                    vec![Target {
                        path: path.into(),
                        script: false,
                    }]
                })
                .unwrap_or_default(),
            _ => vec![],
        };
        Self {
            manager: Some(manager),
            wsl: wsl_backend(metadata),
            sandbox: Some(crate::sandbox::for_execution(base, metadata)),
            targets,
            ..Self::default()
        }
    }

    pub fn state(&self) -> Value {
        json!({
            "targets": self.targets,
            "observations": self.observations,
            "remaining": MAX_CHECKS as usize - self.checks.len(),
            "history": self.history,
            "history_remaining": self.history.as_ref().map_or(0, |_| history::MAX_LOOKUPS - self.lookups.len()),
        })
    }

    async fn inspect(
        &mut self,
        check: Check,
        meter: &mut ApprovalMeter,
    ) -> Result<(), ToolRiskReview> {
        let Some(target) = self.targets.get(check.target) else {
            return Err(review_failure("调查目标未包含在本次操作中，需人工确认。"));
        };
        if self.checks.len() >= MAX_CHECKS as usize
            || self.checks.contains(&check)
            || (check.operation == Operation::ReadScript && !target.script)
        {
            return Err(review_failure(
                "审批调查重复、超限或超出只读范围，需人工确认。",
            ));
        }
        let sandbox = self.sandbox.as_deref().unwrap();
        let manager = self.manager.unwrap();
        meter.checks += 1;
        let result = tokio::time::timeout(CHECK_TIMEOUT, async {
            let path = resolve(sandbox, target, self.wsl).await?;
            if context::sensitive_target(path.to_str()?)
                || ["/proc", "/sys", "/dev"]
                    .iter()
                    .any(|p| path.starts_with(p))
            {
                return None;
            }
            let stat = tokio::fs::metadata(&path).await.ok()?;
            match check.operation {
                Operation::ReadScript => {
                    if !stat.is_file()
                        || stat.len() > MAX_SCRIPT_BYTES
                        || !script_extension(path.to_str()?)
                    {
                        return None;
                    }
                    let mut body = String::new();
                    tokio::fs::File::open(path)
                        .await
                        .ok()?
                        .take(MAX_SCRIPT_BYTES + 1)
                        .read_to_string(&mut body)
                        .await
                        .ok()?;
                    if body.len() as u64 > MAX_SCRIPT_BYTES
                        || body.contains('\0')
                        || manager.review_text(&body)? != body
                        || context::sensitive_target(&body)
                    {
                        return None;
                    }
                    self.script_hash = Some(format!("{:x}", Sha256::digest(body.as_bytes())));
                    Some(json!({"source":body}))
                }
                Operation::Stat => Some(json!({"directory":stat.is_dir(), "bytes":stat.len()})),
                Operation::List => {
                    if !stat.is_dir() || target.script {
                        return None;
                    }
                    let mut dir = tokio::fs::read_dir(path).await.ok()?;
                    let mut names = vec![];
                    while let Some(entry) = dir.next_entry().await.ok()? {
                        if names.len() == 32 {
                            return Some(json!({"entries":names,"partial":true}));
                        }
                        let name = entry.file_name().to_string_lossy().into_owned();
                        names.push(if context::sensitive_target(&name) {
                            "[已隐藏]".into()
                        } else {
                            manager
                                .review_text(&name)
                                .unwrap_or_else(|| "[已隐藏]".into())
                        });
                    }
                    Some(json!({"entries":names,"partial":false}))
                }
            }
        })
        .await
        .map_err(|_| review_failure("只读调查超时，需人工确认。"))?
        .ok_or_else(|| {
            review_failure(if target.script {
                "脚本不可读、过大或可能包含敏感信息，无法安全核实完整内容，需人工确认。"
            } else {
                "无法在当前工作区内只读核实操作目标，需人工确认。"
            })
        })?;
        self.observations
            .push(json!({"check":check, "result":result}));
        self.checks.push(check);
        Ok(())
    }
}

impl ModelApprovalReviewer {
    pub(super) fn meter(&self, tool: &str, phase: &'static str) -> ApprovalMeter {
        let provider = match &self.backend {
            ApprovalReviewerBackend::Chat(profile) => crate::usage::provider(profile),
            ApprovalReviewerBackend::Jev { .. } => "jev".into(),
        };
        ApprovalMeter::new(provider, self.model(), tool, phase)
    }

    pub(super) async fn run_agent(
        &self,
        request: &ToolApprovalRequest,
        metadata: Option<&Value>,
        manager: Option<&ToolApprovalManager>,
        meter: &mut ApprovalMeter,
    ) -> Result<ToolRiskReview, ToolRiskReview> {
        // Only the executor of a local tool owns its desktop output.
        let allow_hidden = match manager {
            Some(manager) if !matches!(request.tool_name.as_str(), "desktop_operation" | "acp_bash") =>
                manager.session_policy(&request.session_id).await == ApprovalSessionPolicy::Smart,
            _ => false,
        };
        let mut investigation = Investigation::new(manager, request, metadata);
        // History is independent of local filesystem access (desktop actions,
        // SSH and ACP may have no sandbox or verifiable local paths).
        let history = self.history.view(manager);
        investigation.history = history.as_ref().map(history::View::overview);
        // The script is essential evidence, including for choice-only models.
        if investigation.targets.first().is_some_and(|t| t.script) {
            investigation
                .inspect(
                    Check {
                        target: 0,
                        operation: Operation::ReadScript,
                    },
                    meter,
                )
                .await?;
        }
        loop {
            meter.model_steps += 1;
            let mut review = match &self.backend {
                ApprovalReviewerBackend::Chat(profile) => {
                    let system = format!(
                        "{}\n{}\n{}\n{}",
                        prompts::RISK_POLICY,
                        prompts::RISK_OUTPUT,
                        if allow_hidden { prompts::HIDDEN_OUTPUT } else { "" },
                        prompts::INVESTIGATION
                    );
                    let prompt = approval_review_prompt(request, metadata, &investigation.state());
                    let text = self.complete_review(profile, &system, &prompt).await?;
                    let value = serde_json::from_str::<Value>(&text).unwrap_or_default();
                    if value.get("inspect").is_some() {
                        let action = serde_json::from_value::<CheckRequest>(value)
                            .map_err(|_| review_failure("审批调查请求格式无效，需人工确认。"))?;
                        match action.inspect {
                            Inspection::File(check) => investigation.inspect(check, meter).await?,
                            Inspection::History(lookup) => {
                                if investigation.lookups.len() >= history::MAX_LOOKUPS
                                    || investigation.lookups.contains(&lookup)
                                {
                                    return Err(review_failure("审批历史回查重复或超出次数限制。"));
                                }
                                meter.checks += 1;
                                let result = history.as_ref().and_then(|view| view.lookup(&lookup))
                                    .ok_or_else(|| review_failure("无法在当前会话核实指定的历史消息。"))?;
                                investigation.observations.push(json!({"check":lookup,"result":result}));
                                investigation.lookups.push(lookup);
                            }
                        }
                        continue;
                    }
                    parse_review_json(&text)
                }
                ApprovalReviewerBackend::Jev {
                    profile,
                    min_low_probability,
                } => {
                    self.review_jev(
                        profile,
                        *min_low_probability,
                        request,
                        metadata,
                        &investigation.state(),
                        allow_hidden,
                    )
                    .await
                }
            };
            if !allow_hidden && review.decision == Some(ModelDecision::AllowRedacted) {
                return Err(review_failure("当前审批不支持隐藏工具结果，需人工核对。"));
            }
            if !investigation.checks.is_empty() || !investigation.lookups.is_empty() {
                review.evidence_key = Some(command_key("inspection", &investigation.state()));
            }
            review.script_hash = investigation.script_hash;
            return Ok(review);
        }
    }
}

const SCRIPT_HASHES: &str = "__approval_script_hashes";

pub(crate) fn bind_script(ctx: &bot_runtime_core::ToolContext, request: &ToolApprovalRequest) {
    let Some(hash) = request.review.as_ref().and_then(|r| r.script_hash.as_ref()) else {
        return;
    };
    let Some(key) = request.command_key.as_deref() else {
        return;
    };
    ctx.update(|state| {
        let metadata = state.metadata.get_or_insert_with(|| json!({}));
        if !metadata[SCRIPT_HASHES].is_object() {
            metadata[SCRIPT_HASHES] = json!({});
        }
        metadata[SCRIPT_HASHES][key] = json!(hash);
    });
}

// Recheck after a possible human wait or other tool calls in the same batch.
pub(crate) async fn script_unchanged(
    sandbox: &dyn Sandbox,
    metadata: Option<&Value>,
    args: &Value,
) -> bool {
    let Some(hashes) = metadata.and_then(|m| m.get(SCRIPT_HASHES)) else {
        return true;
    };
    let Some(expected) = hashes[command_key("bash", args)].as_str() else {
        return true;
    };
    let result = tokio::time::timeout(CHECK_TIMEOUT, async {
        let script = operands(shell_command_arg(args)?)
            .into_iter()
            .find(|t| t.script)?;
        let path = resolve(sandbox, &script, wsl_backend(metadata)).await?;
        if !tokio::fs::metadata(&path).await.ok()?.is_file() {
            return None;
        }
        let mut body = Vec::new();
        tokio::fs::File::open(path)
            .await
            .ok()?
            .take(MAX_SCRIPT_BYTES + 1)
            .read_to_end(&mut body)
            .await
            .ok()?;
        Some(format!("{:x}", Sha256::digest(&body)))
    })
    .await;
    matches!(result,Ok(Some(actual)) if actual == expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wsl_drive_translation_only_accepts_unambiguous_mount_paths() {
        assert_eq!(
            wsl_drive_path("/mnt/e/rea-graph-build.py").as_deref(),
            Some("E:/rea-graph-build.py")
        );
        for path in [
            "/mnt/e/../c/tool.py",
            "/mnt/e/a.py:secret.py",
            "/mnt/share/tool.py",
            "/tmp/a.py",
            "//server/a.py",
        ] {
            assert!(wsl_drive_path(path).is_none());
        }
    }

    #[tokio::test]
    async fn investigation_stays_in_executing_workspace_and_never_creates_it() {
        let dir = tempfile::tempdir().unwrap();
        let sandbox = crate::sandbox::NoSandbox::new(dir.path().join("pending"));
        assert!(sandbox.inspection_path("missing", false).await.is_err());
        assert!(!dir.path().join("pending").exists());
        std::fs::create_dir(dir.path().join("pending")).unwrap();
        std::fs::write(dir.path().join("outside.py"), "print(1)").unwrap();
        assert!(sandbox
            .inspection_path("../outside.py", false)
            .await
            .is_err());
        assert!(sandbox.inspection_path("../outside.py", true).await.is_ok());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                dir.path().join("outside.py"),
                dir.path().join("pending/link.py"),
            )
            .unwrap();
            assert!(sandbox.inspection_path("link.py", true).await.is_err());
        }
    }
}
