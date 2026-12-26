//! Shared model-facing tool contract. No backend or session storage.
use anyhow::{ensure, Context};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const NAMES: [&str; 4] = [
    "agent__discover",
    "agent__inspect",
    "agent__chat",
    "agent__start",
];

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    Running,
    Recent,
    Project,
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
        let agent = self.agent.as_deref();
        let session = self.session.as_deref();
        ensure!(
            agent.is_none_or(|id| !id.trim().is_empty()),
            "Copy a non-empty agent ID from agent__discover."
        );
        ensure!(
            session.is_none_or(|id| !id.trim().is_empty()),
            "Copy a non-empty session ID from agent__discover."
        );
        match name {
            "agent__discover" => {
                ensure!(session.is_none(), "Use agent__inspect to view a session.");
                match self.scope {
                    Some(SessionScope::Project) => ensure!(agent.is_none(), "Project discovery takes no agent ID."),
                    Some(_) => ensure!(agent.is_some(), "Pass agent for running or recent sessions."),
                    None => {}
                }
            }
            "agent__inspect" => ensure!(agent.is_some() ^ session.is_some(), "Supply exactly one of agent or session."),
            "agent__start" => ensure!(agent.is_some() && session.is_none(), "Supply only an agent ID to start a new session."),
            "agent__chat" => ensure!(session.is_some() && agent.is_none(), "agent__chat requires a session ID, without agent. Discover a session or use agent__start for new work."),
            _ => anyhow::bail!("Unknown collaboration tool"),
        }
        ensure!(
            name == "agent__discover" || (self.query.is_none() && self.scope.is_none()),
            "Only agent__discover accepts query and scope."
        );
        if matches!(name, "agent__start" | "agent__chat") {
            ensure!(
                self.limit.is_none() && self.cursor.is_none(),
                "Remove limit and cursor when sending messages."
            );
            ensure!(
                self.message
                    .as_deref()
                    .is_some_and(|m| !m.trim().is_empty()),
                "Provide a non-empty message."
            );
        } else {
            ensure!(self.message.is_none(), "Remove message when reading.");
        }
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
        "{reason} Use agent__discover with scope=project or agent and scope=recent. Copy sessions[].id, never task_id."
    )
}

pub fn description(name: &str) -> &'static str {
    match name {
        "agent__discover" => "Find agents and sessions on the host that has the requested resources. If the client offers env:desktop, pass it as agent to list client Profiles and connected hosts.",
        "agent__inspect" => "Inspect an agent or session on its own host using the full discovered ID.",
        "agent__start" => "Delegate a new task to a discovered agent or Profile. It runs on the target host with that host's files, tools and permissions. Use the full ID, not a host ID.",
        "agent__chat" => "Continue an existing session on its own host using the full session ID.",
        _ => unreachable!(),
    }
}

pub fn parameters_schema(name: &str) -> Value {
    let mut p = json!({});
    let id = json!({"type":"string","minLength":1});
    if name != "agent__chat" {
        p["agent"] = id.clone();
    }
    if matches!(name, "agent__inspect" | "agent__chat") {
        p["session"] = id;
    }
    if name == "agent__discover" {
        p["query"] = json!({"type":"string"});
        p["scope"] = json!({"type":"string","enum":["project","running","recent"],"description":"project alone, running or recent with agent."});
    }
    let required = if matches!(name, "agent__chat" | "agent__start") {
        p["message"] = json!({"type":"string","minLength":1});
        vec![
            if name == "agent__chat" {
                "session"
            } else {
                "agent"
            },
            "message",
        ]
    } else {
        p["limit"] = json!({"type":"integer","minimum":1,"maximum":100});
        p["cursor"] = json!({"type":"string"});
        vec![]
    };
    json!({"type":"object","properties":p,"required":required,"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn start_and_chat_have_distinct_targets() {
        let chat = "agent__chat";
        let start = "agent__start";
        for (name, target, other) in [(chat, "session", "agent"), (start, "agent", "session")] {
            let schema = parameters_schema(name);
            assert_eq!(schema["required"], json!([target, "message"]));
            assert!(schema["properties"].get(other).is_none());
            for invalid in [
                json!({"message":"x"}),
                json!({target:" ","message":"x"}),
                json!({other:"a","message":"x"}),
                json!({"agent":"a","session":"b","message":"x"}),
            ] {
                assert!(Args::parse(name, invalid).is_err());
            }
            assert!(Args::parse(name, json!({target:"a","message":"x"})).is_ok());
        }
    }
}
