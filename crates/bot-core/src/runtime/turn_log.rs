//! A per-turn write-ahead log. Deltas are written before the stream yields
//! them. The OS releases the writer lock even if the stream or process dies.
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use remi_agentloop::prelude::{Message, Role};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::PartialTurnRecorder;
use crate::CatEvent;

#[derive(Serialize, Deserialize)]
enum Delta {
    Text(String),
    Thinking(String),
    ProviderState(Value),
    Start(String, String),
    Args(String, String),
    Call(String, String, Value),
    HiddenCall(String, String, Value),
    Output(String, String, bool),
    Result(String, String, Value, String, bool, u64),
    Checkpoint(Vec<Message>),
    Cancelled,
    Error,
}

impl Delta {
    fn apply(self, turn: &mut PartialTurnRecorder) {
        match self {
            Self::Text(text) => turn.on_text(&text),
            Self::Thinking(text) => turn.on_thinking(&text),
            Self::ProviderState(value) => turn.on_provider_state(value),
            Self::Start(id, name) => turn.on_tool_start(id, name),
            Self::Args(id, delta) => turn.on_tool_arguments_delta(&id, &delta),
            Self::Call(id, name, args) => turn.on_tool_call(id, name, args),
            Self::HiddenCall(id, name, args) => turn.on_hidden_tool_call(id, name, args),
            Self::Output(id, text, snapshot) => turn.on_tool_output(&id, &text, snapshot),
            Self::Result(id, name, args, result, success, ms) => {
                turn.on_tool_result(id, name, args, result, success, ms)
            }
            Self::Checkpoint(messages) => turn.checkpoint(&messages),
            Self::Cancelled | Self::Error => {}
        }
    }
}

pub(crate) struct TurnLog {
    file: Option<File>,
    synced: Instant,
    failed: bool,
}

impl TurnLog {
    pub(crate) fn start(path: &Path, input: &Message) -> Self {
        let open = || -> io::Result<File> {
            std::fs::create_dir_all(path.parent().unwrap())?;
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(path)?;
            fs2::FileExt::try_lock_exclusive(&file)?;
            write_record(&mut file, input)?;
            file.sync_data()?;
            Ok(file)
        };
        let file = open()
            .map_err(|error| {
                tracing::error!(%error, "cannot open turn log, relying on terminal persistence");
            })
            .ok();
        Self {
            file,
            synced: Instant::now(),
            failed: false,
        }
    }

    pub(crate) fn observe(&mut self, event: &CatEvent, turn: &mut PartialTurnRecorder) {
        let delta = match event {
            CatEvent::Text(text) => Delta::Text(text.clone()),
            CatEvent::Thinking(text) => Delta::Thinking(text.clone()),
            CatEvent::AssistantProviderState(value) => Delta::ProviderState(value.clone()),
            CatEvent::ToolCallStart { id, name } => Delta::Start(id.clone(), name.clone()),
            CatEvent::ToolCallArgumentsDelta { id, delta } => {
                Delta::Args(id.clone(), delta.clone())
            }
            CatEvent::ToolCall { id, name, args, output_hidden: true } => {
                Delta::HiddenCall(id.clone(), name.clone(), args.clone())
            }
            CatEvent::ToolCall { id, name, args, .. } => {
                Delta::Call(id.clone(), name.clone(), args.clone())
            }
            CatEvent::ToolDelta { id, delta, .. } => {
                Delta::Output(id.clone(), delta.clone(), false)
            }
            CatEvent::ToolCallOutputSnapshot { id, screen, .. } => {
                Delta::Output(id.clone(), screen.clone(), true)
            }
            CatEvent::ToolCallResult {
                id,
                name,
                args,
                result,
                success,
                elapsed_ms,
                ..
            } => Delta::Result(
                id.clone(),
                name.clone(),
                args.clone(),
                result.clone(),
                *success,
                *elapsed_ms,
            ),
            CatEvent::History(messages, _) => {
                // A steer can replace the model context. Never log prior turns
                // or injected system prompts along with the current input.
                let Some(start) = messages.iter().position(|m| Some(&m.id) == turn.input_id())
                else {
                    return;
                };
                Delta::Checkpoint(messages[start..].to_vec())
            }
            CatEvent::Cancelled | CatEvent::UserInterrupted { .. } => Delta::Cancelled,
            CatEvent::Error(_) => Delta::Error,
            _ => return,
        };
        if let Some(file) = self.file.as_mut().filter(|_| !self.failed) {
            // Don't fsync each token. Unbuffered writes precede delivery, and
            // phase boundaries and long streams also flush to stable storage.
            let sync = self.synced.elapsed() >= Duration::from_millis(500)
                || matches!(
                    delta,
                    Delta::Checkpoint(_) | Delta::ProviderState(_) | Delta::Result(..) | Delta::Cancelled | Delta::Error
                );
            if let Err(error) =
                write_record(file, &delta)
                    .and_then(|_| if sync { file.sync_data() } else { Ok(()) })
            {
                tracing::error!(%error, "turn log write failed, retaining last complete record");
                // Keep the lock until the live run exits.
                self.failed = true;
            }
            if sync {
                self.synced = Instant::now();
            }
        }
        delta.apply(turn);
    }
}

fn write_record(file: &mut File, record: &impl Serialize) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    file.write_all(&bytes)
}

#[test]
fn interrupted_tool_keeps_provider_state_on_the_assistant_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("turn.jsonl");
    let input = Message::user("read");
    let mut log = TurnLog::start(&path, &input);
    let mut turn = PartialTurnRecorder::new(vec![input]);
    log.observe(&CatEvent::ToolCallStart { id: "a".into(), name: "read".into() }, &mut turn);
    let state = serde_json::json!({"openai_responses":{"version":1,"reasoning_items":[{"id":"r"}]}});
    log.observe(&CatEvent::AssistantProviderState(state.clone()), &mut turn);
    drop(log);
    let file = claim(&path).unwrap().unwrap();
    for messages in [replay(&file).unwrap(), turn.synthesize_cancelled_history(None).unwrap()] {
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[1].metadata.as_ref().unwrap()["provider_state"], state);
        assert!(messages[2].metadata.as_ref().unwrap().get("provider_state").is_none());
        let mut projected = messages[1].clone();
        projected.strip_provider_state();
        assert!(projected.metadata.unwrap().get("provider_state").is_none());
    }
}

// Keep the lock through recovery and cleanup. Another process may still be
// generating the same turn, or may already have claimed it for recovery.
pub(crate) fn claim(path: &Path) -> io::Result<Option<File>> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => Ok(None),
        Err(e) => Err(e),
    }
}

pub(crate) fn replay(file: &File) -> io::Result<Vec<Message>> {
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    if !line.ends_with(b"\n") {
        return Ok(vec![]);
    }
    let input: Message = serde_json::from_slice(&line)?;
    if input.role != Role::User {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid turn input",
        ));
    }
    let mut turn = PartialTurnRecorder::new(vec![input]);
    let mut checkpoint = None;
    let mut end = "disconnected";
    loop {
        line.clear();
        reader.read_until(b'\n', &mut line)?;
        // A crash can truncate the last UTF-8 character or JSON record.
        if !line.ends_with(b"\n") {
            break;
        }
        match serde_json::from_slice(&line)? {
            Delta::Checkpoint(messages) => {
                turn.checkpoint(&messages);
                checkpoint = Some(messages);
            }
            Delta::Cancelled => end = "cancelled",
            Delta::Error => end = "error",
            delta => delta.apply(&mut turn),
        }
    }
    let mut messages = turn.synthesize_history(checkpoint, end).unwrap_or_default();
    if let Ok(time) = file.metadata()?.modified() {
        if let Some(reply) = messages
            .iter_mut()
            .rev()
            .find(|m| m.role == Role::Assistant)
        {
            if let Some(metadata) = reply.metadata.as_mut().and_then(Value::as_object_mut) {
                metadata.insert(
                    "timestamp".into(),
                    chrono::DateTime::<chrono::Utc>::from(time)
                        .to_rfc3339()
                        .into(),
                );
            }
        }
    }
    Ok(messages)
}
