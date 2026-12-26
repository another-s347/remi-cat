//! Run-scoped adapter for external tools. No transport or global state.
use super::{
    registry::ToolRegistry, BoxedToolResult, BoxedToolStream, ToolDefinition,
    ToolDefinitionContext, ToolOutput, ToolResult,
};
use crate::{
    error::AgentError,
    types::{ChatCtx, ParsedToolCall, ResumePayload},
};
use futures::{
    future::{join_all, BoxFuture},
    stream::BoxStream,
};
use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

/// In-process only. Never serialize a ChatCtx into a remote request.
pub struct ExternalToolRequest {
    pub call: ParsedToolCall,
    pub context: ChatCtx,
    pub resume: Option<ResumePayload>,
}
pub type ProviderResult = Result<ToolResult<BoxStream<'static, ToolOutput>>, AgentError>;

/// Discovery uses a previously fetched catalog. Dropping the future or its
/// stream must release any provider-owned pending work.
pub trait ExternalToolProvider: Send + Sync {
    fn definitions(&self, ctx: &ToolDefinitionContext) -> Vec<ToolDefinition>;
    fn execute(&self, request: ExternalToolRequest) -> BoxFuture<'_, ProviderResult>;
}

/// Immutable per-run routing. Reject collisions rather than shadowing tools.
#[derive(Clone, Default)]
pub struct ProviderToolRegistry {
    definitions: Vec<ToolDefinition>,
    routes: HashMap<String, Arc<dyn ExternalToolProvider>>,
}
impl ProviderToolRegistry {
    pub fn snapshot(
        providers: impl IntoIterator<Item = Arc<dyn ExternalToolProvider>>,
        ctx: &ToolDefinitionContext,
    ) -> Result<Self, AgentError> {
        let mut registry = Self::default();
        for provider in providers {
            for definition in provider.definitions(ctx) {
                let name = &definition.function.name;
                if name.trim().is_empty() || registry.routes.contains_key(name) {
                    return Err(AgentError::tool(
                        name,
                        "empty or duplicate external tool name",
                    ));
                }
                registry.routes.insert(name.clone(), provider.clone());
                registry.definitions.push(definition);
            }
        }
        Ok(registry)
    }
    pub fn catalog(&self) -> &[ToolDefinition] {
        &self.definitions
    }
    /// Send-preserving entry point for hosts which own their dispatch loop.
    pub async fn invoke(
        &self,
        call: ParsedToolCall,
        resume: Option<ResumePayload>,
        ctx: &ChatCtx,
    ) -> ProviderResult {
        let provider = self
            .routes
            .get(&call.name)
            .ok_or_else(|| AgentError::ToolNotFound(call.name.clone()))?;
        let context = ctx.fork_for_tool(call.id.clone(), call.name.clone());
        provider
            .execute(ExternalToolRequest {
                call,
                context,
                resume,
            })
            .await
    }
}
impl ToolRegistry for ProviderToolRegistry {
    fn definitions(&self, _: &serde_json::Value) -> Vec<ToolDefinition> {
        self.definitions.clone()
    }
    fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }
    fn contains(&self, name: &str) -> bool {
        self.routes.contains_key(name)
    }
    fn execute_parallel<'a>(
        &'a self,
        calls: &'a [ParsedToolCall],
        resumes: &'a HashMap<String, ResumePayload>,
        ctx: &'a ChatCtx,
    ) -> Pin<Box<dyn Future<Output = Vec<(String, Result<BoxedToolResult, AgentError>)>> + 'a>>
    {
        Box::pin(join_all(calls.iter().map(move |call| async move {
            let result = self
                .invoke(call.clone(), resumes.get(&call.id).cloned(), ctx)
                .await
                .map(|result| result.map_stream(|stream| -> BoxedToolStream { stream }));
            (call.id.clone(), result)
        })))
    }
}
