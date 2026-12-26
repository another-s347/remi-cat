use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use bot_core::{approval::ToolApprovalRequired, CatEvent};
use futures::StreamExt;
use im_feishu::FeishuMessage;
use remi_agentloop::prelude::CancellationToken;
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::app::CliConfig;
use crate::channel::feishu::collect_cli_bot_reply;
use crate::channel::{Channel, ChannelKind};
use crate::core::{ChatChannel, ChatRequest, CoreChatEvent, Runtime};

fn async_agent_enabled() -> bool {
    std::env::var("REMI_ASYNC_AGENT")
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

pub(crate) struct CliChannel {
    config: CliConfig,
}

pub(crate) async fn run_cli(runtime: Rc<Runtime>, cli: CliConfig) -> anyhow::Result<()> {
    println!(
        "CLI IM ready. channel=`{}` user=`{}`. Type messages to chat, `quit` exits.",
        cli.channel_id, cli.user_id
    );
    let stdin = BufReader::new(tokio::io::stdin());
    let mut lines = stdin.lines();
    while let Some(line) = lines.next_line().await? {
        let text = line.trim().to_string();
        if text.is_empty() {
            continue;
        }
        if matches!(text.as_str(), "quit" | "exit") {
            break;
        }
        if let Err(error) = process_cli_message(Rc::clone(&runtime), &cli, text).await {
            if error.is::<ToolApprovalRequired>() {
                eprintln!("{error}");
                continue;
            }
            return Err(error);
        }
    }
    Ok(())
}

pub(crate) async fn process_cli_message(
    runtime: Rc<Runtime>,
    cli: &CliConfig,
    text: String,
) -> anyhow::Result<()> {
    let msg = FeishuMessage {
        message_id: format!("cli-msg-{}", uuid::Uuid::new_v4()),
        sender_user_id: cli.user_id.clone(),
        chat_id: cli.channel_id.clone(),
        chat_type: "p2p".to_string(),
        text,
        images: Vec::new(),
        files: Vec::new(),
        documents: Vec::new(),
        parent_id: None,
        thread_id: None,
        is_merge_forward: false,
        at_bot: true,
        mentions: Vec::new(),
    };
    let reply = collect_cli_bot_reply(runtime, msg, Some(cli.username.clone())).await?;
    println!("{reply}");
    Ok(())
}

pub(crate) async fn process_prompt_message(
    runtime: Rc<Runtime>,
    cli: &CliConfig,
    text: String,
) -> anyhow::Result<()> {
    let session_id = runtime.sessions.lock().await.resolve_channel(
        "prompt",
        &cli.channel_id,
        &runtime.root_agent_id,
    )?;
    if let Some(policy) = cli.permissions.as_deref() {
        let policy = match policy {
            "smart" => bot_core::approval::ApprovalSessionPolicy::Smart,
            "strict" => bot_core::approval::ApprovalSessionPolicy::Strict,
            "allow-all" => bot_core::approval::ApprovalSessionPolicy::AllowAll,
            _ => anyhow::bail!("unsupported permission policy `{policy}`"),
        };
        runtime
            .bot
            .approval_manager()
            .set_session_policy(&session_id, policy)
            .await;
    }
    let cancel = CancellationToken::new();
    let request = ChatRequest::text(session_id, ChatChannel::Cli, text)
        .with_cancel(cancel.clone())
        .with_async_agent(cli.async_agent || cli.wait_background_tasks || async_agent_enabled());
    let mut stream = std::pin::pin!(Rc::clone(&runtime).chat(request));
    let mut output = String::new();
    let mut completed = false;
    let mut model_completed = false;
    let mut direct_reply = false;
    let mut denied_tool = None;
    let timeout = tokio::time::sleep(Duration::from_secs(300));
    tokio::pin!(timeout);
    loop {
        tokio::select! {
            event = stream.next() => {
                let Some(event) = event else { break };
                match event {
                    CoreChatEvent::Prefix(prefix) => {
                        print!("{prefix}");
                        io::stdout().flush()?;
                        output.push_str(&prefix);
                    }
                    CoreChatEvent::Reply(reply) => {
                        print!("{reply}");
                        io::stdout().flush()?;
                        output.push_str(&reply);
                        direct_reply = true;
                    }
                    CoreChatEvent::Bot(CatEvent::Text(delta)) => {
                        print!("{delta}");
                        io::stdout().flush()?;
                        output.push_str(&delta);
                    }
                    CoreChatEvent::Bot(CatEvent::Error(err)) => {
                        crate::telemetry::capture_agent_error(&err, "cli.chat");
                        anyhow::bail!(err.to_string())
                    }
                    CoreChatEvent::Bot(CatEvent::ToolApprovalRequested(request)) => {
                        cancel.cancel();
                        runtime.bot.approval_manager().cancel_request(&request.id).await;
                        return Err(ToolApprovalRequired(request.tool_name).into());
                    }
                    CoreChatEvent::Bot(CatEvent::ToolApprovalResolved { request, decision })
                        if decision == bot_core::ToolApprovalDecision::Deny => {
                            denied_tool = Some(request.tool_name);
                        }
                    CoreChatEvent::Bot(CatEvent::Done) => model_completed = true,
                    CoreChatEvent::Done => {
                        completed = true;
                        break;
                    }
                    _ => {}
                }
            }
            _ = &mut timeout, if !cli.wait_background_tasks => {
                cancel.cancel();
                anyhow::bail!("prompt timed out");
            }
        }
    }
    if !output.ends_with('\n') {
        println!();
    }
    anyhow::ensure!(completed, "prompt stream ended before completion");
    anyhow::ensure!(
        model_completed || direct_reply,
        "prompt stream ended without a model completion or direct reply"
    );
    if output.trim().is_empty() {
        if let Some(tool) = denied_tool {
            anyhow::bail!(
                "prompt completed without a reply after approval denied for `{tool}` under the current permission policy"
            );
        }
        anyhow::bail!("prompt completed without a visible reply");
    }
    Ok(())
}

impl CliChannel {
    pub(crate) fn new(config: CliConfig) -> Self {
        Self { config }
    }
}

impl Channel for CliChannel {
    fn kind(&self) -> ChannelKind {
        ChannelKind::Cli
    }

    fn run<'a>(
        &'a self,
        runtime: Rc<Runtime>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>> {
        let config = self.config.clone();
        Box::pin(async move { run_cli(runtime, config).await })
    }
}
