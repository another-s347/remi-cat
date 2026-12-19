//! Shared model-facing tool contract. No backend or session storage.
use anyhow::{ensure, Context};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const NAMES: [&str; 3] = ["agent__discover", "agent__inspect", "agent__chat"];

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    Running,
    Recent,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Args {
    pub agent: Option<String>,
    pub session: Option<String>,
    pub message: Option<String>,
    pub query: Option<String>,
    pub scope: Option<SessionScope>,
    pub limit: Option<usize>,
    pub cursor: Option<String>,
}

impl Args {
    pub fn parse(name: &str, input: Value) -> anyhow::Result<Self> {
        let args: Self = serde_json::from_value(input).with_context(|| {
            format!("Invalid arguments for {name}. Check the field names, types and allowed values")
        })?;
        args.validate(name)?;
        Ok(args)
    }

    pub fn validate(&self, name: &str) -> anyhow::Result<()> {
        let args = self;
        let discover = name == "agent__discover";
        let chat = name == "agent__chat";
        ensure!(
            args.scope.is_none() || (discover && args.agent.is_some()),
            "Use scope only with agent__discover and an agent ID. Choose running or recent."
        );
        ensure!(
            !discover || args.session.is_none(),
            "agent__discover does not accept session. Use agent__inspect to view a session."
        );
        ensure!(
            discover || args.agent.is_some() ^ args.session.is_some(),
            "Supply exactly one of agent or session. Copy the full ID from agent__discover."
        );
        ensure!(
            discover || args.query.is_none(),
            "Remove query. Only agent__discover accepts it."
        );
        ensure!(
            chat || args.message.is_none(),
            "Remove message. Only agent__chat accepts it."
        );
        ensure!(
            !chat || (args.limit.is_none() && args.cursor.is_none()),
            "Remove limit and cursor. agent__chat does not support pagination."
        );
        ensure!(
            !chat
                || args
                    .message
                    .as_deref()
                    .is_some_and(|m| !m.trim().is_empty()),
            "Provide a non-empty message describing the task or follow-up for agent__chat."
        );
        Ok(())
    }
}
pub fn page(mut rows: Vec<Value>, args: &Args, key: &str) -> anyhow::Result<Value> {
    if let Some(q) = &args.query {
        let q = q.to_lowercase();
        rows.retain(|row| row.to_string().to_lowercase().contains(&q));
    }
    let offset = args.cursor.as_deref().unwrap_or("0").parse::<usize>().context("Invalid cursor. Copy next_cursor from the previous page or omit cursor for the first page.")?;
    let limit = args.limit.unwrap_or(20);
    ensure!((1..=100).contains(&limit), "Use a limit between 1 and 100.");
    let next = offset.saturating_add(limit);
    Ok(
        json!({(key):rows.iter().skip(offset).take(limit).collect::<Vec<_>>(),
        "next_cursor":(next<rows.len()).then(||next.to_string())}),
    )
}
pub fn failure(message: impl std::fmt::Display) -> Value {
    json!({"success":false,"message":message.to_string()})
}

pub fn check_steer(status: &str) -> anyhow::Result<()> {
    match status {
        "running" => Ok(()),
        "waiting_approval" => anyhow::bail!("The session is waiting for approval. The follow-up was not sent. Wait for the approval decision."),
        "waiting_input" => anyhow::bail!("The session is waiting for user input. The follow-up was not sent. Wait for the user to respond."),
        _ => anyhow::bail!("The session stopped before the follow-up could be sent. Check progress with agent__inspect."),
    }
}

// Do not search other conversations to distinguish missing from inaccessible IDs.
pub fn session_lookup_error(current: bool) -> anyhow::Error {
    let reason = if current {
        "You supplied the current conversation ID. Use the existing context to review this conversation."
    } else {
        "No accessible collaboration session matches that ID in this conversation."
    };
    anyhow::anyhow!(
        "{reason} Use the session returned by agent__chat or call agent__discover with the agent ID and scope=recent, then copy sessions[].id. Do not use a task_id."
    )
}

pub fn description(name: &str) -> &'static str {
    match name {
            "agent__discover"=>"List available agents with {}. Pass agent ID for running sessions in this conversation. With agent, set scope=recent for sessions in latest activity order, including completed ones. Optional query, limit and cursor.",
            "agent__inspect"=>"Inspect an agent by agent ID, or read one session by session ID. History returns the latest page first.",
            _=>"Send a message. Supply agent ID to start a NEW session or session ID to continue it (steer while running if supported), never both. Copy IDs from agent__discover or a previous chat result."
        }
}
pub fn parameters_schema(name: &str) -> Value {
    let mut p = json!({"agent":{"type":"string","description":"Exact id from an agent__discover result, including the prefix. Wait for discovery before using an unknown ID."}});
    if name != "agent__discover" {
        p["session"] = json!({"type":"string","description":"Only a collaboration session in this conversation. Copy session from agent__chat or sessions[].id from agent__discover. Never use the current conversation ID or a task_id."});
    }
    if name == "agent__discover" {
        p["query"] = json!({"type":"string"});
        p["scope"] = json!({"type":"string","enum":["running","recent"],"description":"Only with agent. Defaults to running."});
    }
    if name == "agent__chat" {
        p["message"] = json!({"type":"string","minLength":1});
    } else {
        p["limit"] = json!({"type":"integer","minimum":1,"maximum":100});
        p["cursor"] = json!({"type":"string"});
    }
    json!({"type":"object","properties":p,"required":if name=="agent__chat"{vec!["message"]}else{vec![]},"additionalProperties":false})
}
