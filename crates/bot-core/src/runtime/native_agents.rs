//! Model-facing collaboration tools. Backends stay private to the current agent.
use super::*;
use anyhow::{ensure, Context};
use remi_agentloop::{
    tool::{BoxedToolResult, BoxedToolStream},
    types::ParsedToolCall,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::collaboration::*;
pub(super) const SKILL_NAME: &str = "agent-collaboration";

pub(super) fn skill() -> crate::skill::BuiltinSkill {
    const CONTENT: &str = include_str!("../../skills/agent-collaboration/SKILL.md");
    crate::skill::BuiltinSkill {
        name: SKILL_NAME,
        description: CONTENT
            .lines()
            .find_map(|line| line.strip_prefix("description: "))
            .expect("collaboration skill description"),
        content: CONTENT.into(),
    }
}

pub(super) fn available(agent: &CatAgent<InnerAgent>) -> bool {
    NAMES
        .iter()
        .all(|name| cat_agent_tool_available(agent, name))
}

pub(super) fn adapter(name: &str) -> bool {
    matches!(name, "external_agent_ask" | "external_agent_discover")
}
fn has_legacy_route(allowed: &[String], acp: &str) -> bool {
    allowed.iter().any(|n| {
        adapter(n) || n == acp || (n.starts_with("agent__") && !NAMES.contains(&n.as_str()))
    })
}
pub(super) fn allow(allowed: &mut Vec<String>, acp: &str) {
    if has_legacy_route(allowed, acp) && !allowed.iter().any(|n| NAMES.contains(&n.as_str())) {
        allowed.extend(NAMES.map(String::from));
    }
}

pub(super) fn register(
    deps: &LocalToolDeps,
    registry: &mut DefaultToolRegistry,
    include_host: bool,
) {
    let allowed = |name: &str| {
        deps.allowed
            .as_ref()
            .is_none_or(|items| items.iter().any(|n| n == name))
    };
    let mut backends = std::mem::take(registry);
    let mut local = Vec::new();
    for def in backends.definitions(&Value::Null) {
        let f = def.function;
        if allowed(&f.name) {
            let id = f.name.strip_prefix("agent__").expect("delegate name");
            if f.name == delegate_tool_name(&deps.active_agent_id) {
                continue;
            }
            let description = f
                .description
                .split(". Every call must choose")
                .next()
                .unwrap_or_default();
            local.push(json!({"id":format!("local:{id}"),"name":id,"description":description}));
        }
    }
    if include_host {
        for tool in &deps.host_tools {
            if (adapter(tool.name()) || NAMES.contains(&tool.name())) && allowed(tool.name()) {
                backends.register(tool.clone());
            }
        }
        let acp = deps.acp_backend.active_tool_name();
        if allowed(&acp) && !backends.contains(&acp) && deps.acp_backend.active_tool_available() {
            local.push(json!({"id":format!("acp:{acp}"),"name":acp,"description":deps.acp_backend.active_tool_description()}));
            acp::register_acp_tools_with_reviewer(
                &mut backends,
                deps.acp_backend.clone(),
                deps.approval_manager.clone(),
                deps.approval_reviewer.clone(),
            );
        }
    }
    if local.is_empty() && !backends.contains("external_agent_discover") {
        if include_host {
            for tool in &deps.host_tools {
                if NAMES.contains(&tool.name()) && allowed(tool.name()) {
                    registry.register(tool.clone());
                }
            }
        }
        return;
    }
    let router = Arc::new(Router {
        backends,
        local,
        root: deps.data_dir.join("agent-sessions"),
        owner: deps.active_agent_id.clone(),
        redactor: deps.redactor.clone(),
        sessions: deps.subagent_sessions.clone(),
    });
    for name in NAMES {
        registry.register(AgentTool(name, router.clone()));
    }
}

struct Router {
    backends: DefaultToolRegistry,
    local: Vec<Value>,
    root: PathBuf,
    owner: String,
    redactor: SharedRedactor,
    sessions: Arc<SubagentSessionCoordinator>,
}
struct AgentTool(&'static str, Arc<Router>);

#[derive(Serialize, Deserialize)]
struct Session {
    id: String,
    agent: String,
    backend_session: Option<String>,
    updated_at: String,
    messages: Vec<Value>,
    status: String,
}
impl Session {
    fn active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "running" | "waiting_approval" | "waiting_input"
        )
    }
    fn summary(&self) -> Value {
        json!({"id":self.id,"agent":self.agent,"status":self.status,"updated_at":self.updated_at,
          "title":self.messages.first().and_then(|v|v["text"].as_str()).unwrap_or("").chars().take(80).collect::<String>()})
    }
    fn save(&mut self, dir: &Path) -> anyhow::Result<()> {
        self.updated_at = chrono::Utc::now().to_rfc3339();
        let file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(file.as_file(), self)?;
        file.persist(dir.join(format!("{}.json", self.id)))?;
        Ok(())
    }
}

fn output(value: Value) -> BoxedToolResult {
    ToolResult::Output(Box::pin(futures::stream::iter([ToolOutput::text(
        value.to_string(),
    )])))
}
impl Router {
    fn directory(&self, ctx: &ToolContext) -> PathBuf {
        // The model loop can be rebuilt between turns. Its execution ID is not the conversation ID.
        let thread = crate::agent::outer_thread_id_from_metadata(
            &ctx.thread_id().0,
            ctx.metadata().as_ref(),
        );
        let key = json!([self.owner, thread]).to_string();
        self.root
            .join(Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes()).to_string())
    }
    async fn call(
        &self,
        name: &str,
        arguments: Value,
        ctx: &ToolContext,
    ) -> anyhow::Result<BoxedToolResult> {
        let call = ParsedToolCall {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            arguments,
        };
        Ok(self
            .backends
            .execute_parallel(&[call], &HashMap::new(), ctx)
            .await
            .pop()
            .context("missing backend result")?
            .1?)
    }
    async fn agents(
        &self,
        ctx: &ToolContext,
        project: &mut Option<Value>,
    ) -> anyhow::Result<Vec<Value>> {
        let mut items = self.local.clone();
        if self.backends.contains("agent__discover") {
            let mut cursor = Value::Null;
            loop {
                let input = json!({"limit":100,"cursor":cursor});
                let ToolResult::Output(mut stream) =
                    self.call("agent__discover", input, ctx).await?
                else {
                    anyhow::bail!("unexpected discovery interrupt")
                };
                cursor = Value::Null;
                while let Some(event) = stream.next().await {
                    if let ToolOutput::Result(text) = event {
                        let data: Value = serde_json::from_str(&text.text_content())?;
                        if data["success"] == false {
                            anyhow::bail!("{}", data["message"].as_str().or_else(|| data["error"].as_str())
                                .unwrap_or("Could not load the agent list. Check the Desktop connection and retry."));
                        }
                        if project.is_none() && data["project"].is_object() {
                            *project = Some(data["project"].clone());
                        }
                        items.extend(
                            data["agents"]
                                .as_array()
                                .context("invalid agent catalog")?
                                .iter()
                                .cloned(),
                        );
                        cursor = data["next_cursor"].clone();
                    }
                }
                if cursor.is_null() {
                    return Ok(items);
                }
            }
        }
        if !self.backends.contains("external_agent_discover") {
            return Ok(items);
        }
        let ToolResult::Output(mut stream) =
            self.call("external_agent_discover", json!({}), ctx).await?
        else {
            anyhow::bail!("unexpected discovery interrupt")
        };
        while let Some(event) = stream.next().await {
            if let ToolOutput::Result(text) = event {
                let data: Value = serde_json::from_str(&text.text_content())?;
                for entry in data
                    .as_array()
                    .or_else(|| data["agents"].as_array())
                    .context("invalid agent catalog")?
                {
                    let Some(reference) = entry["reference"].as_str() else {
                        continue;
                    };
                    if entry["endpoint_type"] == "remote" {
                        continue;
                    }
                    let mut row = entry.clone();
                    let id = format!("profile:{reference}");
                    if items.iter().any(|item| item["id"] == id) {
                        continue;
                    }
                    row["id"] = json!(id);
                    items.push(row);
                }
            }
        }
        Ok(items)
    }
    fn read(&self, dir: &Path, id: &str) -> anyhow::Result<Session> {
        let raw = id.strip_prefix("acp-").unwrap_or(id);
        ensure!(
            Uuid::parse_str(raw).is_ok_and(|uuid| uuid.to_string() == raw),
            session_lookup_error(false)
        );
        let path = dir.join(format!("{id}.json"));
        let mut row: Session = serde_json::from_reader(std::fs::File::open(&path).map_err(
            |error| match error.kind() {
                std::io::ErrorKind::NotFound => session_lookup_error(false),
                _ => anyhow::Error::new(error).context("cannot read collaboration session"),
            },
        )?)?;
        ensure!(
            row.id == id && row.agent.starts_with("acp:") == id.starts_with("acp-"),
            "invalid session identity"
        );
        if row.active() && lock(dir, id).is_ok() {
            row.status = "interrupted".into();
        }
        Ok(row)
    }
    fn redact(&self, text: &str) -> String {
        self.redactor
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .redact(text)
    }
    // Only an active backend may accept a steer. Never start another turn on a busy session.
    async fn steer(&self, row: &Session, message: &str) -> anyhow::Result<()> {
        check_steer(&row.status)?;
        if let Some(agent) = row.agent.strip_prefix("local:") {
            let task = self
                .sessions
                .remote(&format!("subagent:{agent}:{}", row.id))
                .context("No running subtask was found. The follow-up was not sent. Check the session with agent__inspect.")?;
            task.client
                .steer(&task.task_id, Content::text(message))
                .await
                .map_err(anyhow::Error::msg)?;
        } else {
            anyhow::bail!("This agent cannot accept a follow-up while running. Wait for completion and send it to the same session.")
        }
        Ok(())
    }
    async fn execute(
        self: &Arc<Self>,
        name: &str,
        args: Args,
        ctx: ToolContext,
    ) -> anyhow::Result<BoxedToolResult> {
        let dir = self.directory(&ctx);
        let discover = name == "agent__discover";
        args.validate(name)?;
        let send = matches!(name, "agent__start" | "agent__chat");
        if let Some(id) = &args.session {
            let metadata = ctx.metadata();
            let thread =
                crate::agent::outer_thread_id_from_metadata(&ctx.thread_id().0, metadata.as_ref());
            let raw = id.strip_prefix("project:").unwrap_or(id);
            ensure!(
                raw != thread && raw != ctx.thread_id().0,
                session_lookup_error(true)
            );
        }
        if args.scope == Some(SessionScope::Project) && !self.backends.contains(name) {
            return Ok(output(page(vec![], &args, "sessions")?));
        }
        // A host can supply the same collaboration API for additional agents.
        // Only native sessions are persisted by this backend.
        if self.backends.contains(name) {
            let host_agent = args
                .agent
                .as_deref()
                .is_some_and(|id| !id.starts_with("local:") && !id.starts_with("acp:"));
            let host_session = args.session.as_deref().is_some_and(|id| {
                Uuid::parse_str(id).is_ok() && !dir.join(format!("{id}.json")).exists()
            });
            if host_agent
                || host_session
                || args.scope == Some(SessionScope::Project)
                || args
                    .session
                    .as_deref()
                    .is_some_and(|id| id.starts_with("project:") || id.starts_with("env:"))
            {
                return self.call(name, serde_json::to_value(args)?, &ctx).await;
            }
        }
        let session = args
            .session
            .as_deref()
            .map(|id| self.read(&dir, id))
            .transpose()?;
        let agent = args
            .agent
            .as_deref()
            .or_else(|| session.as_ref().map(|s| s.agent.as_str()));
        ensure!(
            !agent
                .and_then(|id| id.strip_prefix("local:"))
                .is_some_and(|id| delegate_tool_name(id) == delegate_tool_name(&self.owner)),
            "Cannot delegate to yourself."
        );
        let mut project = None;
        let items = if agent.is_some_and(|id| id.starts_with("local:") || id.starts_with("acp:")) {
            self.local.clone()
        } else {
            self.agents(&ctx, &mut project).await?
        };
        let Some(agent) = agent else {
            let mut result = page(items, &args, "agents")?;
            if let Some(project) = project {
                result["project"] = project;
            }
            return Ok(output(result));
        };
        let item = items
            .iter()
            .find(|row| row["id"] == agent)
            .context("This agent is unavailable. Use agent__discover and copy an available ID including its prefix.")?;
        if discover {
            let mut rows = Vec::new();
            if dir.is_dir() {
                for file in std::fs::read_dir(&dir)? {
                    let path = file?.path();
                    if path.extension().is_some_and(|e| e == "json") {
                        let row = self.read(
                            &dir,
                            path.file_stem()
                                .unwrap()
                                .to_str()
                                .context("invalid session name")?,
                        )?;
                        if row.agent == agent
                            && (row.status == "running" || args.scope == Some(SessionScope::Recent))
                        {
                            rows.push(row.summary());
                        }
                    }
                }
            }
            rows.sort_by(|a, b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()));
            return Ok(output(page(rows, &args, "sessions")?));
        }
        if !send {
            if let Some(row) = session {
                let mut info = row.summary();
                let mut history =
                    page(row.messages.into_iter().rev().collect(), &args, "messages")?;
                history["messages"].as_array_mut().unwrap().reverse();
                info.as_object_mut()
                    .unwrap()
                    .append(history.as_object_mut().unwrap());
                return Ok(output(info));
            }
            let mut details = item.clone();
            if details["status"].is_null() {
                details["status"] = json!("available");
            }
            let mut capabilities = vec!["discover_sessions", "inspect_session"];
            if !agent.starts_with("profile:") || self.backends.contains("external_agent_ask") {
                capabilities.extend(["start", "chat"]);
            }
            details["capabilities"] = json!(capabilities);
            return Ok(output(details));
        }
        let message = args.message.unwrap();
        let agent = agent.to_owned();
        let acp = agent.starts_with("acp:");
        let mut row = match session {
            Some(row) => row,
            None if name == "agent__start" => Session {
                id: format!("{}{}", if acp { "acp-" } else { "" }, Uuid::new_v4()),
                agent: agent.clone(),
                backend_session: None,
                updated_at: String::new(),
                messages: Vec::new(),
                status: String::new(),
            },
            None => anyhow::bail!("agent__chat requires an existing session."),
        };
        std::fs::create_dir_all(&dir)?;
        let guard = match lock(&dir, &row.id) {
            Ok(guard) => guard,
            Err(err)
                if row.active()
                    && err.downcast_ref::<std::io::Error>().is_some_and(|e| {
                        e.raw_os_error() == fs2::lock_contended_error().raw_os_error()
                    }) =>
            {
                let gate = self
                    .sessions
                    .session_lock(&format!("router:{}", row.id))
                    .await;
                let _writer = gate.lock().await;
                row = self.read(&dir, &row.id)?;
                self.steer(&row, &message).await?;
                row.messages
                    .push(json!({"role":"user","text":self.redact(&message),"steer":true}));
                row.save(&dir).context("The follow-up was queued but its history could not be saved. Do not resend it. Wait for the result.")?;
                return Ok(output(
                    json!({"agent":agent,"session":row.id,"status":"queued"}),
                ));
            }
            Err(err) => return Err(err),
        };
        if !row.messages.is_empty() {
            row = self.read(&dir, &row.id)?;
        }
        let (backend, input) = if let Some(id) = agent.strip_prefix("local:") {
            (
                format!("agent__{id}"),
                json!({"named":row.id,"task":message}),
            )
        } else if let Some(id) = agent.strip_prefix("acp:") {
            ensure!(
                row.messages.is_empty() || row.backend_session.is_some(),
                "The previous connection did not establish an ACP session. Check connectivity and start a new session with agent__start."
            );
            (
                id.into(),
                json!({"session_id":row.backend_session,"message":message}),
            )
        } else {
            (
                "external_agent_ask".into(),
                json!({"profile":item["reference"],"task":message,"named":row.id}),
            )
        };
        ensure!(
            self.backends.contains(&backend),
            "This agent cannot receive messages. Check capabilities with agent__inspect and choose another agent."
        );
        row.messages
            .push(json!({"role":"user","text":self.redact(&message)}));
        row.status = "running".into();
        row.save(&dir)?;
        let gate = self
            .sessions
            .session_lock(&format!("router:{}", row.id))
            .await;
        let router = self.clone();
        let stream: BoxedToolStream = Box::pin(stream! {
            let _guard=guard;
            let mut text=String::new();
            let mut error=None;
            match router.call(&backend,input,&ctx).await {
                Ok(ToolResult::Output(mut events))=>{
                    while let Some(event)=events.next().await {
                        match event {
                            ToolOutput::Result(content)=>text.push_str(&content.text_content()),
                            ToolOutput::SubSession(event)=>{
                                let status=match cat_event_from_subagent_approval_marker(&event){
                                    Some(CatEvent::ToolApprovalRequested(_))=>Some("waiting_approval"),
                                    Some(CatEvent::UserQuestionRequested(_))=>Some("waiting_input"),
                                    Some(CatEvent::ToolApprovalResolved{..}|CatEvent::UserQuestionResolved{..})=>Some("running"),
                                    _=>None
                                };
                                if let Some(status)=status{
                                    let _writer=gate.lock().await;
                                    if let Ok(mut current)=router.read(&dir,&row.id){
                                        current.status=status.into();
                                        if let Err(e)=current.save(&dir){tracing::warn!(%e,"could not persist agent status");}
                                    }
                                }
                                yield ToolOutput::SubSession(event);
                            }
                            other=>yield other,
                        }
                    }
                }
                Ok(ToolResult::Interrupt(_))=>error=Some("Agent execution was interrupted.".to_owned()),
                Err(e)=>error=Some(e.to_string()),
            }
            if let Ok(data)=serde_json::from_str::<Value>(&text) {
                if acp {
                    row.backend_session=data["session_id"].as_str().map(str::to_owned);
                    if let Some(reply)=data["response"]["reply"].as_str(){text=reply.to_owned();}
                } else if agent.starts_with("local:") {
                    if let Some(reply)=data["final_output"].as_str(){text=reply.to_owned();}
                }
                if data["success"]==false || (acp && data["error"].is_string()){
                    error=Some(data["message"].as_str().or_else(|| data["error"].as_str()).unwrap_or("Delegation failed.").to_owned());
                }
            }
            if text.is_empty() && error.is_none(){error=Some("The agent returned no reply.".into());}
            let writer=gate.lock().await;
            if let Ok(latest)=router.read(&dir,&row.id){row.messages=latest.messages;}
            row.status=if error.is_some(){"error"}else{"completed"}.into();
            let reply=router.redact(error.as_deref().unwrap_or(&text));
            row.messages.push(json!({"role":"assistant","text":reply,"status":row.status}));
            let mut result = if error.is_some() {
                failure(format!("Session {} failed. {reply} Check progress with agent__inspect before retrying to avoid duplicate work.", row.id))
            } else {
                json!({"agent":agent,"session":row.id,"status":row.status,"success":true,"reply":reply})
            };
            if let Err(e) = row.save(&dir) {
                result = failure(router.redact(&format!("Session {} ended but its history could not be saved ({e}). Verify the outcome before sending anything again. Status {}. Result follows. {reply}", row.id, row.status)));
            }
            drop(writer);
            drop(_guard);
            yield ToolOutput::text(result.to_string());
        });
        Ok(ToolResult::Output(stream))
    }
}

fn lock(dir: &Path, id: &str) -> anyhow::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{id}.lock")))?;
    fs2::FileExt::try_lock_exclusive(&file)?;
    Ok(file)
}

impl Tool for AgentTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        description(self.0)
    }
    fn parameters_schema(&self) -> Value {
        parameters_schema(self.0)
    }
    async fn execute(
        &self,
        args: Value,
        resume: Option<ResumePayload>,
        ctx: ToolContext,
    ) -> Result<ToolResult<impl Stream<Item = ToolOutput> + 'static>, AgentError> {
        // A host collaboration tool may have suspended on a client capability.
        // Never route a resume through discovery or start a second delegation.
        if let Some(payload) = resume {
            let call = ParsedToolCall { id: payload.interrupt_id.0.clone(), name: self.0.into(), arguments: args };
            let resumes = HashMap::from([(call.id.clone(), payload)]);
            return self.1.backends.execute_parallel(&[call], &resumes, &ctx).await
                .pop().ok_or_else(|| AgentError::ToolNotFound(self.0.into()))?.1;
        }
        let result = match Args::parse(self.0, args) {
            Ok(args) => self.1.execute(self.0, args, ctx).await,
            Err(error) => Err(error),
        };
        Ok(result.unwrap_or_else(|error| output(failure(self.1.redact(&format!("{error:#}"))))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(root: &Path) -> Arc<Router> {
        let mut backends = DefaultToolRegistry::new();
        for name in ["external_agent_discover", "external_agent_ask"] {
            backends.register(bot_runtime_core::DynamicTool::from_parts(
                name,
                "test",
                json!({}),
                move |input, _, _| async move {
                    let value = if name == "external_agent_discover" {
                        json!({"agents":[{"name":"Writer","reference":"@writer"}]})
                    } else {
                        json!({"echo":input["task"],"named":input["named"]})
                    };
                    Ok::<_, AgentError>(ToolResult::Output(futures::stream::iter([
                        ToolOutput::text(value.to_string()),
                    ])))
                },
            ));
        }
        Arc::new(Router {
            root: root.into(),
            owner: "parent".into(),
            backends,
            local: Vec::new(),
            redactor: Arc::new(std::sync::RwLock::new(SecretRedactor::empty())),
            sessions: Arc::new(SubagentSessionCoordinator::default()),
        })
    }

    async fn invoke(
        router: &Arc<Router>,
        ctx: &ToolContext,
        op: usize,
        input: Value,
    ) -> anyhow::Result<Value> {
        let ToolResult::Output(mut events) = router
            .execute(NAMES[op], Args::parse(NAMES[op], input)?, ctx.clone())
            .await?
        else {
            anyhow::bail!("interrupted")
        };
        let Some(ToolOutput::Result(content)) = events.next().await else {
            anyhow::bail!("missing result")
        };
        Ok(serde_json::from_str(&content.text_content())?)
    }

    #[tokio::test]
    async fn mixed_catalog_forwards_host_sessions_without_writing_native_history(
    ) -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let ctx = ToolContext::default();
        let mut router = fixture(tmp.path());
        let state = Arc::get_mut(&mut router).unwrap();
        state.local.push(json!({"id":"local:worker"}));
        let session = Uuid::new_v4();
        for name in NAMES {
            state.backends.register(
                bot_runtime_core::DynamicTool::from_parts(
                    name,
                    description(name),
                    parameters_schema(name),
                    move |input, _, _| async move {
                        let response = match name {
                            "agent__discover" if input["scope"] == "project" => json!({"sessions":[{"id":"project:peer"}]}),
                            "agent__discover" => json!({"agents":[{"id":"profile:writer"}],"project":{"profile":"default","sessions":[{"id":"project:peer"}]}}),
                            "agent__inspect" => json!({"id":input["session"]}),
                            _ => json!({"session":session,"message":input["message"]}),
                        };
                        Ok::<_, AgentError>(ToolResult::Output(futures::stream::iter([
                            ToolOutput::text(response.to_string()),
                        ])))
                    },
                )
                .override_builtin(),
            );
        }
        let catalog = invoke(&router, &ctx, 0, json!({})).await?;
        assert_eq!(
            catalog["agents"],
            json!([{"id":"local:worker"},{"id":"profile:writer"}])
        );
        assert_eq!(catalog["project"]["profile"], "default");
        let scoped = invoke(&router, &ctx, 0, json!({"scope":"project"})).await?;
        assert_eq!(catalog["project"]["sessions"], scoped["sessions"]);
        let peer = invoke(&router, &ctx, 1, json!({"session":"project:peer"})).await?;
        assert_eq!(peer["id"], "project:peer");
        let first = invoke(
            &router,
            &ctx,
            3,
            json!({"agent":"profile:writer","message":"one"}),
        )
        .await?;
        assert_eq!(first["session"], json!(session));
        let info = invoke(&router, &ctx, 1, json!({"session":session})).await?;
        assert_eq!(info["id"], first["session"]);
        let next = invoke(&router, &ctx, 2, json!({"session":session,"message":"two"})).await?;
        assert_eq!(next["message"], "two");
        assert!(!router.directory(&ctx).exists());
        Ok(())
    }

    #[tokio::test]
    async fn session_isolation_pagination_and_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolContext::default();
        let router = fixture(tmp.path());
        let catalog = invoke(&router, &ctx, 0, json!({"query":"WRITER"}))
            .await
            .unwrap();
        let agent = &catalog["agents"][0]["id"];
        let first = invoke(&router, &ctx, 3, json!({"agent":agent,"message":"one"}))
            .await
            .unwrap();
        let session = &first["session"];
        let second = invoke(&router, &ctx, 3, json!({"agent":agent,"message":"two"}))
            .await
            .unwrap();
        assert_ne!(session, &second["session"]);
        assert!(invoke(
            &router,
            &ToolContext::default(),
            1,
            json!({"session":session})
        )
        .await
        .is_err());
        assert!(invoke(&router, &ctx, 1, json!({"session":"../x"}))
            .await
            .is_err());
        assert!(invoke(
            &router,
            &ctx,
            2,
            json!({"agent":agent,"session":session,"message":"bad"})
        )
        .await
        .is_err());
        let router = fixture(tmp.path());
        let resumed = invoke(
            &router,
            &ctx,
            2,
            json!({"session":session,"message":"three"}),
        )
        .await
        .unwrap();
        assert_eq!(&resumed["session"], session);
        assert_eq!(
            serde_json::from_str::<Value>(resumed["reply"].as_str().unwrap()).unwrap()["named"],
            *session
        );
        let running = invoke(&router, &ctx, 0, json!({"agent":agent}))
            .await
            .unwrap();
        assert_eq!(running["sessions"], json!([]));
        assert!(invoke(&router, &ctx, 0, json!({"scope":"recent"}))
            .await
            .is_err());
        let list = invoke(
            &router,
            &ctx,
            0,
            json!({"agent":agent,"scope":"recent","limit":1}),
        )
        .await
        .unwrap();
        assert_eq!(list["next_cursor"], "1");
        assert_eq!(&list["sessions"][0]["id"], session);
        let last = invoke(&router, &ctx, 1, json!({"session":session,"limit":2}))
            .await
            .unwrap();
        assert_eq!(last["messages"][0]["text"], "three");
        let first = invoke(
            &router,
            &ctx,
            1,
            json!({"session":session,"cursor":last["next_cursor"]}),
        )
        .await
        .unwrap();
        assert_eq!(first["messages"][0]["text"], "one");
    }

    #[tokio::test]
    async fn unsupported_steer_and_detect_interruption() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolContext::default();
        let router = fixture(tmp.path());
        let input = json!({"agent":"profile:@writer","message":"first"});
        let pending = router
            .execute(
                NAMES[3],
                serde_json::from_value(input).unwrap(),
                ctx.clone(),
            )
            .await
            .unwrap();
        let list = invoke(&router, &ctx, 0, json!({"agent":"profile:@writer"}))
            .await
            .unwrap();
        let id = &list["sessions"][0]["id"];
        assert_eq!(list["sessions"][0]["status"], "running");
        let steer = invoke(
            &router,
            &ctx,
            2,
            json!({"session":id,"message":"clarification"}),
        )
        .await;
        assert!(steer.is_err());
        drop(pending);
        let state = invoke(&router, &ctx, 1, json!({"session":id}))
            .await
            .unwrap();
        assert_eq!(state["status"], "interrupted");
        assert_eq!(state["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn scope_survives_new_model_loops_but_does_not_cross_conversations() {
        let tmp = tempfile::tempdir().unwrap();
        let router = fixture(tmp.path());
        let make = |id: &str| {
            ToolContext::new(remi_agentloop::types::ChatCtxState {
                metadata: Some(json!({"thread_id":id})),
                ..Default::default()
            })
        };
        let first = make("one");
        let second = make("one");
        assert_ne!(first.thread_id(), second.thread_id());
        assert_eq!(router.directory(&first), router.directory(&second));
        assert_ne!(router.directory(&first), router.directory(&make("two")));
    }

    #[tokio::test]
    async fn tool_failures_have_one_actionable_message() {
        let tmp = tempfile::tempdir().unwrap();
        let router = fixture(tmp.path());
        for (name, args, expected) in [
            ("agent__discover", json!({"cursor":"bad"}), "next_cursor"),
            (
                "agent__inspect",
                json!({"session":"missing"}),
                "scope=recent",
            ),
            (
                "agent__start",
                json!({"agent":"local:worker"}),
                "non-empty message",
            ),
        ] {
            let tool = AgentTool(name, router.clone());
            let ToolResult::Output(mut stream) = tool
                .execute(args, None, ToolContext::default())
                .await
                .unwrap()
            else {
                panic!("expected a tool result");
            };
            let Some(ToolOutput::Result(content)) = stream.next().await else {
                panic!("expected text");
            };
            let value: Value = serde_json::from_str(&content.text_content()).unwrap();
            assert_eq!(value.as_object().unwrap().len(), 2);
            assert_eq!(value["success"], false);
            assert!(
                value["message"].as_str().unwrap().contains(expected),
                "{value}"
            );
        }
    }

    #[tokio::test]
    async fn inspect_explains_current_and_missing_session_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let router = fixture(tmp.path());
        let id = Uuid::new_v4().to_string();
        let ctx = ToolContext::new(remi_agentloop::types::ChatCtxState {
            metadata: Some(json!({"thread_id":id})),
            ..Default::default()
        });
        for (session, reason) in [
            (id, "You supplied the current conversation"),
            (
                Uuid::new_v4().to_string(),
                "No accessible collaboration session",
            ),
        ] {
            let error = invoke(&router, &ctx, 1, json!({"session":session}))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(reason) && error.contains("scope=recent"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn self_and_missing_sessions_never_start_work() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolContext::default();
        let router = fixture(tmp.path());
        for (op, args) in [
            (3, json!({"agent":"local:parent","message":"self"})),
            (2, json!({"agent":"profile:@writer","message":"implicit"})),
            (2, json!({"session":ctx.thread_id().0,"message":"self"})),
            (
                2,
                json!({"session":format!("project:{}",ctx.thread_id().0),"message":"self"}),
            ),
        ] {
            assert!(invoke(&router, &ctx, op, args).await.is_err());
        }
        assert!(!router.directory(&ctx).exists());
        let peers = invoke(&router, &ctx, 0, json!({"scope":"project"}))
            .await
            .unwrap();
        assert_eq!(peers["sessions"], json!([]));
    }

    #[test]
    fn explicit_read_only_tools_are_not_expanded() {
        let mut allowed = vec!["agent__discover".to_owned(), "agent__worker".to_owned()];
        allow(&mut allowed, "codex");
        assert!(!allowed.contains(&"agent__chat".to_owned()));
    }
}
