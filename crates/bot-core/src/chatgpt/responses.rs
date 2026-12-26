use super::{ChatGptAuthManager, API_BASE};
use anyhow::{bail, ensure, Context, Result};
use futures::{Stream, StreamExt};
use remi_agentloop::prelude::{
    Agent, AgentError, ChatCtx, ChatResponseChunk, Content, ContentPart, Message, ModelRequest,
};
use serde_json::{json, Value};
use remi_agentloop::types::ModelRetry;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    pin::Pin,
    time::Duration,
};

const NAMESPACE: &str = "remi_cat";
const MAX_EVENT: usize = 8 * 1024 * 1024;

#[derive(Clone)]
enum ResponsesAuth {
    Subscription(ChatGptAuthManager),
    ApiKey {
        key: String,
        state_root: std::path::PathBuf,
    },
}

impl ResponsesAuth {
    async fn access_grant(&self) -> Result<(String, std::path::PathBuf)> {
        match self {
            Self::Subscription(manager) => manager.access_grant().await,
            Self::ApiKey { key, state_root } => {
                ensure!(!key.trim().is_empty(), "OPENAI_API_KEY must be set");
                Ok((key.clone(), state_root.clone()))
            }
        }
    }
}

#[derive(Clone)]
pub struct ChatGptResponsesClient {
    auth: ResponsesAuth,
    client: reqwest::Client,
    configuration_error: Option<String>,
    #[cfg(test)]
    endpoint: Option<String>,
}
impl ChatGptResponsesClient {
    pub fn new(auth: ChatGptAuthManager) -> Self {
        Self::with_auth(ResponsesAuth::Subscription(auth))
    }

    pub(crate) fn for_profile(
        profile: &crate::ModelProfileConfig,
        api_key: &str,
        data_dir: &std::path::Path,
        base_url: Option<&str>,
    ) -> Option<Self> {
        let client = if profile.provider.as_deref() == Some("chatgpt") {
            Self::new(ChatGptAuthManager::new(data_dir))
        } else if profile.uses_openai_responses()
            && base_url.is_none_or(|url| url.trim().trim_end_matches('/') == API_BASE)
        {
            Self::with_api_key(api_key, data_dir)
        } else {
            return None;
        };
        Some(client.with_profile(profile))
    }

    fn with_api_key(key: &str, data_dir: &std::path::Path) -> Self {
        // Continuations are scoped to a credential and model, never shared with OAuth.
        let state_root = data_dir
            .join("auth/openai/responses")
            .join(format!("{:x}", Sha256::digest(key.as_bytes())));
        Self::with_auth(ResponsesAuth::ApiKey {
            key: key.to_owned(),
            state_root,
        })
    }

    fn with_auth(auth: ResponsesAuth) -> Self {
        Self {
            auth,
            configuration_error: None,
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(15))
                .build()
                .expect("TLS client"),
            #[cfg(test)]
            endpoint: None,
        }
    }
    pub(crate) fn with_profile(mut self, profile: &crate::ModelProfileConfig) -> Self {
        self.configuration_error = profile.validate().err().map(|e| e.to_string());
        self
    }
    /// Strict, one-turn probe used by CLI and the approval reviewer.
    pub async fn complete_text(
        &self,
        model: &str,
        system: &str,
        prompt: &str,
        extra_body: serde_json::Map<String, Value>,
    ) -> Result<String> {
        let req = ModelRequest {
            model: model.into(),
            messages: vec![Message::system(system), Message::user(prompt)],
            tools: None,
            temperature: None,
            max_tokens: None,
            stream: true,
            stream_options: None,
            metadata: None,
            rate_limit_retry: None,
            extra_body,
        };
        let ctx = ChatCtx::default();
        let mut stream = self
            .response_stream(ctx, req)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let mut text = String::new();
        let mut done = false;
        while let Some(chunk) = stream.next().await {
            match chunk {
                ChatResponseChunk::Delta { content, .. } => text.push_str(&content),
                ChatResponseChunk::Done => done = true,
                ChatResponseChunk::Error(e) => bail!("{e}"),
                ChatResponseChunk::ToolCallStart { .. } => {
                    bail!("unexpected tool call in text-only request")
                }
                _ => {}
            }
        }
        ensure!(
            done && !text.trim().is_empty(),
            "Responses inference did not complete with visible text"
        );
        Ok(text)
    }
    fn endpoint(&self) -> String {
        #[cfg(test)]
        if let Some(endpoint) = &self.endpoint {
            return endpoint.clone();
        }
        format!("{API_BASE}/responses")
    }
}
impl Agent for ChatGptResponsesClient {
    type Request = ModelRequest;
    type Response = ChatResponseChunk;
    type Error = AgentError;
    #[allow(refining_impl_trait)]
    async fn chat(
        &self,
        ctx: ChatCtx,
        req: ModelRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = ChatResponseChunk> + '_>>, AgentError> {
        Ok(self.response_stream(ctx, req).await?)
    }
}

impl ChatGptResponsesClient {
    // Desktop approval runs on a Send future. Keep that bound for text
    // requests and erase it only at the generic Agent boundary.
    async fn response_stream(
        &self,
        ctx: ChatCtx,
        req: ModelRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = ChatResponseChunk> + Send + '_>>, AgentError> {
        if let Some(error) = &self.configuration_error {
            return Err(AgentError::other(error.clone()));
        }
        let provider = match &self.auth {
            ResponsesAuth::Subscription(_) => "chatgpt",
            ResponsesAuth::ApiKey { .. } => "openai",
        };
        let model = req.model.clone();
        let cancellation = ctx.runtime().cancellation();
        let stream = async_stream::stream! {
            let policy = req.rate_limit_retry.clone().unwrap_or_else(|| remi_agentloop::prelude::RateLimitRetryPolicy {
                initial_delay_ms: 2_000, max_delay_ms: 16_000, ..Default::default()
            });
            let mut pending: Option<ModelRetry> = None;
            // One budget per model call, even if errors alternate between HTTP and SSE.
            'attempt: for attempt in 0..=policy.max_retries.max(2) {
                if let Some(retry) = pending.take() {
                    let delay = Duration::from_millis(retry.delay_ms);
                    yield ChatResponseChunk::ModelRetry(retry);
                    tokio::select! {
                        _ = cancellation.cancelled() => {
                            yield ChatResponseChunk::Error(AgentError::other("Responses request cancelled"));
                            return;
                        },
                        _ = tokio::time::sleep(delay) => {},
                    }
                }
                if ctx.is_cancelled() { yield ChatResponseChunk::Error(AgentError::other("Responses request cancelled")); return; }
                let (token, root) = match self.auth.access_grant().await {
                    Ok(grant) => grant,
                    Err(e) => { yield ChatResponseChunk::Error(agent_error(e)); return; }
                };
                let scope = ContinuationScope::new(provider, &model, &root);
                // Use the same authorization snapshot for the token and continuation.
                let (mut request_body, names) = match request_body(&req, Some(&scope)) {
                    Ok(built) => built,
                    Err(e) => { yield ChatResponseChunk::Error(agent_error(e)); return; }
                };
                if let (ResponsesAuth::ApiKey { .. }, Some(limit)) = (&self.auth, req.max_tokens) {
                    request_body["max_output_tokens"] = json!(limit);
                }
                let mut meter = crate::usage::Attempt::new(provider, &model, req.metadata.as_ref());
                let result = tokio::select! {
                    _ = cancellation.cancelled() => { yield ChatResponseChunk::Error(AgentError::other("Responses request cancelled")); return; },
                    v = tokio::time::timeout(Duration::from_secs(60), self.client.post(self.endpoint()).bearer_auth(token).json(&request_body).send()) => v,
                };
                let response = match result {
                    Ok(Ok(r)) if r.status().is_success() => r,
                    Ok(Ok(r)) => {
                        let status = r.status();
                        let headers = r.headers().clone();
                        let request_id = r.headers().get("x-request-id").and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
                        let value = match tokio::time::timeout(Duration::from_secs(15), r.json::<Value>()).await { Ok(Ok(v)) => v, _ => Value::Null };
                        drop(meter);
                        let error = api_error(status.as_u16(), &value, &request_id);
                        let code = error_code(&value);
                        if !is_terminal_code(code) {
                            if status.as_u16() == 429 || code == "rate_limit_exceeded" {
                                pending = rate_limit_retry(attempt, &policy, &headers);
                            } else if attempt < 2 && matches!(status.as_u16(), 500 | 502 | 503 | 504 | 520) {
                                pending = retry_delay(attempt as u32, &headers)
                                    .map(|delay| ModelRetry::new(attempt + 1, 2, delay, "server"));
                            }
                            if pending.is_some() { continue; }
                        }
                        yield ChatResponseChunk::Error(error); return;
                    }
                    _ if attempt < 2 => {
                        drop(meter);
                        pending = Some(ModelRetry::new(attempt + 1, 2, Duration::from_secs(1 << attempt), "network"));
                        continue;
                    }
                    _ => { yield ChatResponseChunk::Error(AgentError::other("Responses request transport failed before stream opened")); return; }
                };
                let headers = response.headers().clone();
                let mut emitted = false;
                let mut bytes = response.bytes_stream();
                let mut decoder = SseDecoder::default();
                let mut events = ResponseEvents::new(names);
                loop {
                    let next = tokio::select! {
                        v = tokio::time::timeout(Duration::from_secs(90), bytes.next()) => Some(v),
                        _ = cancellation.cancelled() => None,
                    };
                    let chunk = match next {
                        None => { yield ChatResponseChunk::Error(AgentError::other("Responses stream cancelled")); return; }
                        Some(Ok(Some(Ok(chunk)))) => chunk,
                        Some(Ok(None)) => { yield ChatResponseChunk::Error(AgentError::other("Responses stream ended without response.completed")); return; }
                        _ => { yield ChatResponseChunk::Error(AgentError::other("Responses stream interrupted or timed out")); return; }
                    };
                    let frames = match decoder.push(&chunk) { Ok(v) => v, Err(e) => { yield ChatResponseChunk::Error(agent_error(e)); return; } };
                    for frame in frames {
                        let chunks = events.accept(&frame);
                        if let Some(counts) = events.usage {
                            meter.counts = counts;
                        }
                        let chunks = match chunks { Ok(v) => v, Err(e) => { yield ChatResponseChunk::Error(agent_error(e)); return; } };
                        // Never replay a streamed answer or an already announced tool call.
                        if events.rate_limited && !emitted {
                            pending = rate_limit_retry(attempt, &policy, &headers);
                            if pending.is_some() { continue 'attempt; }
                        }
                        for chunk in chunks {
                            emitted |= matches!(chunk, ChatResponseChunk::Delta { .. } | ChatResponseChunk::ReasoningDelta { .. } | ChatResponseChunk::ToolCallStart { .. } | ChatResponseChunk::ToolCallDelta { .. });
                            if matches!(chunk, ChatResponseChunk::Done) {
                                if ctx.is_cancelled() { yield ChatResponseChunk::Error(AgentError::other("Responses stream cancelled")); return; }
                                if !events.call_ids.is_empty() && !events.reasoning.is_empty() {
                                    yield scope.chunk(std::mem::take(&mut events.reasoning));
                                }
                                yield chunk; return;
                            }
                            let failed = matches!(chunk, ChatResponseChunk::Error(_));
                            yield chunk;
                            if failed { return; }
                        }
                    }
                }
            }
        };
        Ok(Box::pin(stream))
    }
}
fn agent_error(e: anyhow::Error) -> AgentError {
    AgentError::other(e.to_string())
}

/// Do not retry sooner than the server requests, or keep a turn waiting indefinitely.
/// Returning None leaves long Retry-After responses to the user instead of shortening them.
fn rate_limit_retry(
    attempt: usize,
    policy: &remi_agentloop::prelude::RateLimitRetryPolicy,
    headers: &reqwest::header::HeaderMap,
) -> Option<ModelRetry> {
    if attempt >= policy.max_retries {
        return None;
    }
    let delay = policy.delay_for_retry(attempt, Some(retry_after(headers)));
    (delay <= Duration::from_secs(60)).then(|| {
        ModelRetry::new(attempt + 1, policy.max_retries, delay, "rate_limit")
    })
}

fn retry_delay(attempt: u32, headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let backoff = Duration::from_secs(1 << attempt.min(2));
    let delay = retry_after(headers).max(backoff);
    (delay <= Duration::from_secs(60)).then_some(delay)
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.trim()
                .parse::<u64>()
                .ok()
                .map(Duration::from_secs)
                .or_else(|| {
                    httpdate::parse_http_date(v).ok().map(|date| {
                        date.duration_since(std::time::SystemTime::now())
                            .unwrap_or_default()
                    })
                })
        })
        .unwrap_or_default()
}

fn wire_name(name: &str) -> String {
    if !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        name.into()
    } else {
        format!(
            "tool_{:.58}",
            format!("{:x}", Sha256::digest(name.as_bytes()))
        )
    }
}
fn request_body(
    req: &ModelRequest,
    scope: Option<&ContinuationScope>,
) -> Result<(Value, HashMap<String, String>)> {
    let mut input = Vec::new();
    let mut names = HashMap::new();
    let mut seen = HashSet::new();
    for message in &req.messages {
        let role = serde_json::to_value(&message.role)?;
        let role = role.as_str().context("invalid role")?;
        if role == "tool" {
            let id = message
                .tool_call_id
                .as_deref()
                .context("tool result has no call ID")?;
            ensure!(!id.is_empty(), "tool result has empty call ID");
            input.push(json!({"type":"function_call_output","call_id":id,"output":text_content(&message.content)?}));
            continue;
        }
        let role = if role == "system" { "developer" } else { role };
        ensure!(
            matches!(role, "developer" | "user" | "assistant"),
            "unsupported message role"
        );
        let content = response_content(&message.content, role == "assistant")?;
        if !content.is_empty() {
            input.push(json!({"role":role,"content":content}));
        }
        if let Some(calls) = &message.tool_calls {
            ensure!(role == "assistant", "only assistant messages can call tools");
            if let Some(scope) = scope {
                scope.append_reasoning(message, &mut input, &mut seen);
            }
            for call in calls {
                ensure!(!call.id.is_empty(), "tool call has empty call ID");
                let name = wire_name(&call.function.name);
                input.push(json!({"type":"function_call","call_id":call.id,"namespace":NAMESPACE,"name":name,"arguments":call.function.arguments}));
            }
        }
    }
    let mut body = json!({"model":req.model,"input":input,"store":false,"stream":true,"include":["reasoning.encrypted_content"]});
    if let Some(tools) = req.tools.as_ref().filter(|t| !t.is_empty()) {
        let mut functions = Vec::new();
        for tool in tools {
            ensure!(
                tool.tool_type == "function",
                "Responses supports only local function tools"
            );
            let f = &tool.function;
            let name = wire_name(&f.name);
            if let Some(old) = names.insert(name.clone(), f.name.clone()) {
                ensure!(old == f.name, "tool wire-name collision");
            }
            let description = match &f.extra_prompt {
                Some(extra) => format!("{}\n{}", f.description, extra),
                None => f.description.clone(),
            };
            functions.push(json!({"type":"function","name":name,"description":description,"parameters":f.parameters,"strict":false}));
        }
        body["tools"] = json!([{"type":"namespace","name":NAMESPACE,"description":"Tools executed by remi-cat on the user's host, subject to local permissions.","tools":functions}]);
    }
    for (key, value) in &req.extra_body {
        match key.as_str() {
            "reasoning_effort" => {
                ensure!(value.is_string(), "reasoning_effort must be a string");
                body["reasoning"]["effort"] = value.clone();
            }
            "reasoning" => {
                let r = value.as_object().context("reasoning must be an object")?;
                ensure!(
                    r.keys().all(|k| matches!(k.as_str(), "effort" | "summary")),
                    "unsupported reasoning parameter"
                );
                body["reasoning"] = value.clone();
            }
            _ => bail!("unsupported Responses request option: {key}"),
        }
    }
    Ok((body, names))
}
fn text_content(content: &Content) -> Result<String> {
    match content {
        Content::Text(t) => Ok(t.clone()),
        Content::Parts(parts) => parts
            .iter()
            .map(|p| match p {
                ContentPart::Text { text } => Ok(text.clone()),
                _ => bail!("non-text tool output is unsupported by Responses adapter"),
            })
            .collect::<Result<Vec<_>>>()
            .map(|p| p.join("\n")),
    }
}
fn response_content(content: &Content, assistant: bool) -> Result<Vec<Value>> {
    let text_type = if assistant {
        "output_text"
    } else {
        "input_text"
    };
    let parts = match content {
        Content::Text(t) => {
            return Ok(if t.is_empty() {
                vec![]
            } else {
                vec![json!({"type":text_type,"text":t})]
            });
        }
        Content::Parts(parts) => parts,
    };
    parts.iter().map(|part| match part {
        ContentPart::Text { text } => Ok(json!({"type":text_type,"text":text})),
        ContentPart::ImageUrl { image_url } if !assistant => Ok(json!({"type":"input_image","image_url":image_url.url,"detail":"auto"})),
        ContentPart::ImageBase64 { media_type, data } if !assistant => Ok(json!({"type":"input_image","image_url":format!("data:{media_type};base64,{data}"),"detail":"auto"})),
        _ => bail!("unsupported Responses input: only text and user images are supported"),
    }).collect()
}
#[derive(Default)]
struct SseDecoder {
    bytes: Vec<u8>,
    data: Vec<String>,
}
impl SseDecoder {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>> {
        self.bytes.extend_from_slice(bytes);
        ensure!(
            self.bytes.len() + self.data.iter().map(String::len).sum::<usize>() <= MAX_EVENT,
            "Responses SSE event exceeds size limit"
        );
        let mut frames = Vec::new();
        let mut consumed = 0;
        while let Some(end) = self.bytes[consumed..].iter().position(|b| *b == b'\n') {
            let end = consumed + end;
            let line = std::str::from_utf8(&self.bytes[consumed..end])?.trim_end_matches('\r');
            if line.is_empty() {
                if !self.data.is_empty() {
                    frames.push(self.data.join("\n"));
                    self.data.clear();
                }
            } else if let Some(data) = line.strip_prefix("data:") {
                self.data
                    .push(data.strip_prefix(' ').unwrap_or(data).to_owned());
            }
            consumed = end + 1;
        }
        self.bytes.drain(..consumed);
        Ok(frames)
    }
}
struct Call {
    id: String,
    name: String,
    arguments: String,
}
struct ResponseEvents {
    rate_limited: bool,
    usage: Option<crate::usage::Counts>,
    names: HashMap<String, String>,
    calls: HashMap<usize, Call>,
    reasoning: Vec<Value>,
    call_ids: Vec<String>,
    finished_calls: HashSet<usize>,
}
impl ResponseEvents {
    fn new(names: HashMap<String, String>) -> Self {
        Self {
            rate_limited: false,
            names,
            usage: None,
            calls: HashMap::new(),
            reasoning: vec![],
            call_ids: vec![],
            finished_calls: HashSet::new(),
        }
    }
    fn accept(&mut self, frame: &str) -> Result<Vec<ChatResponseChunk>> {
        ensure!(
            frame != "[DONE]",
            "Responses stream has no response.completed"
        );
        let v: Value = serde_json::from_str(frame).context("invalid Responses SSE JSON")?;
        let mut chunks = Vec::new();
        if v["response"]["usage"].is_object() {
            self.usage.get_or_insert_with(Default::default).update(&v["response"]["usage"]);
        }
        match v["type"].as_str().context("missing Responses event type")? {
            "response.output_text.delta" | "response.refusal.delta" => {
                chunks.push(ChatResponseChunk::Delta {
                    content: v["delta"].as_str().context("text delta missing")?.into(),
                    role: None,
                })
            }
            "response.reasoning_summary_text.delta" => {
                chunks.push(ChatResponseChunk::ReasoningDelta {
                    content: v["delta"].as_str().context("summary delta missing")?.into(),
                })
            }
            "response.output_item.added" if v["item"]["type"] == "function_call" => {
                let item = &v["item"];
                let index = index(&v)?;
                ensure!(
                    !self.calls.contains_key(&index),
                    "duplicate tool output index"
                );
                let id = item["call_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("tool call ID missing")?
                    .to_owned();
                ensure!(!self.call_ids.contains(&id), "duplicate tool call ID");
                let name = item["name"].as_str().context("tool name missing")?;
                ensure!(
                    item["namespace"].as_str().is_none_or(|n| n == NAMESPACE),
                    "unknown tool namespace"
                );
                let name = name.strip_prefix("remi_cat.").unwrap_or(name);
                let original = self
                    .names
                    .get(name)
                    .context("model called an unknown tool")?
                    .clone();
                chunks.push(ChatResponseChunk::ToolCallStart {
                    index,
                    id: id.clone(),
                    name: original,
                });
                let arguments = item["arguments"].as_str().unwrap_or("").to_owned();
                if !arguments.is_empty() {
                    chunks.push(ChatResponseChunk::ToolCallDelta {
                        index,
                        arguments_delta: arguments.clone(),
                    });
                }
                self.call_ids.push(id.clone());
                self.calls.insert(
                    index,
                    Call {
                        id,
                        name: name.into(),
                        arguments,
                    },
                );
            }
            "response.function_call_arguments.delta" => {
                let index = index(&v)?;
                let delta = v["delta"].as_str().context("tool argument delta missing")?;
                let call = self
                    .calls
                    .get_mut(&index)
                    .context("tool argument arrived before call")?;
                call.arguments.push_str(delta);
                chunks.push(ChatResponseChunk::ToolCallDelta {
                    index,
                    arguments_delta: delta.into(),
                });
            }
            "response.function_call_arguments.done" => {
                let index = index(&v)?;
                let call = self
                    .calls
                    .get_mut(&index)
                    .context("unknown tool arguments completion")?;
                let args = v["arguments"]
                    .as_str()
                    .or(v["item"]["arguments"].as_str())
                    .context("completed tool arguments missing")?;
                if call.arguments.is_empty() {
                    call.arguments = args.into();
                    chunks.push(ChatResponseChunk::ToolCallDelta {
                        index,
                        arguments_delta: args.into(),
                    });
                } else {
                    ensure!(call.arguments == args, "tool argument stream mismatch");
                }
            }
            "response.output_item.done" if v["item"]["type"] == "reasoning" => {
                self.reasoning.push(v["item"].clone())
            }
            "response.output_item.done" if v["item"]["type"] == "function_call" => {
                let index = index(&v)?;
                let call = self.calls.get(&index).context("unknown completed tool")?;
                let item = &v["item"];
                ensure!(
                    item["call_id"].as_str() == Some(&call.id)
                        && item["name"]
                            .as_str()
                            .map(|name| name.strip_prefix("remi_cat.").unwrap_or(name))
                            == Some(&call.name)
                        && item["namespace"]
                            .as_str()
                            .is_none_or(|name| name == NAMESPACE)
                        && item["arguments"].as_str() == Some(&call.arguments),
                    "completed tool differs from stream"
                );
                self.finished_calls.insert(index);
            }
            "response.completed" => {
                ensure!(
                    v["response"]["status"]
                        .as_str()
                        .is_none_or(|s| s == "completed"),
                    "response terminal status mismatch"
                );
                // Subscription streams can omit assembled output in the terminal event.
                // In that case, require individual tool completion events instead.
                let output = v["response"]["output"]
                    .as_array()
                    .filter(|items| !items.is_empty());
                if let Some(output) = output {
                    ensure!(
                        output
                            .iter()
                            .filter(|v| v["type"] == "function_call")
                            .count()
                            == self.calls.len(),
                        "completed response tool set differs from stream"
                    );
                    self.reasoning = output
                        .iter()
                        .filter(|v| v["type"] == "reasoning")
                        .cloned()
                        .collect();
                    for item in output.iter().filter(|v| v["type"] == "function_call") {
                        let id = item["call_id"]
                            .as_str()
                            .context("completed tool has no call ID")?;
                        let call = self
                            .calls
                            .values()
                            .find(|c| c.id == id)
                            .context("tool missing from streamed events")?;
                        ensure!(
                            item["name"]
                                .as_str()
                                .map(|name| name.strip_prefix("remi_cat.").unwrap_or(name))
                                == Some(&call.name)
                                && item["arguments"].as_str() == Some(&call.arguments),
                            "completed tool differs from stream"
                        );
                    }
                } else {
                    ensure!(
                        self.calls
                            .keys()
                            .all(|index| self.finished_calls.contains(index)),
                        "tool stream ended without item completion"
                    );
                }
                for call in self.calls.values() {
                    serde_json::from_str::<Value>(&call.arguments)
                        .context("invalid completed tool arguments")?;
                }
                if let Some(usage) = v["response"]["usage"].as_object() {
                    let token = |name: &str| {
                        usage
                            .get(name)
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                            .min(u32::MAX as u64) as u32
                    };
                    chunks.push(ChatResponseChunk::Usage {
                        prompt_tokens: token("input_tokens"),
                        completion_tokens: token("output_tokens"),
                        total_tokens: token("total_tokens"),
                    });
                }
                chunks.push(ChatResponseChunk::Done);
            }
            "response.failed" | "response.incomplete" | "error" => {
                let error = if v["response"].is_object() { &v["response"] } else { &v };
                self.rate_limited = v["type"] != "response.incomplete"
                    && error_code(error) == "rate_limit_exceeded";
                let detail = if v["type"] == "response.incomplete" {
                    "Responses API returned an incomplete response".into()
                } else {
                    api_error(
                        0,
                        if v["response"].is_object() {
                            &v["response"]
                        } else {
                            &v
                        },
                        "",
                    )
                    .to_string()
                };
                chunks.push(ChatResponseChunk::Error(AgentError::other(detail)));
            }
            _ => {}
        }
        Ok(chunks)
    }
}
fn index(v: &Value) -> Result<usize> {
    Ok(v["output_index"]
        .as_u64()
        .context("tool output index missing")? as usize)
}
fn error_code(v: &Value) -> &str {
    v["error"]["code"]
        .as_str()
        .or(v["code"].as_str())
        .unwrap_or("unknown")
}
fn is_terminal_code(code: &str) -> bool {
    matches!(
        code,
        "subscription_sharing_user_not_eligible"
            | "insufficient_quota"
            | "billing_hard_limit_reached"
            | "invalid_api_key"
            | "subscription_sharing_usage_limit_exceeded"
            | "subscription_sharing_unsupported_capability"
            | "subscription_sharing_route_not_supported"
            | "subscription_sharing_invalid_user"
    )
}
fn api_error(status: u16, v: &Value, request_id: &str) -> AgentError {
    let code = error_code(v);
    let advice = match code {
        "rate_limit_exceeded" => "模型请求被限流，请稍后再试",
        "subscription_sharing_usage_limit_exceeded" => {
            "ChatGPT usage limit reached; review https://chatgpt.com/settings/usage"
        }
        "subscription_sharing_user_not_eligible" => {
            "ChatGPT plan is unavailable for this account/workspace"
        }
        "subscription_sharing_unsupported_capability" => {
            "unsupported ChatGPT capability; adjust model options"
        }
        "subscription_sharing_route_not_supported" => "ChatGPT route not supported",
        "subscription_sharing_invalid_user" => "ChatGPT authorization invalid; log in again",
        _ => "Responses request failed; no alternate billing path was used",
    };
    // Keep machine code/request ID, but do not log arbitrary server bodies.
    let source = if status == 0 { "Responses stream".into() } else { format!("HTTP {status}") };
    AgentError::other(format!(
        "{advice} ({source}; code={}; request_id={})",
        safe_label(code),
        safe_label(request_id)
    ))
}
fn safe_label(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(160)
        .collect()
}
// The last root component is the existing credential/account fingerprint.
// Never serialize the key, profile directory, or account identifiers.
struct ContinuationScope {
    binding: String,
    legacy_dir: std::path::PathBuf,
}

impl ContinuationScope {
    fn new(provider: &str, model: &str, root: &std::path::Path) -> Self {
        let identity = root.file_name().expect("credential fingerprint").as_encoded_bytes();
        let digest = Sha256::new().chain_update(provider).chain_update([0])
            .chain_update(identity).chain_update([0]).chain_update(model);
        Self {
            binding: format!("{:x}", digest.finalize()),
            legacy_dir: root.join(format!("{:x}", Sha256::digest(model.as_bytes()))),
        }
    }

    fn chunk(&self, items: Vec<Value>) -> ChatResponseChunk {
        ChatResponseChunk::ProviderState {
            namespace: "openai_responses".into(),
            value: json!({"version":1,"binding":self.binding,"reasoning_items":items}),
        }
    }

    // Older sessions used one file per call. Read only when the message has no
    // inline state. A mismatched account/model must never fall back to disk.
    fn legacy(&self, id: &str) -> Option<Vec<Value>> {
        let file = self.legacy_dir.join(format!("{:x}.json", Sha256::digest(id.as_bytes())));
        serde_json::from_slice(&std::fs::read(file).ok()?).ok()
    }

    fn append_reasoning(&self, message: &Message, input: &mut Vec<Value>, seen: &mut HashSet<String>) {
        let Some(calls) = message.tool_calls.as_ref().filter(|calls| !calls.is_empty()) else {
            return;
        };
        let mut append = |items: &[Value]| {
            for item in items {
                if item["type"] == "reasoning"
                    && item["id"].as_str().is_none_or(|id| seen.insert(id.to_owned()))
                {
                    input.push(item.clone());
                }
            }
        };
        if let Some(state) = message.metadata.as_ref().and_then(|m| m.get("provider_state")) {
            let v = &state["openai_responses"];
            if v["version"] == 1 && v["binding"] == self.binding {
                if let Some(items) = v["reasoning_items"].as_array() {
                    append(items);
                }
            }
        } else if let Some(items) = calls.iter().find_map(|call| self.legacy(&call.id)) {
            // Old parallel calls each held a copy of the same response.
            append(&items);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State,
        http::HeaderMap,
        response::{
            sse::{Event, Sse},
            IntoResponse,
        },
        routing::post,
        Json, Router,
    };
    use remi_agentloop::tool::{FunctionDefinition, ToolDefinition};
    use remi_agentloop::types::{FunctionCall, ToolCallMessage};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tokio::sync::Mutex;
    fn request() -> ModelRequest {
        ModelRequest {
            model: "test-model".into(),
            messages: vec![Message::system("system"), Message::user("hello")],
            tools: None,
            temperature: None,
            max_tokens: Some(100),
            stream: true,
            stream_options: None,
            metadata: None,
            rate_limit_retry: None,
            extra_body: Default::default(),
        }
    }
    fn call_message() -> Message {
        Message::assistant_with_tool_calls(
            "",
            vec![ToolCallMessage {
                id: "call-1".into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "read_file".into(),
                    arguments: "{\"path\":\"test.txt\"}".into(),
                },
            }],
            None,
        )
    }
    fn tool() -> ToolDefinition {
        ToolDefinition {
            tool_type: "function".into(),
            function: FunctionDefinition {
                name: "read_file".into(),
                description: "Read local file".into(),
                parameters: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
                extra_prompt: None,
            },
        }
    }
    fn terminal() -> Value {
        json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13,"input_tokens_details":{"cached_tokens":7},"output_tokens_details":{"reasoning_tokens":2}},"output":[]}})
    }
    #[test]
    fn request_contract_preserves_roles_calls_images_and_rejects_options() {
        let mut req = request();
        req.tools = Some(vec![tool()]);
        req.messages.push(call_message());
        req.messages
            .push(Message::tool_result("call-1", "file contents"));
        req.extra_body
            .insert("reasoning".into(), json!({"effort":"high"}));
        let (body, names) = request_body(&req, None).unwrap();
        assert_eq!(body["input"][0]["role"], "developer");
        assert_eq!(body["input"][2]["namespace"], NAMESPACE);
        assert_eq!(body["input"][3]["call_id"], "call-1");
        assert_eq!(body["tools"][0]["type"], "namespace");
        assert_eq!(names["read_file"], "read_file");
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        for key in [
            "max_output_tokens",
            "max_tokens",
            "temperature",
            "previous_response_id",
            "conversation",
            "metadata",
        ] {
            assert!(body.get(key).is_none());
        }
        let mut image = Message::user("");
        image.content = Content::Parts(vec![ContentPart::ImageBase64 {
            media_type: "image/png".into(),
            data: "aGVsbG8=".into(),
        }]);
        req.messages.push(image);
        let (body, _) = request_body(&req, None).unwrap();
        assert_eq!(body["input"][4]["content"][0]["type"], "input_image");
        for key in [
            "temperature",
            "max_output_tokens",
            "tool_search",
            "store",
            "stream",
            "previous_response_id",
        ] {
            req.extra_body.insert(key.into(), json!(true));
            assert!(request_body(&req, None).is_err());
            req.extra_body.remove(key);
        }
        let alias = wire_name("invalid/name.with.dots");
        assert!(alias.len() <= 64);
    }
    #[test]
    fn sse_handles_split_utf8_crlf_and_multiline_data() {
        let mut decoder = SseDecoder::default();
        let data="event: response\r\ndata: {\"type\":\"response.output_text.delta\",\r\ndata: \"delta\":\"你好\"}\r\n\r\n";
        let mut frames = vec![];
        for byte in data.as_bytes() {
            frames.extend(decoder.push(&[*byte]).unwrap());
        }
        assert_eq!(frames.len(), 1);
        let mut events = ResponseEvents::new(Default::default());
        assert!(
            matches!(&events.accept(&frames[0]).unwrap()[0],ChatResponseChunk::Delta {content,..} if content=="你好")
        );
    }
    #[test]
    fn terminal_without_assembled_output_requires_completed_tool_items() {
        let mut events =
            ResponseEvents::new(HashMap::from([("read_file".into(), "read_file".into())]));
        let call = json!({"type":"function_call","call_id":"call-1","name":"read_file","namespace":NAMESPACE,"arguments":"{}"});
        events
            .accept(
                &json!({"type":"response.output_item.added","output_index":0,"item":call})
                    .to_string(),
            )
            .unwrap();
        assert!(events.accept(&terminal().to_string()).is_err());
        let invalid = json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"wrong","name":"read_file","arguments":"{}"}});
        assert!(events.accept(&invalid.to_string()).is_err());
        events
            .accept(
                &json!({"type":"response.output_item.done","output_index":0,"item":call})
                    .to_string(),
            )
            .unwrap();
        let reasoning = json!({"type":"reasoning","encrypted_content":"opaque-test"});
        events
            .accept(
                &json!({"type":"response.output_item.done","output_index":1,"item":reasoning})
                    .to_string(),
            )
            .unwrap();
        assert!(events
            .accept(&terminal().to_string())
            .unwrap()
            .iter()
            .any(|chunk| matches!(chunk, ChatResponseChunk::Done)));
        assert_eq!(events.reasoning, vec![reasoning]);
    }
    #[test]
    fn parser_requires_terminal_success_and_validates_tool_stream() {
        let mut e = ResponseEvents::new(HashMap::from([("read_file".into(), "read_file".into())]));
        let added = json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","call_id":"call-1","name":"read_file","namespace":NAMESPACE,"arguments":""}});
        assert!(matches!(
            e.accept(&added.to_string()).unwrap()[0],
            ChatResponseChunk::ToolCallStart { index: 2, .. }
        ));
        e.accept(
            &json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"{}"})
                .to_string(),
        )
        .unwrap();
        assert!(e.accept(&json!({"type":"response.function_call_arguments.done","output_index":2,"arguments":"[]"}).to_string()).is_err());
        for event in [
            json!({"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded"}}}),
            json!({"type":"response.incomplete"}),
            json!({"type":"error","code":"subscription_sharing_user_not_eligible"}),
        ] {
            assert!(matches!(
                e.accept(&event.to_string()).unwrap()[0],
                ChatResponseChunk::Error(_)
            ));
        }
        assert!(e.accept("[DONE]").is_err());
        assert!(matches!(
            ResponseEvents::new(Default::default())
                .accept(&terminal().to_string())
                .unwrap()
                .last(),
            Some(ChatResponseChunk::Done)
        ));
    }
    #[derive(Clone, Default)]
    struct Mock {
        requests: Arc<Mutex<Vec<Value>>>,
        mode: Arc<AtomicUsize>,
    }
    async fn endpoint(
        State(state): State<Mock>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> axum::response::Response {
        assert_eq!(headers["authorization"], "Bearer test-access");
        let mut requests = state.requests.lock().await;
        requests.push(body);
        let request_number = requests.len();
        drop(requests);
        let mode = state.mode.load(Ordering::SeqCst);
        if matches!(mode, 4..=7) && (mode != 4 || request_number <= 2) {
            let body = if mode == 6 {
                json!({"error":{"code":"subscription_sharing_usage_limit_exceeded"}}).to_string()
            } else {
                "<html>unknown origin error</html>".into()
            };
            return (
                axum::http::StatusCode::from_u16(520).unwrap(),
                [("retry-after", if mode == 7 { "60" } else { "0" })],
                body,
            )
                .into_response();
        }
        if mode == 8 {
            return (axum::http::StatusCode::UNAUTHORIZED, "unauthorized").into_response();
        }
        if state.mode.load(Ordering::SeqCst) == 2 {
            return (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{"code":"subscription_sharing_usage_limit_exceeded"}})),
            )
                .into_response();
        }
        if mode == 9 && request_number == 1 {
            return (axum::http::StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{"code":"rate_limit_exceeded"}}))).into_response();
        }
        if mode == 10 {
            return (axum::http::StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{"code":"insufficient_quota"}}))).into_response();
        }
        let events = if state.mode.load(Ordering::SeqCst) == 3 && request_number == 1 {
            let call = json!({"type":"function_call","call_id":"call-1","name":"read_file","namespace":NAMESPACE,"arguments":"{\"path\":\"test.txt\"}"});
            let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque-test-state"});
            vec![
                json!({"type":"response.output_item.added","output_index":1,"item":call}),
                json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
                json!({"type":"response.completed","response":{"status":"completed","output":[reasoning,call]}}),
            ]
        } else if mode == 9 && request_number == 2 {
            vec![json!({"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded"}}})]
        } else if mode == 11 {
            vec![json!({"type":"error","code":"rate_limit_exceeded"})]
        } else if mode == 12 {
            vec![
                json!({"type":"response.output_text.delta","delta":"partial"}),
                json!({"type":"error","code":"rate_limit_exceeded"}),
            ]
        } else if state.mode.load(Ordering::SeqCst) == 1 {
            vec![json!({"type":"response.output_text.delta","delta":"partial"})]
        } else {
            vec![
                json!({"type":"response.output_text.delta","delta":"hello"}),
                terminal(),
            ]
        };
        Sse::new(futures::stream::iter(events.into_iter().map(|v| {
            Ok::<_, std::convert::Infallible>(Event::default().data(v.to_string()))
        })))
        .into_response()
    }
    async fn server() -> (
        tempfile::TempDir,
        ChatGptResponsesClient,
        Mock,
        tokio::task::JoinHandle<()>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let auth = super::super::auth::test_auth(dir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint_url = format!("http://{}/v1/responses", listener.local_addr().unwrap());
        let state = Mock::default();
        let app = Router::new()
            .route("/v1/responses", post(endpoint))
            .with_state(state.clone());
        let h = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut client = ChatGptResponsesClient::new(auth);
        client.endpoint = Some(endpoint_url);
        (dir, client, state, h)
    }
    #[tokio::test]
    async fn api_key_responses_keep_tools_and_output_limit_without_subscription() {
        let (dir, subscription, state, h) = server().await;
        let ResponsesAuth::Subscription(auth) = &subscription.auth else {
            unreachable!()
        };
        auth.logout().await.unwrap();
        for model in ["gpt-6.3-astra", "gpt-6.2-sol"] {
            let profile: crate::ModelProfileConfig = serde_json::from_value(json!({
                "id":"api","name":"api","model":model,"provider":"openai",
                "base_url":API_BASE,"max_output_tokens":100,"context_tokens":64000,
                "supports_images":true,"overflow_bytes":4096,
            }))
            .unwrap();
            let mut provider = crate::runtime::model_provider::build_provider_client_with_auth(
                "test-access",
                &profile,
                profile.base_url.clone(),
                dir.path(),
            );
            let crate::runtime::model_provider::ProviderClient::Responses { client, .. } =
                &mut provider
            else {
                panic!("expected Responses with API key");
            };
            assert!(matches!(client.auth, ResponsesAuth::ApiKey { .. }));
            client.endpoint = subscription.endpoint.clone();
            let mut req = request();
            req.model = model.into();
            req.tools = Some(vec![tool()]);
            req.extra_body = profile
                .merged_extra_options(None, Some(crate::model_profile::ReasoningEffort::High))
                .unwrap();
            let mut stream = provider.chat(ChatCtx::default(), req).await.unwrap();
            let mut done = false;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    ChatResponseChunk::Done => done = true,
                    ChatResponseChunk::Error(e) => panic!("{e}"),
                    _ => {}
                }
            }
            assert!(done);
            let requests = state.requests.lock().await;
            let body = requests.last().unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(body["max_output_tokens"], 100);
            assert!(
                body.get("max_tokens").is_none() && body.get("max_completion_tokens").is_none()
            );
            assert_eq!(body["reasoning"]["effort"], "high");
            assert_eq!(body["tools"][0]["tools"][0]["name"], "read_file");
            assert_eq!(body["store"], false);
            let proxy = crate::runtime::model_provider::build_provider_client_with_auth(
                "proxy-key",
                &profile,
                Some("https://proxy.invalid/v1".into()),
                dir.path(),
            );
            assert!(matches!(
                proxy,
                crate::runtime::model_provider::ProviderClient::OpenAI { .. }
            ));
        }
        h.abort();
    }

    #[tokio::test]
    async fn http_520_retries_before_stream_and_recovers() {
        let (_dir, client, state, h) = server().await;
        state.mode.store(4, Ordering::SeqCst);
        let (send, mut records) = tokio::sync::mpsc::unbounded_channel();
        let result = crate::usage::scope(
            Some(Arc::new(move |r| send.send(r).unwrap())),
            "test-session".into(),
            "chat",
            client.complete_text("test", "system", "hello", Default::default()),
        ).await.unwrap();
        assert_eq!(result, "hello");
        for total in [None, None, Some(13)] {
            let record = records.try_recv().unwrap();
            assert_eq!(record.counts.total, total);
            assert_eq!(record.provider, "chatgpt");
            assert_eq!(record.counts.details.cached, total.map(|_| 7));
            assert_eq!(record.counts.details.reasoning, total.map(|_| 2));
            assert_eq!(record.session, "test-session");
        }
        assert!(records.try_recv().is_err());
        let requests = state.requests.lock().await;
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|request| request == &requests[0]));
        h.abort();
    }
    #[tokio::test]
    async fn http_520_stops_after_three_attempts_and_preserves_terminal_errors() {
        let (_dir, client, state, h) = server().await;
        state.mode.store(5, Ordering::SeqCst);
        let error = client
            .complete_text("test", "system", "hello", Default::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("HTTP 520"));
        assert_eq!(state.requests.lock().await.len(), 3);
        for mode in [6, 8] {
            state.requests.lock().await.clear();
            state.mode.store(mode, Ordering::SeqCst);
            assert!(client
                .complete_text("test", "system", "hello", Default::default())
                .await
                .is_err());
            assert_eq!(state.requests.lock().await.len(), 1);
        }
        h.abort();
    }
    #[tokio::test]
    async fn rate_limits_retry_in_stream_without_replaying_output() {
        let (dir, mock, state, h) = server().await;
        let mut client = ChatGptResponsesClient::with_api_key("test-access", dir.path());
        client.endpoint = mock.endpoint.clone();
        // HTTP 429 → SSE response.failed → success; quota and partial answers must not replay.
        for (mode, retries, success) in [(9, 2, true), (10, 0, false), (11, 2, false), (12, 0, false)] {
            state.mode.store(mode, Ordering::SeqCst);
            state.requests.lock().await.clear();
            let mut req = request();
            req.rate_limit_retry = Some(remi_agentloop::prelude::RateLimitRetryPolicy {
                max_retries: 2, initial_delay_ms: 1, ..Default::default()
            });
            let mut stream = client.chat(ChatCtx::default(), req).await.unwrap();
            let mut attempts = vec![];
            let mut text = String::new();
            let mut terminal = vec![];
            while let Some(chunk) = stream.next().await {
                match chunk {
                    ChatResponseChunk::ModelRetry(info) => {
                        assert_eq!(info.reason, "rate_limit");
                        assert_eq!(info.max_retries, 2);
                        assert_eq!(info.delay_ms, 1 << attempts.len());
                        attempts.push(info.attempt);
                    }
                    ChatResponseChunk::Delta { content, .. } => text.push_str(&content),
                    ChatResponseChunk::Done => terminal.push(true),
                    ChatResponseChunk::Error(error) => {
                        if mode == 11 {
                            assert!(error.to_string().contains("rate_limit_exceeded"));
                        }
                        terminal.push(false);
                    }
                    _ => {}
                }
            }
            assert_eq!(attempts, (1..=retries).collect::<Vec<_>>());
            assert_eq!(terminal, vec![success]);
            if success { assert_eq!(text, "hello"); }
            if mode == 12 { assert_eq!(text, "partial"); }
            let requests = state.requests.lock().await;
            assert_eq!(requests.len(), retries + 1);
            assert!(requests.iter().all(|r| r == &requests[0]));
        }
        h.abort();
    }

    #[tokio::test]
    async fn cancellation_interrupts_retry_after_without_another_request() {
        let (_dir, client, state, h) = server().await;
        state.mode.store(7, Ordering::SeqCst);
        let ctx = ChatCtx::default();
        let mut stream = client.chat(ctx.clone(), request()).await.unwrap();
        let cancel = async {
            while state.requests.lock().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            ctx.cancel();
        };
        let (_, chunk) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(cancel, async {
                assert!(matches!(stream.next().await, Some(ChatResponseChunk::ModelRetry(info))
                    if info.attempt == 1 && info.delay_ms == 60_000));
                stream.next().await
            })
        })
        .await
        .unwrap();
        assert!(
            matches!(chunk, Some(ChatResponseChunk::Error(e)) if e.to_string().contains("cancelled"))
        );
        assert_eq!(state.requests.lock().await.len(), 1);
        h.abort();
    }
    #[test]
    fn retry_after_seconds_dates_invalid_and_long_delays() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(retry_delay(0, &headers), Some(Duration::from_secs(1)));
        assert_eq!(retry_delay(1, &headers), Some(Duration::from_secs(2)));
        headers.insert("retry-after", "5".parse().unwrap());
        assert_eq!(retry_delay(0, &headers), Some(Duration::from_secs(5)));
        headers.insert("retry-after", "61".parse().unwrap());
        assert_eq!(retry_delay(0, &headers), None);
        headers.insert("retry-after", "invalid".parse().unwrap());
        assert_eq!(retry_delay(1, &headers), Some(Duration::from_secs(2)));
        let date = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(10));
        headers.insert("retry-after", date.parse().unwrap());
        let delay = retry_delay(0, &headers).unwrap();
        assert!(delay > Duration::from_secs(8) && delay <= Duration::from_secs(10));
        headers.insert(
            "retry-after",
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_delay(0, &headers), Some(Duration::from_secs(1)));
    }
    #[tokio::test]
    async fn http_success_disconnect_quota_cancel_and_logout() {
        let (_dir, client, state, h) = server().await;
        assert_eq!(
            client
                .complete_text("test", "system", "hello", Default::default())
                .await
                .unwrap(),
            "hello"
        );
        state.mode.store(1, Ordering::SeqCst);
        assert!(client
            .complete_text("test", "system", "hello", Default::default())
            .await
            .unwrap_err()
            .to_string()
            .contains("without response.completed"));
        state.mode.store(2, Ordering::SeqCst);
        assert!(client
            .complete_text("test", "system", "hello", Default::default())
            .await
            .unwrap_err()
            .to_string()
            .contains("usage limit"));
        assert_eq!(state.requests.lock().await.len(), 3); // no retry on a usage-limit error
        let ctx = ChatCtx::default();
        ctx.cancel();
        let mut stream = client.chat(ctx, request()).await.unwrap();
        assert!(matches!(
            stream.next().await,
            Some(ChatResponseChunk::Error(_))
        ));
        drop(stream);
        assert_eq!(state.requests.lock().await.len(), 3);
        let ResponsesAuth::Subscription(auth) = &client.auth else {
            panic!("expected subscription")
        };
        auth.logout().await.unwrap();
        assert!(client
            .complete_text("test", "system", "hello", Default::default())
            .await
            .is_err());
        assert_eq!(state.requests.lock().await.len(), 3);
        h.abort();
    }
    #[test]
    fn encrypted_reasoning_replays_once_before_parallel_tool_calls_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("account");
        let scope = ContinuationScope::new("openai", "model", &root);
        let item = json!({"type":"reasoning","id":"rs_1","encrypted_content":"opaque"});
        let ChatResponseChunk::ProviderState { value, .. } = scope.chunk(vec![item.clone()]) else { unreachable!() };
        let mut msg = call_message();
        let calls = msg.tool_calls.as_mut().unwrap();
        let mut second = calls[0].clone();
        second.id = "call-2".into();
        calls.push(second);
        msg.metadata = Some(json!({"provider_state":{"openai_responses":value}}));
        let mut req = request();
        req.messages = serde_json::from_slice(&serde_json::to_vec(&vec![msg]).unwrap()).unwrap();
        let (body, _) = request_body(&req, None).unwrap();
        let (restored, _) = request_body(&req, Some(&scope)).unwrap();
        assert_eq!(restored["input"].as_array().unwrap().len(), 3);
        assert_eq!(restored["input"][0], item);
        assert!(!root.exists());
        for other in [
            ContinuationScope::new("chatgpt", "model", &root),
            ContinuationScope::new("openai", "other", &root),
            ContinuationScope::new("openai", "model", &dir.path().join("other")),
        ] {
            let (isolated, _) = request_body(&req, Some(&other)).unwrap();
            assert_eq!(isolated, body);
        }
        // Pre-migration files are read-only compatibility input, not a write target.
        std::fs::create_dir_all(&scope.legacy_dir).unwrap();
        let path = scope.legacy_dir.join(format!("{:x}.json", Sha256::digest(b"call-1")));
        std::fs::write(path, json!([item]).to_string()).unwrap();
        req.messages[0].metadata = None;
        let (legacy, _) = request_body(&req, Some(&scope)).unwrap();
        assert_eq!(legacy, restored);
    }
    #[tokio::test]
    async fn provider_rejects_custom_endpoint_before_network() {
        let (_dir, client, state, h) = server().await;
        let mut profile = crate::ModelProfileConfig {
            id: "test".into(),
            name: "test".into(),
            model: "test".into(),
            base_url: Some("https://attacker.invalid/v1".into()),
            thinking: None,
            reasoning_effort: None,
            max_output_tokens: 100,
            context_tokens: 1000,
            supports_images: false,
            legacy_short_term_tokens: None,
            overflow_bytes: 1000,
            context_compaction: crate::ContextCompactionMode::Off,
            description: None,
            provider: Some("chatgpt".into()),
            extra_options: Default::default(),
        };
        assert!(client
            .clone()
            .with_profile(&profile)
            .complete_text("test", "system", "hello", Default::default())
            .await
            .is_err());
        profile.base_url = None;
        profile.extra_options.insert("temperature".into(), json!(1));
        assert!(client
            .with_profile(&profile)
            .complete_text("test", "system", "hello", Default::default())
            .await
            .is_err());
        assert!(state.requests.lock().await.is_empty());
        h.abort();
    }
    struct ReadFixture(std::path::PathBuf);
    impl remi_agentloop::tool::Tool for ReadFixture {
        fn name(&self) -> &str {
            "read_file"
        }
        fn description(&self) -> &str {
            "Read the test fixture"
        }
        fn parameters_schema(&self) -> Value {
            json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]})
        }
        async fn execute(
            &self,
            args: Value,
            _resume: Option<remi_agentloop::types::ResumePayload>,
            _ctx: ChatCtx,
        ) -> Result<
            remi_agentloop::tool::ToolResult<
                impl Stream<Item = remi_agentloop::tool::ToolOutput> + 'static,
            >,
            AgentError,
        > {
            if args["path"] != "test.txt" {
                return Err(AgentError::other("unexpected fixture path"));
            }
            let text = std::fs::read_to_string(self.0.join("test.txt"))
                .map_err(|_| AgentError::other("fixture unavailable"))?;
            Ok(remi_agentloop::tool::ToolResult::Output(
                futures::stream::once(async move { remi_agentloop::tool::ToolOutput::text(text) }),
            ))
        }
    }
    #[tokio::test]
    #[ignore = "Consumes subscription usage; set REMI_CHATGPT_LIVE_DATA_DIR explicitly"]
    async fn live_subscription_agent_tool_and_compression() {
        use remi_agentloop::prelude::{AgentBuilder, AgentConfig, LoopInput};
        use remi_agentloop::types::AgentEvent;
        let root = std::path::PathBuf::from(
            std::env::var("REMI_CHATGPT_LIVE_DATA_DIR")
                .expect("explicit live auth directory required"),
        );
        let profile: crate::ModelProfileConfig = serde_json::from_value(json!({
            "id":"live-subscription", "name":"Live subscription acceptance", "model":"gpt-6-luna",
            "provider":"chatgpt", "context_tokens":32768, "max_output_tokens":4096,
            "supports_images":false, "overflow_bytes":32768, "context_compaction":"hard"
        }))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let nonce = format!(
            "remi-live-{:x}",
            Sha256::digest(dir.path().as_os_str().as_encoded_bytes())
        );
        std::fs::write(dir.path().join("test.txt"), &nonce).unwrap();
        let agent = AgentBuilder::new()
            .model(crate::runtime::model_provider::build_provider_client_with_auth("", &profile, None, &root))
            .config(AgentConfig::default().with_model(&profile.model))
            .system("Use read_file to read test.txt. After the tool returns, reply with its exact contents. Never invent file contents.")
            .tool(ReadFixture(dir.path().into()))
            .max_turns(4).build_loop();
        let mut stream = agent
            .chat(
                ChatCtx::default(),
                LoopInput::start("Read test.txt and return its full contents."),
            )
            .await
            .unwrap();
        let mut done = false;
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::TextDelta(delta) => text.push_str(&delta),
                AgentEvent::Done => done = true,
                AgentEvent::Error(error) => panic!("live agent failed: {error}"),
                _ => {}
            }
        }
        assert!(
            done && text.contains(&nonce),
            "live tool result was not read back"
        );
        println!("Live subscription AgentLoop: completed with real file tool readback.");
        let compressor = crate::memory::LlmCompressor::from_profile("", &profile, None, &root);
        let summary = compressor
            .compress(&[
                Message::user(format!(
                    "Remember the exact verification identifier: {nonce}"
                )),
                Message::assistant("I will preserve that exact identifier."),
            ])
            .await
            .unwrap();
        assert!(!summary.trim().is_empty() && summary.contains(&nonce));
        println!(
            "Live subscription compressor: nonempty summary preserved verification identifier."
        );
    }
    #[tokio::test]
    async fn agent_loop_executes_tool_and_returns_result_with_reasoning_then_resumes() {
        check_tool_continuation(false).await;
    }

    #[tokio::test]
    async fn api_key_tool_continuation_needs_no_writable_auth_directory() {
        check_tool_continuation(true).await;
    }

    async fn check_tool_continuation(api_key: bool) {
        use remi_agentloop::prelude::{AgentBuilder, AgentConfig, LoopInput};
        use remi_agentloop::types::AgentEvent;
        let (dir, mut client, state, h) = server().await;
        if api_key {
            // A regular file in place of the directory makes all old sidecar writes fail,
            // even when the test runs as an administrator.
            let blocker = dir.path().join("auth/openai");
            std::fs::write(&blocker, b"not a directory").unwrap();
            let mut api = ChatGptResponsesClient::with_api_key("test-access", dir.path());
            api.endpoint = client.endpoint.clone();
            client = api;
        }
        state.mode.store(3, Ordering::SeqCst);
        std::fs::write(dir.path().join("test.txt"), "real fixture contents").unwrap();
        let model = crate::runtime::model_provider::ProviderClient::Responses {
            client: client.clone(),
            supports_multimodal: true,
            trace: None,
        };
        let agent = AgentBuilder::new()
            .model(model)
            .config(AgentConfig::default().with_model("test-model"))
            .system("Read the requested file.")
            .tool(ReadFixture(dir.path().into()))
            .max_turns(3)
            .build_loop();
        let mut stream = agent
            .chat(ChatCtx::default(), LoopInput::start("read test.txt"))
            .await
            .unwrap();
        let mut done = false;
        let mut text = String::new();
        let mut saved = None;
        while let Some(event) = stream.next().await {
            match event {
                AgentEvent::Checkpoint(checkpoint) => {
                    if let Some(msg) = checkpoint.state.messages.iter().find(|m| m.tool_calls.is_some()) {
                        saved = Some(serde_json::to_vec(msg).unwrap());
                    }
                }
                AgentEvent::TextDelta(t) => text.push_str(&t),
                AgentEvent::Done => done = true,
                AgentEvent::Error(e) => panic!("agent error: {e}"),
                _ => {}
            }
        }
        assert!(done);
        assert_eq!(text, "hello");
        let requests = state.requests.lock().await;
        assert_eq!(requests.len(), 2);
        let input = requests[1]["input"].as_array().unwrap();
        assert!(input.iter().any(|i| i["type"] == "function_call_output"
            && i["call_id"] == "call-1"
            && i["output"] == "real fixture contents"));
        assert!(input
            .iter()
            .any(|i| i["encrypted_content"] == "opaque-test-state"));
        drop(requests);
        // Restart with only a serialized session message; no per-call files.
        assert!(!dir.path().join("auth/chatgpt/responses").exists());
        let saved: Message = serde_json::from_slice(&saved.unwrap()).unwrap();
        assert!(!serde_json::to_string(&saved).unwrap().contains("test-access"));
        let mut restarted = if api_key {
            assert_eq!(std::fs::read(dir.path().join("auth/openai")).unwrap(), b"not a directory");
            ChatGptResponsesClient::with_api_key("test-access", dir.path())
        } else {
            ChatGptResponsesClient::new(ChatGptAuthManager::new(dir.path()))
        };
        restarted.endpoint = client.endpoint.clone();
        let mut req = request();
        req.tools = Some(vec![tool()]);
        req.messages.extend([
            saved,
            Message::tool_result("call-1", "real fixture contents"),
            Message::user("what did you read?"),
        ]);
        let mut stream = restarted.chat(ChatCtx::default(), req).await.unwrap();
        while let Some(chunk) = stream.next().await {
            if let ChatResponseChunk::Error(e) = chunk {
                panic!("restart: {e}");
            }
        }
        let requests = state.requests.lock().await;
        assert!(requests[2]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["encrypted_content"] == "opaque-test-state"));
        h.abort();
    }
}
