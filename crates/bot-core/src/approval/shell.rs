//! Shell routing is separate from static risk classification. In particular,
//! Destructive matches must never be learned, even after repeated safe verdicts.
use super::*;
use crate::tools::SharedRedactor;
use serde_json::json;
use std::path::Path;

mod stats;
#[cfg(test)]
mod tests;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    rules: Vec<Rule>,
    learn_after: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    workspace: PathBuf,
    tool: String,
    command: String,
    action: Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Allow,
    Review,
}

#[derive(Default)]
pub(super) struct ShellPolicy {
    pub(super) redactor: Option<SharedRedactor>,
    pub(super) sandbox: Option<Arc<dyn crate::sandbox::Sandbox>>,
    config: Config,
    learned: stats::LearnedRules,
    workspace: PathBuf,
}

impl std::fmt::Debug for ShellPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellPolicy")
            .field("rules", &self.config.rules.len())
            .finish_non_exhaustive()
    }
}

impl ShellPolicy {
    pub(super) fn load(data_dir: &Path, workspace: &Path, redactor: SharedRedactor) -> Self {
        let config = match std::fs::read(data_dir.join("shell-approval.yaml")) {
            Ok(bytes) => serde_yaml::from_slice::<Config>(&bytes).unwrap_or_else(|err| {
                tracing::warn!(
                    line = ?err.location().map(|l| l.line()),
                    "invalid shell-approval.yaml, ignoring custom rules and disabling learning"
                );
                Config {
                    learn_after: Some(0),
                    ..Config::default()
                }
            }),
            Err(err) => {
                if err.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(%err, "could not read shell-approval.yaml");
                    return Self {
                        redactor: Some(redactor),
                        ..Self::default()
                    };
                }
                Config::default()
            }
        };
        Self {
            learned: stats::LearnedRules::load(data_dir, config.learn_after.unwrap_or(5)),
            config,
            redactor: Some(redactor),
            workspace: workspace.into(),
            sandbox: None,
        }
    }

    pub(super) fn workspace<'a>(&'a self, metadata: Option<&'a Value>) -> &'a Path {
        crate::sandbox::execution_metadata(metadata)
            .and_then(|scope| scope["workspace"].as_str())
            .map(Path::new)
            .unwrap_or(&self.workspace)
    }

    fn action(&self, workspace: &Path, tool: &str, command: &str) -> Option<Action> {
        self.config
            .rules
            .iter()
            .filter(|r| r.tool == tool && r.workspace == workspace && r.command == command)
            .map(|r| r.action)
            .max_by_key(|action| match action {
                Action::Allow => 0,
                Action::Review => 1,
            })
    }
}

pub(crate) fn is_shell_command(tool: &str, args: &Value) -> bool {
    match tool {
        "ssh" => {
            shell_command_arg(args).is_some()
                || args["pid"].as_str().is_none_or(|s| s.trim().is_empty())
        }
        "bash" | "workspace_bash" | "acp_bash" | "powershell" => true,
        _ => false,
    }
}

// Restrict direct expansion to well-known environment metadata. A full
// dump can include inherited credentials outside the runtime's secret store.
fn ordinary_variable(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "PATH",
        "HOME",
        "PWD",
        "USER",
        "USERNAME",
        "USERPROFILE",
        "SHELL",
        "TERM",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "OS",
        "SYSTEMROOT",
        "APPDATA",
        "LOCALAPPDATA",
        "PATHEXT",
        "COMSPEC",
        "PROCESSOR_ARCHITECTURE",
        "JAVA_HOME",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "GOPATH",
        "GOROOT",
        "NODE_ENV",
        "VIRTUAL_ENV",
        "CONDA_PREFIX",
        "WSL_DISTRO_NAME",
    ];
    NAMES.contains(&name)
}

pub(super) fn ordinary_bash_environment(command: &str) -> bool {
    let command = command.trim();
    if command == "compgen -e" {
        return true;
    }
    if let Some(names) = command.strip_prefix("printenv ") {
        return !names.is_empty()
            && !names.contains(['\n', '\r'])
            && names.split_ascii_whitespace().all(ordinary_variable);
    }
    let Some(arg) = command.strip_prefix("echo ") else {
        return false;
    };
    let arg = arg
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(arg);
    arg.strip_prefix("${")
        .and_then(|s| s.strip_suffix('}'))
        .or_else(|| arg.strip_prefix('$'))
        .is_some_and(ordinary_variable)
}

// One native cmdlet with literal filesystem arguments. PowerShell has its
// own providers, redirections and expressions, so never parse it as Bash.
pub(super) fn readonly_powershell(command: &str) -> bool {
    let upper = command.trim().to_ascii_uppercase();
    if upper == "GET-CHILDITEM ENV: -NAME"
        || ["$ENV:", "GET-ITEM ENV:", "GET-CONTENT ENV:", "TEST-PATH ENV:"]
            .iter().any(|prefix| upper.strip_prefix(prefix).is_some_and(ordinary_variable))
    {
        return true;
    }
    if context::sensitive_target(command)
        || !command
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._-/\\:'".contains(&b))
    {
        return false;
    }
    let command = command.to_ascii_lowercase();
    let Some((cmd, rest)) = command.trim().split_once(' ') else {
        return matches!(
            command.trim(),
            "get-location" | "get-date" | "get-childitem" | "get-process"
        );
    };
    if !matches!(
        cmd,
        "get-childitem" | "get-item" | "get-content" | "test-path" | "resolve-path"
    ) {
        return false;
    }
    let mut has_path = false;
    for value in rest.split_ascii_whitespace() {
        if matches!(
            value,
            "-path" | "-literalpath" | "-file" | "-directory" | "-name" | "-force"
        ) {
            continue;
        }
        let path = value
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .unwrap_or(value);
        let path = path.replace('\\', "/");
        if path.ends_with('.') && path != "." && path != ".." {
            return false;
        }
        let local_drive = path.as_bytes().get(1..3) == Some(b":/")
            && path.as_bytes()[0].is_ascii_alphabetic()
            && !path[2..].contains(':');
        if has_path
            || path.is_empty()
            || path.contains('\'')
            || path.starts_with('-')
            || path.starts_with("//")
            || (path.contains(':') && !local_drive)
        {
            return false;
        }
        has_path = true;
    }
    has_path || cmd == "get-childitem"
}

pub(super) fn assessment(risk: ToolRiskLevel) -> ToolRiskAssessment {
    match risk {
        ToolRiskLevel::Safe => ToolRiskAssessment::Known(risk),
        ToolRiskLevel::Risky => ToolRiskAssessment::NeedsModelReview {
            reason: "No read-only shell rule matched.".into(),
        },
    }
}

// Configured low-risk exceptions are exact, single, local invocations.
// Never apply a workspace exception to another host or a persistent shell.
fn configurable(tool: &str, args: &Value, command: &str) -> bool {
    matches!(tool, "bash" | "workspace_bash" | "powershell")
        && args.get("named").is_none_or(Value::is_null)
        && !command.is_empty()
        && command.len() <= 256
        && command
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" -_.".contains(&b))
        && command
            .split_ascii_whitespace()
            .next()
            .is_some_and(|s| s.as_bytes()[0].is_ascii_alphabetic())
}

fn redact(value: &mut Value, guard: &crate::tools::SecretRedactor) {
    match value {
        Value::String(s) => *s = guard.redact(s),
        Value::Object(fields) => fields.values_mut().for_each(|v| redact(v, guard)),
        Value::Array(values) => values.iter_mut().for_each(|v| redact(v, guard)),
        _ => (),
    }
}

impl ToolApprovalManager {
    // Check the original values, including text past the card preview, without
    // serializing, copying or hashing normal calls just to skip approval.
    pub(crate) fn contains_registered_secret(&self, args: &Value) -> bool {
        fn contains(value: &Value, guard: &crate::tools::SecretRedactor) -> bool {
            match value {
                Value::String(text) => guard.contains_secret(text),
                Value::Array(items) => items.iter().any(|item| contains(item, guard)),
                Value::Object(fields) => fields.values().any(|item| contains(item, guard)),
                _ => false,
            }
        }
        self.shell.redactor.as_ref().is_some_and(|redactor| {
            redactor.read().map_or(true, |guard| contains(args, &guard))
        })
    }

    pub(crate) fn redact_for_review(
        &self,
        request: &mut ToolApprovalRequest,
        args: &Value,
    ) -> bool {
        let mut masked = false;
        // The reviewer may use a different provider from the main agent.
        // Redact configured credentials before serializing or truncating the command.
        if let Some(redactor) = &self.shell.redactor {
            request.args_summary = match redactor.read() {
                Ok(guard) if args.is_null() => guard.redact(&request.args_summary),
                Ok(guard) => {
                    let mut sanitized = args.clone();
                    redact(&mut sanitized, &guard);
                    masked = sanitized != *args;
                    approval_args(&request.tool_name, &sanitized)
                }
                Err(_) => {
                    masked = true;
                    "[redacted]".into()
                }
            };
        }
        masked
    }

    pub(crate) async fn review_shell(
        &self,
        request: &mut ToolApprovalRequest,
        args: &Value,
        metadata: Option<&Value>,
        reviewer: Option<&ModelApprovalReviewer>,
    ) {
        self.redact_for_review(request, args);
        if self.session_policy(&request.session_id).await == ApprovalSessionPolicy::AllowAll {
            // Keep the request so the executor binds any write grant to this exact call.
            return;
        }
        let tool = &request.tool_name;
        let command = shell_command_arg(args).unwrap_or_default();
        let sensitive = context::sensitive_target(command);
        let script = investigation::references_script(command);
        let workspace = self.shell.workspace(metadata);
        let action = self.shell.action(workspace, tool, command);
        let declared = self.custom_tool_risk(tool, args, metadata);
        let risk = classify_tool_risk(tool, args);
        // Unknown commands (including learned exceptions) still need the
        // model to interpret free-form warnings. Scope the built-in fast path.
        let warned = context::shell_credential_query(command)
            || (context::warnings(metadata).is_some()
                && (risk != ToolRiskLevel::Safe || context::warning_applies(metadata, tool, args)));
        let complete = request.verified_args().is_some() && !command.trim().is_empty();
        // A request for extra writes must not inherit a read-only verdict
        // or a learned allowance for the same command text.
        let extra_writes = args.get("write_dirs").is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()));
        let high = extra_writes || is_destructive_shell_command(command) || declared == Some(ToolRiskLevel::Risky);
        // A high-risk match always goes to the reviewer, even after repeated
        // low verdicts. Only genuine misses participate in learning.
        let learn_key = if complete
            && !script
            && !sensitive
            && !warned
            && !high
            && risk == ToolRiskLevel::Risky
            && action.is_none()
            && declared.is_none()
            && self.shell.learned.enabled()
        {
            reviewer.map(|model| {
                let session = args["named"].as_str().map(|_| &request.session_id);
                command_key(
                    tool,
                    &json!([
                        workspace,
                        request.command_key,
                        request.app_id,
                        session,
                        model.model()
                    ]),
                )
            })
        } else {
            None
        };
        let fast_path = match action {
            Some(Action::Review) => None,
            Some(Action::Allow) if configurable(tool, args, command) => {
                Some("命中当前工作区的精确允许规则。")
            }
            None if risk == ToolRiskLevel::Safe => Some("命中内置只读命令规则。"),
            None if learn_key
                .as_ref()
                .is_some_and(|key| self.shell.learned.contains(key)) =>
            {
                Some("该命令已连续多次被审查模型判为无风险。")
            }
            _ => None,
        };
        if let Some(reason) = fast_path
            .filter(|_| complete && !high && !sensitive && !warned && !script && declared.is_none())
        {
            request.risk = ToolRiskLevel::Safe;
            let mut review = review_tool_risk(tool, &request.args_summary, request.risk);
            review.reason = reason.into();
            request.review = Some(review);
            return;
        }
        let reason = if extra_writes {
            "Review the command and the requested write_dirs. These directories will be writable by the command and its children.".to_owned()
        } else if !complete {
            "The complete command could not be verified.".to_owned()
        } else if sensitive || warned {
            "Check sensitive access and applicable skill warnings.".to_owned()
        } else if action == Some(Action::Review) && !high {
            "Workspace policy requests model review.".to_owned()
        } else {
            match assessment(risk) {
                _ if high => "A destructive or privilege rule matched. Reassess all actual effects independently.".into(),
                ToolRiskAssessment::NeedsModelReview { reason } => reason,
                ToolRiskAssessment::Known(_) => "A host restriction requires model review.".into(),
            }
        };
        request.model_review_reason = Some(reason.clone());
        let finalize = |review: &mut ToolRiskReview| {
            if sensitive {
                if review.risk == ToolRiskLevel::Safe {
                    let model = review.model.take();
                    *review = context::sensitive_review(tool);
                    review.model = model;
                }
            }
            if !complete {
                review.reason = if review.risk == ToolRiskLevel::Safe {
                    "命令参数不完整或已脱敏，无法核验完整操作，需人工确认。".into()
                } else {
                    format!("命令参数不完整或已脱敏，需人工核对。{}", review.reason)
                };
                review.risk = ToolRiskLevel::Risky;
                review.requires_human_approval = true;
            }
        };
        let review = match reviewer {
            Some(reviewer) => {
                reviewer
                    .review_with_context(request, metadata, Some(self), finalize)
                    .await
            }
            None => ToolRiskReview {
                risk: ToolRiskLevel::Risky,
                reason: "未配置审查模型，需人工确认。".into(),
                concerns: vec![],
                model: None,
                low_probability: None,
                decision: None,
                requires_human_approval: true,
                evidence_key: None,
                script_hash: None,
            },
        };
        if let Some(key) = learn_key.filter(|_| review.evidence_key.is_none()) {
            self.shell.learned.record(key, tool, &review).await;
        }
        tracing::info!(tool, rule = reason, model = ?review.model, risk = ?review.risk, human = review.requires_human_approval, "shell_approval.reviewed");
        request.risk = review.risk;
        request.review = Some(review);
    }
}
