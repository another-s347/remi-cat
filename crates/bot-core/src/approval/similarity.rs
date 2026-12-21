//! Only explicit grants are examples. A model match never extends a grant.
use super::*;
use serde_json::json;

const MAX_EXAMPLES: usize = 16;

pub(super) struct Example {
    scope: String,
    args: Value,
}

impl std::fmt::Debug for Example {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Example")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl ApprovalState {
    pub(super) fn strict(&self, session: &str) -> bool {
        self.policies.get(session) == Some(&ApprovalSessionPolicy::Strict)
    }

    pub(super) fn remember(&mut self, request: &ToolApprovalRequest, scope: String) {
        let Some(args) = request.verified_args() else {
            return;
        };
        let examples = self.similar.entry(request.session_id.clone()).or_default();
        examples.retain(|e| e.scope != scope || e.args != args);
        examples.insert(0, Example { scope, args });
        examples.truncate(MAX_EXAMPLES);
    }
}

impl ToolApprovalManager {
    pub(super) async fn similarity_scope(
        &self,
        request: &ToolApprovalRequest,
        reviewer: Option<&ModelApprovalReviewer>,
        metadata: Option<&Value>,
    ) -> Option<String> {
        let reviewer = reviewer?;
        if request.session_id.trim().is_empty()
            || !request.supports_decision(ToolApprovalDecision::AllowSimilarSession)
            || self.state.lock().await.strict(&request.session_id)
        {
            return None;
        }
        let args = request.verified_args()?;
        let target = [
            "host",
            "user",
            "port",
            "named",
            "acp_session_id",
            "app_id",
            "app",
            "cwd",
            "workspace",
            "chat_id",
            "recipient",
        ]
        .map(|field| &args[field]);
        Some(command_key(
            &request.tool_name,
            &json!([
                self.shell.workspace(metadata),
                request.app_id,
                request.platform,
                reviewer.model(),
                context::warnings(metadata),
                request
                    .review
                    .as_ref()
                    .and_then(|r| r.evidence_key.as_deref()),
                target,
            ]),
        ))
    }

    pub(super) async fn matches_grant(
        &self,
        request: &ToolApprovalRequest,
        scope: &str,
        reviewer: &ModelApprovalReviewer,
    ) -> bool {
        let examples: Vec<Value> = {
            let state = self.state.lock().await;
            if state.strict(&request.session_id) {
                return false;
            }
            state
                .similar
                .get(&request.session_id)
                .into_iter()
                .flatten()
                .filter(|e| e.scope == scope)
                .map(|e| e.args.clone())
                .collect()
        };
        if examples.is_empty() {
            return false;
        }
        let Some(args) = request.verified_args() else {
            return false;
        };
        let input = json!({"tool": request.tool_name, "authorized": examples, "proposed": args});
        let mut meter = reviewer.meter(&request.tool_name, "similarity");
        meter.model_steps = 1;
        let matched = match &reviewer.backend {
            ApprovalReviewerBackend::Chat(profile) => {
                let Ok(text) = reviewer
                    .complete_review(
                        profile,
                        &format!("{}\n{}", prompts::MATCH_POLICY, prompts::MATCH_OUTPUT),
                        &input.to_string(),
                    )
                    .await
                else {
                    meter.status = "manual";
                    return false;
                };
                serde_json::from_str::<Comparison>(&text).is_ok_and(|answer| {
                    answer.reference_index.is_some_and(|i| i < examples.len())
                        && answer.same_purpose
                        && answer.same_scope
                        && answer.certain
                })
            }
            ApprovalReviewerBackend::Jev {
                profile,
                min_low_probability,
            } => {
                let body = json!({
                    "model":profile.model, "state":input,
                    "questions":{"tool_risk":{
                        "type":"choice","instructions":prompts::MATCH_POLICY,
                        "criteria":{
                            "safe":"Certain match in both purpose and scope to a single authorized operation.",
                            "risky":"Different, ambiguous, expanded or uncertain."
                        }
                    }}
                });
                let verdict = reviewer
                    .jev_choice(profile, min_low_probability.max(0.95), body)
                    .await;
                verdict.risk == ToolRiskLevel::Safe && !verdict.requires_human_approval
            }
        };
        meter.status = if matched { "matched" } else { "unmatched" };
        matched
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Comparison {
    reference_index: Option<usize>,
    same_purpose: bool,
    same_scope: bool,
    certain: bool,
}
