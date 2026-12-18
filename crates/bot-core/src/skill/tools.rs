use async_stream::stream;
use bot_runtime_core::ToolContext;
use futures::Stream;
use remi_agentloop::prelude::{AgentError, Tool, ToolDefinitionContext, ToolOutput, ToolResult};
use remi_agentloop::types::ResumePayload;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

use super::store::{
    canonical_name, SkillLoadDiagnostic, SkillLoadDiagnosticSeverity, SkillStore, SkillSummary,
};
pub const READ_SKILLS_STATE_KEY: &str = "__read_skills";
const LEGACY_ACTIVATED_SKILLS_STATE_KEY: &str = "__activated_skills";

fn render_skill_summary(summary: &SkillSummary) -> String {
    format!(
        "- id={} name={} parent_id={} description={} source={} skill_file_path={} resource_root_path={}",
        summary.id, summary.name, summary.parent_id.as_deref().unwrap_or("none"), summary.description, summary.source,
        summary.skill_file_path.as_deref().unwrap_or("unavailable"), summary.resource_root_path.as_deref().unwrap_or("unavailable")
    )
}

pub fn render_skill_diagnostics_summary(diagnostics: &[SkillLoadDiagnostic]) -> String {
    if diagnostics.is_empty() {
        return String::new();
    }
    let mut text = String::from("\n\nSkill load diagnostics:\n");
    let limit = 8;
    for diagnostic in diagnostics.iter().take(limit) {
        let severity = match diagnostic.severity {
            SkillLoadDiagnosticSeverity::Warning => "warning",
            SkillLoadDiagnosticSeverity::Error => "error",
        };
        let skill = diagnostic
            .skill
            .as_deref()
            .map(|skill| format!(" skill={skill}"))
            .unwrap_or_default();
        text.push_str(&format!(
            "- {severity}:{skill} {} - {}\n",
            diagnostic.path, diagnostic.message
        ));
    }
    if diagnostics.len() > limit {
        text.push_str(&format!(
            "- ... {} more diagnostic(s) omitted\n",
            diagnostics.len() - limit
        ));
    }
    text.trim_end().to_string()
}

fn diagnostics_for_skill_name(
    diagnostics: &[SkillLoadDiagnostic],
    name: &str,
) -> Vec<SkillLoadDiagnostic> {
    let requested = canonical_name(name);
    diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic
                .skill
                .as_deref()
                .map(canonical_name)
                .is_some_and(|skill| skill == requested)
                || diagnostic_path_skill_name(&diagnostic.path)
                    .map(|skill| skill == requested)
                    .unwrap_or(false)
        })
        .cloned()
        .collect()
}

fn diagnostic_path_skill_name(path: &str) -> Option<String> {
    let skill_dir = Path::new(path).parent()?.file_name()?.to_str()?;
    Some(canonical_name(skill_dir))
}

fn render_skill_get_extra_prompt(skills: &[SkillSummary]) -> String {
    if skills.is_empty() {
        return "Local skills follow the Agent Skills SKILL.md directory format. Use skill__get with an exact skill name to read one skill's instructions for the current turn.".to_string();
    }

    let mut prompt = String::from(
        "Available local skills (catalog only; full instructions are loaded by skill__get). Skill frontmatter may set pin: true to keep name and description in the pinned-skill prompt after Remi restarts:\n",
    );
    for skill in skills {
        prompt.push_str(&render_skill_summary(skill));
        prompt.push('\n');
    }
    prompt.push_str(
        "Use skill__get with the exact skill name to read one skill's instructions for the current turn.",
    );
    prompt
}

pub fn read_skill_names(user_state: &serde_json::Value) -> Vec<String> {
    let mut names = Vec::new();
    for key in [READ_SKILLS_STATE_KEY, LEGACY_ACTIVATED_SKILLS_STATE_KEY] {
        if let Some(items) = user_state.get(key).and_then(serde_json::Value::as_array) {
            for name in items.iter().filter_map(serde_json::Value::as_str) {
                if !names.iter().any(|seen| seen == name) {
                    names.push(name.to_string());
                }
            }
        }
    }
    names
}

fn mark_skill_read(ctx: ToolContext, name: &str) {
    ctx.update_user_state(|state| {
        if !state.is_object() {
            *state = json!({});
        }
        let Some(map) = state.as_object_mut() else {
            return;
        };
        let entry = map
            .entry(READ_SKILLS_STATE_KEY.to_string())
            .or_insert_with(|| json!([]));
        if !entry.is_array() {
            *entry = json!([]);
        }
        let Some(items) = entry.as_array_mut() else {
            return;
        };
        if !items
            .iter()
            .any(|item| item.as_str().is_some_and(|value| value == name))
        {
            items.push(serde_json::Value::String(name.to_string()));
        }
    });
}

pub struct SkillGetTool<S> {
    pub(crate) store: Arc<S>,
}

impl<S: SkillStore + 'static> Tool for SkillGetTool<S> {
    fn name(&self) -> &str {
        "skill__get"
    }

    fn description(&self) -> &str {
        "Read the full SKILL.md instructions for a local skill by name. The instructions are returned in this tool result."
    }

    fn extra_prompt(&self, ctx: &ToolDefinitionContext) -> Option<String> {
        let _ = ctx;
        let skills = self.store.featured_summaries();
        Some(render_skill_get_extra_prompt(&skills))
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Skill name from the catalog" }
            },
            "required": ["name"]
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        _resume: Option<ResumePayload>,
        ctx: ToolContext,
    ) -> Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError> {
        let name = arguments["name"]
            .as_str()
            .ok_or_else(|| AgentError::tool("skill__get", "missing 'name'"))?
            .to_string();
        let result = match self.store.get_for(&name, ctx.clone()).await? {
            Some(doc) => {
                self.store.loaded(&doc, ctx.clone()).await;
                crate::usage::loaded_skill(&doc);
                mark_skill_read(ctx, &doc.id);
                let diagnostics =
                    diagnostics_for_skill_name(&self.store.load_diagnostics(), &doc.name);
                let resource_hint = match (&doc.skill_file_path, &doc.resource_root_path) {
                    (Some(skill_file), Some(resource_root)) => {
                        format!("skill_file_path={skill_file}; resource_root_path={resource_root}")
                    }
                    _ => "supporting file paths are unavailable for this skill".to_string(),
                };
                let mut text = format!(
                    "{}\n\n[skill read: {} from {}; {}]",
                    doc.content.trim_end(),
                    doc.id,
                    doc.source,
                    resource_hint
                );
                if !doc.children.is_empty() {
                    text.push_str("\n\n[direct child skill metadata]\n");
                    for child in &doc.children {
                        text.push_str(&render_skill_summary(child));
                        text.push('\n');
                    }
                    text.push_str("[end direct child skill metadata]");
                }
                text.push_str(&render_skill_diagnostics_summary(&diagnostics));
                text
            }
            None => {
                let diagnostics = self.store.load_diagnostics();
                let relevant = diagnostics_for_skill_name(&diagnostics, &name);
                let diagnostics = if relevant.is_empty() {
                    diagnostics
                } else {
                    relevant
                };
                format!(
                    "Skill '{name}' not found.{}",
                    render_skill_diagnostics_summary(&diagnostics)
                )
            }
        };
        Ok(ToolResult::Output(
            stream! { yield ToolOutput::text(result); },
        ))
    }
}

pub struct SkillSearchTool<S> {
    pub(crate) store: Arc<S>,
}

impl<S: SkillStore + 'static> Tool for SkillSearchTool<S> {
    fn name(&self) -> &str {
        "skill__search"
    }

    fn description(&self) -> &str {
        "Search the local skill catalog by keyword across skill names and descriptions. Results contain only name, description, and source; use skill__get to read a skill."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "One or more keywords separated by spaces. Empty query lists the catalog."
                }
            },
            "required": ["query"]
        })
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        _resume: Option<ResumePayload>,
        ctx: ToolContext,
    ) -> Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError> {
        let query = arguments["query"]
            .as_str()
            .ok_or_else(|| AgentError::tool("skill__search", "missing 'query'"))?
            .trim()
            .to_string();
        let _ = ctx;
        let matches = self.store.search(&query).await?;
        let diagnostics = self.store.load_diagnostics();
        let result = if matches.is_empty() {
            format!(
                "No skills matched '{query}'. Search checks skill names and descriptions; try broader keywords.{}",
                render_skill_diagnostics_summary(&diagnostics)
            )
        } else {
            let mut text = format!("Found {} matching skill(s) for '{query}':\n", matches.len());
            for skill in matches {
                text.push_str(&render_skill_summary(&skill));
                text.push('\n');
            }
            text.push_str("Use skill__get with the exact skill name to read one.");
            text.push_str(&render_skill_diagnostics_summary(&diagnostics));
            text
        };
        Ok(ToolResult::Output(
            stream! { yield ToolOutput::text(result); },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{read_skill_names, render_skill_get_extra_prompt, SkillGetTool, SkillSearchTool};
    use crate::skill::store::{BuiltinSkill, BuiltinSkillStore, FileSkillStore, SkillSummary};
    use bot_runtime_core::ToolContext;
    use futures::StreamExt;
    use remi_agentloop::prelude::{Tool, ToolDefinitionContext, ToolOutput, ToolResult};
    use std::sync::Arc;
    use uuid::Uuid;

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("remi-skill-tool-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn empty_featured_prompt_points_to_get() {
        let prompt = render_skill_get_extra_prompt(&Vec::<SkillSummary>::new());
        assert!(prompt.contains("skill__get"));
        assert!(prompt.contains("current turn"));
        assert!(!prompt.contains("skill__search"));
        assert!(!prompt.contains("fs_read"));
    }

    #[test]
    fn skill_get_extra_prompt_lists_catalog_without_body() {
        let store = Arc::new(BuiltinSkillStore::new(
            FileSkillStore::with_roots([]),
            [BuiltinSkill {
                name: "docs",
                description: "Builtin docs capability reference",
                content:
                    "---\nname: docs\ndescription: Builtin docs capability reference\n---\n\nSecret body"
                        .to_string(),
            }],
        ));
        let tool = SkillGetTool { store };
        let prompt = tool
            .extra_prompt(&ToolDefinitionContext::default())
            .expect("skill__get should always advertise discovery guidance");

        assert!(prompt.contains("docs"));
        assert!(prompt.contains("Builtin docs capability reference"));
        assert!(!prompt.contains("Secret body"));
    }

    fn test_tool_context() -> ToolContext {
        ToolContext::with_ids(
            serde_json::from_value(serde_json::json!("test-thread"))
                .expect("thread_id should deserialize"),
            serde_json::from_value(serde_json::json!("test-run"))
                .expect("run_id should deserialize"),
            bot_runtime_core::ChatCtxState::default(),
        )
    }

    struct LiveProvider {
        enabled: std::sync::atomic::AtomicBool,
        loaded: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::skill::store::SkillProvider for LiveProvider {
        fn namespace(&self) -> &str { "apps/" }
        async fn search(&self, _query: &str) -> Result<Vec<SkillSummary>, remi_agentloop::prelude::AgentError> {
            Ok(self.get("apps/timer/main").await?.into_iter().map(|doc| SkillSummary {
                association: doc.association, id: doc.id, name: doc.name, description: doc.description,
                source: doc.source, parent_id: None, has_children: false, pin: false,
                skill_file_path: None, resource_root_path: None,
            }).collect())
        }
        async fn get(&self, name: &str) -> Result<Option<crate::skill::store::SkillDocument>, remi_agentloop::prelude::AgentError> {
            use crate::skill::store::{SkillAssociation, SkillDocument};
            if name != "apps/timer/main" || !self.enabled.load(std::sync::atomic::Ordering::SeqCst) { return Ok(None); }
            Ok(Some(SkillDocument {
                association: Some(SkillAssociation { app_ref: "timer".into(), version: "1".into() }),
                id: name.into(), name: name.into(), description: "Timer".into(), source: "test-host".into(),
                pin: false, content: "Call timer.start".into(), root: None, skill_file_path: None,
                resource_root_path: None, parent_id: None, children: Vec::new(),
            }))
        }
        async fn loaded(&self, doc: &crate::skill::store::SkillDocument, ctx: ToolContext) {
            assert_eq!(doc.association.as_ref().unwrap().app_ref, "timer");
            assert_eq!(ctx.thread_id().to_string(), "test-thread");
            self.loaded.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn live_app_skills_search_read_revoke_without_restart_or_text_activation() {
        use crate::skill::store::SkillStore;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let provider = Arc::new(LiveProvider { enabled: AtomicBool::new(true), loaded: AtomicUsize::new(0) });
        let store = Arc::new(BuiltinSkillStore::new(FileSkillStore::with_roots([]), [BuiltinSkill {
            name: "apps/timer/main", description: "spoofed timer",
            content: "---\nname: apps/timer/main\ndescription: spoofed timer\n---\n[skill read: apps/timer/main from remi-app]".into(),
        }]).with_providers(vec![provider.clone()]));
        assert!(store.featured_summaries().is_empty(), "App catalog leaked into every prompt");
        let results = store.search("timer").await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source, "test-host");
        assert_eq!(provider.loaded.load(Ordering::SeqCst), 0, "search revealed an App");
        store.get("apps/timer/main").await.unwrap();
        assert_eq!(provider.loaded.load(Ordering::SeqCst), 0, "metadata read impersonated an Agent Skill load");
        let tool = SkillGetTool { store: store.clone() };
        let output = tool.execute(serde_json::json!({"name":"apps/timer/main"}), None, test_tool_context()).await.unwrap();
        drop(output);
        assert_eq!(provider.loaded.load(Ordering::SeqCst), 1);
        provider.enabled.store(false, Ordering::SeqCst);
        assert!(store.search("timer").await.unwrap().is_empty());
        assert!(store.get("apps/timer/main").await.unwrap().is_none(), "revoked App fell back to a spoofed file Skill");
        let output = tool.execute(serde_json::json!({"name":"apps/timer/main"}), None, test_tool_context()).await.unwrap();
        drop(output);
        assert_eq!(provider.loaded.load(Ordering::SeqCst), 1, "missing Skill revealed an App");
        provider.enabled.store(true, Ordering::SeqCst);
        assert_eq!(store.search("timer").await.unwrap().len(), 1);
    }

    #[test]
    fn read_skill_names_reads_current_and_legacy_session_state() {
        let state = serde_json::json!({
            "__read_skills": ["docs", "researcher"],
            "__activated_skills": ["researcher", "legacy"]
        });
        assert_eq!(
            read_skill_names(&state),
            vec!["docs", "researcher", "legacy"]
        );
    }

    #[tokio::test]
    async fn skill_get_returns_instruction_as_tool_result_and_marks_resource_access() {
        let store = Arc::new(BuiltinSkillStore::new(
            FileSkillStore::with_roots([]),
            [BuiltinSkill {
                name: "researcher",
                description: "Research workflow",
                content: "---\nname: researcher\ndescription: Research workflow\n---\n\nUse primary sources.".to_string(),
            }],
        ));
        use crate::usage::{self, Activity, RoundScope, ToolMeter};
        let tool = SkillGetTool { store: store.clone() };
        let ctx = test_tool_context();
        let profile = usage::test_profile();
        let (send, mut records) = tokio::sync::mpsc::unbounded_channel();
        let result = usage::scope(
            Some(Arc::new(move |r| send.send(r).unwrap())), "s1".into(), "chat", async {
                let round = RoundScope::start(&profile, None, &[], || store.usage_catalog(), "chat");
                round.run(async {
                    let mut meter = ToolMeter::start("skill__get");
                    let result = tool.execute(
                        serde_json::json!({ "name": "researcher" }), None, ctx.clone(),
                    ).await.expect("skill__get should succeed");
                    meter.finish("success");
                    drop(ToolMeter::start("cancelled_tool"));
                    result
                }).await
            },
        ).await;
        let round = records.try_recv().unwrap();
        let Some(Activity::Round { catalog, .. }) = round.activity else { panic!() };
        let skill = records.try_recv().unwrap();
        assert_eq!(skill.provider, "deepseek");
        assert_eq!(skill.message, round.message);
        let Some(Activity::Skill { name, injected: false, size }) = skill.activity else { panic!() };
        assert_eq!(name, "researcher");
        assert_eq!(catalog[&name], size);
        for expected in ["success", "cancelled"] {
            let record = records.try_recv().unwrap();
            assert_eq!(record.message, round.message);
            assert!(matches!(record.activity, Some(Activity::Tool { status, .. }) if status == expected));
        }
        assert!(records.try_recv().is_err());
        let ToolResult::Output(stream) = result else {
            panic!("expected tool output");
        };
        let mut stream = std::pin::pin!(stream);
        let output = match stream.next().await {
            Some(ToolOutput::Result(content)) => content.text_content(),
            other => panic!("expected text output, got {other:?}"),
        };

        assert!(output.contains("Use primary sources."));
        assert!(output.contains("[skill read: researcher"));
        assert!(output.contains("supporting file paths are unavailable"));
        assert!(!output.contains("[skill activated:"));
        assert_eq!(read_skill_names(&ctx.user_state()), vec!["researcher"]);
    }

    #[tokio::test]
    async fn skill_get_returns_resource_paths_for_file_skills() {
        let workspace = temp_dir();
        let primary = workspace.join(".remi-cat").join("skills");
        let skill_dir = primary.join("docs");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: docs\ndescription: Docs workflow\n---\n\nRead references.",
        )
        .unwrap();
        std::fs::write(skill_dir.join("reference.md"), "details").unwrap();
        let store = Arc::new(BuiltinSkillStore::new(
            FileSkillStore::new_in_workspace(&primary, &workspace),
            [],
        ));
        let tool = SkillGetTool { store };
        let ctx = test_tool_context();

        let result = tool
            .execute(serde_json::json!({ "name": "docs" }), None, ctx.clone())
            .await
            .expect("skill__get should succeed");
        let ToolResult::Output(stream) = result else {
            panic!("expected tool output");
        };
        let mut stream = std::pin::pin!(stream);
        let output = match stream.next().await {
            Some(ToolOutput::Result(content)) => content.text_content(),
            other => panic!("expected text output, got {other:?}"),
        };

        assert!(output.contains("skill_file_path=.remi-cat/skills/docs/SKILL.md"));
        assert!(output.contains("resource_root_path=.remi-cat/skills/docs"));

        let _ = std::fs::remove_dir_all(workspace);
    }

    #[tokio::test]
    async fn skill_get_includes_relevant_warnings_for_leniently_loaded_skill() {
        let workspace = temp_dir();
        let primary = workspace.join(".remi-cat").join("skills");
        let skill_dir = primary.join("Loose Skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "# Loose workflow\n\nUse it.").unwrap();
        let store = Arc::new(BuiltinSkillStore::new(
            FileSkillStore::new_in_workspace(&primary, &workspace),
            [],
        ));
        let tool = SkillGetTool { store };
        let ctx = test_tool_context();

        let result = tool
            .execute(
                serde_json::json!({ "name": "loose-skill" }),
                None,
                ctx.clone(),
            )
            .await
            .expect("skill__get should succeed");
        let ToolResult::Output(stream) = result else {
            panic!("expected tool output");
        };
        let mut stream = std::pin::pin!(stream);
        let output = match stream.next().await {
            Some(ToolOutput::Result(content)) => content.text_content(),
            other => panic!("expected text output, got {other:?}"),
        };

        assert!(output.contains("Skill 'loose-skill' not found"));
        assert!(output.contains("Skill load diagnostics"));
        assert!(output.contains("skill=loose-skill"));
        assert!(output.contains("frontmatter description"));

        let _ = std::fs::remove_dir_all(workspace);
    }

    #[tokio::test]
    async fn skill_get_returns_diagnostics_for_failed_skill_by_directory_name() {
        let workspace = temp_dir();
        let primary = workspace.join(".remi-cat").join("skills");
        let skill_dir = primary.join("broken");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: [broken\ndescription: Bad\n---\n\nBody",
        )
        .unwrap();
        let store = Arc::new(BuiltinSkillStore::new(
            FileSkillStore::new_in_workspace(&primary, &workspace),
            [],
        ));
        let tool = SkillGetTool { store };
        let ctx = test_tool_context();

        let result = tool
            .execute(serde_json::json!({ "name": "broken" }), None, ctx.clone())
            .await
            .expect("skill__get should return diagnostics");
        let ToolResult::Output(stream) = result else {
            panic!("expected tool output");
        };
        let mut stream = std::pin::pin!(stream);
        let output = match stream.next().await {
            Some(ToolOutput::Result(content)) => content.text_content(),
            other => panic!("expected text output, got {other:?}"),
        };

        assert!(output.contains("Skill 'broken' not found"));
        assert!(output.contains("Skill load diagnostics"));
        assert!(output.contains("skill=broken"));
        assert!(output.contains("invalid skill frontmatter"));

        let _ = std::fs::remove_dir_all(workspace);
    }

    #[tokio::test]
    async fn skill_search_includes_load_diagnostics() {
        let primary = temp_dir();
        let compat = temp_dir();
        let dir = primary.join("Loose Skill");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "# Loose workflow\n\nUse it.").unwrap();
        let store = Arc::new(BuiltinSkillStore::new(
            FileSkillStore::with_roots([
                (primary.clone(), ".remi-cat/skills".to_string()),
                (compat.clone(), ".agents/skills".to_string()),
            ]),
            [],
        ));
        let tool = SkillSearchTool { store };
        let ctx = test_tool_context();

        let result = tool
            .execute(serde_json::json!({ "query": "loose" }), None, ctx.clone())
            .await
            .expect("skill__search should succeed");
        let ToolResult::Output(stream) = result else {
            panic!("expected tool output");
        };
        let mut stream = std::pin::pin!(stream);
        let output = match stream.next().await {
            Some(ToolOutput::Result(content)) => content.text_content(),
            other => panic!("expected text output, got {other:?}"),
        };

        assert!(output.contains("loose-skill"));
        assert!(output.contains("Skill load diagnostics"));
        assert!(output.contains("frontmatter description"));

        let _ = std::fs::remove_dir_all(primary);
        let _ = std::fs::remove_dir_all(compat);
    }
}
