//! Versioned, one-request JSON bridge for a trusted Desktop SSH connection.
//! The request travels over stdin; neither prompts nor manifest values become
//! process arguments or shell fragments.
use std::io::{Read, Write};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{profile_command, profile_instance, ProfileRegistry, ProfileService};

const VERSION: u32 = 1;
const MAX_REQUEST: u64 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    op: String,
    #[serde(default)]
    reference: Option<String>,
    #[serde(default)]
    field: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    alias: Option<String>,
    #[serde(default)]
    instance: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
}

fn required<'a>(value: &'a Option<String>, name: &str) -> Result<&'a str> {
    value.as_deref().filter(|value| !value.trim().is_empty())
        .with_context(|| format!("missing {name}"))
}

pub(crate) async fn run() -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin().take(MAX_REQUEST + 1).read_to_end(&mut input)?;
    let result: Result<Value> = async {
        anyhow::ensure!(input.len() as u64 <= MAX_REQUEST, "bridge request too large");
        let request: Request = serde_json::from_slice(&input).context("invalid bridge request")?;
        anyhow::ensure!(request.version == VERSION, "unsupported bridge version");
        let root = crate::app::resolve_profile_registry_root();
        let service = ProfileService::new(&root);
        let mut registry = ProfileRegistry::load(&root)?;
        let reference = &request.reference;
        let instance = request.instance.as_deref().unwrap_or("default");
        match request.op.as_str() {
            "hello" => Ok(json!({"version": VERSION, "platform": std::env::consts::OS, "capabilities": ["discover", "show", "check", "register", "unregister", "set", "unset", "status", "start", "stop", "restart", "chat_stdio", "sessions", "session_turn"]})),
            "sessions" | "session_history" | "session_turn" => {
                let profile = service.resolve(required(reference, "reference")?)?;
                let turn = if request.op == "session_turn" {
                    Some((required(&request.text, "text")?.to_string(), required(&request.request_id, "request_id")?.to_string()))
                } else { None };
                if request.op != "sessions" { required(&request.session_id, "session_id")?; }
                crate::proactive::session_control(&profile.data_dir, request.session_id, turn).await
            }
            "discover" => Ok(json!({"registered": service.list()?, "unregistered": service.discovered()?})),
            "show" => Ok(serde_json::to_value(service.details(required(reference, "reference")?)?)?),
            "check" => Ok(serde_json::to_value(service.check(required(reference, "reference")?))?),
            "status" => Ok(serde_json::to_value(profile_instance::status(&root, &registry, Some(required(reference, "reference")?), request.instance.as_deref(), false)?)?),
            "start" => Ok(serde_json::to_value(profile_instance::start(&root, &registry, required(reference, "reference")?, instance)?)?),
            "stop" => Ok(serde_json::to_value(profile_instance::stop(&root, &registry, required(reference, "reference")?, instance, false)?)?),
            "restart" => Ok(serde_json::to_value(profile_instance::restart(&root, &registry, required(reference, "reference")?, instance, false)?)?),
            "register" => Ok(serde_json::to_value(service.register(std::path::Path::new(required(&request.path, "path")?), request.alias.as_deref(), false)?)?),
            "unregister" => Ok(serde_json::to_value(service.unregister(required(reference, "reference")?)?)?),
            "set" | "unset" => {
                profile_command::edit_manifest_quiet(
                    &mut registry,
                    required(reference, "reference")?,
                    required(&request.field, "field")?,
                    if request.op == "set" { Some(required(&request.value, "value")?) } else { None },
                )?;
                Ok(serde_json::to_value(service.details(required(reference, "reference")?)?)?)
            }
            _ => anyhow::bail!("unsupported bridge operation"),
        }
    }.await;
    let response = match result {
        Ok(data) => json!({"version": VERSION, "ok": true, "data": data}),
        Err(error) => json!({"version": VERSION, "ok": false, "error": format!("{error:#}")}),
    };
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &response)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}
