//! Only decisions produced locally for the current invocation carry authority.
use super::*;
use serde_json::json;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelDecision {
    Allow,
    AllowRedacted,
    Ask,
    Deny,
}

impl ModelDecision {
    pub(super) fn allows(self) -> bool {
        matches!(self, Self::Allow | Self::AllowRedacted)
    }
}

impl ToolRiskReview {
    pub(super) fn check_authorization(&mut self, metadata: Option<&Value>) {
        if self.risk == ToolRiskLevel::Safe || !self.decision.is_some_and(ModelDecision::allows) {
            return;
        }
        let task = context::transcript(metadata)
            .and_then(|v| v["user_task"].as_str())
            .unwrap_or("")
            .trim();
        if task.is_empty() || task == "[已隐藏敏感内容]" {
            self.decision = Some(ModelDecision::Ask);
            self.requires_human_approval = true;
            self.reason = "缺少可核实的用户任务或授权信息。".into();
        } else if self.requires_human_approval || !self.concerns.is_empty() {
            self.decision = Some(ModelDecision::Ask);
            self.requires_human_approval = true;
        }
    }

    pub(super) fn permits_risk(&self) -> bool {
        self.decision.is_some_and(ModelDecision::allows)
            && !self.requires_human_approval
            && self.concerns.is_empty()
    }

    pub(super) fn needs_user(&self) -> bool {
        self.decision != Some(ModelDecision::Deny) && !self.permits_risk()
    }

    fn explanation(&self) -> String {
        let reason = self
            .reason
            .trim()
            .replace("，需人工确认。", "。")
            .replace("，需人工核对。", "。");
        if self.decision.is_none() && !self.requires_human_approval {
            format!("审批模型未给出明确的授权决定。{reason}")
        } else {
            reason
        }
    }

    pub(super) fn advice(&self) -> String {
        if self.needs_user() {
            return format!("请你决定。{}", self.explanation());
        }
        let advice = if self.permits_risk() {
            "建议同意"
        } else {
            "建议拒绝"
        };
        format!("{advice}。{}", self.explanation())
    }

    pub(crate) fn refusal(&self) -> String {
        if self.decision.is_none() {
            // Review service failures and timeouts never produced a verdict.
            // Keep the "需人工确认" signal instead of framing this as a denial.
            return format!("审批未完成，操作未执行。{}", self.reason.trim());
        }
        format!("审批拒绝，操作未执行。{}", self.explanation())
    }
}

// Desktop tools validate their targets and build a separate approval snapshot
// inside execute(). Scope the private task transcript to the polled future,
// never serializing it into tool arguments, events, or shared session state.
#[derive(Clone)]
struct ReviewScope {
    manager: Arc<ToolApprovalManager>,
    reviewer: Option<Arc<ModelApprovalReviewer>>,
    session: String,
    metadata: Option<Value>,
}
tokio::task_local! { static CURRENT: ReviewScope; }

pub(crate) async fn scope_review<T>(
    manager: Arc<ToolApprovalManager>,
    reviewer: Option<Arc<ModelApprovalReviewer>>,
    session: String,
    metadata: Option<Value>,
    work: impl std::future::Future<Output = T>,
) -> T {
    CURRENT
        .scope(
            ReviewScope {
                manager,
                reviewer,
                session,
                metadata,
            },
            work,
        )
        .await
}

/// Capture while constructing a host tool. Its output stream can be
/// consumed on a background task after the review scope has ended.
pub fn current_tool_output_redactor() -> impl Fn(String) -> String + Send + Sync + 'static {
    let redactor = CURRENT
        .try_with(|scope| scope.manager.shell.redactor.clone())
        .ok()
        .flatten();
    move |text| match &redactor {
        Some(shared) => shared
            .read()
            .map(|guard| guard.redact(&text))
            .unwrap_or_else(|_| "[redacted]".into()),
        None => text,
    }
}

pub(crate) fn current_review_history() -> Option<history::History> {
    CURRENT
        .try_with(|scope| scope.reviewer.as_ref().map(|r| r.history.clone()))
        .ok()
        .flatten()
}

pub(crate) fn current_review_metadata() -> Option<Value> {
    CURRENT
        .try_with(|scope| scope.metadata.clone())
        .ok()
        .flatten()
}

pub enum HostDecision {
    Allow,
    Deny(String),
    Ask(Option<(ModelDecision, String)>),
}

pub async fn review_host_operation(payload: &Value) -> HostDecision {
    let Ok(scope) = CURRENT.try_with(Clone::clone) else {
        // Direct host/UI requests have no agent session. Preserve their prompt.
        return HostDecision::Ask(None);
    };
    if scope.manager.session_policy(&scope.session).await == ApprovalSessionPolicy::AllowAll {
        return HostDecision::Allow;
    }
    let mut input = payload["input"].clone();
    if payload["credential"] == true {
        input = json!({"key":input["key"]});
    } else if payload["operation"] == "apps.development.authorize" {
        // This host-generated description contains the effect, never the key.
        if let Some(fields) = input.as_object_mut() {
            if let Some(effect) = fields.remove("authorization") {
                fields.insert("effect".into(), effect);
            }
        }
    }
    let args = json!({
        "operation":payload["operation"], "profile":payload["profileKey"],
        "scope":payload["scope"], "target":payload["target"],
        "credential":payload["credential"], "input":input,
    });
    let tool = "desktop_operation";
    let request = ToolApprovalRequest {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: scope.session.clone(),
        run_id: String::new(),
        tool_call_id: String::new(),
        tool_name: tool.into(),
        risk: ToolRiskLevel::Risky,
        args_summary: redacted_args_json(&args),
        command_key: Some(command_key(tool, &args)),
        model_review_reason: Some(AUTHORIZATION_REQUIRED.into()),
        platform: Some("desktop".into()),
        app_id: None,
        review: None,
    };
    let review = if request.verified_args().is_none()
        || scope.manager.contains_registered_secret(&args)
        || context::contains_secret_value(&args)
    {
        review_failure("桌面请求含有敏感内容，无法安全核实操作范围。")
    } else if let Some(reviewer) = scope.reviewer {
        reviewer
            .review_with_context(
                &request,
                scope.metadata.as_ref(),
                Some(&scope.manager),
                |r| {
                    r.risk = ToolRiskLevel::Risky;
                },
            )
            .await
    } else {
        review_failure("未配置审查模型。")
    };
    let policy = scope.manager.session_policy(&scope.session).await;
    if policy == ApprovalSessionPolicy::AllowAll {
        HostDecision::Allow
    } else if review.needs_user() {
        HostDecision::Ask(Some((ModelDecision::Ask, review.advice())))
    } else if policy == ApprovalSessionPolicy::Strict {
        HostDecision::Ask(Some((
            if review.permits_risk() {
                ModelDecision::Allow
            } else {
                ModelDecision::Deny
            },
            review.advice(),
        )))
    } else if review.permits_risk() {
        HostDecision::Allow
    } else {
        HostDecision::Deny(review.refusal())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_failure_is_never_presented_as_an_approval_denial() {
        let review = review_failure("审查服务返回 HTTP 400，需人工确认。");
        assert!(review.needs_user());
        let refusal = review.refusal();
        assert!(refusal.starts_with("审批未完成，操作未执行。"), "{refusal}");
        assert!(refusal.contains("需人工确认"), "{refusal}");
        assert!(!refusal.starts_with("审批拒绝"), "{refusal}");

        let mut denied = review_failure("审查服务返回 HTTP 400，需人工确认。");
        denied.decision = Some(ModelDecision::Deny);
        assert!(denied.refusal().starts_with("审批拒绝，操作未执行。"));
    }
}
