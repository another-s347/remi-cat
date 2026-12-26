//! Invocation-private capability snapshots. Only the host supplies schemas and policy.
use super::{
    AgentError, Content, DynamicTool, DynamicToolRisk, ParsedToolCall, ToolOutput, ToolResult,
};
pub use super::{ChatCtx, ToolDefinition};
use anyhow::{ensure, Result};
use futures::{future::BoxFuture, stream, StreamExt};
pub use remi_agentloop::prelude::{
    ExternalToolProvider, ExternalToolRequest, ProviderResult, ProviderToolRegistry,
    ToolDefinitionContext,
};
pub use remi_agentloop::tool::FunctionDefinition;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

pub struct JsonProvider<F> {
    pub definitions: Vec<ToolDefinition>,
    pub handler: F,
}
impl<F, Fut> ExternalToolProvider for JsonProvider<F>
where
    F: Fn(String, Value) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Result<Value>> + Send + 'static,
{
    fn definitions(&self, _: &ToolDefinitionContext) -> Vec<ToolDefinition> {
        self.definitions.clone()
    }
    fn execute(&self, request: ExternalToolRequest) -> BoxFuture<'_, ProviderResult> {
        Box::pin(async move {
            let name = request.call.name;
            if request.resume.is_some() || !self.definitions.iter().any(|d| d.function.name == name)
            {
                return Err(AgentError::tool(
                    name,
                    "unknown capability or unsupported resume",
                ));
            }
            let cancel = request.context.runtime().cancellation();
            let value = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AgentError::tool(name,"external call cancelled; outcome may be unknown")),
                value = (self.handler)(name.clone(),request.call.arguments) => value.map_err(|e|AgentError::tool(name,e.to_string()))?,
            };
            Ok(ToolResult::Output(
                stream::iter([ToolOutput::text(value.to_string())]).boxed(),
            ))
        })
    }
}

/// Internal JSON calls never interpret provider data as context mutations,
/// interrupts, custom events or another tool invocation.
pub async fn invoke_json(
    registry: &ProviderToolRegistry,
    name: &str,
    arguments: Value,
    ctx: &ChatCtx,
) -> Result<Value> {
    let call = ParsedToolCall {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.to_owned(),
        arguments,
    };
    let ToolResult::Output(mut outputs) = registry.invoke(call, None, ctx).await? else {
        anyhow::bail!("external JSON calls cannot interrupt")
    };
    let Some(ToolOutput::Result(Content::Text(text))) = outputs.next().await else {
        anyhow::bail!("expected one JSON result")
    };
    ensure!(
        outputs.next().await.is_none(),
        "unexpected extra provider output"
    );
    Ok(serde_json::from_str(&text)?)
}

/// Explicit opt-in. Register as an ordinary DynamicTool so runtime policies
/// apply. Do not capture a global connection or override a builtin.
pub fn model_tool<F>(definition: ToolDefinition, risk: DynamicToolRisk, resolve: F) -> DynamicTool
where
    F: Fn(&ChatCtx) -> Option<Arc<ProviderToolRegistry>> + Send + Sync + 'static,
{
    let name = definition.function.name.clone();
    DynamicTool::new(definition, move |args, resume, ctx| {
        let registry = resolve(&ctx);
        let name = name.clone();
        async move {
            let registry = registry.ok_or_else(|| AgentError::ToolNotFound(name.clone()))?;
            registry
                .invoke(
                    ParsedToolCall {
                        id: uuid::Uuid::new_v4().to_string(),
                        name,
                        arguments: args,
                    },
                    resume,
                    &ctx,
                )
                .await
        }
    })
    .risk(risk)
}

pub struct BoundProvider<T> {
    pub info: T,
    pub registry: Arc<ProviderToolRegistry>,
    profile: String,
    session: String,
}
type Table<T> = Arc<Mutex<HashMap<String, Arc<BoundProvider<T>>>>>;
pub struct RunProviders<T>(Table<T>);
impl<T> Default for RunProviders<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}
impl<T> Clone for RunProviders<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
pub struct ProviderLease<T> {
    owner: Table<T>,
    id: String,
}
impl<T> Drop for ProviderLease<T> {
    fn drop(&mut self) {
        self.owner.lock().unwrap().remove(&self.id);
    }
}
impl<T> RunProviders<T> {
    pub fn bind(
        &self,
        id: &str,
        profile: &str,
        session: &str,
        info: T,
        registry: ProviderToolRegistry,
    ) -> Result<ProviderLease<T>> {
        ensure!(
            !id.is_empty() && !profile.is_empty() && !session.is_empty(),
            "missing run identity"
        );
        let mut table = self.0.lock().unwrap();
        ensure!(!table.contains_key(id), "duplicate provider binding");
        table.insert(
            id.into(),
            Arc::new(BoundProvider {
                info,
                registry: Arc::new(registry),
                profile: profile.into(),
                session: session.into(),
            }),
        );
        Ok(ProviderLease {
            owner: self.0.clone(),
            id: id.into(),
        })
    }
    pub fn lookup(&self, id: &str, profile: &str, session: &str) -> Option<Arc<BoundProvider<T>>> {
        let table = self.0.lock().unwrap();
        let binding = table.get(id)?;
        (binding.profile == profile && binding.session == session).then(|| binding.clone())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[tokio::test]
    async fn same_session_runs_have_distinct_snapshots() -> Result<()> {
        let runs = RunProviders::default();
        let snapshot = |label: &'static str| {
            let provider:Arc<dyn ExternalToolProvider>=Arc::new(JsonProvider {
                definitions:vec![serde_json::from_value(json!({"type":"function","function":{"name":"echo","description":"test","parameters":{}}})).unwrap()],
                handler:move |_:String,args:Value| async move {Ok(json!([label,args]))},
            });
            ProviderToolRegistry::snapshot([provider], &Default::default()).unwrap()
        };
        let a = runs.bind("a", "p", "s", (), snapshot("A"))?;
        let _b = runs.bind("b", "p", "s", (), snapshot("B"))?;
        assert!(runs.bind("a", "p", "s", (), snapshot("B")).is_err());
        assert!(runs.lookup("a", "p", "other").is_none());
        assert!(runs.lookup("a", "other", "s").is_none());
        for (id, label) in [("a", "A"), ("b", "B")] {
            let binding = runs.lookup(id, "p", "s").unwrap();
            let ctx = ChatCtx::default();
            assert_eq!(
                invoke_json(&binding.registry, "echo", json!(1), &ctx).await?,
                json!([label, 1])
            );
            assert!(invoke_json(&binding.registry, "missing", json!(1), &ctx)
                .await
                .is_err());
            ctx.cancel();
            assert!(invoke_json(&binding.registry, "echo", json!(1), &ctx)
                .await
                .is_err());
        }
        use super::super::Tool;
        let definition = runs.lookup("a", "p", "s").unwrap().registry.catalog()[0].clone();
        let runs_for_tool = runs.clone();
        let tool = model_tool(definition, DynamicToolRisk::High, move |_| {
            runs_for_tool
                .lookup("a", "p", "s")
                .map(|r| r.registry.clone())
        });
        assert_eq!(tool.declared_risk(), Some(DynamicToolRisk::High));
        assert!(!tool.allows_builtin_override());
        assert!(tool
            .execute(json!(42), None, ChatCtx::default())
            .await?
            .is_output());
        drop(a);
        assert!(tool
            .execute(json!(42), None, ChatCtx::default())
            .await
            .is_err());
        assert!(runs.lookup("a", "p", "s").is_none());
        assert!(runs.lookup("b", "p", "s").is_some());
        Ok(())
    }
}

/// One suspended, approved tool. State and earlier outcomes stay in the
/// driving stream; only `call` and the opaque interrupt ID leave the process.
/// This is deliberately not serializable or cloneable across connections.
pub struct ExternalStep {
    pub call: ParsedToolCall,
    pub id: remi_agentloop::types::InterruptId,
    answer: std::sync::OnceLock<Result<Value, String>>,
    ready: tokio::sync::Notify,
}
impl std::fmt::Debug for ExternalStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalStep")
            .field("name", &self.call.name)
            .finish_non_exhaustive()
    }
}
const EXTERNAL_STEP: &str = "remi.external_tool";
/// Return this interrupt from an approved host tool. On reentry, consume the
/// supplied ResumePayload instead of executing its initial side effects again.
pub fn suspend<S>(name: String, arguments: Value) -> ToolResult<S> {
    ToolResult::Interrupt(remi_agentloop::tool::InterruptRequest::new(
        EXTERNAL_STEP,
        serde_json::json!({"name":name,"arguments":arguments}),
    ))
}
impl ExternalStep {
    pub fn from_result<S>(
        id: &str,
        result: &Result<ToolResult<S>, AgentError>,
    ) -> Option<Arc<Self>> {
        let Ok(ToolResult::Interrupt(request)) = result else {
            return None;
        };
        if request.kind != EXTERNAL_STEP {
            return None;
        }
        Some(Arc::new(Self {
            call: ParsedToolCall {
                id: id.into(),
                name: request.data["name"].as_str()?.to_owned(),
                arguments: request.data.get("arguments")?.clone(),
            },
            id: request.interrupt_id.clone(),
            answer: Default::default(),
            ready: Default::default(),
        }))
    }
    pub fn resume(&self, answer: Result<Value, String>) -> bool {
        if self.answer.set(answer).is_err() {
            return false;
        }
        self.ready.notify_one();
        true
    }
    pub async fn wait(&self) -> Result<super::ResumePayload, AgentError> {
        if self.answer.get().is_none() {
            if tokio::time::timeout(std::time::Duration::from_secs(600), self.ready.notified())
                .await
                .is_err()
            {
                self.resume(Err(
                    "External call expired; outcome unknown. Do not retry automatically.".into(),
                ));
            }
        }
        let answer = self
            .answer
            .get()
            .expect("only resume wakes a suspended call");
        Ok(super::ResumePayload {
            interrupt_id: self.id.clone(),
            result: answer
                .clone()
                .map_err(|e| AgentError::tool(&self.call.name, e))?,
        })
    }
}
