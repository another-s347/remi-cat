//! Optional, per-application accounting. Only numeric usage and routing identifiers
//! leave the provider boundary. No global "current session" across async runs.
use crate::{ModelProfileConfig, SkillDocument};
use remi_agentloop::openai::UsageDetails;
use serde_json::Value;
use std::{collections::BTreeMap, time::Instant};
use std::{future::Future, sync::Arc};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub total: Option<u64>,
    pub details: UsageDetails,
}

impl Counts {
    pub fn from_usage(value: &Value) -> Self {
        let mut counts = Self::default();
        counts.update(value);
        counts
    }

    pub(crate) fn update(&mut self, value: &Value) {
        self.input = value["prompt_tokens"]
            .as_u64()
            .or_else(|| value["input_tokens"].as_u64())
            .or(self.input);
        self.output = value["completion_tokens"]
            .as_u64()
            .or_else(|| value["output_tokens"].as_u64())
            .or(self.output);
        self.total = self
            .input
            .zip(self.output)
            .and_then(|(i, o)| i.checked_add(o))
            .or_else(|| value["total_tokens"].as_u64())
            .or(self.total);
        self.details.update(value);
    }
}

pub(crate) fn provider(profile: &ModelProfileConfig) -> String {
    let id = crate::model_usage::infer_provider(profile);
    let local = profile
        .base_url
        .as_deref()
        .and_then(|s| reqwest::Url::parse(s).ok())
        .is_some_and(|url| matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")));
    if local && matches!(id.as_str(), "unknown" | "openai" | "compatible" | "custom") {
        return "local".into();
    }
    match id.as_str() {
        "moonshot" => "kimi".into(),
        "bigmodel" | "zhipu" => "glm".into(),
        "unknown" => "compatible".into(),
        _ => id,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Size {
    chars: usize,
    estimate: u32,
}

pub fn skill_size(content: &str) -> Size {
    let text = content.trim_end();
    Size {
        chars: text.chars().count(),
        estimate: crate::estimate_model_input_tokens(text),
    }
}

pub type Catalog = BTreeMap<String, Size>;

pub type SegmentCounts = BTreeMap<String, u64>;
pub type ToolSegments = BTreeMap<String, SegmentCounts>;

/// Use only the exact segments that went into this snapshot. In particular, tool
/// executions in this turn are not the outputs replayed from previous turns.
pub fn input_segments(snapshot: &crate::ModelInputSnapshot) -> (SegmentCounts, ToolSegments) {
    use crate::ModelInputSegmentCategory as Category;
    let mut totals = SegmentCounts::new();
    let mut tools = ToolSegments::new();
    let mut calls = BTreeMap::new();
    for segment in &snapshot.segments {
        let Ok(Value::String(key)) = serde_json::to_value(&segment.category) else {
            continue;
        };
        let tokens = u64::from(segment.token_estimate);
        *totals.entry(key.clone()).or_default() += tokens;
        // These formats come from model_input_snapshot_from_loop_input. A
        // missing call must stay unattributed, never inferred from output text.
        let name = match segment.category {
            Category::ToolDefinition => segment
                .title
                .strip_prefix("Tool definition: ")
                .map(str::to_owned),
            Category::ToolInput => {
                #[derive(serde::Deserialize)]
                struct Call {
                    id: String,
                    function: Function,
                }
                #[derive(serde::Deserialize)]
                struct Function {
                    name: String,
                }
                let Ok(call) = serde_json::from_str::<Call>(&segment.content) else {
                    continue;
                };
                let name = call.function.name;
                if !call.id.is_empty() {
                    calls.insert(call.id, name.clone());
                }
                Some(name)
            }
            Category::ToolOutput => {
                let id = segment
                    .title
                    .strip_prefix("Pending tool result: ")
                    .or_else(|| {
                        segment
                            .title
                            .strip_prefix("Tool output ")?
                            .split_once(" (")?
                            .1
                            .strip_suffix(')')
                    });
                id.and_then(|id| calls.get(id)).cloned()
            }
            _ => None,
        };
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            *tools.entry(key).or_default().entry(name).or_default() += tokens;
        }
    }
    (totals, tools)
}

#[derive(Debug, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Activity {
    Approval {
        name: String,
        phase: &'static str,
        model_steps: u32,
        checks: u32,
        duration_ms: u64,
        status: &'static str,
    },
    Round {
        segments: SegmentCounts,
        tool_segments: ToolSegments,
        #[serde(skip)]
        catalog: Catalog,
    },
    Skill {
        name: String,
        size: Size,
        injected: bool,
    },
    Tool {
        name: String,
        duration_ms: u64,
        status: &'static str,
    },
}

#[derive(Debug)]
pub struct Record {
    pub provider: String,
    pub activity: Option<Activity>,
    pub session: String,
    pub message: Option<String>,
    pub model: String,
    pub purpose: &'static str,
    pub counts: Counts,
    pub ended_ms: i64,
}
pub type Sink = Arc<dyn Fn(Record) + Send + Sync>;
#[derive(Clone)]
struct Context {
    round: Option<Arc<Round>>,
    sink: Sink,
    session: String,
    purpose: &'static str,
}
tokio::task_local! { static CURRENT: Context; }

pub async fn scope<F: Future>(
    sink: Option<Sink>,
    session: String,
    purpose: &'static str,
    work: F,
) -> F::Output {
    if let Some(sink) = sink {
        CURRENT
            .scope(
                Context {
                    round: None,
                    sink,
                    session,
                    purpose,
                },
                work,
            )
            .await
    } else {
        work.await
    }
}

pub(crate) async fn purpose<F: Future>(purpose: &'static str, work: F) -> F::Output {
    match CURRENT.try_with(Clone::clone) {
        Ok(ctx) => CURRENT.scope(Context { purpose, ..ctx }, work).await,
        Err(_) => work.await,
    }
}

// Tokio task locals are not automatically inherited by spawned tool workers.
pub(crate) fn inherit<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let ctx = CURRENT.try_with(Clone::clone);
    async move {
        match ctx {
            Ok(ctx) => CURRENT.scope(ctx, work).await,
            Err(_) => work.await,
        }
    }
}

pub(crate) fn active() -> bool {
    CURRENT.try_with(|_| ()).is_ok()
}

// One guard per HTTP attempt. Dropping a cancelled stream records a missing
// report instead of fabricating zero. Repeated cumulative reports replace it.
pub(crate) struct Attempt {
    ctx: Option<Context>,
    model: String,
    provider: String,
    message: Option<String>,
    pub counts: Counts,
}
impl Attempt {
    pub fn new(provider: &str, model: &str, metadata: Option<&Value>) -> Self {
        let message = metadata
            .and_then(|v| v["message_id"].as_str())
            .map(str::to_owned);
        let mut ctx = CURRENT.try_with(Clone::clone).ok();
        if let Some(c) = &mut ctx {
            if c.purpose == "chat" && crate::metadata_flag_enabled(metadata, "supervisor_run") {
                c.purpose = "supervisor";
            }
        }
        Self {
            ctx,
            provider: provider.to_owned(),
            model: model.to_owned(),
            message,
            counts: Counts::default(),
        }
    }
    pub fn for_purpose(profile: &ModelProfileConfig, purpose: &'static str) -> Self {
        Self::for_model(&provider(profile), &profile.model, purpose)
    }

    pub fn for_model(provider: &str, model: &str, purpose: &'static str) -> Self {
        let mut attempt = Self::new(provider, model, None);
        if let Some(ctx) = &mut attempt.ctx {
            ctx.purpose = purpose;
        }
        attempt
    }
    pub fn observe(&mut self, value: &Value) {
        if value.is_object() {
            self.counts.update(value);
        }
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(ctx) = self.ctx.take() {
            (ctx.sink)(Record {
                provider: std::mem::take(&mut self.provider),
                activity: None,
                session: ctx.session,
                message: self.message.take(),
                model: std::mem::take(&mut self.model),
                purpose: ctx.purpose,
                counts: self.counts,
                ended_ms: chrono::Utc::now().timestamp_millis(),
            });
        }
    }
}

pub(crate) fn observe_openai(
    provider: &str,
    model: &str,
    metadata: Option<&Value>,
) -> Box<dyn FnOnce(remi_agentloop::openai::OAIUsage) + Send> {
    let mut attempt = Attempt::new(provider, model, metadata);
    Box::new(move |raw| {
        let input = raw.prompt_tokens.map(u64::from);
        let output = raw.completion_tokens.map(u64::from);
        let total = input
            .zip(output)
            .map(|(i, o)| i + o)
            .or_else(|| raw.total_tokens.map(u64::from));
        attempt.counts = Counts {
            input,
            output,
            total,
            details: raw.details,
        };
        drop(attempt);
    })
}

// A round is scoped to polling its agent stream. Capturing it when tools
// start also keeps late background completions on the originating session.
struct Round {
    message: String,
    model: String,
    provider: String,
    started: i64,
}

impl Context {
    fn event(&self, activity: Activity) {
        let Some(round) = &self.round else { return };
        let time = if matches!(activity, Activity::Tool { .. }) {
            chrono::Utc::now().timestamp_millis()
        } else {
            round.started
        };
        (self.sink)(Record {
            provider: round.provider.clone(),
            session: self.session.clone(),
            message: Some(round.message.clone()),
            model: round.model.clone(),
            purpose: self.purpose,
            counts: Counts::default(),
            activity: Some(activity),
            ended_ms: time,
        });
    }
    fn skill(&self, doc: &SkillDocument, injected: bool) {
        self.event(Activity::Skill {
            name: doc.id.clone(),
            size: skill_size(&doc.content),
            injected,
        });
    }
}

pub(crate) struct RoundScope(Option<Context>);
impl RoundScope {
    pub fn start(
        profile: &ModelProfileConfig,
        snapshot: Option<&crate::ModelInputSnapshot>,
        injected: &[SkillDocument],
        catalog: impl FnOnce() -> Catalog,
        purpose: &'static str,
    ) -> Self {
        let Ok(mut ctx) = CURRENT.try_with(Clone::clone) else {
            return Self(None);
        };
        ctx.purpose = purpose;
        ctx.round = Some(Arc::new(Round {
            message: snapshot
                .map(|s| s.run_id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            model: profile.model.clone(),
            provider: provider(profile),
            started: chrono::Utc::now().timestamp_millis(),
        }));
        let (segments, tool_segments) = snapshot.map(input_segments).unwrap_or_default();
        ctx.event(Activity::Round {
            segments,
            tool_segments,
            catalog: catalog(),
        });
        for skill in injected {
            ctx.skill(skill, true);
        }
        Self(Some(ctx))
    }

    pub async fn run<F: Future>(&self, work: F) -> F::Output {
        match &self.0 {
            Some(ctx) => CURRENT.scope(ctx.clone(), work).await,
            None => work.await,
        }
    }
}

pub(crate) fn loaded_skill(doc: &SkillDocument) {
    let _ = CURRENT.try_with(|ctx| ctx.skill(doc, false));
}

/// One agent run, independent of per-request token meters and human wait time.
pub(crate) struct ApprovalMeter {
    ctx: Option<Context>,
    started: Instant,
    provider: String,
    model: String,
    name: String,
    phase: &'static str,
    pub model_steps: u32,
    pub checks: u32,
    pub status: &'static str,
}

impl ApprovalMeter {
    pub fn new(provider: String, model: &str, name: &str, phase: &'static str) -> Self {
        Self {
            ctx: CURRENT.try_with(Clone::clone).ok(),
            started: Instant::now(),
            provider,
            model: model.to_owned(),
            name: name.to_owned(),
            phase,
            model_steps: 0,
            checks: 0,
            status: "cancelled",
        }
    }
}

impl Drop for ApprovalMeter {
    fn drop(&mut self) {
        let duration_ms = self.started.elapsed().as_millis() as u64;
        tracing::info!(tool=%self.name, model=%self.model, phase=self.phase, status=self.status,
            model_steps=self.model_steps, checks=self.checks, duration_ms, "approval_agent.completed");
        if let Some(ctx) = self.ctx.take() {
            (ctx.sink)(Record {
                provider: std::mem::take(&mut self.provider),
                model: std::mem::take(&mut self.model),
                purpose: "approval",
                session: ctx.session,
                message: ctx.round.as_ref().map(|r| r.message.clone()),
                ended_ms: chrono::Utc::now().timestamp_millis(),
                counts: Counts::default(),
                activity: Some(Activity::Approval {
                    name: std::mem::take(&mut self.name),
                    phase: self.phase,
                    model_steps: self.model_steps,
                    checks: self.checks,
                    duration_ms,
                    status: self.status,
                }),
            });
        }
    }
}

pub(crate) struct ToolMeter {
    ctx: Option<Context>,
    name: String,
    started: Option<Instant>,
    elapsed: std::time::Duration,
}
impl ToolMeter {
    pub fn start(name: &str) -> Self {
        Self {
            ctx: CURRENT.try_with(Clone::clone).ok(),
            name: name.into(),
            started: Some(Instant::now()),
            elapsed: Default::default(),
        }
    }
    // A fast tool can return its stream before the other tools in the batch.
    // Exclude the registry join and waiting for the collector to be scheduled.
    pub fn pause(&mut self) {
        if let Some(start) = self.started.take() {
            self.elapsed += start.elapsed();
        }
    }
    pub fn resume(&mut self) {
        self.started.get_or_insert_with(Instant::now);
    }
    pub fn finish_result(&mut self, cancelled: bool, preview: &str) {
        if self.ctx.is_some() {
            self.pause();
            self.finish(if cancelled {
                "cancelled"
            } else {
                tool_status(&self.name, preview)
            });
        }
    }
    pub fn finish(&mut self, status: &'static str) {
        self.pause();
        if let Some(ctx) = self.ctx.take() {
            ctx.event(Activity::Tool {
                name: std::mem::take(&mut self.name),
                status,
                duration_ms: self.elapsed.as_millis() as u64,
            });
        }
    }
}
impl Drop for ToolMeter {
    fn drop(&mut self) {
        self.finish("cancelled");
    }
}

fn tool_status(name: &str, result: &str) -> &'static str {
    if matches!(name, "bash" | "ssh") {
        if let Ok(task) = serde_json::from_str::<Value>(result) {
            if task["status"] == "cancelled" {
                return "cancelled";
            }
            if task["timed_out"] == true
                || task["status"] == "not_found"
                || task["exit_code"].as_i64().is_some_and(|code| code != 0)
            {
                return "failed";
            }
        }
    }
    if name == "skill__get" && result.starts_with("Skill '") && result.contains("' not found.") {
        return "failed";
    }
    if crate::tool_pretty::tool_success(result) {
        "success"
    } else {
        "failed"
    }
}

#[cfg(test)]
pub(crate) fn test_profile() -> ModelProfileConfig {
    serde_json::from_value(serde_json::json!({
            "id":"demo","name":"Example","model":"deepseek-chat","max_output_tokens":512,
            "context_tokens":8192,"supports_images":false,"overflow_bytes":2048
    }))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cumulative_snapshots_keep_partial_details() {
        let mut counts = Counts::from_usage(
            &json!({"input_tokens":10,"input_tokens_details":{"cached_tokens":7}}),
        );
        counts.update(&json!({"input_tokens":null,"output_tokens":3,"output_tokens_details":{"reasoning_tokens":2}}));
        assert_eq!(counts.total, Some(13));
        assert_eq!(counts.details.cached, Some(7));
        assert_eq!(counts.details.reasoning, Some(2));
    }

    #[test]
    fn tool_outcome_recognizes_command_envelopes_and_failed_reads() {
        assert_eq!(tool_status("bash", r#"{"exit_code":0}"#), "success");
        assert_eq!(tool_status("bash", r#"{"exit_code":2}"#), "failed");
        assert_eq!(
            tool_status("bash", r#"{"timed_out":true,"exit_code":0}"#),
            "failed"
        );
        assert_eq!(tool_status("ssh", r#"{"status":"cancelled"}"#), "cancelled");
        assert_eq!(tool_status("ssh", r#"{"status":"not_found"}"#), "failed");
        assert_eq!(
            tool_status("skill__get", "Skill 'missing' not found."),
            "failed"
        );
        assert_eq!(tool_status("get", "error: failed to load"), "failed");
    }
}
