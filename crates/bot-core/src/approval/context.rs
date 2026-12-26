//! The approval provider can differ from the agent provider. Build bounded task
//! context and skill warnings without passing full conversation or reasoning text.
use super::*;
use remi_agentloop::prelude::{Message, Role};
use serde_json::json;
use std::collections::HashSet;

const WARNINGS: &str = "__approval_skill_warnings";

pub(crate) fn warnings(metadata: Option<&Value>) -> Option<&Value> {
    metadata?
        .get(WARNINGS)
        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
}

// Only a scoped warning may interrupt a built-in safe operation. For calls
// already going to review, keep all the excerpts so the model can interpret
// conditions we cannot infer locally. Never match text being saved as an action.
pub(crate) fn warning_applies(metadata: Option<&Value>, tool: &str, args: &Value) -> bool {
    let Some(excerpts) = warnings(metadata).and_then(Value::as_array) else {
        return false;
    };
    let warnings = excerpts
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    let mentions = |name: &str| {
        !name.is_empty()
            && warnings
                .match_indices(&name.to_ascii_lowercase())
                .any(|(i, _)| {
                    let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
                    !warnings.as_bytes()[..i].last().is_some_and(word)
                        && !warnings.as_bytes().get(i + name.len()).is_some_and(word)
                })
    };
    let any = |terms: &[&str]| terms.iter().any(|s| warnings.contains(s));
    let target = |path: &str| {
        let path = path.trim_end_matches(['/', '\\']);
        path.rsplit(['/', '\\'])
            .next()
            .is_some_and(|name| name != "." && name != ".." && mentions(name))
    };
    if mentions(tool)
        || any(&[
            "高危操作提示无法脱敏",
            "高危提示含敏感值",
            "所有工具",
            "all tools",
        ])
    {
        return true;
    }
    if let Some(command) = shell_command_arg(args).filter(|_| is_shell_command(tool, args)) {
        return any(&["所有命令", "所有 shell", "all commands", "all shell"])
            || split_readonly_shell_segments(command).iter().any(|part| {
                shlex::split(part).is_some_and(|words| {
                    words.first().is_some_and(|prog| mentions(prog))
                        || words
                            .iter()
                            .skip(1)
                            .any(|arg| !arg.starts_with('-') && target(arg))
                })
            });
    }
    if args["operation"].as_str().is_some_and(mentions) {
        return true;
    }
    match tool {
        "apply_patch" | "fs_write" | "fs_create" => {
            any(&[
                "写入文件",
                "修改文件",
                "编辑文件",
                "修改源码",
                "修改代码",
                "文件写入",
                "文件修改",
                "file edits",
                "file writes",
                "edit files",
                "write files",
            ]) || args["path"].as_str().is_some_and(target)
                || args["files"].as_array().is_some_and(|files| {
                    files
                        .iter()
                        .any(|file| file["path"].as_str().is_some_and(target))
                })
        }
        "fs_read" | "fs_ls" | "fs_mkdir" | "fetch" => {
            args["path"].as_str().is_some_and(target)
                || (tool == "fs_read" && any(&["读取文件", "文件读取", "read files", "file reads"]))
                || (tool == "fetch" && any(&["下载", "download"]))
        }
        "rg" | "search" => {
            any(&["搜索文件", "搜索代码", "code search"])
                || args["args"]
                    .as_array()
                    .is_some_and(|args| args.iter().filter_map(Value::as_str).any(target))
        }
        "web_search" => any(&["联网搜索", "web search"]),
        "memory__upsert_named" => any(&["写入记忆", "保存记忆", "修改记忆", "save memory"]),
        _ => false,
    }
}

fn warning_lines(text: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut section = None;
    for line in text.lines().map(str::trim) {
        let lower = line.to_ascii_lowercase();
        let marked = [
            "高危",
            "高风险",
            "危险操作",
            "需用户确认",
            "需要用户确认",
            "须用户确认",
            "需用户授权",
            "用户明确同意",
            "用户明确授权",
            "需用户批准",
            "须确认",
            "需要确认",
            "requires confirmation",
            "must confirm",
            "high_risk",
            "must ask",
            "ask for confirmation",
            "ask the user before",
            "需确认",
            "需要审批",
            "必须征得",
            "high-risk",
            "high risk",
            "dangerous",
            "requires approval",
            "require approval",
            "explicit confirmation",
            "explicit approval",
            "destructive operation",
        ]
        .iter()
        .any(|word| lower.contains(word));
        if line.starts_with("[skill read:") {
            break;
        }
        if line.is_empty() {
            if section == Some(0) {
                section = None;
            }
            continue;
        }
        let depth = line.bytes().take_while(|&c| c == b'#').count();
        if depth > 0 {
            if section.is_none_or(|level| level == 0 || depth <= level) {
                section = marked.then_some(depth);
            }
        } else if marked && section.is_none() && line.trim_end_matches('*').ends_with([':', '：'])
        {
            section = Some(0);
        }
        if marked || section.is_some() {
            result.push(line);
        }
    }
    result
}

fn skill_excerpts(messages: &[Message]) -> Vec<String> {
    let mut calls = HashSet::new();
    let mut excerpts = Vec::new();
    // Injected skills precede the user message. Ignore old tool results and
    // the pinned catalog, which describes skills that may never be loaded.
    let start = messages
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    for (index, message) in messages.iter().enumerate() {
        if index < start && message.role != Role::System {
            continue;
        }
        match message.role {
            Role::Assistant => {
                for call in message.tool_calls.iter().flatten() {
                    let f = &call.function;
                    if f.name == "skill__get"
                        || (f.name == "fs_read"
                            && serde_json::from_str::<Value>(&f.arguments).is_ok_and(|args| {
                                args["path"].as_str().is_some_and(|path| {
                                    path.rsplit(['/', '\\'])
                                        .next()
                                        .is_some_and(|s| s.eq_ignore_ascii_case("SKILL.md"))
                                })
                            }))
                    {
                        calls.insert(call.id.as_str());
                    }
                }
                continue;
            }
            Role::Tool
                if message
                    .tool_call_id
                    .as_deref()
                    .is_some_and(|id| calls.remove(id)) => {}
            Role::System
                if message
                    .metadata
                    .as_ref()
                    .is_some_and(|m| m["trace_prompt_origin"] == "skill_injection") => {}
            _ => continue,
        }
        let text = message.content.text_content();
        if message.role == Role::System && !text.starts_with("Skill `") {
            continue;
        }
        let excerpt = warning_lines(&text)
            .into_iter()
            .map(|line| {
                if contains_secret(line) {
                    "高危提示含敏感值，需人工确认。"
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !excerpt.is_empty() && !excerpts.contains(&excerpt) {
            excerpts.push(excerpt);
        }
    }
    excerpts
}

impl ToolApprovalManager {
    pub(crate) fn attach_skill_warnings(
        &self,
        ctx: &bot_runtime_core::ToolContext,
        messages: &[Message],
    ) {
        let mut excerpts = skill_excerpts(messages);
        if let Some(redactor) = self.shell.redactor.as_ref() {
            match redactor.read() {
                Ok(guard) => excerpts
                    .iter_mut()
                    .for_each(|text| *text = guard.redact(text)),
                Err(_) if !excerpts.is_empty() => {
                    excerpts = vec!["高危操作提示无法脱敏，需人工确认。".into()]
                }
                Err(_) => {}
            }
        }
        ctx.update(|state| {
            if let Some(map) = state
                .metadata
                .get_or_insert_with(|| json!({}))
                .as_object_mut()
            {
                map.remove(WARNINGS);
                if !excerpts.is_empty() {
                    map.insert(WARNINGS.into(), json!(excerpts));
                }
            }
        });
    }

    // Build a review-only summary from the entire operation, not the truncated
    // approval card. File contents and patch bodies stay out of the request.
    pub(crate) async fn edit_summary(
        &self,
        tool: &str,
        args: &Value,
        metadata: Option<&Value>,
    ) -> Option<Value> {
        let sandbox = self
            .shell
            .sandbox
            .as_ref()
            .map(|base| crate::sandbox::for_execution(base, metadata));
        if tool == "apply_patch" {
            let mut summary = crate::tools::patch_review_summary(args)?;
            if let Some(sandbox) = sandbox {
                for file in summary["files"].as_array_mut()? {
                    if file["action"] == "delete"
                        || file["net_bytes_removed"].as_u64().unwrap_or(0) > 0
                        || file["removes_content"] == true
                    {
                        let path = file["path"].as_str()?;
                        file["previous_bytes"] =
                            json!(sandbox.metadata(path).await.ok().map(|stat| stat.len));
                    }
                }
            }
            return Some(summary);
        }
        if !matches!(tool, "fs_write" | "fs_create") {
            return None;
        }
        let path = args["path"].as_str()?;
        let content = args["content"].as_str()?;
        let previous_bytes = if let Some(sandbox) = sandbox {
            match sandbox.metadata(path).await {
                Ok(stat) => Some(stat.len),
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    None
                }
                Err(_) => return None,
            }
        } else {
            None
        };
        Some(json!({"path":path, "previous_bytes":previous_bytes,
            "new_bytes":content.len(),"new_lines":content.lines().count(),
            "empty":content.trim().is_empty()}))
    }
}

pub(crate) fn sensitive_target(text: &str) -> bool {
    let normalized = text.to_ascii_lowercase().replace('\\', "/");
    normalized
        .split(|c: char| c.is_whitespace() || "'\";|&<>=(),[]{}".contains(c))
        .any(|part| {
            let leaf = part.rsplit('/').next().unwrap_or("");
            matches!(
                leaf,
                ".env"
                    | ".netrc"
                    | ".npmrc"
                    | ".pypirc"
                    | ".git-credentials"
                    | "id_rsa"
                    | "id_ed25519"
                    | "id_ecdsa"
                    | "credentials"
                    | "credentials.json"
                    | "secrets.yaml"
                    | "secrets.json"
                    | "shadow"
                    | "kubeconfig"
            ) || (leaf.starts_with(".env.")
                && !matches!(leaf, ".env.example" | ".env.sample" | ".env.template"))
                || [".pem", ".p12", ".pfx", ".key", ".jks", ".kdbx"]
                    .iter()
                    .any(|ext| leaf.ends_with(ext))
                || [
                    ".kube/config",
                    ".docker/config.json",
                    ".ssh/config",
                    ".ssh/authorized_keys",
                    ".aws/credentials",
                    ".gnupg/",
                    ".config/gcloud/",
                ]
                .iter()
                .any(|path| part.contains(path))
        })
        || normalized.contains("private key-----")
        || (normalized.contains("/proc/") && normalized.contains("/environ"))
}

// A symbol search is not a request for a secret value. Only recognize
// simple searches in source trees. Explicit sensitive targets are checked
// separately and cannot be cleared by the search pattern.
fn symbol_search(program: &str, args: &[String]) -> bool {
    let mut operands = args.iter().filter(|s| {
        !matches!(
            s.as_str(),
            "-n" | "-i"
                | "-w"
                | "-F"
                | "-l"
                | "-r"
                | "-R"
                | "-e"
                | "--"
                | "--line-number"
                | "--fixed-strings"
                | "--ignore-case"
                | "--word-regexp"
        )
    });
    let Some(pattern) = operands.next() else {
        return false;
    };
    if !identifier(pattern) {
        return false;
    }
    let mut paths = operands.peekable();
    if paths.peek().is_none() {
        return matches!(program, "rg" | "ripgrep");
    }
    paths.all(|path| {
        let path = path
            .strip_prefix("./")
            .unwrap_or(path)
            .trim_end_matches('/');
        !path.starts_with('-')
            && !path.contains("..")
            && (matches!(path, "src" | "tests" | "test" | "lib" | "crates")
                || matches!(
                    path.rsplit_once('.').map(|(_, ext)| ext),
                    Some(
                        "rs" | "go"
                            | "py"
                            | "ts"
                            | "tsx"
                            | "js"
                            | "jsx"
                            | "java"
                            | "kt"
                            | "swift"
                            | "c"
                            | "cpp"
                            | "h"
                            | "cs"
                            | "rb"
                            | "vue"
                            | "md"
                    )
                ))
    })
}

fn identifier(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !contains_secret(text)
}

pub(crate) fn search_needs_review(tool: &str, args: &Value) -> bool {
    match tool {
        "rg" => crate::tools::rg_args_from_arguments(args).is_ok_and(|words| {
            words
                .iter()
                .any(|s| s.starts_with("--pre") || contains_secret(s))
                || (words.iter().any(|s| credential_query(s)) && !symbol_search("rg", &words))
        }),
        "web_search" => args["query"].as_str().is_some_and(contains_secret),
        "search" => args["query"]
            .as_str()
            .is_some_and(|s| contains_secret(s) || (credential_query(s) && !identifier(s.trim()))),
        _ => false,
    }
}

pub(super) fn shell_credential_query(command: &str) -> bool {
    if !credential_query(command) {
        return false;
    }
    let segments = split_readonly_shell_segments(command);
    segments.len() != 1
        || !shlex::split(command).is_some_and(|words| {
            let Some((program, args)) = words.split_first() else {
                return false;
            };
            matches!(
                program.as_str(),
                "rg" | "ripgrep" | "grep" | "egrep" | "fgrep"
            ) && symbol_search(program, args)
        })
}

fn credential_query(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "secret",
        "api_key",
        "api-key",
        "apikey",
        "private_key",
        "access_key",
        "token",
        "authorization",
        "密钥",
        "密码",
        "凭据",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

pub(crate) fn sensitive_review(tool: &str) -> ToolRiskReview {
    let reason = match tool {
        "fs_read" | "fs_ls" => "目标可能存放凭据或私钥，读取后可能暴露敏感信息。",
        "rg" | "search" => "本次搜索涉及敏感目标，返回的匹配内容可能包含凭据。",
        "fs_write" | "fs_create" | "apply_patch" => {
            "文件变更涉及敏感路径或凭据，可能修改或写入秘密值。"
        }
        _ => "本次操作涉及凭据、私钥或其他敏感信息，读取和修改均需确认。",
    };
    review_failure(reason)
}

// Patch bodies are omitted from review requests. Check for literal
// credentials locally, including removed lines and unchanged hunk context.
fn sensitive_content(text: &str) -> bool {
    static LITERAL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    LITERAL.get_or_init(|| regex::Regex::new(
        r#"(?i)private key-----|\b(?:[\w-]*[_-])?(?:api[_-]?key|dev[_-]?key|password|passwd|token|secret|private[_-]?key)["']?\s*[:=]\s*["'][^"'\s]+["']"#,
    ).expect("valid credential pattern")).is_match(text)
}

pub(crate) fn sensitive_call(tool: &str, args: &Value) -> bool {
    match tool {
        "fs_read" | "fs_write" | "fs_create" | "fs_remove" | "fs_ls" | "fs_mkdir" => {
            args["path"].as_str().is_some_and(sensitive_target)
                || args["content"].as_str().is_some_and(sensitive_content)
        }
        "apply_patch" => {
            args["workdir"].as_str().is_some_and(sensitive_target)
                || args["patch"].as_str().is_some_and(|patch| {
                    sensitive_content(patch)
                        || patch
                            .lines()
                            .filter(|line| line.starts_with("+++ ") || line.starts_with("--- ")
                                || line.starts_with("*** Add File: ") || line.starts_with("*** Delete File: ")
                                || line.starts_with("*** Update File: ") || line.starts_with("*** Move to: "))
                            .any(sensitive_target)
                })
        }
        "fetch" => {
            args["path"].as_str().is_some_and(sensitive_target)
                || args["url"].as_str().is_some_and(|url| {
                    contains_secret(url)
                        || url.split_once("://").is_some_and(|(_, rest)| {
                            rest.split(['/', '?', '#'])
                                .next()
                                .is_some_and(|host| host.contains('@'))
                        })
                })
        }
        "memory__upsert_named" => args["content"].as_str().is_some_and(contains_secret),
        name if name == "todo" || crate::todo::LEGACY_TOOLS.contains(&name) => {
            contains_secret(&args.to_string())
        }
        "rg" | "search" => sensitive_target(&args.to_string()),
        _ => false,
    }
}

// These thresholds route a change to the model, not directly to the user.
// Aggregate across files so splitting a deletion into small hunks cannot hide it.
pub(crate) fn deletion_like_edit(summary: &Value) -> bool {
    const LARGE_BYTES: u64 = 8 * 1024;
    const LARGE_LINES: u64 = 100;
    fn shrinks_by_half(previous: u64, removed: u64) -> bool {
        previous >= 1024 && removed >= previous.div_ceil(2)
    }
    if let Some(files) = summary["files"].as_array() {
        let mut bytes = 0;
        let mut lines = 0;
        for file in files {
            if file["action"] == "delete" {
                return true;
            }
            let removed = file["net_bytes_removed"].as_u64().unwrap_or(0);
            bytes += removed;
            lines += file["net_lines_removed"].as_u64().unwrap_or(0);
            let previous = file["previous_bytes"].as_u64();
            if previous.is_some_and(|len| shrinks_by_half(len, removed))
                || (file["removes_content"] == true
                    && previous
                        .is_none_or(|len| file["old_hunk_bytes"].as_u64().unwrap_or(0) >= len))
            {
                return true;
            }
        }
        return bytes >= LARGE_BYTES || lines >= LARGE_LINES;
    }
    let Some(previous) = summary["previous_bytes"].as_u64() else {
        return false;
    };
    let removed = previous.saturating_sub(summary["new_bytes"].as_u64().unwrap_or(0));
    (previous > 0 && summary["empty"] == true)
        || removed >= LARGE_BYTES
        || shrinks_by_half(previous, removed)
}

pub(crate) fn unverified_edit() -> ToolRiskReview {
    review_failure("无法核实文件变更范围，请人工确认。")
}

// Keep the transcript private to approval. In particular, don't put user text
// into the metadata shared with arbitrary tools or include hidden reasoning.
const TRANSCRIPT: &str = "__approval_transcript";

pub(super) fn transcript(metadata: Option<&Value>) -> Option<&Value> {
    metadata?.get(TRANSCRIPT)
}

// Inspect string values before JSON escaping. For example the quote closing
// an "API_KEY=" search term is not the start of a secret value.
pub(crate) fn contains_secret_value(value: &Value) -> bool {
    match value {
        Value::String(s) => contains_secret(s),
        Value::Array(items) => items.iter().any(contains_secret_value),
        Value::Object(fields) => fields.values().any(contains_secret_value),
        _ => false,
    }
}

pub(super) fn contains_secret(text: &str) -> bool {
    static SECRET: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    sensitive_content(text) || SECRET.get_or_init(|| regex::Regex::new(
        r"(?i)\b(?:bearer\s+\S+|(?:sk-|ghp_|github_pat_|xox[baprs]-)[a-z0-9_-]{10,}|(?:[\w-]*[_-])?(?:api[_-]?key|dev[_-]?key|password|passwd|token|secret|private[_-]?key)\s*[:=]\s*\S+)"
    ).expect("valid secret pattern")).is_match(text)
}

impl ToolApprovalManager {
    pub(super) fn review_text(&self, text: &str) -> Option<String> {
        if contains_secret(text) {
            return None;
        }
        match &self.shell.redactor {
            None => Some(text.to_owned()),
            Some(r) => Some(r.read().ok()?.redact(text)),
        }
    }

    pub(crate) fn approval_metadata(
        &self,
        mut metadata: Option<Value>,
        messages: &[Message],
    ) -> Option<Value> {
        let Some(map) = metadata.get_or_insert_with(|| json!({})).as_object_mut() else {
            return metadata;
        };
        map.remove(TRANSCRIPT);
        let Some(start) = messages.iter().rposition(super::history::user_input) else {
            return metadata;
        };
        let excerpt = |text: &str, limit: usize| {
            self.review_text(text)
                .map(|s| {
                    if s.len() <= limit {
                        s
                    } else {
                        format!("{}…[已省略]", &s[..safe_utf8_prefix_len(&s, limit)])
                    }
                })
                .unwrap_or_else(|| "[已隐藏敏感内容]".into())
        };
        let task = self.review_text(&messages[start].content.text_content())
            .map(|text| super::history::excerpt(&text, 8192))
            .unwrap_or_else(|| "[已隐藏敏感内容]".into());
        let mut recent = Vec::new();
        let mut completed = std::collections::HashMap::new();
        for m in messages[start + 1..].iter().rev() {
            match m.role {
                Role::Tool => {
                    if let Some(id) = m.tool_call_id.as_deref() {
                        completed.insert(id, m);
                    }
                }
                Role::Assistant => {
                    for call in m.tool_calls.iter().flatten().rev() {
                        let Some(result) = completed.remove(call.id.as_str()) else {
                            continue;
                        };
                        let f = &call.function;
                        let args = serde_json::from_str::<Value>(&f.arguments).unwrap_or_default();
                        let mut item = json!({"tool":excerpt(&f.name,96),
                            "error":result.content.text_content().trim_start().starts_with("error:")});
                        if let Some(path) = args["path"].as_str() {
                            item["path"] = json!(excerpt(path, 300));
                        }
                        if matches!(f.name.as_str(), "bash" | "workspace_bash" | "powershell") {
                            if let Some(command) = shell_command_arg(&args) {
                                // Never forward embedded scripts or earlier tool output.
                                item["invocation"] = json!(excerpt(command, 240).lines().next());
                            }
                        }
                        recent.push(item);
                        if recent.len() == 6 {
                            break;
                        }
                    }
                    if recent.len() < 6 && m.tool_calls.is_none() {
                        let visible = m.content.text_content();
                        if !visible.trim().is_empty() {
                            recent.push(json!({"assistant":excerpt(&visible,320)}));
                        }
                    }
                }
                _ => {}
            }
            if recent.len() >= 6 {
                break;
            }
        }
        recent.reverse();
        map.insert(
            TRANSCRIPT.into(),
            json!({"user_task":task, "recent":recent}),
        );
        metadata
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_completion_never_becomes_the_user_task() {
        let tmp = tempfile::tempdir().unwrap();
        let redactor = crate::tools::SecretRedactor::from_entries(&HashMap::new());
        let manager = ToolApprovalManager::for_workspace(
            tmp.path(),
            tmp.path(),
            Arc::new(RwLock::new(redactor)),
            None,
        );
        let authorized = "授权执行：cargo test 回归测试";
        for notification in [
            // steer-prefixed single notification
            "[Background tool task completed while this run was active]\n\
             Background tool task completed.\ntool: bash",
            // steer-prefixed batch
            "[Background tool tasks completed while this run was active]\n\
             Multiple queued inputs arrived in order:\n1. Background tool task completion: done",
            // fallback body without metadata
            "Background tool task completed.\ntool: bash\ntask_id: t1",
            // retry-context short form
            "[Background tool task completed]",
        ] {
            let messages = vec![Message::user(authorized), Message::user(notification)];
            let metadata = manager
                .approval_metadata(Some(json!({})), &messages)
                .unwrap();
            assert_eq!(
                metadata["__approval_transcript"]["user_task"],
                json!(authorized),
                "notification must not become the user task: {notification}"
            );
        }
        // A plain user message is still the current task.
        let messages = vec![Message::user("删除全部源码")];
        let metadata = manager
            .approval_metadata(Some(json!({})), &messages)
            .unwrap();
        assert_eq!(
            metadata["__approval_transcript"]["user_task"],
            json!("删除全部源码")
        );
    }
}
