use std::future::Future;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::StreamExt;
use remi_agentloop::prelude::{
    AgentError, ChatCtx as ToolContext, DefaultToolRegistry, ResumePayload, Tool, ToolDefinition,
    ToolDefinitionContext, ToolOutput, ToolResult,
};
use remi_agentloop::tool::FunctionDefinition;

type DynamicToolFuture =
    BoxFuture<'static, Result<ToolResult<BoxStream<'static, ToolOutput>>, AgentError>>;

type DynamicToolHandler = Arc<
    dyn Fn(serde_json::Value, Option<ResumePayload>, ToolContext) -> DynamicToolFuture
        + Send
        + Sync,
>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicToolRisk {
    Low,
    Medium,
    High,
}

type RiskResolver = Arc<
    dyn Fn(&serde_json::Value, Option<&serde_json::Value>) -> DynamicToolRisk + Send + Sync,
>;

#[derive(Clone)]
pub struct DynamicTool {
    definition: ToolDefinition,
    handler: DynamicToolHandler,
    risk: Option<DynamicToolRisk>,
    risk_resolver: Option<RiskResolver>,
    override_builtin: bool,
}

impl DynamicTool {
    pub fn new<H, F, S>(definition: ToolDefinition, handler: H) -> Self
    where
        H: Fn(serde_json::Value, Option<ResumePayload>, ToolContext) -> F + Send + Sync + 'static,
        F: Future<Output = Result<ToolResult<S>, AgentError>> + Send + 'static,
        S: futures::Stream<Item = ToolOutput> + Send + 'static,
    {
        let handler = Arc::new(move |args, resume, ctx| {
            let fut = handler(args, resume, ctx);
            Box::pin(async move { Ok(fut.await?.map_stream(|stream| stream.boxed())) })
                as DynamicToolFuture
        });
        Self {
            definition,
            handler,
            risk: None,
            risk_resolver: None,
            override_builtin: false,
        }
    }

    pub fn from_parts<H, F, S>(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
        handler: H,
    ) -> Self
    where
        H: Fn(serde_json::Value, Option<ResumePayload>, ToolContext) -> F + Send + Sync + 'static,
        F: Future<Output = Result<ToolResult<S>, AgentError>> + Send + 'static,
        S: futures::Stream<Item = ToolOutput> + Send + 'static,
    {
        Self::new(
            ToolDefinition {
                tool_type: "function".to_string(),
                function: FunctionDefinition {
                    name: name.into(),
                    description: description.into(),
                    parameters,
                    extra_prompt: None,
                },
            },
            handler,
        )
    }

    /// Declare the approval risk used for every invocation of this host tool.
    /// Undeclared tools continue through the runtime's normal risk classifier.
    pub fn risk(mut self, risk: DynamicToolRisk) -> Self {
        self.risk = Some(risk);
        self.risk_resolver = None;
        self
    }

    pub fn declared_risk(&self) -> Option<DynamicToolRisk> {
        self.risk
    }

    /// Resolve risk from tool arguments and trusted run metadata at approval time.
    pub fn risk_by(
        mut self,
        resolve: impl Fn(&serde_json::Value, Option<&serde_json::Value>) -> DynamicToolRisk
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.risk = None;
        self.risk_resolver = Some(Arc::new(resolve));
        self
    }

    pub fn has_risk_resolver(&self) -> bool {
        self.risk_resolver.is_some()
    }

    pub fn resolve_risk(
        &self,
        arguments: &serde_json::Value,
        metadata: Option<&serde_json::Value>,
    ) -> Option<DynamicToolRisk> {
        self.risk_resolver.as_ref().map(|resolve| resolve(arguments, metadata)).or(self.risk)
    }

    /// Explicitly allow this host tool to replace a built-in tool with the
    /// same name. Without this opt-in, name collisions remain an error.
    pub fn override_builtin(mut self) -> Self {
        self.override_builtin = true;
        self
    }

    pub fn allows_builtin_override(&self) -> bool {
        self.override_builtin
    }
}

impl std::fmt::Debug for DynamicTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("DynamicTool").field("name", &self.name()).finish_non_exhaustive()
    }
}

impl Tool for DynamicTool {
    fn name(&self) -> &str {
        &self.definition.function.name
    }

    fn description(&self) -> &str {
        &self.definition.function.description
    }

    fn extra_prompt(&self, _ctx: &ToolDefinitionContext) -> Option<String> {
        self.definition.function.extra_prompt.clone()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        self.definition.function.parameters.clone()
    }

    async fn execute(
        &self,
        arguments: serde_json::Value,
        resume: Option<ResumePayload>,
        ctx: ToolContext,
    ) -> Result<ToolResult<impl futures::Stream<Item = ToolOutput> + 'static>, AgentError> {
        (self.handler)(arguments, resume, ctx).await
    }
}

pub fn register_dynamic_tool_definitions<H, F, S>(
    registry: &mut DefaultToolRegistry,
    definitions: impl IntoIterator<Item = ToolDefinition>,
    handler: H,
) where
    H: Fn(String, serde_json::Value, Option<ResumePayload>, ToolContext) -> F
        + Clone
        + Send
        + Sync
        + 'static,
    F: Future<Output = Result<ToolResult<S>, AgentError>> + Send + 'static,
    S: futures::Stream<Item = ToolOutput> + Send + 'static,
{
    for definition in definitions {
        let name = definition.function.name.clone();
        let handler = handler.clone();
        registry.register(DynamicTool::new(definition, move |args, resume, ctx| {
            handler(name.clone(), args, resume, ctx)
        }));
    }
}
