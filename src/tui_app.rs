use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use base64::Engine as _;
use bot_core::{
    model_profile_key_status, preserves_multiline_summary, tool_success, CatEvent, Content,
    ContentPart, ContextCompactionEvent, ContextCompactionSource, ContextCompactionStatus,
    ModelProfileConfig, PrettyToolCall, PrettyToolStatus, ReasoningEffort, SteerSubmitResult,
    SupervisorTraceEvent, ThreadHistoryMessage, TokenUsage, ToolApprovalDecision,
    ToolApprovalRequest, UserQuestionRequest, UserQuestionResponse, UserQuestionStatus,
    WorkflowReport, WorkflowStatus,
};
#[cfg(test)]
use bot_core::{AgentModelBindings, AgentProfile, Message};
use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::style::ResetColor;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnableLineWrap, EnterAlternateScreen, LeaveAlternateScreen,
};
use futures::StreamExt;
use git2::Repository;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::prelude::{Color, Line, Modifier, Span, Style};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use remi_agentloop::prelude::{ProtocolEvent, SubSessionEvent};
#[cfg(test)]
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

mod components;
mod composer;
mod render;

use components::*;
use composer::*;

use crate::command::model_reasoning_effort_label;
#[cfg(test)]
use crate::session::ChannelBinding;
use crate::session::{Session, SubSessionKind};
use crate::tui_markdown::{render_markdown_lines, MarkdownTheme};
#[cfg(test)]
use crate::tui_text::contains_tui_control;
use crate::tui_text::sanitize_tui_text;
use crate::workspace_files::{
    default_file_search_limit, search_workspace_files, WorkspaceFileMatch,
};
use crate::{
    A2aConversationContext, Application, ApplicationCatalog, ApplicationEvent, ChannelConfig,
    ChannelHandle, CliConfig, CommandPreprocessResult, OutputCapabilities, OutputCapability,
    OutputEntity, OutputEntityKind, OutputProtocolContext, RunControl, RunOptions, RunRequest,
    SessionPatch, SESSION_AGENT_ID_METADATA_KEY, SESSION_INPUT_HISTORY_METADATA_KEY,
    SESSION_MODEL_PROFILE_METADATA_KEY,
};

const TUI_CHANNEL: &str = "tui";
const MAX_HISTORY_CELLS: usize = 400;
const CODEX_CYAN: Color = crate::tui_theme::ACCENT;
const CODEX_DIM: Color = crate::tui_theme::DIM;
const CODEX_BORDER: Color = crate::tui_theme::BORDER;
const CODEX_GREEN: Color = crate::tui_theme::SUCCESS;
const FOOTER_INDENT: &str = "  ";
const HISTORY_GUTTER_WIDTH: u16 = 2;
const MAX_TOOL_BODY_CHARS: usize = 240;
const MAX_HISTORY_BODY_LINES: usize = 220;
const MAX_HISTORY_LINE_CACHE_CELLS: usize = 64;
const QUIT_HINT_TIMEOUT: Duration = Duration::from_secs(1);
const PASTE_CHUNK_LINE_THRESHOLD: usize = 3;
const PASTE_CHUNK_CHAR_THRESHOLD: usize = 1000;
const MAX_TUI_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const TUI_WORKSPACE_DIR_METADATA_KEY: &str = "tui_workspace_dir";
const ACTIVE_FRAME_INTERVAL: Duration = Duration::from_millis(33);
const BACKGROUND_POLL_INTERVAL: Duration = Duration::from_millis(120);

type CrosstermTerminal = Terminal<CrosstermBackend<Stdout>>;

fn spawn_tui_task(task: impl Future<Output = ()> + Send + 'static) {
    tokio::spawn(task);
}

#[derive(Clone)]
struct CachedHistoryCell {
    width: u16,
    fingerprint: u64,
    lines: Vec<Line<'static>>,
}

pub(crate) async fn run_tui(application: Application, cli: CliConfig) -> anyhow::Result<()> {
    let channel = application.handle().channel(
        ChannelConfig::new(TUI_CHANNEL)
            .sender(cli.user_id.clone(), cli.username.clone())
            .chat_type("p2p"),
    );
    let current_workspace_dir = current_tui_workspace_dir()?;
    let mut terminal = TerminalGuard::enter()?;
    let session_id = if cli.resume {
        if let Some(selector) = cli.resume_session_id.as_deref() {
            let session_id = resolve_resume_session_id(&channel, selector).await?;
            confirm_resume_workspace_if_mismatched(
                &channel,
                &mut terminal.terminal,
                &session_id,
                &current_workspace_dir,
            )
            .await?;
            session_id
        } else {
            select_resume_session_id(&channel, &mut terminal.terminal, &current_workspace_dir)
                .await?
        }
    } else {
        let session_channel = tui_start_channel_id(&cli.channel_id);
        let session_id = channel.resolve_session(session_channel).await?.id;
        ensure_tui_session_workspace_binding(&channel, &session_id, &current_workspace_dir).await?;
        session_id
    };

    let mut app = TuiApp::new(channel.clone(), cli.clone(), session_id.clone()).await;
    let result = app.run(&mut terminal.terminal).await;
    terminal.restore()?;
    if should_cleanup_session_on_exit(app.has_activity, cli.resume) {
        let _ = channel.delete_session(&session_id).await;
    } else {
        let exe = std::env::current_exe()?;
        let resume_args = tui_resume_command_args(&exe, &session_id, &cli);
        let resume_command = shell_join_command(&resume_args);
        eprintln!("\nYou can resume this session using: {resume_command}");
    }
    application.shutdown().await?;
    result
}

fn tui_start_channel_id(cli_channel_id: &str) -> String {
    if cli_channel_id == crate::CLI_CHAT_ID {
        format!("tui:{}", uuid::Uuid::new_v4())
    } else {
        cli_channel_id.to_string()
    }
}

fn current_tui_workspace_dir() -> anyhow::Result<PathBuf> {
    let cwd = std::env::current_dir().context("resolve current working directory")?;
    Ok(cwd.canonicalize().unwrap_or(cwd))
}

fn workspace_metadata_value(workspace_dir: &Path) -> String {
    workspace_dir.display().to_string()
}

async fn ensure_tui_session_workspace_binding(
    channel: &ChannelHandle,
    session_id: &str,
    current_workspace_dir: &Path,
) -> anyhow::Result<()> {
    let Some(session) = channel.session(session_id).await? else {
        return Ok(());
    };
    if !session
        .metadata
        .contains_key(TUI_WORKSPACE_DIR_METADATA_KEY)
    {
        let mut patch = SessionPatch::default();
        patch.metadata.insert(
            TUI_WORKSPACE_DIR_METADATA_KEY.into(),
            serde_json::Value::String(workspace_metadata_value(current_workspace_dir)),
        );
        channel.patch_session(session_id, patch).await?;
    }
    Ok(())
}

fn tui_session_workspace_dir(session: &Session) -> Option<&str> {
    session
        .metadata
        .get(TUI_WORKSPACE_DIR_METADATA_KEY)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn resume_sessions_for_workspace(
    sessions: Vec<Session>,
    current_workspace_dir: &Path,
) -> Vec<Session> {
    let current_workspace = workspace_metadata_value(current_workspace_dir);
    let mut current = Vec::new();
    let mut legacy = Vec::new();

    for session in sessions {
        if session.channel_binding.platform != TUI_CHANNEL {
            continue;
        }
        match tui_session_workspace_dir(&session) {
            Some(workspace) if workspace == current_workspace => current.push(session),
            None => legacy.push(session),
            _ => {}
        }
    }

    current.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    legacy.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    current.extend(legacy);
    current
}

fn resume_session_workspace_label(session: &Session, current_workspace_dir: &Path) -> String {
    match tui_session_workspace_dir(session) {
        Some(workspace) if workspace == workspace_metadata_value(current_workspace_dir) => {
            format!("cwd {}", compact_workspace_label(workspace))
        }
        Some(workspace) => format!("cwd {}", compact_workspace_label(workspace)),
        None => "legacy/no cwd".to_string(),
    }
}

fn resume_workspace_mismatch(session: &Session, current_workspace_dir: &Path) -> Option<String> {
    let session_workspace = tui_session_workspace_dir(session)?;
    let current_workspace = workspace_metadata_value(current_workspace_dir);
    if session_workspace == current_workspace {
        None
    } else {
        Some(session_workspace.to_string())
    }
}

async fn confirm_resume_workspace_if_mismatched(
    channel: &ChannelHandle,
    terminal: &mut CrosstermTerminal,
    session_id: &str,
    current_workspace_dir: &Path,
) -> anyhow::Result<()> {
    let session = channel
        .session(session_id)
        .await?
        .with_context(|| format!("session `{session_id}` disappeared before resume"))?;
    let Some(session_workspace) = resume_workspace_mismatch(&session, current_workspace_dir) else {
        return Ok(());
    };

    let mut events = EventStream::new();
    loop {
        terminal
            .draw(|frame| {
                render_resume_workspace_mismatch_warning(
                    frame,
                    &session,
                    current_workspace_dir,
                    &session_workspace,
                )
            })
            .context("draw resume workspace warning")?;

        let Some(event) = events.next().await else {
            anyhow::bail!("resume selection ended");
        };
        match event.context("read resume workspace warning event")? {
            Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => return Ok(()),
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => {
                    anyhow::bail!("resume cancelled")
                }
                _ => {}
            },
            _ => {}
        }
    }
}

fn render_resume_workspace_mismatch_warning(
    frame: &mut Frame<'_>,
    session: &Session,
    current_workspace_dir: &Path,
    session_workspace: &str,
) {
    let area = frame.area();
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(30),
            Constraint::Length(10),
            Constraint::Min(0),
        ])
        .split(area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title("Workspace differs");
    let title = sanitize_tui_text(session.title.as_deref().unwrap_or("untitled"));
    let lines = vec![
        Line::from(vec![
            Span::styled("session ", Style::default().fg(CODEX_DIM)),
            Span::styled(&session.id, Style::default().fg(CODEX_CYAN)),
        ]),
        Line::from(format!("title: {title}")),
        Line::from(format!(
            "session cwd: {}",
            sanitize_tui_text(session_workspace)
        )),
        Line::from(format!(
            "current cwd: {}",
            sanitize_tui_text(&workspace_metadata_value(current_workspace_dir))
        )),
        Line::from(""),
        Line::from(Span::styled(
            "Press Enter to resume anyway, or Esc/q to cancel.",
            Style::default().fg(Color::Yellow),
        )),
    ];
    frame.render_widget(Clear, layout[1]);
    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
        layout[1],
    );
}

async fn select_resume_session_id(
    channel: &ChannelHandle,
    terminal: &mut CrosstermTerminal,
    current_workspace_dir: &Path,
) -> anyhow::Result<String> {
    let sessions = resume_sessions_for_workspace(channel.sessions().await?, current_workspace_dir);
    if sessions.is_empty() {
        anyhow::bail!(
            "no TUI sessions available to resume for current directory `{}`",
            workspace_metadata_value(current_workspace_dir)
        );
    }

    let mut events = EventStream::new();
    let mut selected = 0usize;

    loop {
        terminal
            .draw(|frame| render_resume_selector(frame, &sessions, selected, current_workspace_dir))
            .context("draw resume selector")?;

        let Some(event) = events.next().await else {
            anyhow::bail!("resume selection ended");
        };
        match event.context("read resume selector event")? {
            Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => {
                    anyhow::bail!("resume cancelled");
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    selected = selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    selected = (selected + 1).min(sessions.len() - 1);
                }
                KeyCode::PageUp => {
                    selected = selected.saturating_sub(10);
                }
                KeyCode::PageDown => {
                    selected = (selected + 10).min(sessions.len() - 1);
                }
                KeyCode::Home => selected = 0,
                KeyCode::End => selected = sessions.len() - 1,
                KeyCode::Enter => return Ok(sessions[selected].id.clone()),
                KeyCode::Char(ch) if ch.is_ascii_digit() => {
                    if let Some(number) = ch.to_digit(10).map(|value| value as usize) {
                        if number > 0 && number <= sessions.len().min(9) {
                            return Ok(sessions[number - 1].id.clone());
                        }
                    }
                }
                _ => {}
            },
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => selected = selected.saturating_sub(3),
                MouseEventKind::ScrollDown => selected = (selected + 3).min(sessions.len() - 1),
                _ => {}
            },
            _ => {}
        }
    }
}

fn render_resume_selector(
    frame: &mut Frame<'_>,
    sessions: &[Session],
    selected: usize,
    current_workspace_dir: &Path,
) {
    let area = frame.area();
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(6),
            Constraint::Length(4),
        ])
        .split(area);

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled(
                    "Resume session",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        "  {}",
                        compact_workspace_label(&workspace_metadata_value(current_workspace_dir))
                    ),
                    Style::default().fg(CODEX_DIM),
                ),
            ]),
            Line::from(Span::styled(
                "Up/Down choose · Enter resume · 1-9 quick select · Esc cancel",
                Style::default().fg(CODEX_DIM),
            )),
        ]),
        layout[0],
    );

    let list_height = layout[1].height.saturating_sub(2).max(1) as usize;
    let offset = selected
        .saturating_sub(list_height.saturating_sub(1))
        .min(sessions.len().saturating_sub(list_height));
    let items = sessions
        .iter()
        .enumerate()
        .skip(offset)
        .take(list_height)
        .map(|(index, session)| {
            let title = sanitize_tui_text(session.title.as_deref().unwrap_or("untitled"));
            let workspace = resume_session_workspace_label(session, current_workspace_dir);
            let marker = crate::tui_theme::selection_marker(index == selected);
            let prefix = if index < 9 {
                format!("{marker} {}. ", index + 1)
            } else {
                format!("{marker}    ")
            };
            ListItem::new(Line::from(vec![
                Span::styled(prefix, crate::tui_theme::accent_style(Modifier::empty())),
                Span::styled(
                    short_session_id(&session.id),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw("  "),
                Span::styled(
                    format!(
                        "{}:{}",
                        session.channel_binding.platform, session.channel_binding.channel_id
                    ),
                    Style::default().fg(CODEX_DIM),
                ),
                Span::raw("  "),
                Span::styled(workspace, Style::default().fg(CODEX_DIM)),
                Span::raw("  "),
                Span::raw(truncate_for_width(&title, 36)),
                Span::styled(
                    format!("  {}", session.updated_at),
                    Style::default().fg(CODEX_DIM),
                ),
            ]))
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        List::new(items).block(Block::default().borders(Borders::TOP | Borders::BOTTOM)),
        layout[1],
    );

    let session = &sessions[selected];
    let title = sanitize_tui_text(session.title.as_deref().unwrap_or("untitled"));
    let workspace = resume_session_workspace_label(session, current_workspace_dir);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled("selected ", Style::default().fg(CODEX_DIM)),
                Span::styled(&session.id, Style::default().fg(CODEX_CYAN)),
            ]),
            Line::from(format!(
                "{}:{} · {} · {} · {}",
                session.channel_binding.platform,
                session.channel_binding.channel_id,
                workspace,
                title,
                session.updated_at
            )),
        ])
        .wrap(Wrap { trim: true }),
        layout[2],
    );
}

fn short_session_id(id: &str) -> String {
    if id.chars().count() <= 12 {
        id.to_string()
    } else {
        format!("{}…", id.chars().take(11).collect::<String>())
    }
}

async fn resolve_resume_session_id(
    channel: &ChannelHandle,
    selector: &str,
) -> anyhow::Result<String> {
    let selector = selector.trim();
    if selector.is_empty() {
        anyhow::bail!("--resume requires a session id, unique prefix, title, or channel id");
    }

    let sessions = channel.sessions().await?;
    if let Some(session) = sessions.iter().find(|session| session.id == selector) {
        return Ok(session.id.clone());
    }

    let mut matches = sessions
        .into_iter()
        .filter(|session| {
            session.id.starts_with(selector)
                || session.title.as_deref() == Some(selector)
                || session.channel_binding.channel_id == selector
        })
        .collect::<Vec<_>>();
    matches.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));

    match matches.as_slice() {
        [session] => Ok(session.id.clone()),
        [] => anyhow::bail!("no session matches resume selector `{selector}`"),
        _ => {
            let candidates = matches
                .iter()
                .take(5)
                .map(|session| {
                    let title = session.title.as_deref().unwrap_or("untitled");
                    format!(
                        "{}  {}:{}  {title}",
                        session.id,
                        session.channel_binding.platform,
                        session.channel_binding.channel_id
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::bail!("resume selector `{selector}` is ambiguous:\n{candidates}");
        }
    }
}

struct TerminalGuard {
    terminal: CrosstermTerminal,
    restored: bool,
}

impl TerminalGuard {
    fn enter() -> anyhow::Result<Self> {
        enable_raw_mode().context("enable raw mode")?;
        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        )
        .context("enter alternate screen")?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend).context("create terminal")?;
        Ok(Self {
            terminal,
            restored: false,
        })
    }

    fn restore(&mut self) -> anyhow::Result<()> {
        if self.restored {
            return Ok(());
        }
        execute!(
            self.terminal.backend_mut(),
            DisableBracketedPaste,
            DisableMouseCapture,
            ResetColor,
            Show,
            EnableLineWrap
        )
        .context("restore terminal modes")?;
        drain_terminal_events();
        disable_raw_mode().context("disable raw mode")?;
        execute!(
            self.terminal.backend_mut(),
            DisableBracketedPaste,
            DisableMouseCapture,
            ResetColor,
            Show,
            EnableLineWrap,
            LeaveAlternateScreen
        )
        .context("leave alternate screen")?;
        self.terminal.show_cursor().context("show cursor")?;
        // Reset terminal title to a generic label on exit.
        set_terminal_title(&std::env::current_dir().unwrap_or_default(), "exited");
        self.restored = true;
        Ok(())
    }
}

fn drain_terminal_events() {
    while crossterm::event::poll(Duration::from_millis(0)).unwrap_or(false) {
        if crossterm::event::read().is_err() {
            break;
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn current_workspace_root_label(workspace_dir: &std::path::Path) -> String {
    let kind = std::env::var("REMI_SANDBOX_KIND")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase());
    if matches!(kind.as_deref(), Some("docker")) {
        std::env::var("REMI_SANDBOX_CONTAINER_DIR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "/workspace".to_string())
    } else {
        workspace_dir.display().to_string()
    }
}

fn compact_workspace_label(label: &str) -> String {
    let sanitized = sanitize_tui_text(label);
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        return ".".to_string();
    }
    let path = std::path::Path::new(trimmed);
    if let Some(name) = path.file_name().and_then(|value| value.to_str()) {
        if !name.trim().is_empty() {
            return name.to_string();
        }
    }
    trimmed.to_string()
}

fn current_git_status(workspace_dir: &std::path::Path) -> Option<String> {
    let repository = Repository::discover(workspace_dir).ok()?;
    let head = repository.head().ok()?;
    let branch = if head.is_branch() {
        head.shorthand().ok()?.trim().to_string()
    } else {
        format!(
            "detached {}",
            head.target()?
                .to_string()
                .chars()
                .take(7)
                .collect::<String>()
        )
    };
    if branch.is_empty() {
        return None;
    }
    Some(branch)
}

fn effective_tui_model_status(
    catalog: &ApplicationCatalog,
    session: Option<&Session>,
) -> (String, String, u32) {
    let agent_id = session
        .and_then(|session| {
            session
                .metadata
                .get(SESSION_AGENT_ID_METADATA_KEY)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .or_else(|| Some(session.root_agent_id.as_str()))
        })
        .unwrap_or("default")
        .to_string();
    let agent = catalog.agents.iter().find(|agent| agent.id == agent_id);
    let session_model_id = session.and_then(|session| {
        session
            .metadata
            .get(SESSION_MODEL_PROFILE_METADATA_KEY)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
    });
    let model = session_model_id
        .and_then(|id| catalog.models.iter().find(|model| model.id == id))
        .or_else(|| {
            session_model_id.is_none().then(|| {
                agent
                    .and_then(|agent| agent.models.primary.as_deref())
                    .and_then(|id| catalog.models.iter().find(|model| model.id == id))
            })?
        })
        .or_else(|| {
            catalog
                .default_model_profile_id
                .as_deref()
                .and_then(|id| catalog.models.iter().find(|model| model.id == id))
        });
    let model_id = model
        .map(|model| model.id.clone())
        .unwrap_or_else(|| "default".to_string());
    let context_tokens = model.map(|model| model.context_tokens).unwrap_or(0);
    (agent_id, model_id, context_tokens)
}

fn watch_git_metadata(
    workspace_dir: &std::path::Path,
) -> Option<(RecommendedWatcher, mpsc::UnboundedReceiver<()>)> {
    let repository = git2::Repository::discover(workspace_dir).ok()?;
    let git_dir = repository.path().to_path_buf();
    let (tx, rx) = mpsc::unbounded_channel();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.as_ref().is_ok_and(git_event_affects_head) {
            let _ = tx.send(());
        }
    })
    .ok()?;
    // A branch switch changes HEAD in the per-worktree Git directory. Watching
    // only that directory's immediate entries avoids traversing refs and the
    // object database, which is especially expensive on WSL-mounted drives.
    watcher.watch(&git_dir, RecursiveMode::NonRecursive).ok()?;
    Some((watcher, rx))
}

fn git_event_affects_head(event: &notify::Event) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    event.paths.iter().any(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| matches!(name, "HEAD" | "HEAD.lock"))
    })
}

struct TuiApp {
    channel: ChannelHandle,
    catalog: ApplicationCatalog,
    cli: CliConfig,
    session_id: String,
    effective_agent_id: String,
    effective_model_profile_id: String,
    effective_model_context_tokens: u32,
    cells: Vec<HistoryCell>,
    composer: ComposerInput,
    scroll: u16,
    command_catalog: Vec<CommandEntry>,
    workspace_dir: std::path::PathBuf,
    workspace_root_label: String,
    git_status: Option<String>,
    // Must remain alive for the lifetime of the TUI; dropping it stops native
    // filesystem notifications.
    _git_watcher: Option<RecommendedWatcher>,
    git_change_rx: mpsc::UnboundedReceiver<()>,
    git_status_tx: mpsc::UnboundedSender<Option<String>>,
    git_status_rx: mpsc::UnboundedReceiver<Option<String>>,
    git_refresh_in_flight: bool,
    git_refresh_dirty: bool,
    is_sub_session_view: bool,
    // Cell rendering (especially streamed Markdown) dominates redraw cost.
    // Cache each rendered cell independently so a new delta only re-renders
    // that cell instead of rebuilding the entire visible transcript.
    history_line_cache: std::collections::HashMap<usize, CachedHistoryCell>,
    file_query: Option<String>,
    file_matches: Vec<WorkspaceFileMatch>,
    popup_selected: usize,
    show_shortcuts: bool,
    quit_hint_until: Option<Instant>,
    running: bool,
    compressing_memory: bool,
    awaiting_background_tasks: bool,
    background_task_count: usize,
    run_started_at: Option<Instant>,
    interrupt_requested: bool,
    exit_after_run: bool,
    run_control: Option<RunControl>,
    handoff_cancel: Option<HandoffCancellation>,
    handoff_active: bool,
    queued_inputs: VecDeque<SubmittedInput>,
    pending_steers: VecDeque<PendingSteer>,
    input_history: Vec<String>,
    history_index: Option<usize>,
    history_draft: Option<String>,
    history_browsing: bool,
    status: StatusLine,
    last_stats_snapshot: TokenStatsSnapshot,
    pending_token_delta: TokenDelta,
    last_token_cell_index: Option<usize>,
    active_tool_args: std::collections::HashMap<String, String>,
    active_tool_names: std::collections::HashMap<String, String>,
    active_tool_started_at: std::collections::HashMap<String, Instant>,
    active_tool_execution_started_at: std::collections::HashMap<String, Instant>,
    sub_tool_args: std::collections::HashMap<String, String>,
    sub_tool_names: std::collections::HashMap<String, String>,
    sub_sessions: std::collections::HashMap<String, SubSessionUiState>,
    supervisors: std::collections::HashMap<String, SupervisorUiState>,
    pending_approval: Option<ToolApprovalRequest>,
    approval_selected: usize,
    approval_state: &'static str,
    pending_user_question: Option<UserQuestionRequest>,
    user_question_selected: usize,
    user_question_state: &'static str,
    active_supervisor_id: Option<String>,
    last_todo_body: Option<String>,
    latest_active_todo_label: Option<String>,
    loaded_thread_history_len: usize,
    sub_session_event_log_lines: usize,
    sub_session_event_log_offset: u64,
    has_activity: bool,
    bot_tx: mpsc::UnboundedSender<BotEvent>,
    bot_rx: UnboundedReceiverStream<BotEvent>,
}

#[derive(Clone)]
struct SubmittedInput {
    display_text: String,
    content: Content,
}

struct PendingSteer {
    steer_id: String,
    display_text: String,
    content: Content,
    next_turn: bool,
}

#[derive(Debug, Clone)]
struct TuiMentionAgent {
    reference: String,
    profile_reference: Option<String>,
    profile_id: String,
    label: String,
}

#[derive(Debug, Clone)]
struct TuiOutputProtocol {
    context: OutputProtocolContext,
    agents: HashMap<String, TuiMentionAgent>,
    workspace: PathBuf,
}

impl TuiOutputProtocol {
    fn render(&self, text: &str) -> String {
        let document = crate::parse_output(text, &self.context);
        let with_resources = document.render_resources(|path, image, label| {
            Some(
                match if image {
                    crate::resolve_image_resource_path(path, &self.workspace)
                } else {
                    crate::resolve_resource_path(path, &self.workspace, &[])
                } {
                    Ok(path) if image => {
                        format!("![{}](<{}>)", markdown_label(label), path.display())
                    }
                    Ok(path) => format!("[{}](<{}>)", markdown_label(label), path.display()),
                    Err(_) => format!("**⚠ 资源不可用：{}**", markdown_label(label)),
                },
            )
        });
        crate::parse_output(&with_resources, &self.context).render_mentions(
            |reference, kind, _| {
                let label = self
                    .context
                    .entity(reference)
                    .map(|entity| entity.label.as_str())
                    .unwrap_or(reference);
                Some(match kind {
                    OutputEntityKind::User => format!("**@{}**", markdown_label(label)),
                    OutputEntityKind::Agent => format!("`@{}`", markdown_code(label)),
                })
            },
            |_| Some("**@所有人**".into()),
        )
    }
}

fn markdown_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

fn markdown_code(value: &str) -> String {
    value.replace('`', "'")
}

#[derive(Debug, Clone)]
struct PendingAgentHandoff {
    handoff_id: String,
    parent_handoff_id: Option<String>,
    sequence: u64,
    caller_reference: String,
    target_reference: String,
    source_message_id: String,
    text: String,
}

#[derive(Debug, Clone, Default)]
struct HandoffCancellation {
    cancelled: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl HandoffCancellation {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        self.notify.notified().await;
    }
}

/// Update the terminal window title with the current workspace and agent state.
fn set_terminal_title(workspace: &Path, status: &str) {
    use std::io::Write;
    let dir = workspace
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| workspace.display().to_string());
    let _ = write!(io::stdout(), "\x1b]0;remi-cat: {dir} [{status}]\x07");
    let _ = io::stdout().flush();
}

impl TuiApp {
    async fn new(channel: ChannelHandle, cli: CliConfig, session_id: String) -> Self {
        let catalog = channel.catalog().await.unwrap_or_default();
        let session = channel.session(&session_id).await.ok().flatten();
        let (effective_agent_id, effective_model_profile_id, effective_model_context_tokens) =
            effective_tui_model_status(&catalog, session.as_ref());
        let (bot_tx, bot_rx) = mpsc::unbounded_channel();
        let workspace_dir = current_tui_workspace_dir().unwrap_or_else(|_| PathBuf::from("."));
        let workspace_root_label = current_workspace_root_label(&workspace_dir);
        let git_status_workspace = workspace_dir.clone();
        let git_status =
            tokio::task::spawn_blocking(move || current_git_status(&git_status_workspace))
                .await
                .ok()
                .flatten();
        let is_sub_session_view = channel
            .session(&session_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|session| session.metadata.contains_key("sub_session_thread_id"));
        let (git_watcher, git_change_rx) = watch_git_metadata(&workspace_dir)
            .map(|(watcher, rx)| (Some(watcher), rx))
            .unwrap_or_else(|| {
                let (_tx, rx) = mpsc::unbounded_channel();
                (None, rx)
            });
        let (git_status_tx, git_status_rx) = mpsc::unbounded_channel();
        let mut app = Self {
            channel,
            catalog,
            cli,
            session_id,
            effective_agent_id,
            effective_model_profile_id,
            effective_model_context_tokens,
            cells: Vec::new(),
            composer: ComposerInput::default(),
            scroll: 0,
            command_catalog: Vec::new(),
            workspace_dir,
            workspace_root_label,
            git_status,
            _git_watcher: git_watcher,
            git_change_rx,
            git_status_tx,
            git_status_rx,
            git_refresh_in_flight: false,
            git_refresh_dirty: false,
            is_sub_session_view,
            history_line_cache: std::collections::HashMap::new(),
            file_query: None,
            file_matches: Vec::new(),
            popup_selected: 0,
            show_shortcuts: false,
            quit_hint_until: None,
            running: false,
            compressing_memory: false,
            awaiting_background_tasks: false,
            background_task_count: 0,
            run_started_at: None,
            interrupt_requested: false,
            exit_after_run: false,
            run_control: None,
            handoff_cancel: None,
            handoff_active: false,
            queued_inputs: VecDeque::new(),
            pending_steers: VecDeque::new(),
            input_history: Vec::new(),
            history_index: None,
            history_draft: None,
            history_browsing: false,
            status: StatusLine::default(),
            last_stats_snapshot: TokenStatsSnapshot::default(),
            pending_token_delta: TokenDelta::default(),
            last_token_cell_index: None,
            active_tool_args: std::collections::HashMap::new(),
            active_tool_names: std::collections::HashMap::new(),
            active_tool_started_at: std::collections::HashMap::new(),
            active_tool_execution_started_at: std::collections::HashMap::new(),
            sub_tool_args: std::collections::HashMap::new(),
            sub_tool_names: std::collections::HashMap::new(),
            sub_sessions: std::collections::HashMap::new(),
            supervisors: std::collections::HashMap::new(),
            pending_approval: None,
            approval_selected: 0,
            approval_state: "waiting",
            pending_user_question: None,
            user_question_selected: 0,
            user_question_state: "waiting",
            active_supervisor_id: None,
            last_todo_body: None,
            latest_active_todo_label: None,
            loaded_thread_history_len: 0,
            sub_session_event_log_lines: 0,
            sub_session_event_log_offset: 0,
            has_activity: false,
            bot_tx,
            bot_rx: UnboundedReceiverStream::new(bot_rx),
        };
        app.refresh_command_catalog();
        app.load_input_history().await;
        app.cells.push(HistoryCell::system(
            "Remi Cat TUI ready. Type / for commands. Ctrl+C clears input, cancels a run, or exits when idle.",
        ));
        app.cells.push(HistoryCell::system(format!(
            "session id: {}",
            app.session_id
        )));
        app.load_thread_history().await;
        app.restore_context_usage().await;
        app
    }

    async fn run(&mut self, terminal: &mut CrosstermTerminal) -> anyhow::Result<()> {
        let mut events = EventStream::new();
        // This timer is enabled only while the agent is active. Idle TUI
        // sessions wait on terminal, bot, and filesystem events instead.
        let mut tick = tokio::time::interval(ACTIVE_FRAME_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sub_session_tick = tokio::time::interval(BACKGROUND_POLL_INTERVAL);
        sub_session_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut needs_draw = true;

        set_terminal_title(&self.workspace_dir, "idle");
        loop {
            if needs_draw {
                terminal
                    .draw(|frame| self.render(frame))
                    .context("draw TUI frame")?;
                needs_draw = false;
            }

            tokio::select! {
                maybe_event = events.next() => {
                    match maybe_event {
                        Some(Ok(event)) => {
                            if self.handle_terminal_event(event).await? {
                                break;
                            }
                            needs_draw = true;
                        }
                        Some(Err(err)) => return Err(anyhow::Error::from(err)).context("read terminal event"),
                        None => break,
                    }
                }
                Some(event) = self.bot_rx.next() => {
                    self.handle_bot_event(event).await;
                    needs_draw = true;
                    if self.exit_after_run && !self.running {
                        break;
                    }
                }
                Some(_) = self.git_change_rx.recv() => {
                    while self.git_change_rx.try_recv().is_ok() {}
                    self.schedule_git_status_refresh();
                }
                Some(status) = self.git_status_rx.recv() => {
                    self.git_status = status;
                    self.git_refresh_in_flight = false;
                    needs_draw = true;
                    if std::mem::take(&mut self.git_refresh_dirty) {
                        self.schedule_git_status_refresh();
                    }
                }
                _ = tick.tick(), if self.running || self.active_tool_count() > 0 => {
                    self.flush_status_elapsed();
                    needs_draw = true;
                }
                _ = sub_session_tick.tick(), if self.is_sub_session_view => {
                    let sub_session_event_log_lines = self.sub_session_event_log_lines;
                    self.poll_sub_session_history().await;
                    needs_draw |= self.sub_session_event_log_lines != sub_session_event_log_lines;
                }
            }
        }
        Ok(())
    }

    fn schedule_git_status_refresh(&mut self) {
        if self.git_refresh_in_flight {
            self.git_refresh_dirty = true;
            return;
        }
        self.git_refresh_in_flight = true;
        let workspace_dir = self.workspace_dir.clone();
        let tx = self.git_status_tx.clone();
        spawn_tui_task(async move {
            let status = tokio::task::spawn_blocking(move || current_git_status(&workspace_dir))
                .await
                .ok()
                .flatten();
            let _ = tx.send(status);
        });
    }

    async fn handle_terminal_event(&mut self, event: Event) -> anyhow::Result<bool> {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => self.handle_key(key).await,
            Event::Paste(text) => {
                if self.composer.is_empty() && text == "?" {
                    self.show_shortcuts = !self.show_shortcuts;
                    return Ok(false);
                }
                self.handle_paste(text).await;
                Ok(false)
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => {
                    self.scroll = self.scroll.saturating_add(3);
                    Ok(false)
                }
                MouseEventKind::ScrollDown => {
                    self.scroll = self.scroll.saturating_sub(3);
                    Ok(false)
                }
                _ => Ok(false),
            },
            Event::Resize(_, _) => Ok(false),
            _ => Ok(false),
        }
    }

    async fn handle_key(&mut self, key: KeyEvent) -> anyhow::Result<bool> {
        if self.pending_approval.is_some() {
            match key.code {
                KeyCode::Up => {
                    self.move_approval_selection(-1);
                    return Ok(false);
                }
                KeyCode::Down => {
                    self.move_approval_selection(1);
                    return Ok(false);
                }
                KeyCode::Enter => {
                    let decision = self.pending_approval.as_ref()
                        .and_then(|request| approval_option(request, self.approval_selected))
                        .map(|option| option.decision)
                        .unwrap_or(ToolApprovalDecision::Deny);
                    self.decide_pending_approval(decision).await;
                    return Ok(false);
                }
                KeyCode::Char('1') => {
                    self.decide_pending_approval(ToolApprovalDecision::AllowOnce)
                        .await;
                    return Ok(false);
                }
                KeyCode::Char('2') => {
                    self.decide_pending_approval(ToolApprovalDecision::AllowSameCommandSession)
                        .await;
                    return Ok(false);
                }
                KeyCode::Char('3') => {
                    self.decide_pending_approval(ToolApprovalDecision::AllowRiskLevelSession)
                        .await;
                    return Ok(false);
                }
                KeyCode::Char('4') => {
                    self.decide_pending_approval(ToolApprovalDecision::Deny)
                        .await;
                    return Ok(false);
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.decide_pending_approval(ToolApprovalDecision::AllowOnce)
                        .await;
                    return Ok(false);
                }
                KeyCode::Char('s') | KeyCode::Char('S') => {
                    self.decide_pending_approval(ToolApprovalDecision::AllowSameCommandSession)
                        .await;
                    return Ok(false);
                }
                KeyCode::Char('m') | KeyCode::Char('M') => {
                    self.decide_pending_approval(ToolApprovalDecision::AllowRiskLevelSession)
                        .await;
                    return Ok(false);
                }
                KeyCode::Char('p') | KeyCode::Char('P') => {
                    self.decide_pending_approval(ToolApprovalDecision::AllowSameCommandSession)
                        .await;
                    return Ok(false);
                }
                KeyCode::Char('a') | KeyCode::Char('A') | KeyCode::Char('5') => {
                    self.decide_pending_approval(ToolApprovalDecision::AlwaysAllowSameCommand)
                        .await;
                    return Ok(false);
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.decide_pending_approval(ToolApprovalDecision::Deny)
                        .await;
                    return Ok(false);
                }
                _ => {}
            }
        }

        if self.pending_user_question.is_some() {
            match key.code {
                KeyCode::Up => {
                    self.move_user_question_selection(-1);
                    return Ok(false);
                }
                KeyCode::Down => {
                    self.move_user_question_selection(1);
                    return Ok(false);
                }
                KeyCode::Enter => {
                    self.answer_pending_user_question(false).await;
                    return Ok(false);
                }
                KeyCode::Esc => {
                    self.answer_pending_user_question(true).await;
                    return Ok(false);
                }
                KeyCode::Char(ch) if ch.is_ascii_digit() && self.composer.is_empty() => {
                    if let Some(index) = ch.to_digit(10).and_then(|digit| digit.checked_sub(1)) {
                        let index = index as usize;
                        if self
                            .pending_user_question
                            .as_ref()
                            .is_some_and(|request| index < request.options.len())
                        {
                            self.user_question_selected = index;
                            self.answer_pending_user_question(false).await;
                            return Ok(false);
                        }
                    }
                }
                _ => {}
            }
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') if !self.composer.is_empty() => {
                    self.clear_composer_draft();
                    return Ok(false);
                }
                KeyCode::Char('c') | KeyCode::Char('d') => return Ok(self.handle_cancel_or_quit()),
                KeyCode::Char('l') => {
                    self.scroll = 0;
                    return Ok(false);
                }
                KeyCode::Char('u') => {
                    self.scroll = self.scroll.saturating_add(8);
                    return Ok(false);
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Up if key.modifiers.contains(KeyModifiers::ALT) => {
                self.recall_history(-1);
                Ok(false)
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::ALT) => {
                self.recall_history(1);
                Ok(false)
            }
            KeyCode::Esc => {
                match self.active_popup() {
                    Some(PopupKind::Command) => self.composer.clear(),
                    Some(PopupKind::File) => {
                        self.file_query = None;
                        self.file_matches.clear();
                    }
                    None => {}
                }
                self.show_shortcuts = false;
                self.quit_hint_until = None;
                self.popup_selected = 0;
                self.reset_history_navigation();
                Ok(false)
            }
            KeyCode::Char('?') if self.composer.is_empty() => {
                self.show_shortcuts = !self.show_shortcuts;
                Ok(false)
            }
            KeyCode::Char('/')
                if self.composer.is_empty() && key.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                self.show_shortcuts = !self.show_shortcuts;
                Ok(false)
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_add(12);
                Ok(false)
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(12);
                Ok(false)
            }
            KeyCode::Up => {
                if self.history_browsing {
                    self.recall_history(-1);
                } else if self.popup_visible() {
                    self.move_popup_selection(-1);
                } else if self.composer.display_text().contains('\n') {
                    self.move_input_cursor_vertical(-1);
                } else {
                    self.recall_history(-1);
                }
                Ok(false)
            }
            KeyCode::Down => {
                if self.history_browsing {
                    self.recall_history(1);
                } else if self.popup_visible() {
                    self.move_popup_selection(1);
                } else if self.composer.display_text().contains('\n') {
                    self.move_input_cursor_vertical(1);
                } else {
                    self.recall_history(1);
                }
                Ok(false)
            }
            KeyCode::Tab if self.history_browsing && self.popup_visible() => {
                self.history_browsing = false;
                Ok(false)
            }
            KeyCode::Tab if self.popup_visible() => {
                match self.active_popup() {
                    Some(PopupKind::Command) => self.complete_selected_command(),
                    Some(PopupKind::File) => self.complete_selected_file(),
                    None => {}
                }
                Ok(false)
            }
            KeyCode::BackTab => {
                self.cycle_agent().await?;
                Ok(false)
            }
            KeyCode::Enter if self.history_browsing => self.submit().await,
            KeyCode::Enter if self.popup_visible() => {
                match self.active_popup() {
                    Some(PopupKind::Command) if self.selected_command_accepts_arguments() => {
                        self.complete_selected_command();
                    }
                    Some(PopupKind::File) => self.complete_selected_file(),
                    _ => {
                        return self.submit().await;
                    }
                }
                Ok(false)
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.insert_text("\n");
                Ok(false)
            }
            KeyCode::Enter => self.submit().await,
            KeyCode::Backspace => {
                self.backspace();
                Ok(false)
            }
            KeyCode::Delete => {
                self.delete();
                Ok(false)
            }
            KeyCode::Left => {
                self.composer.move_left();
                self.refresh_file_matches();
                Ok(false)
            }
            KeyCode::Right => {
                self.composer.move_right();
                self.refresh_file_matches();
                Ok(false)
            }
            KeyCode::Home => {
                self.composer.move_home();
                self.refresh_file_matches();
                Ok(false)
            }
            KeyCode::End => {
                self.composer.move_end();
                self.refresh_file_matches();
                Ok(false)
            }
            KeyCode::Char(ch) => {
                self.insert_char(ch);
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    async fn submit(&mut self) -> anyhow::Result<bool> {
        if self.composer.is_empty() {
            return Ok(false);
        }
        if self.pending_user_question.is_some() {
            self.answer_pending_user_question(false).await;
            return Ok(false);
        }
        let content = self.composer.to_content();
        let text = self.composer.to_text().trim().to_string();
        let display_text = self.composer.display_text().trim().to_string();
        self.composer.clear();
        self.reset_history_navigation();
        self.scroll = 0;
        self.popup_selected = 0;
        self.show_shortcuts = false;
        self.quit_hint_until = None;
        self.record_input_history(display_text.clone()).await;
        if is_tui_exit_command(&text) {
            self.cells.push(HistoryCell::user(display_text));
            if self.running {
                self.exit_after_run = true;
                self.request_cancel_current_run();
                self.cells.push(HistoryCell::system(
                    "收到退出请求，正在取消当前 run 并保存已产生的对话...",
                ));
                return Ok(false);
            }
            return Ok(true);
        }
        if is_tui_fork_command(&text) {
            self.start_fork_command();
            return Ok(false);
        }
        if is_tui_new_command(&text) {
            self.start_new_command();
            return Ok(false);
        }
        if text == "/compact" {
            self.start_compact_command(display_text);
            return Ok(false);
        }
        if self.running && text.trim_start().starts_with('/') {
            match self
                .channel
                .preprocess_command(&self.session_id, text.trim())
                .await
            {
                Ok(CommandPreprocessResult::Reply(reply)) => {
                    self.cells.push(HistoryCell::user(display_text));
                    self.cells.push(HistoryCell::system(reply));
                    self.refresh_effective_model_status().await;
                }
                Ok(CommandPreprocessResult::Continue) => {
                    self.queued_inputs.push_back(SubmittedInput {
                        display_text,
                        content,
                    })
                }
                Err(error) => {
                    self.cells.push(HistoryCell::user(display_text));
                    self.cells
                        .push(HistoryCell::system(format!("command failed: {error:#}")));
                }
            }
            return Ok(false);
        }
        // The foreground turn has already yielded when the runtime is only
        // waiting for asynchronous tool tasks. The runtime intentionally
        // keeps its steer queue registered so task completions can resume the
        // workflow, but new user input belongs to the next turn rather than
        // that internal continuation.
        if should_queue_for_next_turn(self.running, self.awaiting_background_tasks) {
            let request = RunRequest::new(self.session_id.clone(), content.clone());
            match self.channel.next_turn(request).await? {
                SteerSubmitResult::Queued(event) => {
                    self.has_activity = true;
                    self.pending_steers.push_back(PendingSteer {
                        steer_id: event.steer_id,
                        display_text,
                        content,
                        next_turn: true,
                    });
                }
                SteerSubmitResult::NotRunning => {
                    self.queued_inputs.push_back(SubmittedInput {
                        display_text,
                        content,
                    });
                }
            }
            return Ok(false);
        }
        if self.running {
            let request = RunRequest::new(self.session_id.clone(), content.clone());
            match self.channel.steer(request).await? {
                SteerSubmitResult::Queued(event) => {
                    self.has_activity = true;
                    self.pending_steers.push_back(PendingSteer {
                        steer_id: event.steer_id,
                        display_text,
                        content,
                        next_turn: false,
                    });
                }
                SteerSubmitResult::NotRunning => {
                    self.queued_inputs.push_back(SubmittedInput {
                        display_text,
                        content,
                    });
                }
            }
            return Ok(false);
        }
        self.has_activity = true;
        self.start_turn(SubmittedInput {
            display_text,
            content,
        });
        Ok(false)
    }

    fn start_compact_command(&mut self, display_text: String) {
        self.cells.push(HistoryCell::user(display_text));
        if self.compressing_memory {
            self.cells.push(HistoryCell::system(
                "memory compression is already running".to_string(),
            ));
            return;
        }

        self.compressing_memory = true;
        let id = uuid::Uuid::new_v4().to_string();
        let started = ContextCompactionEvent {
            id: id.clone(),
            thread_id: self.session_id.clone(),
            status: ContextCompactionStatus::Started,
            source: ContextCompactionSource::Manual,
            compacted_messages: 0,
            remaining_messages: 0,
            before_tokens: None,
            after_tokens: None,
            error: None,
        };
        upsert_context_compaction_cell(&mut self.cells, context_compaction_cell(started));

        let channel = self.channel.clone();
        let session_id = self.session_id.clone();
        let tx = self.bot_tx.clone();
        spawn_tui_task(async move {
            let result = async { channel.compact(&session_id).await }.await;
            let (status, compacted_messages, error) = match result {
                Ok(count) => (ContextCompactionStatus::Completed, count, None),
                Err(err) => (ContextCompactionStatus::Failed, 0, Some(format!("{err:#}"))),
            };
            let _ = tx.send(BotEvent::ContextCompaction(ContextCompactionEvent {
                id,
                thread_id: session_id,
                status,
                source: ContextCompactionSource::Manual,
                compacted_messages,
                remaining_messages: 0,
                before_tokens: None,
                after_tokens: None,
                error,
            }));
        });
    }

    fn start_fork_command(&mut self) {
        self.cells.push(HistoryCell::user("/fork".to_string()));
        if self.running {
            self.cells.push(HistoryCell::system(
                "当前 session 正在运行，结束或取消后再 fork。",
            ));
            return;
        }
        self.cells
            .push(HistoryCell::system("fork: 准备复制当前 session..."));
        let channel = self.channel.clone();
        let session_id = self.session_id.clone();
        let cli = self.cli.clone();
        let tx = self.bot_tx.clone();
        spawn_tui_task(async move {
            run_tui_fork_command(channel, session_id, cli, tx).await;
        });
    }

    fn start_new_command(&mut self) {
        self.cells.push(HistoryCell::user("/new".to_string()));
        if self.running {
            self.cells.push(HistoryCell::system(
                "当前 session 正在运行，结束或取消后再创建新 session。",
            ));
            return;
        }
        self.cells
            .push(HistoryCell::system("new: 正在创建空 session..."));
        let channel = self.channel.clone();
        let cli = self.cli.clone();
        let tx = self.bot_tx.clone();
        spawn_tui_task(async move {
            run_tui_new_command(channel, cli, tx).await;
        });
    }

    async fn cycle_agent(&mut self) -> anyhow::Result<()> {
        if self.running {
            self.cells.push(HistoryCell::system(
                "当前 session 正在运行，结束或取消后再切换 agent。",
            ));
            return Ok(());
        }
        let mut agents = self.channel.catalog().await?.agents;
        agents.sort_by(|a, b| a.id.cmp(&b.id));
        if agents.is_empty() {
            self.cells.push(HistoryCell::system("没有可切换的 agent。"));
            return Ok(());
        }
        let session = self
            .channel
            .session(&self.session_id)
            .await?
            .context("current session disappeared")?;
        let current = session
            .metadata
            .get(SESSION_AGENT_ID_METADATA_KEY)
            .and_then(serde_json::Value::as_str);
        let effective = current.unwrap_or(&session.root_agent_id).to_string();
        let current_index = agents
            .iter()
            .position(|agent| agent.id == effective)
            .unwrap_or(0);
        let next = agents[(current_index + 1) % agents.len()].id.clone();
        let mut patch = SessionPatch::default();
        patch.metadata.insert(
            SESSION_AGENT_ID_METADATA_KEY.into(),
            serde_json::Value::String(next.clone()),
        );
        self.channel.patch_session(&self.session_id, patch).await?;
        self.refresh_effective_model_status().await;
        self.cells.push(HistoryCell::system(format!(
            "已切换当前 session agent 为 `{next}`。"
        )));
        Ok(())
    }

    async fn replace_current_session(&mut self, session_id: String, message: String) {
        let old_session_id = self.session_id.clone();
        let old_had_activity = self.has_activity;
        self.session_id = session_id;
        self.refresh_effective_model_status().await;
        self.is_sub_session_view = self
            .channel
            .session(&self.session_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|session| session.metadata.contains_key("sub_session_thread_id"));
        self.has_activity = false;
        self.cells.clear();
        self.history_line_cache.clear();
        self.composer.clear();
        self.scroll = 0;
        self.popup_selected = 0;
        self.file_query = None;
        self.file_matches.clear();
        self.show_shortcuts = false;
        self.quit_hint_until = None;
        self.queued_inputs.clear();
        self.pending_steers.clear();
        self.input_history.clear();
        self.history_index = None;
        self.history_draft = None;
        self.status = StatusLine::default();
        self.active_tool_args.clear();
        self.active_tool_names.clear();
        self.active_tool_started_at.clear();
        self.active_tool_execution_started_at.clear();
        self.sub_tool_args.clear();
        self.sub_tool_names.clear();
        self.sub_sessions.clear();
        self.supervisors.clear();
        self.pending_approval = None;
        self.approval_selected = 0;
        self.approval_state = "waiting";
        self.active_supervisor_id = None;
        self.last_todo_body = None;
        self.latest_active_todo_label = None;
        self.loaded_thread_history_len = 0;
        self.sub_session_event_log_lines = 0;
        self.load_input_history().await;
        self.cells.push(HistoryCell::system(message));
        self.cells.push(HistoryCell::system(format!(
            "session id: {}",
            self.session_id
        )));
        self.load_thread_history().await;
        self.restore_context_usage().await;
        if should_cleanup_old_session_on_switch(old_had_activity) {
            let _ = self.channel.delete_session(&old_session_id).await;
        }
    }

    async fn refresh_effective_model_status(&mut self) {
        let session = self.channel.session(&self.session_id).await.ok().flatten();
        let (agent_id, model_profile_id, context_tokens) =
            effective_tui_model_status(&self.catalog, session.as_ref());
        self.effective_agent_id = agent_id;
        self.effective_model_profile_id = model_profile_id;
        self.effective_model_context_tokens = context_tokens;
    }

    async fn restore_context_usage(&mut self) {
        match self.channel.context_estimate(&self.session_id).await {
            Ok(tokens) => {
                self.status.max_prompt_tokens = tokens;
                self.status.context_estimated = true;
            }
            Err(error) => {
                tracing::warn!(session_id = %self.session_id, error = %error, "failed to estimate current context");
                self.status.max_prompt_tokens = 0;
                self.status.context_estimated = false;
            }
        }
    }

    fn start_turn(&mut self, input: SubmittedInput) {
        self.cells
            .push(HistoryCell::user(input.display_text.clone()));
        while self.cells.len() > MAX_HISTORY_CELLS {
            self.cells.remove(0);
        }

        self.running = true;
        self.awaiting_background_tasks = false;
        self.background_task_count = 0;
        self.run_started_at = Some(Instant::now());
        self.interrupt_requested = false;
        self.exit_after_run = false;
        self.status.state = "running".to_string();
        set_terminal_title(&self.workspace_dir, "running");
        self.status.last_error = None;
        self.last_stats_snapshot = TokenStatsSnapshot::default();
        self.pending_token_delta = TokenDelta::default();
        self.last_token_cell_index = None;
        self.active_supervisor_id = Some(format!("supervisor-{}", uuid::Uuid::new_v4()));

        let channel = self.channel.clone();
        let session_id = self.session_id.clone();
        let sender_user_id = self.cli.user_id.clone();
        let sender_username = self.cli.username.clone();
        let async_agent = self.cli.async_agent;
        let tx = self.bot_tx.clone();
        let handoff_cancel = HandoffCancellation::default();
        self.handoff_cancel = Some(handoff_cancel.clone());
        tokio::spawn(async move {
            run_bot_turn(
                channel,
                session_id,
                input.content,
                sender_user_id,
                sender_username,
                async_agent,
                handoff_cancel,
                tx,
            )
            .await;
        });
    }

    async fn handle_bot_event(&mut self, event: BotEvent) {
        match event {
            BotEvent::RunStarted(control) => self.run_control = Some(control),
            BotEvent::BackgroundTasksWaiting { count } => {
                self.awaiting_background_tasks = count > 0;
                self.background_task_count = count;
                set_terminal_title(
                    &self.workspace_dir,
                    &format!(
                        "{count} background task{}",
                        if count == 1 { "" } else { "s" }
                    ),
                );
            }
            BotEvent::SupervisorStarted => self.begin_supervisor_execution(),
            BotEvent::Prefix(text) => {
                self.awaiting_background_tasks = false;
                self.cells.push(HistoryCell::assistant(text));
                self.mark_token_cell(self.cells.len().saturating_sub(1));
            }
            BotEvent::Text(delta) => {
                self.awaiting_background_tasks = false;
                self.push_assistant_delta(&delta);
            }
            BotEvent::ResponseCompleted { message_id, text } => {
                let _ = message_id;
                if let Some(cell) = self
                    .cells
                    .iter_mut()
                    .rev()
                    .find(|cell| matches!(cell.kind, CellKind::Assistant))
                {
                    cell.body = text;
                }
            }
            BotEvent::HandoffStarted { agent, queued } => {
                self.handoff_active = true;
                self.cells.push(HistoryCell::system(format!(
                    "A2A → {agent}{}",
                    if queued == 0 {
                        String::new()
                    } else {
                        format!(" · {queued} queued")
                    }
                )));
                self.status.state = format!("handoff:{agent}");
                set_terminal_title(&self.workspace_dir, &format!("handoff {agent}"));
            }
            BotEvent::HandoffReply { agent, text } => {
                self.cells
                    .push(HistoryCell::assistant(format!("**{agent}**\n\n{text}")));
            }
            BotEvent::HandoffFailed { agent, error } => {
                self.cells.push(HistoryCell::error(format!(
                    "A2A handoff to {agent} failed: {error}"
                )));
            }
            BotEvent::Thinking(delta) => {
                self.awaiting_background_tasks = false;
                self.push_thinking_delta(&delta);
            }
            BotEvent::ToolStart { id, name } => {
                self.awaiting_background_tasks = false;
                self.active_tool_args.insert(id.clone(), String::new());
                self.active_tool_names.insert(id.clone(), name.clone());
                self.active_tool_started_at
                    .entry(id.clone())
                    .or_insert_with(Instant::now);
                let meta = self
                    .active_tool_started_at
                    .get(&id)
                    .map(|started| running_tool_meta(*started, None))
                    .unwrap_or_else(|| format_elapsed(0));
                let pretty = PrettyToolCall::started(&id, &name, &empty_tool_args());
                if name == "apply_patch" {
                    self.cells.push(HistoryCell::patch_diff(
                        id.clone(),
                        "waiting for patch...".to_string(),
                        meta,
                        ToolVisualStatus::Running,
                    ));
                } else {
                    let body = tool_body(&pretty);
                    self.cells.push(HistoryCell::tool(
                        id.clone(),
                        pretty.title,
                        body,
                        meta,
                        ToolVisualStatus::Running,
                    ));
                }
                if let Some(index) = self
                    .cells
                    .iter()
                    .rposition(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id))
                {
                    self.mark_token_cell(index);
                }
            }
            BotEvent::ToolArgs { id, delta } => {
                let args = self.active_tool_args.entry(id.clone()).or_default();
                args.push_str(&delta);
                let is_patch = self
                    .active_tool_names
                    .get(&id)
                    .is_some_and(|name| name == "apply_patch");
                if let Some(cell) = self
                    .cells
                    .iter_mut()
                    .rev()
                    .find(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id))
                {
                    if is_patch {
                        if let Some(patch) = extract_patch_arg(args) {
                            cell.body = patch;
                        }
                    } else if let (Some(name), Some(args_value)) =
                        (self.active_tool_names.get(&id), parse_tool_args(args))
                    {
                        let pretty = PrettyToolCall::started(&id, name, &args_value);
                        let body = tool_body(&pretty);
                        cell.title = pretty.title;
                        cell.body = body;
                    } else if cell.body.trim().is_empty() {
                        cell.body = "reading tool arguments...".to_string();
                    }
                }
            }
            BotEvent::ToolCall { id, name, args } => {
                self.active_tool_args.insert(id.clone(), args.clone());
                self.active_tool_names.insert(id.clone(), name.clone());
                self.active_tool_started_at
                    .entry(id.clone())
                    .or_insert_with(Instant::now);
                self.active_tool_execution_started_at
                    .entry(id.clone())
                    .or_insert_with(Instant::now);
                let meta = self
                    .active_tool_started_at
                    .get(&id)
                    .map(|started| {
                        running_tool_meta(
                            *started,
                            self.active_tool_execution_started_at.get(&id).copied(),
                        )
                    })
                    .unwrap_or_else(|| format_elapsed(0));
                let args_value = parse_tool_args(&args).unwrap_or(serde_json::Value::Null);
                let pretty = PrettyToolCall::started(&id, &name, &args_value);
                let existing = self
                    .cells
                    .iter_mut()
                    .rev()
                    .find(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id));
                if name == "apply_patch" {
                    let body =
                        extract_patch_arg(&args).unwrap_or_else(|| "reading patch...".to_string());
                    if let Some(cell) = existing {
                        cell.body = body;
                        cell.meta = preserve_token_meta(meta, &cell.meta);
                    } else {
                        self.cells.push(HistoryCell::patch_diff(
                            id.clone(),
                            body,
                            meta,
                            ToolVisualStatus::Running,
                        ));
                    }
                } else if let Some(cell) = existing {
                    let body = tool_body(&pretty);
                    cell.title = pretty.title;
                    cell.body = body;
                    cell.meta = preserve_token_meta(meta, &cell.meta);
                } else {
                    let body = tool_body(&pretty);
                    self.cells.push(HistoryCell::tool(
                        id.clone(),
                        pretty.title,
                        body,
                        meta,
                        ToolVisualStatus::Running,
                    ));
                }
                if let Some(index) = self
                    .cells
                    .iter()
                    .rposition(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id))
                {
                    self.mark_token_cell(index);
                }
            }
            BotEvent::ToolDone {
                id,
                name,
                args,
                result,
                success,
                elapsed_ms,
            } => {
                let args = if args.trim().is_empty() {
                    self.active_tool_args.remove(&id).unwrap_or_default()
                } else {
                    self.active_tool_args.remove(&id);
                    args
                };
                self.active_tool_names.remove(&id);
                let started_at = self.active_tool_started_at.remove(&id);
                let execution_started_at = self.active_tool_execution_started_at.remove(&id);
                let args_value = parse_tool_args(&args).unwrap_or(serde_json::Value::Null);
                let pretty = PrettyToolCall::completed(
                    &id,
                    &name,
                    &args_value,
                    &result,
                    success,
                    elapsed_ms,
                );
                if name == "apply_patch" {
                    let patch = extract_patch_arg(&args)
                        .unwrap_or_else(|| "patch arguments unavailable".to_string());
                    let meta = patch_tool_meta_with_elapsed(
                        tool_elapsed_meta(started_at, execution_started_at, elapsed_ms),
                        &pretty,
                    );
                    if let Some(cell) = self
                        .cells
                        .iter_mut()
                        .rev()
                        .find(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id))
                    {
                        let meta = preserve_token_meta(meta, &cell.meta);
                        *cell = HistoryCell::patch_diff(
                            id.clone(),
                            patch,
                            meta,
                            ToolVisualStatus::from_success(success),
                        );
                    } else {
                        self.cells.push(HistoryCell::patch_diff(
                            id.clone(),
                            patch,
                            meta,
                            ToolVisualStatus::from_success(success),
                        ));
                    }
                    if let Some(index) = self
                        .cells
                        .iter()
                        .rposition(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id))
                    {
                        self.mark_token_cell(index);
                    }
                    return;
                }
                let status = ToolVisualStatus::from_pretty(&pretty.status);
                let meta = tool_elapsed_meta(started_at, execution_started_at, elapsed_ms);
                if let Some(cell) = self
                    .cells
                    .iter_mut()
                    .rev()
                    .find(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id))
                {
                    let body = tool_body(&pretty);
                    let meta = preserve_token_meta(meta, &cell.meta);
                    cell.title = pretty.title;
                    cell.body = body;
                    cell.meta = meta;
                    cell.status = status;
                } else {
                    let body = tool_body(&pretty);
                    self.cells.push(HistoryCell::tool(
                        id.clone(),
                        pretty.title,
                        body,
                        meta,
                        status,
                    ));
                }
                if let Some(index) = self
                    .cells
                    .iter()
                    .rposition(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id))
                {
                    self.mark_token_cell(index);
                }
            }
            BotEvent::ToolDelta { id, name, delta } => {
                self.active_tool_names.insert(id.clone(), name.clone());
                self.active_tool_started_at
                    .entry(id.clone())
                    .or_insert_with(Instant::now);
                let meta = self
                    .active_tool_started_at
                    .get(&id)
                    .map(|started| {
                        running_tool_meta(
                            *started,
                            self.active_tool_execution_started_at.get(&id).copied(),
                        )
                    })
                    .unwrap_or_else(|| format_elapsed(0));
                if let Some(cell) = self
                    .cells
                    .iter_mut()
                    .rev()
                    .find(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id))
                {
                    cell.title = format!("调用 {name}");
                    cell.body = truncate_chars(&delta, MAX_TOOL_BODY_CHARS);
                    cell.meta = preserve_token_meta(meta, &cell.meta);
                    cell.status = ToolVisualStatus::Running;
                } else {
                    self.cells.push(HistoryCell::tool(
                        id.clone(),
                        format!("调用 {name}"),
                        truncate_chars(&delta, MAX_TOOL_BODY_CHARS),
                        meta,
                        ToolVisualStatus::Running,
                    ));
                }
                if let Some(index) = self
                    .cells
                    .iter()
                    .rposition(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id))
                {
                    self.mark_token_cell(index);
                }
            }
            BotEvent::SupervisorProgress(progress) => self.upsert_supervisor_progress(progress),
            BotEvent::SupervisorReport(report) => self.upsert_supervisor_report(report),
            BotEvent::SubSession(event) => self.upsert_sub_session(event).await,
            BotEvent::ContextCompaction(event) => {
                self.compressing_memory = matches!(event.status, ContextCompactionStatus::Started);
                if event.thread_id == self.session_id {
                    if let Some(tokens) = match event.status {
                        ContextCompactionStatus::Started | ContextCompactionStatus::Failed => {
                            event.before_tokens
                        }
                        ContextCompactionStatus::Completed => event.after_tokens,
                    } {
                        self.status.max_prompt_tokens = tokens;
                        self.status.context_estimated = true;
                    }
                }
                if matches!(event.status, ContextCompactionStatus::Completed)
                    && event.thread_id == self.session_id
                    && matches!(event.source, ContextCompactionSource::Manual)
                {
                    self.restore_context_usage().await;
                }
                upsert_context_compaction_cell(&mut self.cells, context_compaction_cell(event));
            }
            BotEvent::TodoState {
                body,
                latest_active,
                has_items,
            } => {
                if !has_items {
                    self.cells
                        .retain(|cell| !matches!(cell.kind, CellKind::TodoState));
                    self.last_todo_body = None;
                    self.latest_active_todo_label = None;
                    return;
                }
                if self.last_todo_body.as_deref() == Some(body.as_str()) {
                    self.latest_active_todo_label = latest_active;
                    return;
                }
                self.latest_active_todo_label = latest_active;
                self.last_todo_body = Some(body.clone());
                if let Some(cell) = self
                    .cells
                    .iter_mut()
                    .rev()
                    .find(|cell| matches!(cell.kind, CellKind::TodoState))
                {
                    *cell = HistoryCell::todo_state(body);
                } else {
                    self.cells.push(HistoryCell::todo_state(body));
                }
            }
            BotEvent::ApprovalRequested(request) => {
                self.pending_approval = Some(request.clone());
                self.approval_selected = 0;
                self.approval_state = "waiting";
                self.upsert_approval_cell(approval_cell(
                    &request,
                    self.approval_state,
                    0,
                    None,
                    None,
                ));
            }
            BotEvent::ApprovalUpdated(request) => {
                self.pending_approval = Some(request.clone());
                self.approval_selected = self.approval_selected.min(approval_options_len(&request) - 1);
                self.approval_state = "reviewed";
                self.upsert_approval_cell(approval_cell(
                    &request,
                    self.approval_state,
                    self.approval_selected,
                    None,
                    None,
                ));
            }
            BotEvent::ApprovalResolved { request, decision } => {
                if self
                    .pending_approval
                    .as_ref()
                    .is_some_and(|pending| pending.id == request.id)
                {
                    self.pending_approval = None;
                }
                self.approval_state = "resolved";
                if decision == ToolApprovalDecision::Deny {
                    self.cancel_active_tool_cells("tool approval denied by user");
                }
                self.upsert_approval_cell(approval_cell(
                    &request,
                    "resolved",
                    self.approval_selected,
                    Some(format!("decision: {decision:?}")),
                    Some(decision),
                ));
            }
            BotEvent::UserQuestionRequested(request) => {
                self.pending_user_question = Some(request.clone());
                self.user_question_selected = 0;
                self.user_question_state = "waiting";
                self.upsert_user_question_cell(user_question_cell(
                    &request,
                    self.user_question_state,
                    self.user_question_selected,
                    None,
                    None,
                ));
            }
            BotEvent::UserQuestionUpdated(request) => {
                self.pending_user_question = Some(request.clone());
                self.user_question_selected = self
                    .user_question_selected
                    .min(request.options.len().saturating_sub(1));
                self.user_question_state = "waiting";
                self.upsert_user_question_cell(user_question_cell(
                    &request,
                    self.user_question_state,
                    self.user_question_selected,
                    None,
                    None,
                ));
            }
            BotEvent::UserQuestionResolved { request, response } => {
                if self
                    .pending_user_question
                    .as_ref()
                    .is_some_and(|pending| pending.id == request.id)
                {
                    self.pending_user_question = None;
                }
                self.user_question_state = "resolved";
                self.upsert_user_question_cell(user_question_cell(
                    &request,
                    "resolved",
                    self.user_question_selected,
                    response.answer_text.clone(),
                    Some(response.status),
                ));
            }
            BotEvent::SteerInjected { steer_ids, .. } => {
                self.discard_unexecuted_tool_proposals();
                for steer_id in steer_ids {
                    if let Some(index) = self
                        .pending_steers
                        .iter()
                        .position(|steer| steer.steer_id == steer_id)
                    {
                        if let Some(steer) = self.pending_steers.remove(index) {
                            self.cells.push(HistoryCell::user(steer.display_text));
                        }
                    }
                }
            }
            BotEvent::ToolTaskCompleted(task) => {
                self.has_activity = true;
                self.background_task_count = self.background_task_count.saturating_sub(1);
                self.awaiting_background_tasks = self.background_task_count > 0;
                let pretty = pretty_background_tool_task(&task);
                let status = ToolVisualStatus::from_pretty(&pretty.status);
                let body = tool_body(&pretty);
                let meta = format!(
                    "background · {}",
                    format_elapsed(task.elapsed_ms.unwrap_or(0))
                );
                if let Some(cell) = self
                    .cells
                    .iter_mut()
                    .rev()
                    .find(|cell| cell.tool_id().is_some_and(|id| id == task.tool_call_id))
                {
                    cell.title = pretty.title.clone();
                    cell.body = body;
                    cell.meta = preserve_token_meta(meta, &cell.meta);
                    cell.status = status;
                } else {
                    self.cells.push(HistoryCell::tool(
                        task.tool_call_id,
                        pretty.title,
                        body,
                        meta,
                        status,
                    ));
                }
            }
            BotEvent::Stats {
                prompt_tokens,
                completion_tokens,
                max_prompt_tokens,
                elapsed_ms,
            } => {
                self.status.prompt_tokens = prompt_tokens;
                self.status.completion_tokens = completion_tokens;
                self.status.max_prompt_tokens = max_prompt_tokens;
                self.status.context_estimated = false;
                self.status.model_elapsed_ms = elapsed_ms;
                self.update_cell_tokens_from_stats(prompt_tokens, completion_tokens);
            }
            BotEvent::ForkProgress(message) => {
                self.cells.push(HistoryCell::system(message));
            }
            BotEvent::SwitchToSession {
                session_id,
                message,
            } => {
                self.replace_current_session(session_id, message).await;
            }
            BotEvent::SessionCleared => {
                self.cells.retain(|cell| {
                    !matches!(cell.kind, CellKind::TodoState | CellKind::Supervisor { .. })
                });
                self.supervisors.clear();
                self.last_todo_body = None;
                self.latest_active_todo_label = None;
            }
            BotEvent::Error(message) => {
                self.has_activity = true;
                self.status.last_error = Some(message.clone());
                self.cells.push(HistoryCell::error(message));
                // Preserve user input submitted while the run was still active
                // so it is not silently dropped on error.
                promote_pending_steers_to_queued_inputs(
                    &mut self.pending_steers,
                    &mut self.queued_inputs,
                );
                self.running = false;
                self.awaiting_background_tasks = false;
                self.background_task_count = 0;
                self.interrupt_requested = false;
                self.run_control = None;
                self.handoff_cancel = None;
                self.handoff_active = false;
                self.sub_tool_args.clear();
                self.sub_tool_names.clear();
                self.sub_sessions.clear();
                self.pending_approval = None;
                self.pending_user_question = None;
                self.status.state = "error".to_string();
                set_terminal_title(&self.workspace_dir, "error");
                self.refresh_effective_model_status().await;
            }
            BotEvent::Cancelled => {
                self.has_activity = true;
                promote_pending_steers_to_queued_inputs(
                    &mut self.pending_steers,
                    &mut self.queued_inputs,
                );
                self.running = false;
                self.awaiting_background_tasks = false;
                self.background_task_count = 0;
                self.interrupt_requested = false;
                self.run_control = None;
                self.handoff_cancel = None;
                self.handoff_active = false;
                self.sub_tool_args.clear();
                self.sub_tool_names.clear();
                self.sub_sessions.clear();
                self.pending_approval = None;
                self.pending_user_question = None;
                self.status.state = "idle".to_string();
                set_terminal_title(&self.workspace_dir, "idle");
                self.refresh_command_catalog();
                self.refresh_effective_model_status().await;
            }
            BotEvent::Done => {
                self.has_activity = true;
                self.running = false;
                self.awaiting_background_tasks = false;
                self.background_task_count = 0;
                self.interrupt_requested = false;
                self.run_control = None;
                self.handoff_cancel = None;
                self.handoff_active = false;
                self.sub_tool_args.clear();
                self.sub_tool_names.clear();
                self.sub_sessions.clear();
                self.supervisors.clear();
                self.pending_approval = None;
                self.pending_user_question = None;
                self.active_supervisor_id = None;
                self.status.state = "idle".to_string();
                set_terminal_title(&self.workspace_dir, "idle");
                self.refresh_command_catalog();
                self.refresh_effective_model_status().await;
                self.restore_context_usage().await;
                if self.exit_after_run {
                    self.queued_inputs.clear();
                    self.pending_steers.clear();
                } else {
                    // Some cancellation paths terminate directly with Done
                    // instead of emitting a distinct Cancelled event first.
                    // Preserve any steer that the old run did not consume and
                    // immediately hand it to a fresh turn.
                    promote_pending_steers_to_queued_inputs(
                        &mut self.pending_steers,
                        &mut self.queued_inputs,
                    );
                    if let Some(next) = self.queued_inputs.pop_front() {
                        self.start_turn(next);
                    }
                }
            }
        }
    }

    fn insert_char(&mut self, ch: char) {
        self.composer.insert_char(ch);
        self.popup_selected = 0;
        self.reset_history_navigation();
        self.quit_hint_until = None;
        self.refresh_file_matches();
    }

    fn insert_text(&mut self, text: &str) {
        self.composer.insert_text(text);
        self.popup_selected = 0;
        self.reset_history_navigation();
        self.quit_hint_until = None;
        self.refresh_file_matches();
    }

    async fn handle_paste(&mut self, text: String) {
        match image_parts_from_paste(&text).await {
            Ok(parts) if !parts.is_empty() => {
                for part in parts {
                    self.composer
                        .insert_image(part.media_type, part.data, part.source.as_deref());
                }
                self.after_composer_insert();
            }
            Ok(_) => self.insert_paste(text),
            Err(error) => {
                self.cells
                    .push(HistoryCell::error(format!("paste image failed: {error:#}")));
                self.insert_paste(text);
            }
        }
    }

    fn insert_paste(&mut self, text: String) {
        self.composer.insert_paste(text);
        self.after_composer_insert();
    }

    fn after_composer_insert(&mut self) {
        self.popup_selected = 0;
        self.reset_history_navigation();
        self.quit_hint_until = None;
        self.refresh_file_matches();
    }

    fn backspace(&mut self) {
        self.composer.backspace();
        self.popup_selected = 0;
        self.reset_history_navigation();
        self.refresh_file_matches();
    }

    fn delete(&mut self) {
        self.composer.delete();
        self.popup_selected = 0;
        self.reset_history_navigation();
        self.refresh_file_matches();
    }

    fn move_input_cursor_vertical(&mut self, direction: isize) {
        self.composer.move_vertical(direction);
        self.popup_selected = 0;
        self.reset_history_navigation();
        self.refresh_file_matches();
    }

    fn popup_visible(&self) -> bool {
        matches!(
            self.active_popup(),
            Some(PopupKind::Command | PopupKind::File)
        )
    }

    fn active_popup(&self) -> Option<PopupKind> {
        if self.composer.active_file_mention_token().is_some() && !self.file_matches.is_empty() {
            return Some(PopupKind::File);
        }
        let Some(input) = self.composer.command_text() else {
            return None;
        };
        let first_line = input.lines().next().unwrap_or("");
        if first_line.trim_start().starts_with('/') && !first_line.contains('\n') {
            Some(PopupKind::Command)
        } else {
            None
        }
    }

    fn filtered_commands(&self) -> Vec<&CommandEntry> {
        let Some(input) = self.composer.command_text() else {
            return Vec::new();
        };
        if let Some(scope) = command_hierarchy_scope(input) {
            return self
                .command_catalog
                .iter()
                .filter(|command| command_is_direct_child(command, &scope))
                .collect();
        }
        let terms = command_filter_terms(input);
        if terms.is_empty() && input.trim_start() == "/" {
            return self
                .command_catalog
                .iter()
                .filter(|command| command_is_direct_child(command, &[]))
                .collect();
        }
        self.command_catalog
            .iter()
            .filter(|command| command_matches_filter(command, &terms))
            .collect()
    }

    fn refresh_file_matches(&mut self) {
        let Some(token) = self.composer.active_file_mention_token() else {
            self.file_query = None;
            self.file_matches.clear();
            return;
        };
        if self.file_query.as_deref() == Some(token.query.as_str()) {
            return;
        }
        self.file_query = Some(token.query.clone());
        self.file_matches = search_workspace_files(
            &self.workspace_dir,
            &self.workspace_root_label,
            &token.query,
            default_file_search_limit(Some(8)),
        )
        .unwrap_or_default();
        self.popup_selected = self
            .popup_selected
            .min(self.file_matches.len().saturating_sub(1));
    }

    fn complete_selected_command(&mut self) {
        let commands = self.filtered_commands();
        let Some(command) = commands.get(self.popup_selected).copied() else {
            return;
        };
        self.composer.set_text(command.value.clone());
        self.reset_history_navigation();
    }

    fn selected_command_accepts_arguments(&self) -> bool {
        let commands = self.filtered_commands();
        commands
            .get(self.popup_selected)
            .is_some_and(|command| command.accepts_arguments)
    }

    fn complete_selected_file(&mut self) {
        let Some(token) = self.composer.active_file_mention_token() else {
            return;
        };
        let Some(file) = self.file_matches.get(self.popup_selected) else {
            return;
        };
        let replacement = format!("@{} ", file.mention_path);
        self.composer
            .replace_text_range(token.start, token.end, &replacement);
        self.file_query = None;
        self.file_matches.clear();
        self.popup_selected = 0;
        self.reset_history_navigation();
    }

    fn move_popup_selection(&mut self, direction: isize) {
        let len = match self.active_popup() {
            Some(PopupKind::Command) => self.filtered_commands().len(),
            Some(PopupKind::File) => self.file_matches.len(),
            None => 0,
        };
        if len == 0 {
            self.popup_selected = 0;
        } else if direction < 0 {
            self.popup_selected = self.popup_selected.saturating_sub(1);
        } else {
            self.popup_selected = (self.popup_selected + 1).min(len - 1);
        }
    }

    fn handle_cancel_or_quit(&mut self) -> bool {
        if self.popup_visible() {
            self.composer.clear();
            self.popup_selected = 0;
            self.reset_history_navigation();
            return false;
        }
        if self.show_shortcuts {
            self.show_shortcuts = false;
            return false;
        }
        if self.running {
            self.request_cancel_current_run();
            return false;
        }
        if self.quit_hint_active() {
            return true;
        }
        self.quit_hint_until = Some(Instant::now() + QUIT_HINT_TIMEOUT);
        false
    }

    fn clear_composer_draft(&mut self) {
        self.composer.clear();
        self.file_query = None;
        self.file_matches.clear();
        self.popup_selected = 0;
        self.quit_hint_until = None;
        self.reset_history_navigation();
    }

    fn cancel_active_tool_cells(&mut self, reason: &str) {
        let ids = self
            .active_tool_started_at
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        mark_tool_cells_cancelled(&mut self.cells, &ids, reason);
        self.active_tool_args.clear();
        self.active_tool_names.clear();
        self.active_tool_started_at.clear();
        self.active_tool_execution_started_at.clear();
    }

    fn discard_unexecuted_tool_proposals(&mut self) {
        let discarded = self
            .active_tool_started_at
            .keys()
            .filter(|id| !self.active_tool_execution_started_at.contains_key(*id))
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        retain_executing_tool_proposals(
            &mut self.active_tool_args,
            &mut self.active_tool_names,
            &self.active_tool_execution_started_at,
        );
        self.active_tool_started_at
            .retain(|id, _| !discarded.contains(id));
        self.cells.retain(|cell| {
            !cell
                .tool_id()
                .is_some_and(|tool_id| discarded.contains(tool_id))
        });
    }

    fn request_cancel_current_run(&mut self) {
        if let Some(cancel) = self.handoff_cancel.as_ref() {
            cancel.cancel();
        }
        if self.handoff_active {
            let _ = push_interrupt_requested_once(&mut self.interrupt_requested, &mut self.cells);
            if let Some(control) = self.run_control.take() {
                tokio::spawn(async move {
                    let _ = control.terminate().await;
                });
            }
            return;
        }
        if !push_interrupt_requested_once(&mut self.interrupt_requested, &mut self.cells) {
            if let Some(control) = self.run_control.take() {
                tokio::spawn(async move {
                    let _ = control.terminate().await;
                });
            }
            promote_pending_steers_to_queued_inputs(
                &mut self.pending_steers,
                &mut self.queued_inputs,
            );
            self.running = false;
            self.awaiting_background_tasks = false;
            self.background_task_count = 0;
            self.interrupt_requested = false;
            self.sub_tool_args.clear();
            self.sub_tool_names.clear();
            self.sub_sessions.clear();
            self.supervisors.clear();
            self.pending_approval = None;
            self.pending_user_question = None;
            self.active_supervisor_id = None;
            self.status.state = "idle".to_string();
            self.cells.push(HistoryCell::system(
                "run force-aborted after cancellation did not finish".to_string(),
            ));
            set_terminal_title(&self.workspace_dir, "idle");
            self.refresh_command_catalog();
            return;
        }
        if let Some(control) = self.run_control.clone() {
            tokio::spawn(async move {
                let _ = control.cancel().await;
            });
        }
        self.status.state = "cancelling".to_string();
        set_terminal_title(&self.workspace_dir, "cancelling");
        self.awaiting_background_tasks = false;
        self.cancel_active_tool_cells("cancelled by user");
        self.sub_tool_args.clear();
        self.sub_tool_names.clear();
        self.sub_sessions.clear();
        self.supervisors.clear();
        self.pending_approval = None;
        self.approval_selected = 0;
        self.approval_state = "waiting";
        self.active_supervisor_id = None;
        self.refresh_command_catalog();
    }

    fn quit_hint_active(&self) -> bool {
        self.quit_hint_until
            .is_some_and(|deadline| Instant::now() <= deadline)
    }

    async fn load_input_history(&mut self) {
        let history = self
            .channel
            .session(&self.session_id)
            .await
            .ok()
            .flatten()
            .and_then(|session| {
                session
                    .metadata
                    .get(SESSION_INPUT_HISTORY_METADATA_KEY)
                    .cloned()
            })
            .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
            .unwrap_or_default();
        self.input_history = normalize_input_history(history);
    }

    async fn record_input_history(&mut self, text: String) {
        self.input_history.push(text);
        self.input_history = normalize_input_history(std::mem::take(&mut self.input_history));
        let value = serde_json::json!(normalize_input_history(self.input_history.clone()));
        let mut patch = SessionPatch::default();
        patch
            .metadata
            .insert(SESSION_INPUT_HISTORY_METADATA_KEY.into(), value);
        let _ = self.channel.patch_session(&self.session_id, patch).await;
    }

    fn recall_history(&mut self, direction: isize) {
        let (history_index, history_draft, input) = recall_input_history(
            &self.input_history,
            self.history_index,
            self.history_draft.take(),
            &self.composer.to_text(),
            direction,
        );
        self.history_index = history_index;
        self.history_draft = history_draft;
        self.history_browsing = self.history_index.is_some();
        self.composer.set_text(input);
        self.popup_selected = 0;
        self.refresh_file_matches();
    }

    fn reset_history_navigation(&mut self) {
        self.history_index = None;
        self.history_draft = None;
        self.history_browsing = false;
    }

    fn refresh_command_catalog(&mut self) {
        let mut commands = static_commands();
        {
            let mut workflows = self.catalog.workflows.clone();
            workflows.sort_by(|a, b| a.id.cmp(&b.id));
            commands.extend(
                workflows
                    .iter()
                    .filter(|workflow| workflow.id != "goal")
                    .map(|workflow| CommandEntry {
                        value: format!("/{} ", workflow.id),
                        description: format!("启动 workflow: {}", workflow.name),
                        accepts_arguments: true,
                        searchable: format!(
                            "/{} {} {} workflow {}",
                            workflow.id, workflow.name, workflow.description, workflow.id
                        ),
                    }),
            );
            commands.extend(
                workflows
                    .iter()
                    .filter(|workflow| workflow.id != "goal")
                    .map(|workflow| CommandEntry {
                        value: format!("/workflow start {} ", workflow.id),
                        description: format!("启动 workflow: {}", workflow.name),
                        accepts_arguments: true,
                        searchable: format!(
                            "/workflow start {} {} {} workflow {}",
                            workflow.id, workflow.name, workflow.description, workflow.id
                        ),
                    }),
            );
        }
        let mut skills = self.catalog.skills.clone();
        skills.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.source.cmp(&b.source)));
        commands.extend(skills.into_iter().map(|skill| CommandEntry {
            value: format!("/skill:{} ", skill.id),
            description: skill.description,
            accepts_arguments: true,
            searchable: format!("skill {} 技能 {}", skill.name, skill.source),
        }));
        let mut model_profiles = self.catalog.models.clone();
        model_profiles.sort_by(|a, b| a.id.cmp(&b.id));
        for profile in model_profiles {
            let reasoning = model_reasoning_effort_label(&profile);
            let key_status = model_profile_key_status(&profile);
            let key_label = if profile.provider.as_deref() == Some("chatgpt") {
                if key_status.configured {
                    "ChatGPT authorized".to_string()
                } else {
                    "ChatGPT login required".to_string()
                }
            } else if key_status.configured {
                "key ok".to_string()
            } else {
                format!("key missing: {}", key_status.env_keys.join(" or "))
            };
            commands.push(CommandEntry {
                value: format!("/model {} ", profile.id),
                description: format!(
                    "Model: {} - {} - reasoning {}",
                    profile.name, key_label, reasoning
                ),
                accepts_arguments: true,
                searchable: format!(
                    "/model {} {} {} {} reasoning {}",
                    profile.id, profile.name, profile.model, key_label, reasoning
                ),
            });
            commands.extend(reasoning_effort_menu_entries(&profile).into_iter());
            commands.push(CommandEntry {
                value: format!("/model use {} ", profile.id),
                description: format!(
                    "Switch model: {} - {} - reasoning {}",
                    profile.name, key_label, reasoning
                ),
                accepts_arguments: false,
                searchable: format!(
                    "/model use {} {} {} {} reasoning {}",
                    profile.id, profile.name, profile.model, key_label, reasoning
                ),
            });
        }
        let mut agent_profiles = self.catalog.agents.clone();
        agent_profiles.sort_by(|a, b| a.id.cmp(&b.id));
        commands.extend(agent_profiles.into_iter().map(|profile| CommandEntry {
            value: format!("/agent use {} ", profile.id),
            description: format!("切换 agent: {}", profile.name),
            accepts_arguments: false,
            searchable: format!(
                "/agent use {} {} {}",
                profile.id, profile.name, profile.description
            ),
        }));
        self.command_catalog = commands;
    }

    fn push_assistant_delta(&mut self, delta: &str) {
        if let Some(cell) = self
            .cells
            .last_mut()
            .filter(|cell| matches!(cell.kind, CellKind::Assistant))
        {
            cell.append(delta);
            self.mark_token_cell(self.cells.len().saturating_sub(1));
        } else {
            self.cells.push(HistoryCell::assistant(delta.to_string()));
            self.mark_token_cell(self.cells.len().saturating_sub(1));
        }
    }

    fn push_thinking_delta(&mut self, delta: &str) {
        if let Some(cell) = self
            .cells
            .last_mut()
            .filter(|cell| matches!(cell.kind, CellKind::Thinking))
        {
            cell.append(delta);
            self.mark_token_cell(self.cells.len().saturating_sub(1));
        } else {
            self.cells.push(HistoryCell::thinking(delta.to_string()));
            self.mark_token_cell(self.cells.len().saturating_sub(1));
        }
    }

    fn mark_token_cell(&mut self, index: usize) {
        self.last_token_cell_index = Some(index);
        if !self.pending_token_delta.is_empty() {
            let delta = std::mem::take(&mut self.pending_token_delta);
            if let Some(cell) = self.cells.get_mut(index) {
                append_token_meta(cell, delta);
            }
        }
    }

    fn apply_token_delta(&mut self, delta: TokenDelta) {
        if delta.is_empty() {
            return;
        }
        if let Some(index) = self
            .last_token_cell_index
            .filter(|index| *index < self.cells.len())
        {
            if let Some(cell) = self.cells.get_mut(index) {
                append_token_meta(cell, delta);
                return;
            }
        }
        self.pending_token_delta.prompt_tokens = self
            .pending_token_delta
            .prompt_tokens
            .saturating_add(delta.prompt_tokens);
        self.pending_token_delta.completion_tokens = self
            .pending_token_delta
            .completion_tokens
            .saturating_add(delta.completion_tokens);
    }

    fn update_cell_tokens_from_stats(&mut self, prompt_tokens: u32, completion_tokens: u32) {
        let delta = TokenDelta {
            prompt_tokens: prompt_tokens.saturating_sub(self.last_stats_snapshot.prompt_tokens),
            completion_tokens: completion_tokens
                .saturating_sub(self.last_stats_snapshot.completion_tokens),
        };
        self.last_stats_snapshot = TokenStatsSnapshot {
            prompt_tokens,
            completion_tokens,
        };
        self.apply_token_delta(delta);
    }

    fn flush_status_elapsed(&mut self) {
        if let Some(started) = self.run_started_at {
            self.status.elapsed_ms = started.elapsed().as_millis() as u64;
        }
        for cell in &mut self.cells {
            if cell.status != ToolVisualStatus::Running {
                continue;
            }
            let Some(tool_id) = cell.tool_id() else {
                continue;
            };
            let Some(started) = self.active_tool_started_at.get(tool_id) else {
                continue;
            };
            cell.meta = running_tool_meta(
                *started,
                self.active_tool_execution_started_at.get(tool_id).copied(),
            );
        }
    }

    fn active_tool_count(&self) -> usize {
        self.active_tool_started_at.len()
    }

    async fn decide_pending_approval(&mut self, decision: ToolApprovalDecision) {
        let Some(request) = self.pending_approval.take() else {
            return;
        };
        if !request.supports_decision(decision) {
            self.pending_approval = Some(request);
            return;
        }
        let decided = self
            .channel
            .decide_approval(&request.id, decision)
            .await
            .ok()
            .flatten()
            .is_some();
        tracing::info!(
            approval_id = %request.id,
            tool_name = %request.tool_name,
            session_id = %request.session_id,
            decision = ?decision,
            source = "tui",
            decided,
            "tool_approval.decision"
        );
        let status = if decided {
            format!("submitted decision: {:?}", decision)
        } else {
            "approval already resolved".to_string()
        };
        self.approval_state = "deciding";
        self.upsert_approval_cell(approval_cell(
            &request,
            self.approval_state,
            self.approval_selected,
            Some(status),
            None,
        ));
    }

    fn upsert_approval_cell(&mut self, cell: HistoryCell) {
        upsert_approval_cell(&mut self.cells, cell);
    }

    fn upsert_user_question_cell(&mut self, cell: HistoryCell) {
        upsert_user_question_cell(&mut self.cells, cell);
    }

    fn move_approval_selection(&mut self, direction: isize) {
        let len = self.pending_approval.as_ref().map_or(0, approval_options_len);
        if len == 0 {
            return;
        }
        if direction < 0 {
            self.approval_selected = self.approval_selected.saturating_sub(1);
        } else {
            self.approval_selected = (self.approval_selected + 1).min(len - 1);
        }
        if let Some(request) = self.pending_approval.clone() {
            self.upsert_approval_cell(approval_cell(
                &request,
                self.approval_state,
                self.approval_selected,
                None,
                None,
            ));
        }
    }

    fn move_user_question_selection(&mut self, direction: isize) {
        let Some(request) = self.pending_user_question.clone() else {
            return;
        };
        let len = request.options.len();
        if len == 0 {
            return;
        }
        if direction < 0 {
            self.user_question_selected = self.user_question_selected.saturating_sub(1);
        } else {
            self.user_question_selected = (self.user_question_selected + 1).min(len - 1);
        }
        self.upsert_user_question_cell(user_question_cell(
            &request,
            self.user_question_state,
            self.user_question_selected,
            None,
            None,
        ));
    }

    async fn answer_pending_user_question(&mut self, cancel: bool) {
        let Some(request) = self.pending_user_question.take() else {
            return;
        };
        let free_text = self.composer.to_text().trim().to_string();
        self.composer.clear();
        let selected_option_ids = if !cancel && !request.options.is_empty() {
            request
                .options
                .get(self.user_question_selected)
                .map(|option| vec![option.id.clone()])
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let free_text = if !cancel && !free_text.is_empty() {
            Some(free_text)
        } else {
            None
        };
        let status = if cancel {
            UserQuestionStatus::Cancelled
        } else {
            UserQuestionStatus::Answered
        };
        let answer_text =
            build_tui_user_question_answer_text(&selected_option_ids, free_text.as_deref(), status);
        let response = UserQuestionResponse {
            question_id: request.id.clone(),
            status,
            selected_option_ids,
            free_text,
            answer_text: Some(answer_text.clone()),
            answered_at: None,
            source: Some("tui".to_string()),
        };
        let answered = self
            .channel
            .answer_user_question(&request.id, response)
            .await
            .ok()
            .flatten()
            .is_some();
        tracing::info!(
            question_id = %request.id,
            session_id = %request.session_id,
            source = "tui",
            answered,
            "user_question.answer"
        );
        let status_text = if answered {
            answer_text
        } else {
            "question already resolved".to_string()
        };
        self.upsert_user_question_cell(user_question_cell(
            &request,
            "submitted",
            self.user_question_selected,
            Some(status_text),
            Some(status),
        ));
    }

    fn upsert_supervisor_progress(&mut self, progress: SupervisorTraceEvent) {
        self.begin_supervisor_execution();
        match progress {
            SupervisorTraceEvent::Thinking { content } => {
                let id = self.current_supervisor_id();
                self.upsert_supervisor_stream_cell(
                    format!("{id}:thinking"),
                    "supervisor thinking".to_string(),
                    content,
                    true,
                    ToolVisualStatus::Running,
                );
            }
            SupervisorTraceEvent::OutputDelta { .. } | SupervisorTraceEvent::Output { .. } => {
                // Supervisor output follows its thinking. Reserve a compact
                // transition cell here so it never appears before the
                // thinking stream, then resolve it when the report arrives.
                self.ensure_supervisor_decision_cell();
            }
            SupervisorTraceEvent::AgentMessage { content } => {
                let id = self.current_supervisor_id();
                self.upsert_supervisor_stream_cell(
                    format!("{id}:agent-message"),
                    "supervisor".to_string(),
                    content,
                    false,
                    ToolVisualStatus::Success,
                );
            }
            SupervisorTraceEvent::ToolCallStart { .. }
            | SupervisorTraceEvent::ToolCallArgumentsDelta { .. }
            | SupervisorTraceEvent::ToolCall { .. }
            | SupervisorTraceEvent::ToolResult { .. } => {}
        }
    }

    fn current_supervisor_id(&self) -> String {
        self.active_supervisor_id
            .clone()
            .unwrap_or_else(|| "supervisor".to_string())
    }

    fn begin_supervisor_execution(&mut self) {
        let id = self.current_supervisor_id();
        let state = self.supervisors.entry(id).or_default();
        if !state.executing {
            state.decision_cell_open = false;
        }
        state.executing = true;
    }

    fn ensure_supervisor_decision_cell(&mut self) {
        let id = self.current_supervisor_id();
        let title = {
            let state = self.supervisors.entry(id.clone()).or_default();
            state.executing = true;
            if state.decision_cell_open {
                return;
            }
            state.decision_cell_open = true;
            state.display_name()
        };
        self.cells.push(HistoryCell::supervisor(
            id,
            title,
            "making decision".to_string(),
            String::new(),
            ToolVisualStatus::Running,
        ));
    }

    fn upsert_supervisor_stream_cell(
        &mut self,
        id: String,
        title: String,
        body: String,
        append: bool,
        status: ToolVisualStatus,
    ) {
        let index = push_or_update_current_supervisor_stream_cell(
            &mut self.cells,
            id,
            title,
            body,
            append,
            status,
        );
        self.mark_token_cell(index);
    }

    fn upsert_supervisor_report(&mut self, report: WorkflowReport) {
        let id = self.current_supervisor_id();
        let state = self.supervisors.entry(id.clone()).or_default();
        let has_open_decision_cell = state.decision_cell_open;
        state.apply_report(&report);
        state.decision_cell_open = false;
        let title = state.display_name();
        let body = state.body();
        let meta = state.meta();
        let status = supervisor_visual_status(&report.status);
        // A progress event opens a dedicated decision cell. Keep that cell in
        // place while thinking and other supervisor events stream after it;
        // the report then resolves the same cell. If a backend returns only a
        // report, append a completed cell instead of rewriting an older round.
        if let Some(cell) = has_open_decision_cell
            .then(|| {
                self.cells.iter_mut().rev().find(
            |cell| matches!(&cell.kind, CellKind::Supervisor { id: cell_id } if cell_id == &id),
            )
            })
            .flatten()
        {
            cell.title = title;
            cell.body = body;
            cell.meta = meta;
            cell.status = status;
        } else {
            self.cells
                .push(HistoryCell::supervisor(id, title, body, meta, status));
        }
    }

    async fn upsert_sub_session(&mut self, event: SubSessionEvent) {
        self.render_sub_session_event(&event);
    }

    fn render_sub_session_event(&mut self, event: &SubSessionEvent) {
        let id = sub_session_id(event);
        let status = sub_session_status(event.event.as_ref());
        let state = self
            .sub_sessions
            .entry(id.clone())
            .or_insert_with(|| SubSessionUiState::from_event(&event));
        state.update_context(&event);
        match event.event.as_ref() {
            ProtocolEvent::RunStart { .. } => {}
            ProtocolEvent::Delta { .. } => {}
            ProtocolEvent::ThinkingStart => {
                state.upsert_activity(SubSessionActivity::keyed(
                    "thinking",
                    "thinking",
                    "thinking...",
                    ToolVisualStatus::Running,
                ));
            }
            ProtocolEvent::ThinkingEnd { .. } => {
                state.upsert_activity(SubSessionActivity::keyed(
                    "thinking",
                    "thinking",
                    "thinking complete",
                    ToolVisualStatus::Running,
                ));
            }
            ProtocolEvent::TurnStart { turn } => {
                state.push_activity(SubSessionActivity::message(
                    "turn",
                    &format!("turn {turn}"),
                    ToolVisualStatus::Running,
                ));
            }
            ProtocolEvent::ToolCallStart { id: call_id, name } => {
                self.sub_tool_names.insert(call_id.clone(), name.clone());
                self.sub_tool_args.entry(call_id.clone()).or_default();
                let pretty = PrettyToolCall::started(call_id, name, &empty_tool_args());
                let tool = SubToolDisplay::from_pretty(call_id, &pretty, status);
                state.upsert_tool(tool.clone());
                state.upsert_activity(SubSessionActivity::from_tool(call_id, &tool));
            }
            ProtocolEvent::ToolCallDelta {
                id: call_id,
                arguments_delta,
            } => {
                let args = self.sub_tool_args.entry(call_id.clone()).or_default();
                args.push_str(arguments_delta);
                let name = self
                    .sub_tool_names
                    .get(call_id)
                    .cloned()
                    .unwrap_or_else(|| call_id.clone());
                let args_value = parse_tool_args(args).unwrap_or(serde_json::Value::Null);
                let pretty = PrettyToolCall::started(call_id, &name, &args_value);
                let tool = SubToolDisplay::from_pretty(call_id, &pretty, status);
                state.upsert_tool(tool.clone());
                state.upsert_activity(SubSessionActivity::from_tool(call_id, &tool));
            }
            ProtocolEvent::ToolDelta {
                id: call_id,
                name,
                delta,
            } => {
                self.sub_tool_names.insert(call_id.clone(), name.clone());
                let tool = SubToolDisplay {
                    id: call_id.clone(),
                    title: format!("调用 {name}"),
                    summary: truncate_chars(delta, MAX_TOOL_BODY_CHARS),
                    status,
                };
                state.upsert_tool(tool.clone());
                state.upsert_activity(SubSessionActivity::from_tool(call_id, &tool));
            }
            ProtocolEvent::ToolResult {
                id: call_id,
                name,
                result,
            } => {
                self.sub_tool_names.remove(call_id);
                let args = self.sub_tool_args.remove(call_id).unwrap_or_default();
                let args_value = parse_tool_args(&args).unwrap_or(serde_json::Value::Null);
                let success = bot_core::tool_success(result);
                let pretty =
                    PrettyToolCall::completed(call_id, name, &args_value, result, success, 0);
                let tool = SubToolDisplay::from_pretty(
                    call_id,
                    &pretty,
                    ToolVisualStatus::from_success(success),
                );
                state.upsert_tool(tool.clone());
                state.upsert_activity(SubSessionActivity::from_tool(call_id, &tool));
            }
            ProtocolEvent::Done => {
                state.done = true;
                state.final_output = None;
            }
            ProtocolEvent::Custom { event_type, .. }
                if matches!(
                    event_type.as_str(),
                    "sub_session_done" | "sub_session_handed_off"
                ) =>
            {
                state.done = true;
                state.final_output = None;
            }
            ProtocolEvent::Error { message, .. } => {
                state.failed = true;
                state.final_output =
                    Some(truncate_chars(&single_line(message), MAX_TOOL_BODY_CHARS));
                state.push_activity(SubSessionActivity::message(
                    "error",
                    message,
                    ToolVisualStatus::Error,
                ));
            }
            ProtocolEvent::Cancelled => {
                state.failed = true;
                state.final_output = Some("cancelled".to_string());
                state.push_activity(SubSessionActivity::message(
                    "error",
                    "cancelled",
                    ToolVisualStatus::Error,
                ));
            }
            _ => {}
        }
        let title = state.title();
        let meta = state.meta();
        let body = state.body();
        let status = state.status();
        if let Some(cell) = self.cells.iter_mut().rev().find(
            |cell| matches!(&cell.kind, CellKind::SubSession { id: cell_id } if cell_id == &id),
        ) {
            cell.title = title;
            cell.body = body;
            cell.meta = meta;
            cell.status = status;
        } else {
            self.cells
                .push(HistoryCell::sub_session(id, title, body, meta, status));
        }
    }

    async fn load_thread_history(&mut self) {
        let history = self
            .channel
            .history(&self.session_id)
            .await
            .unwrap_or_default();
        self.loaded_thread_history_len = history.len();
        if self.is_sub_session_view {
            let mut events = Vec::new();
            let mut offset = 0;
            while let Ok(page) = self
                .channel
                .sub_session_events(&self.session_id, offset, 256)
                .await
            {
                if page.events.is_empty() || page.next_offset == offset {
                    break;
                }
                offset = page.next_offset;
                events.extend(page.events);
            }
            if !events.is_empty() {
                self.sub_session_event_log_offset = offset;
                self.sub_session_event_log_lines = events.len();
                for item in crate::sub_session::merge_history_with_events(history, events) {
                    match item {
                        crate::sub_session::HistoryReplayItem::Message(message) => {
                            self.append_history_message(message)
                        }
                        crate::sub_session::HistoryReplayItem::Event(event) => {
                            self.apply_sub_session_event_as_session_view(event).await
                        }
                    }
                }
                while self.cells.len() > MAX_HISTORY_CELLS {
                    self.cells.remove(0);
                }
                return;
            }
        }
        if history.is_empty() {
            self.cells.push(HistoryCell::system("no previous messages"));
            return;
        }
        let loaded = history.len();
        self.cells.push(HistoryCell::system(format!(
            "loaded {loaded} previous messages"
        )));
        for message in history {
            self.append_history_message(message);
        }
        while self.cells.len() > MAX_HISTORY_CELLS {
            self.cells.remove(0);
        }
    }

    async fn poll_sub_session_history(&mut self) {
        if self.running {
            return;
        }
        let is_sub_session = self
            .channel
            .session(&self.session_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|session| session.metadata.contains_key("sub_session_thread_id"));
        if !is_sub_session {
            return;
        }
        self.poll_sub_session_event_log().await;
        while self.cells.len() > MAX_HISTORY_CELLS {
            self.cells.remove(0);
        }
    }

    async fn poll_sub_session_event_log(&mut self) {
        let Ok(page) = self
            .channel
            .sub_session_events(&self.session_id, self.sub_session_event_log_offset, 256)
            .await
        else {
            return;
        };
        self.sub_session_event_log_offset = page.next_offset;
        for event in page.events {
            self.sub_session_event_log_lines += 1;
            self.apply_sub_session_event_as_session_view(event).await;
        }
    }

    async fn apply_sub_session_event_as_session_view(&mut self, event: SubSessionEvent) {
        if let ProtocolEvent::RunStart { metadata, .. } = event.event.as_ref() {
            if let Some(input) =
                crate::sub_session::run_input(metadata.as_ref()).or(event.title.clone())
            {
                self.cells.push(HistoryCell::user(input));
            }
            self.status.state = "running".to_string();
        }
        for output in crate::sub_session::output_events(&event, &self.active_tool_args) {
            if let ApplicationEvent::ResponseCompleted { text, .. } = &output {
                let has_assistant = self
                    .cells
                    .iter()
                    .rev()
                    .take_while(|cell| !matches!(cell.kind, CellKind::User))
                    .any(|cell| matches!(cell.kind, CellKind::Assistant));
                if !has_assistant {
                    Box::pin(self.handle_bot_event(BotEvent::Text(text.clone()))).await;
                }
            }
            let done = matches!(output, ApplicationEvent::Done);
            let (tx, mut rx) = mpsc::unbounded_channel();
            forward_application_event_to_tui(output, &tx, false);
            while let Ok(event) = rx.try_recv() {
                Box::pin(self.handle_bot_event(event)).await;
            }
            if done {
                Box::pin(self.handle_bot_event(BotEvent::Done)).await;
            }
        }
    }

    fn append_history_message(&mut self, message: ThreadHistoryMessage) {
        if message.role == "assistant" && message.pretty.is_none() {
            if message.text.is_empty() {
                return;
            }
            if let Some(cell) = self.cells.last_mut().filter(|cell| {
                matches!(cell.kind, CellKind::Assistant) && cell.status == ToolVisualStatus::Neutral
            }) {
                cell.body.push_str(&message.text);
                return;
            }
        }
        if let Some(cell) = history_cell(message) {
            self.cells.push(cell);
        }
    }

    fn composer_height(&self, width: u16) -> u16 {
        let rows = composer_visual_line_count(&self.composer, width).max(1);
        rows.clamp(1, 6).saturating_add(1)
    }

    fn activity_height(&self) -> u16 {
        let pending_count = self.queued_inputs.len() + self.pending_steers.len();
        u16::from(self.running && self.active_tool_count() > 0)
            + if pending_count == 0 {
                0
            } else {
                1 + pending_count.min(3) as u16
            }
    }

    fn action_panel_height(&self, root_height: u16) -> u16 {
        if self.pending_approval.is_none() && self.pending_user_question.is_none() {
            return 0;
        }
        let cap = (root_height / 3).clamp(4, 12);
        if self.pending_approval.is_some() {
            cap
        } else {
            cap.min(10)
        }
    }

    fn footer_height(&self) -> u16 {
        if self.show_shortcuts {
            4
        } else {
            1
        }
    }

    fn cursor_position(&self, area: Rect) -> (u16, u16) {
        let display = self.composer.display_text();
        let cursor = floor_char_boundary(&display, self.composer.cursor_display_byte());
        let before = expand_tabs(&sanitize_tui_text(&display[..cursor]));
        let (row, col) = composer_visual_position(&before, area.width);
        (
            area.x + col.min(area.width.saturating_sub(1)),
            area.y + row.min(area.height.saturating_sub(1)),
        )
    }
}

fn should_queue_for_next_turn(running: bool, awaiting_background_tasks: bool) -> bool {
    running && awaiting_background_tasks
}

fn promote_pending_steers_to_queued_inputs(
    pending_steers: &mut VecDeque<PendingSteer>,
    queued_inputs: &mut VecDeque<SubmittedInput>,
) {
    while let Some(steer) = pending_steers.pop_back() {
        queued_inputs.push_front(SubmittedInput {
            display_text: steer.display_text,
            content: steer.content,
        });
    }
}

#[cfg(test)]
fn sub_session_event_log_path(data_dir: &Path, session_id: &str) -> PathBuf {
    data_dir
        .join("tui-subsession-events")
        .join(format!("{session_id}.jsonl"))
}

#[cfg(test)]
async fn append_sub_session_event_log(
    data_dir: &Path,
    session_id: &str,
    event: &SubSessionEvent,
) -> anyhow::Result<()> {
    let path = sub_session_event_log_path(data_dir, session_id);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    file.write_all(serde_json::to_string(event)?.as_bytes())
        .await?;
    file.write_all(b"\n").await?;
    Ok(())
}

#[derive(Debug)]
struct TuiImagePart {
    media_type: String,
    data: String,
    source: Option<String>,
}

async fn image_parts_from_paste(text: &str) -> anyhow::Result<Vec<TuiImagePart>> {
    let mut parts = inline_image_parts_from_paste(text)?;
    if !parts.is_empty() {
        return Ok(parts);
    }

    let paths = pasted_image_paths(text);
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    for path in paths {
        parts.push(image_part_from_file(&path).await?);
    }
    Ok(parts)
}

fn inline_image_parts_from_paste(text: &str) -> anyhow::Result<Vec<TuiImagePart>> {
    let mut parts = Vec::new();
    parts.extend(data_url_image_parts(text)?);
    parts.extend(kitty_image_parts(text)?);
    parts.extend(iterm2_image_parts(text)?);
    Ok(parts)
}

fn data_url_image_parts(text: &str) -> anyhow::Result<Vec<TuiImagePart>> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("data:image/") {
        rest = &rest[start + "data:".len()..];
        let Some(marker) = rest.find(";base64,") else {
            break;
        };
        let media_type = &rest[..marker];
        let data_start = marker + ";base64,".len();
        let data_end = rest[data_start..]
            .find(|ch: char| !is_base64_data_char(ch))
            .map(|offset| data_start + offset)
            .unwrap_or(rest.len());
        let data = rest[data_start..data_end].trim().to_string();
        if !data.is_empty() {
            validate_base64_image_size(&data)?;
            parts.push(TuiImagePart {
                media_type: media_type.to_string(),
                data,
                source: None,
            });
        }
        rest = &rest[data_end..];
    }
    Ok(parts)
}

fn kitty_image_parts(text: &str) -> anyhow::Result<Vec<TuiImagePart>> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("\x1b_G") {
        rest = &rest[start + 3..];
        let Some(end) = rest.find("\x1b\\") else {
            break;
        };
        let payload = &rest[..end];
        if let Some((params, data)) = payload.split_once(';') {
            let data = data.trim().to_string();
            if !data.is_empty() {
                validate_base64_image_size(&data)?;
                parts.push(TuiImagePart {
                    media_type: kitty_media_type(params).to_string(),
                    data,
                    source: None,
                });
            }
        }
        rest = &rest[end + 2..];
    }
    Ok(parts)
}

fn iterm2_image_parts(text: &str) -> anyhow::Result<Vec<TuiImagePart>> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("\x1b]1337;File=") {
        rest = &rest[start + "\x1b]1337;File=".len()..];
        let end = rest
            .find('\x07')
            .or_else(|| rest.find("\x1b\\"))
            .unwrap_or(rest.len());
        let payload = &rest[..end];
        if let Some((meta, data)) = payload.split_once(':') {
            let source = iterm2_file_name(meta);
            let media_type = source
                .as_deref()
                .and_then(|name| image_media_type_for_path(Path::new(name)))
                .unwrap_or("image/png");
            let data = data.trim().to_string();
            if !data.is_empty() {
                validate_base64_image_size(&data)?;
                parts.push(TuiImagePart {
                    media_type: media_type.to_string(),
                    data,
                    source,
                });
            }
        }
        rest = &rest[end..];
        if let Some(next) = rest.strip_prefix('\x07') {
            rest = next;
        } else if let Some(next) = rest.strip_prefix("\x1b\\") {
            rest = next;
        }
    }
    Ok(parts)
}

fn pasted_image_paths(text: &str) -> Vec<PathBuf> {
    let tokens = shellish_tokens(text);
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut paths = Vec::new();
    for token in tokens {
        let path = if let Some(path) = token.trim().strip_prefix("file://") {
            PathBuf::from(percent_decode_path(path))
        } else {
            PathBuf::from(token.trim())
        };
        if !path.is_file() || image_media_type_for_path(&path).is_none() {
            return Vec::new();
        }
        paths.push(path);
    }
    paths
}

fn shellish_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => quote = Some(ch),
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (None, c) if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            (None, c) => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

async fn image_part_from_file(path: &Path) -> anyhow::Result<TuiImagePart> {
    let media_type = image_media_type_for_path(path)
        .ok_or_else(|| anyhow::anyhow!("unsupported image type: {}", path.display()))?;
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("read {}", path.display()))?;
    if bytes.len() > MAX_TUI_IMAGE_BYTES {
        anyhow::bail!(
            "image is too large: {} ({:.1} MB, limit {:.1} MB)",
            path.display(),
            bytes.len() as f64 / (1024.0 * 1024.0),
            MAX_TUI_IMAGE_BYTES as f64 / (1024.0 * 1024.0)
        );
    }
    Ok(TuiImagePart {
        media_type: media_type.to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
        source: Some(path.to_string_lossy().to_string()),
    })
}

fn image_media_type_for_path(path: &Path) -> Option<&'static str> {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some(extension) if extension.eq_ignore_ascii_case("png") => Some("image/png"),
        Some(extension)
            if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") =>
        {
            Some("image/jpeg")
        }
        Some(extension) if extension.eq_ignore_ascii_case("gif") => Some("image/gif"),
        Some(extension) if extension.eq_ignore_ascii_case("webp") => Some("image/webp"),
        _ => None,
    }
}

fn validate_base64_image_size(data: &str) -> anyhow::Result<()> {
    let approx_bytes = data.len().saturating_mul(3) / 4;
    if approx_bytes > MAX_TUI_IMAGE_BYTES {
        anyhow::bail!(
            "image is too large: {:.1} MB, limit {:.1} MB",
            approx_bytes as f64 / (1024.0 * 1024.0),
            MAX_TUI_IMAGE_BYTES as f64 / (1024.0 * 1024.0)
        );
    }
    Ok(())
}

fn is_base64_data_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=' | '-' | '_')
}

fn kitty_media_type(params: &str) -> &'static str {
    for param in params.split(',') {
        if matches!(param.trim(), "f=100" | "f=png") {
            return "image/png";
        }
    }
    "image/png"
}

fn iterm2_file_name(meta: &str) -> Option<String> {
    for item in meta.split(';') {
        if let Some(encoded) = item.strip_prefix("name=") {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded) {
                if let Ok(name) = String::from_utf8(bytes) {
                    return Some(name);
                }
            }
        }
    }
    None
}

fn percent_decode_path(value: &str) -> String {
    let mut output = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[index + 1..index + 3]) {
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    output.push(byte);
                    index += 3;
                    continue;
                }
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).to_string()
}

async fn run_bot_turn(
    channel: ChannelHandle,
    session_id: String,
    content: Content,
    sender_user_id: String,
    sender_username: String,
    async_agent: bool,
    handoff_cancel: HandoffCancellation,
    tx: mpsc::UnboundedSender<BotEvent>,
) {
    let is_clear_command = content.text_content().trim() == "/clear";
    let output_protocol =
        build_tui_output_protocol(&channel, &session_id, &sender_user_id, &sender_username);
    let request = RunRequest::new(&session_id, content)
        .options(RunOptions::default().async_agent(async_agent))
        .output_context(output_protocol.context.clone());
    let mut handle = match channel.run(request).await {
        Ok(handle) => handle,
        Err(error) => {
            let _ = tx.send(BotEvent::Error(format!("{error:#}")));
            let _ = tx.send(BotEvent::Done);
            return;
        }
    };
    let _ = tx.send(BotEvent::RunStarted(handle.control()));
    let mut completed = None;
    while let Some(event) = handle.recv().await {
        if let ApplicationEvent::ResponseCompleted { message_id, text } = &event {
            completed = Some((message_id.clone(), text.clone()));
            let _ = tx.send(BotEvent::ResponseCompleted {
                message_id: message_id.clone(),
                text: output_protocol.render(text),
            });
            continue;
        }
        if forward_application_event_to_tui(event, &tx, is_clear_command) {
            break;
        }
    }
    if let Some((message_id, text)) = completed {
        run_tui_agent_handoffs(
            &channel,
            &session_id,
            &output_protocol,
            "a0",
            message_id,
            text,
            &handoff_cancel,
            &tx,
        )
        .await;
    }
    let _ = tx.send(BotEvent::Done);
}

#[cfg(test)]
pub(crate) async fn capture_live_sub_session_view(
    channel: ChannelHandle,
    session_id: String,
) -> serde_json::Value {
    let cli = CliConfig {
        enabled: true,
        tui: true,
        resume: true,
        resume_session_id: Some(session_id.clone()),
        once: None,
        pure_prompt: false,
        channel_id: "live-acceptance".into(),
        user_id: "live-acceptance".into(),
        username: "Live acceptance".into(),
        wait_background_tasks: false,
        async_agent: false,
        permissions: None,
    };
    let app = TuiApp::new(channel, cli, session_id).await;
    serde_json::json!({
        "users": app.cells.iter().filter(|cell| matches!(cell.kind, CellKind::User)).map(|cell| &cell.body).collect::<Vec<_>>(),
        "assistants": app.cells.iter().filter(|cell| matches!(cell.kind, CellKind::Assistant)).map(|cell| &cell.body).collect::<Vec<_>>(),
        "tool_ids": app.cells.iter().filter_map(|cell| cell.tool_id()).collect::<Vec<_>>(),
        "event_log_lines": app.sub_session_event_log_lines,
    })
}

fn build_tui_output_protocol(
    channel: &ChannelHandle,
    session_id: &str,
    _sender_user_id: &str,
    sender_username: &str,
) -> TuiOutputProtocol {
    let info = channel.application_info();
    let mut context = OutputProtocolContext::new("tui", session_id, "p2p", "a0");
    let mut agents = HashMap::new();
    let self_agent = TuiMentionAgent {
        reference: "a0".into(),
        profile_reference: None,
        profile_id: info.profile.id.clone(),
        label: info.profile.name.clone(),
    };
    context.entities.push(OutputEntity::new(
        "a0",
        OutputEntityKind::Agent,
        &self_agent.label,
    ));
    agents.insert("a0".into(), self_agent);
    context.entities.push(OutputEntity::new(
        "u0",
        OutputEntityKind::User,
        sender_username,
    ));

    let registry_root = std::env::var_os("REMI_PROFILE_REGISTRY_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(crate::instance_profile::profile_registry_home_dir);
    if let Ok(registry) = crate::ProfileRegistry::load(registry_root) {
        for entry in registry
            .entries()
            .iter()
            .filter(|entry| entry.id != info.profile.id)
        {
            let reference = format!("a{}", agents.len());
            let agent = TuiMentionAgent {
                reference: reference.clone(),
                profile_reference: Some(format!("@{}", entry.alias)),
                profile_id: entry.id.clone(),
                label: entry.alias.clone(),
            };
            context.entities.push(OutputEntity::new(
                &reference,
                OutputEntityKind::Agent,
                &agent.label,
            ));
            agents.insert(reference, agent);
        }
    }
    context.capabilities = OutputCapabilities {
        user_mentions: OutputCapability::Text,
        agent_mentions: if agents.len() > 1 {
            OutputCapability::Native
        } else {
            OutputCapability::Disabled
        },
        broadcast_all: OutputCapability::Text,
        agent_handoff: agents.len() > 1,
        images: OutputCapability::Native,
        files: OutputCapability::Native,
        math: OutputCapability::Disabled,
        html: OutputCapability::Disabled,
        tables: OutputCapability::Text,
        charts: OutputCapability::Text,
    };
    TuiOutputProtocol {
        context,
        agents,
        workspace: info.workspace,
    }
}

async fn run_tui_agent_handoffs(
    channel: &ChannelHandle,
    session_id: &str,
    protocol: &TuiOutputProtocol,
    initial_caller: &str,
    initial_message_id: String,
    initial_text: String,
    cancel: &HandoffCancellation,
    tx: &mpsc::UnboundedSender<BotEvent>,
) {
    let mut queue = VecDeque::new();
    let mut next_sequence = 1;
    enqueue_agent_handoffs(
        &mut queue,
        protocol,
        initial_caller,
        None,
        &mut next_sequence,
        initial_message_id,
        initial_text,
    );

    while let Some(handoff) = queue.pop_front() {
        if cancel.is_cancelled() {
            break;
        }
        let Some(target) = protocol.agents.get(&handoff.target_reference) else {
            continue;
        };
        let Some(caller) = protocol.agents.get(&handoff.caller_reference) else {
            continue;
        };
        let _ = tx.send(BotEvent::HandoffStarted {
            agent: target.label.clone(),
            queued: queue.len(),
        });
        let mut target_context = protocol.context.clone();
        target_context.self_reference = target.reference.clone();
        target_context.prioritize_entities(Some(&caller.reference));
        let handoff_context = A2aConversationContext {
            conversation_id: session_id.to_string(),
            handoff_id: handoff.handoff_id.clone(),
            parent_handoff_id: handoff.parent_handoff_id.clone(),
            sequence: handoff.sequence,
            source_message_id: handoff.source_message_id.clone(),
            initiator: "u0".into(),
            caller: handoff.caller_reference.clone(),
            recipient: handoff.target_reference.clone(),
            participants: protocol
                .context
                .entities
                .iter()
                .map(|entity| entity.reference.clone())
                .collect(),
        };

        let result = if target.profile_reference.is_none() {
            run_local_handoff(
                channel,
                session_id,
                caller,
                &handoff,
                target_context,
                protocol,
                tx,
            )
            .await
        } else {
            let task = format!(
                "Agent {} handed off this completed response to you:\n\n{}",
                caller.label, handoff.text
            );
            let registry_root = std::env::var_os("REMI_PROFILE_REGISTRY_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(crate::instance_profile::profile_registry_home_dir);
            let ask = crate::external_agent::ask_profile(
                &registry_root,
                &caller.profile_id,
                target.profile_reference.as_deref().unwrap_or_default(),
                &task,
                session_id,
                None,
                Some(&target_context),
                Some(&handoff_context),
                &[],
            );
            tokio::select! {
                result = ask => result.map(|text| (uuid::Uuid::new_v4().to_string(), text)),
                _ = cancel.cancelled() => return,
            }
        };

        match result {
            Ok((message_id, text)) => {
                if target.profile_reference.is_some() {
                    let _ = tx.send(BotEvent::HandoffReply {
                        agent: target.label.clone(),
                        text: protocol.render(&text),
                    });
                }
                enqueue_agent_handoffs(
                    &mut queue,
                    protocol,
                    &target.reference,
                    Some(handoff.handoff_id),
                    &mut next_sequence,
                    message_id,
                    text,
                );
            }
            Err(error) => {
                let _ = tx.send(BotEvent::HandoffFailed {
                    agent: target.label.clone(),
                    error: error.to_string(),
                });
            }
        }
    }
}

fn enqueue_agent_handoffs(
    queue: &mut VecDeque<PendingAgentHandoff>,
    protocol: &TuiOutputProtocol,
    caller_reference: &str,
    parent_handoff_id: Option<String>,
    next_sequence: &mut u64,
    source_message_id: String,
    text: String,
) {
    let document = crate::parse_output(&text, &protocol.context);
    for target_reference in document.agent_mentions() {
        if target_reference == caller_reference || !protocol.agents.contains_key(target_reference) {
            continue;
        }
        queue.push_back(PendingAgentHandoff {
            handoff_id: uuid::Uuid::new_v4().to_string(),
            parent_handoff_id: parent_handoff_id.clone(),
            sequence: *next_sequence,
            caller_reference: caller_reference.to_string(),
            target_reference: target_reference.to_string(),
            source_message_id: source_message_id.clone(),
            text: text.clone(),
        });
        *next_sequence += 1;
    }
}

async fn run_local_handoff(
    channel: &ChannelHandle,
    session_id: &str,
    caller: &TuiMentionAgent,
    handoff: &PendingAgentHandoff,
    output_context: OutputProtocolContext,
    protocol: &TuiOutputProtocol,
    tx: &mpsc::UnboundedSender<BotEvent>,
) -> anyhow::Result<(String, String)> {
    let content = Content::text(format!(
        "Agent {} handed off message {}:\n\n{}",
        caller.label, handoff.source_message_id, handoff.text
    ));
    let mut run = channel
        .run(RunRequest::new(session_id, content).output_context(output_context))
        .await?;
    let _ = tx.send(BotEvent::RunStarted(run.control()));
    let mut completed = None;
    while let Some(event) = run.recv().await {
        if let ApplicationEvent::ResponseCompleted { message_id, text } = &event {
            completed = Some((message_id.clone(), text.clone()));
            let _ = tx.send(BotEvent::ResponseCompleted {
                message_id: message_id.clone(),
                text: protocol.render(text),
            });
            continue;
        }
        if forward_application_event_to_tui(event, tx, false) {
            break;
        }
    }
    completed.context("local handoff completed without a final response")
}

fn forward_application_event_to_tui(
    event: ApplicationEvent,
    tx: &mpsc::UnboundedSender<BotEvent>,
    clear_on_reply: bool,
) -> bool {
    match event {
        ApplicationEvent::SupervisorStarted => {
            let _ = tx.send(BotEvent::SupervisorStarted);
            false
        }
        ApplicationEvent::Prefix(prefix) => {
            let _ = tx.send(BotEvent::Prefix(prefix));
            false
        }
        ApplicationEvent::Reply(reply) => {
            if clear_on_reply {
                let _ = tx.send(BotEvent::SessionCleared);
            }
            let _ = tx.send(BotEvent::Prefix(reply));
            false
        }
        ApplicationEvent::Cat(event) => forward_cat_event_to_tui(event, tx),
        ApplicationEvent::ResponseCompleted { message_id, text } => {
            let _ = tx.send(BotEvent::ResponseCompleted { message_id, text });
            false
        }
        ApplicationEvent::Done => true,
    }
}

fn forward_cat_event_to_tui(event: CatEvent, tx: &mpsc::UnboundedSender<BotEvent>) -> bool {
    match event {
        CatEvent::ToolDelta { id, name, delta } => {
            let _ = tx.send(BotEvent::ToolDelta { id, name, delta });
        }
        CatEvent::Text(delta) => {
            let _ = tx.send(BotEvent::Text(delta));
        }
        CatEvent::Thinking(delta) => {
            let _ = tx.send(BotEvent::Thinking(delta));
        }
        CatEvent::ToolCallStart { id, name } => {
            let _ = tx.send(BotEvent::ToolStart { id, name });
        }
        CatEvent::ToolCallArgumentsDelta { id, delta } => {
            let _ = tx.send(BotEvent::ToolArgs { id, delta });
        }
        CatEvent::ToolCall { id, name, args } => {
            let _ = tx.send(BotEvent::ToolCall {
                id,
                name,
                args: args.to_string(),
            });
        }
        CatEvent::ToolCallResult {
            id,
            name,
            args,
            result,
            success,
            elapsed_ms,
        } => {
            let _ = tx.send(BotEvent::ToolDone {
                id,
                name,
                args: args.to_string(),
                result,
                success,
                elapsed_ms,
            });
        }
        CatEvent::ToolTaskCompleted(task) => {
            let _ = tx.send(BotEvent::ToolTaskCompleted(task));
        }
        CatEvent::BackgroundTasksWaiting { count } => {
            let _ = tx.send(BotEvent::BackgroundTasksWaiting { count });
        }
        CatEvent::SubSession(event) => {
            let _ = tx.send(BotEvent::SubSession(event));
        }
        CatEvent::ContextCompaction(event) => {
            let _ = tx.send(BotEvent::ContextCompaction(event));
        }
        CatEvent::Supervisor(report) => {
            let _ = tx.send(BotEvent::SupervisorReport(report));
        }
        CatEvent::SupervisorProgress(progress) => {
            forward_supervisor_progress_to_tui_tools(&progress, tx);
            let _ = tx.send(BotEvent::SupervisorProgress(progress));
        }
        CatEvent::ToolApprovalRequested(request) => {
            let _ = tx.send(BotEvent::ApprovalRequested(request));
        }
        CatEvent::ToolApprovalUpdated(request) => {
            let _ = tx.send(BotEvent::ApprovalUpdated(request));
        }
        CatEvent::ToolApprovalResolved { request, decision } => {
            let _ = tx.send(BotEvent::ApprovalResolved { request, decision });
        }
        CatEvent::UserQuestionRequested(request) => {
            let _ = tx.send(BotEvent::UserQuestionRequested(request));
        }
        CatEvent::UserQuestionUpdated(request) => {
            let _ = tx.send(BotEvent::UserQuestionUpdated(request));
        }
        CatEvent::UserQuestionResolved { request, response } => {
            let _ = tx.send(BotEvent::UserQuestionResolved { request, response });
        }
        CatEvent::SteerInjected(event) => {
            let _ = tx.send(BotEvent::SteerInjected {
                steer_ids: event.steer_ids,
            });
        }
        CatEvent::StateUpdate(user_state) => {
            let items = bot_core::todo::todos_from_user_state(&user_state);
            let _ = tx.send(BotEvent::TodoState {
                body: format_todo_state(&items),
                latest_active: latest_active_todo_label(&items),
                has_items: !items.is_empty(),
            });
        }
        CatEvent::Stats {
            prompt_tokens,
            completion_tokens,
            max_prompt_tokens,
            elapsed_ms,
        } => {
            let _ = tx.send(BotEvent::Stats {
                prompt_tokens,
                completion_tokens,
                max_prompt_tokens,
                elapsed_ms,
            });
        }
        CatEvent::Error(error) => {
            let _ = tx.send(BotEvent::Error(error.to_string()));
        }
        CatEvent::Cancelled => {
            let _ = tx.send(BotEvent::Cancelled);
        }
        CatEvent::Done => {}
        _ => {}
    }
    false
}

fn forward_supervisor_progress_to_tui_tools(
    progress: &SupervisorTraceEvent,
    tx: &mpsc::UnboundedSender<BotEvent>,
) {
    match progress {
        SupervisorTraceEvent::ToolCallStart { id, name } => {
            let _ = tx.send(BotEvent::ToolStart {
                id: id.clone(),
                name: name.clone(),
            });
        }
        SupervisorTraceEvent::ToolCallArgumentsDelta { id, delta } => {
            let _ = tx.send(BotEvent::ToolArgs {
                id: id.clone(),
                delta: delta.clone(),
            });
        }
        SupervisorTraceEvent::ToolCall { id, name, args } => {
            let _ = tx.send(BotEvent::ToolCall {
                id: id.clone(),
                name: name.clone(),
                args: args.to_string(),
            });
        }
        SupervisorTraceEvent::ToolResult {
            id,
            name,
            args,
            result,
        } => {
            let _ = tx.send(BotEvent::ToolDone {
                id: id.clone(),
                name: name.clone(),
                args: args.to_string(),
                result: result.clone(),
                success: tool_success(result),
                elapsed_ms: 0,
            });
        }
        _ => {}
    }
}

fn supervisor_visual_status(status: &WorkflowStatus) -> ToolVisualStatus {
    match status {
        WorkflowStatus::Active => ToolVisualStatus::Running,
        WorkflowStatus::Paused => ToolVisualStatus::Neutral,
        WorkflowStatus::Completed | WorkflowStatus::Stopped => ToolVisualStatus::Success,
        WorkflowStatus::Error => ToolVisualStatus::Error,
    }
}

fn pretty_background_tool_task(task: &bot_core::ToolTaskRecord) -> PrettyToolCall {
    let result = task
        .result_preview
        .as_deref()
        .or_else(|| task.recent_output.last().map(String::as_str))
        .or(task.message.as_deref())
        .unwrap_or_default();
    let success = task.success.unwrap_or(task.status == "completed");
    PrettyToolCall::completed(
        &task.tool_call_id,
        &task.tool_name,
        &task.args,
        result,
        success,
        task.elapsed_ms.unwrap_or(0),
    )
}

fn push_or_update_current_supervisor_stream_cell(
    cells: &mut Vec<HistoryCell>,
    id: String,
    title: String,
    body: String,
    append: bool,
    status: ToolVisualStatus,
) -> usize {
    // Match the main agent streaming model: only the currently active last cell
    // is extended. If any other event inserted a cell, the next stream chunk
    // starts a fresh cell instead of rewriting older history.
    let last_index = cells.len().saturating_sub(1);
    if let Some(cell) = cells.last_mut() {
        if matches!(&cell.kind, CellKind::SupervisorStream { id: cell_id } if cell_id == &id) {
            cell.title = title;
            cell.status = status;
            if append {
                cell.append(&body);
            } else {
                cell.body = body;
            }
            return last_index;
        }
    }

    cells.push(HistoryCell::supervisor_stream(id, title, body, status));
    cells.len().saturating_sub(1)
}

fn mark_tool_cells_cancelled(cells: &mut [HistoryCell], ids: &[String], reason: &str) {
    for id in ids {
        for cell in cells
            .iter_mut()
            .filter(|cell| cell.tool_id().is_some_and(|tool_id| tool_id == id))
        {
            cell.status = ToolVisualStatus::Error;
            cell.meta = preserve_token_meta("cancelled".to_string(), &cell.meta);
            if !reason.trim().is_empty() && !cell.body.contains(reason) {
                if !cell.body.trim().is_empty() {
                    cell.body.push_str("\n\n");
                }
                cell.body.push_str(reason);
            }
        }
    }
}

fn retain_executing_tool_proposals(
    tool_args: &mut std::collections::HashMap<String, String>,
    tool_names: &mut std::collections::HashMap<String, String>,
    executing: &std::collections::HashMap<String, Instant>,
) {
    tool_args.retain(|id, _| executing.contains_key(id));
    tool_names.retain(|id, _| executing.contains_key(id));
}

fn pretty_supervisor_output(content: &str) -> String {
    let trimmed = content.trim();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return serde_json::to_string_pretty(&value).unwrap_or_else(|_| trimmed.to_string());
    }
    trimmed.to_string()
}

async fn run_tui_fork_command(
    channel: ChannelHandle,
    source_session_id: String,
    cli: CliConfig,
    tx: mpsc::UnboundedSender<BotEvent>,
) {
    let send_progress = |message: String| {
        let _ = tx.send(BotEvent::ForkProgress(message));
    };

    let channel_id = format!("fork:{}", uuid::Uuid::new_v4());
    send_progress("fork: 正在创建新 session...".to_string());
    let fork = match channel
        .fork_session(&source_session_id, &channel_id, None)
        .await
    {
        Ok(Some(fork)) => fork,
        Ok(None) => {
            send_progress(format!(
                "fork 失败: source session `{source_session_id}` not found"
            ));
            return;
        }
        Err(error) => {
            send_progress(format!("fork 失败: {error:#}"));
            return;
        }
    };

    let fork_title = fork.title.as_deref().unwrap_or("新对话").to_string();
    send_progress(format!(
        "fork: 已创建新 session。\n新 session: {}\n标题: {}\n正在复制上下文...",
        fork.id, fork_title
    ));
    send_progress("fork: 上下文复制完成，正在打开新 pane...".to_string());
    let fork_id = fork.id.clone();
    match open_tui_session_in_new_pane(&fork_id, &cli) {
        Ok(Some(kind)) => {
            send_progress(format!(
                "已 fork 当前 session，并在新的 {kind} pane 中打开。\n新 session: {}\n标题: {}",
                fork_id, fork_title
            ));
        }
        Ok(None) => {
            let _ = tx.send(BotEvent::SwitchToSession {
                session_id: fork_id.clone(),
                message: format!(
                    "已 fork 当前 session，并在当前 pane 切换到新 session。\n新 session: {}\n标题: {}",
                    fork_id, fork_title
                ),
            });
        }
        Err(error) => {
            let message = error.to_string();
            let _ = tx.send(BotEvent::SwitchToSession {
                session_id: fork_id.clone(),
                message: format!(
                    "自动打开新 pane 失败，已在当前 pane 切换到 fork session。\n新 session: {}\n标题: {}\n错误: {message}",
                    fork_id, fork_title
                ),
            });
            send_progress(format!(
                "自动打开新 pane 失败，已在当前 pane 切换到 fork session。\n错误: {message}"
            ));
        }
    }
}

async fn run_tui_new_command(
    channel: ChannelHandle,
    cli: CliConfig,
    tx: mpsc::UnboundedSender<BotEvent>,
) {
    let send_progress = |message: String| {
        let _ = tx.send(BotEvent::ForkProgress(message));
    };

    let channel_id = format!("new:{}", uuid::Uuid::new_v4());
    let title = "新对话".to_string();
    let session = match channel.resolve_session(&channel_id).await {
        Ok(session) => session,
        Err(error) => {
            send_progress(format!("new 失败: {error:#}"));
            return;
        }
    };
    if let Ok(current_workspace_dir) = current_tui_workspace_dir() {
        if let Err(error) =
            ensure_tui_session_workspace_binding(&channel, &session.id, &current_workspace_dir)
                .await
        {
            send_progress(format!("new: session cwd 绑定失败: {error:#}"));
        }
    }
    let shown_title = session.title.as_deref().unwrap_or(&title).to_string();
    send_progress(format!(
        "new: 已创建空 session。\n新 session: {}\n标题: {}\n正在打开新 pane...",
        session.id, shown_title
    ));
    let session_id = session.id.clone();
    match open_tui_session_in_new_pane(&session_id, &cli) {
        Ok(Some(kind)) => {
            send_progress(format!(
                "已创建空 session，并在新的 {kind} pane 中打开。\n新 session: {}\n标题: {}",
                session_id, shown_title
            ));
        }
        Ok(None) => {
            let _ = tx.send(BotEvent::SwitchToSession {
                session_id: session_id.clone(),
                message: format!(
                    "已创建空 session，并在当前 pane 切换过去。\n新 session: {}\n标题: {}",
                    session_id, shown_title
                ),
            });
        }
        Err(error) => {
            let message = error.to_string();
            let _ = tx.send(BotEvent::SwitchToSession {
                session_id: session_id.clone(),
                message: format!(
                    "自动打开新 pane 失败，已在当前 pane 切换到新 session。\n新 session: {}\n标题: {}\n错误: {message}",
                    session_id, shown_title
                ),
            });
            send_progress(format!(
                "自动打开新 pane 失败，已在当前 pane 切换到新 session。\n错误: {message}"
            ));
        }
    }
}

#[derive(Debug)]
enum BotEvent {
    RunStarted(RunControl),
    BackgroundTasksWaiting {
        count: usize,
    },
    SupervisorStarted,
    Prefix(String),
    Text(String),
    ResponseCompleted {
        message_id: String,
        text: String,
    },
    HandoffStarted {
        agent: String,
        queued: usize,
    },
    HandoffReply {
        agent: String,
        text: String,
    },
    HandoffFailed {
        agent: String,
        error: String,
    },
    Thinking(String),
    ToolStart {
        id: String,
        name: String,
    },
    ToolArgs {
        id: String,
        delta: String,
    },
    ToolCall {
        id: String,
        name: String,
        args: String,
    },
    ToolDone {
        id: String,
        name: String,
        args: String,
        result: String,
        success: bool,
        elapsed_ms: u64,
    },
    ToolTaskCompleted(bot_core::ToolTaskRecord),
    ToolDelta {
        id: String,
        name: String,
        delta: String,
    },
    SubSession(SubSessionEvent),
    ContextCompaction(ContextCompactionEvent),
    SupervisorProgress(SupervisorTraceEvent),
    SupervisorReport(WorkflowReport),
    Cancelled,
    TodoState {
        body: String,
        latest_active: Option<String>,
        has_items: bool,
    },
    ApprovalRequested(ToolApprovalRequest),
    ApprovalUpdated(ToolApprovalRequest),
    ApprovalResolved {
        request: ToolApprovalRequest,
        decision: ToolApprovalDecision,
    },
    UserQuestionRequested(UserQuestionRequest),
    UserQuestionUpdated(UserQuestionRequest),
    UserQuestionResolved {
        request: UserQuestionRequest,
        response: UserQuestionResponse,
    },
    SteerInjected {
        steer_ids: Vec<String>,
    },
    Stats {
        prompt_tokens: u32,
        completion_tokens: u32,
        max_prompt_tokens: u32,
        elapsed_ms: u64,
    },
    ForkProgress(String),
    SwitchToSession {
        session_id: String,
        message: String,
    },
    SessionCleared,
    Error(String),
    Done,
}

#[derive(Clone)]
struct CommandEntry {
    value: String,
    description: String,
    accepts_arguments: bool,
    searchable: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupKind {
    Command,
    File,
}

fn static_commands() -> Vec<CommandEntry> {
    [
        ("/goal ", "目标命令", true),
        ("/workflow ", "workflow 命令", true),
        ("/model ", "Model commands", true),
        ("/agent ", "agent 命令", true),
        ("/skill ", "skill 命令", true),
        ("/fork", "fork 当前 session 到新 pane", false),
        ("/new", "创建空 session 到新 pane", false),
        ("/exit", "退出 TUI", false),
        ("/quit", "退出 TUI", false),
        ("/tools", "显示当前 Agent 可用的工具", false),
        ("/tasks", "显示当前 session 后台任务", false),
        ("/tasks get ", "查看后台任务详情", true),
        ("/tasks cancel ", "取消后台任务", true),
        ("/goal status", "查看当前会话目标", false),
        ("/goal set ", "设置目标；可嵌套 /skill:<name>", true),
        ("/goal clear", "清除目标", false),
        ("/workflow status", "查看 workflow 状态", false),
        ("/workflow start ", "启动 workflow", true),
        ("/workflow stop", "停止 workflow", false),
        ("/compact", "压缩记忆", false),
        ("/clear", "清空当前 session 历史", false),
        ("/doctor", "运行诊断", false),
        ("/usage", "查询当前模型额度", false),
        ("/model status", "Show model status", false),
        ("/model list", "List model profiles", false),
        ("/model reasoning ", "Reasoning strength commands", true),
        ("/model reasoning status", "Show reasoning strength", false),
        (
            "/model reasoning list",
            "List reasoning strength names",
            false,
        ),
        (
            "/model reasoning set ",
            "Set session reasoning strength",
            true,
        ),
        (
            "/model reasoning reset",
            "Reset session reasoning strength",
            false,
        ),
        ("/model reset", "Reset session model override", false),
        ("/agent status", "显示当前 agent 状态", false),
        ("/agent list", "列出可切换 agents", false),
        ("/agent use ", "切换当前 session agent", true),
        ("/agent reset", "重置 session agent override", false),
        ("/skill list", "列出可用 skills", false),
        ("/skill status", "显示已读取 skills", false),
    ]
    .into_iter()
    .map(|(value, description, accepts_arguments)| CommandEntry {
        value: value.to_string(),
        description: description.to_string(),
        accepts_arguments,
        searchable: format!("{value} {description}"),
    })
    .collect()
}

fn reasoning_effort_menu_entries(profile: &ModelProfileConfig) -> Vec<CommandEntry> {
    ReasoningEffort::VARIANTS
        .into_iter()
        .filter(|effort| {
            *effort == ReasoningEffort::Auto
                || profile.merged_extra_options(None, Some(*effort)).is_ok()
        })
        .map(|effort| CommandEntry {
            value: format!("/model {} {}", profile.id, effort.as_str()),
            description: format!(
                "Use {} with reasoning {}",
                profile.name,
                effort.display_name()
            ),
            accepts_arguments: false,
            searchable: format!(
                "/model {} {} {} reasoning {} {}",
                profile.id,
                effort.as_str(),
                profile.name,
                effort.display_name(),
                effort.description()
            ),
        })
        .collect()
}

fn command_filter_terms(input: &str) -> Vec<String> {
    input
        .trim_start()
        .trim_start_matches('/')
        .to_lowercase()
        .split(|ch: char| ch.is_whitespace() || ch == ':')
        .filter(|term| !term.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn command_matches_filter(command: &CommandEntry, terms: &[String]) -> bool {
    let searchable = command.searchable.to_lowercase();
    terms.iter().all(|term| searchable.contains(term))
}

fn command_hierarchy_scope(input: &str) -> Option<Vec<String>> {
    let trimmed = input.trim_start();
    if !trimmed.starts_with('/')
        || trimmed.contains('\n')
        || !trimmed.chars().last().is_some_and(char::is_whitespace)
    {
        return None;
    }
    let tokens = command_value_tokens(trimmed);
    Some(tokens)
}

fn command_is_direct_child(command: &CommandEntry, scope: &[String]) -> bool {
    let tokens = command_value_tokens(&command.value);
    if tokens.len() != scope.len() + 1 {
        return false;
    }
    tokens
        .iter()
        .zip(scope.iter())
        .all(|(left, right)| left == right)
}

fn command_value_tokens(value: &str) -> Vec<String> {
    value
        .trim()
        .trim_start_matches('/')
        .split(|ch: char| ch.is_whitespace() || ch == ':')
        .map(|token| token.trim_end_matches(':').to_ascii_lowercase())
        .filter(|token| !token.is_empty())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneLaunchCommand {
    kind: &'static str,
    program: &'static str,
    args: Vec<OsString>,
}

fn open_tui_session_in_new_pane(
    session_id: &str,
    cli: &CliConfig,
) -> anyhow::Result<Option<&'static str>> {
    let tmux = std::env::var_os("TMUX").is_some();
    let zellij = std::env::var_os("ZELLIJ").is_some();
    let warp = std::env::var_os("WARP_TERMINAL_SESSION_UUID").is_some()
        || std::env::var_os("WARP_FOCUS_URL").is_some()
        || std::env::var("TERM_PROGRAM").is_ok_and(|value| value == "WarpTerminal");
    let exe = std::env::current_exe()?;

    if !tmux && !zellij && warp {
        let config_name = warp_tab_config_name(session_id);
        let config_dir = warp_tab_config_dir()?;
        std::fs::create_dir_all(&config_dir)
            .with_context(|| format!("creating {}", config_dir.display()))?;
        let config_path = config_dir.join(format!("{config_name}.toml"));
        std::fs::write(
            &config_path,
            warp_tab_config_toml(&config_name, &exe, session_id, cli),
        )
        .with_context(|| format!("writing {}", config_path.display()))?;

        let command = build_warp_open_command(&config_name);
        let status = Command::new(command.program)
            .args(&command.args)
            .status()
            .with_context(|| format!("opening Warp tab config {config_name}"))?;
        if status.success() {
            return Ok(Some(command.kind));
        }
        anyhow::bail!("{} exited with status {}", command.program, status);
    }

    let Some(command) = build_pane_launch_command(tmux, zellij, &exe, session_id, cli) else {
        return Ok(None);
    };
    let status = Command::new(command.program)
        .args(&command.args)
        .status()
        .with_context(|| format!("launching {} pane", command.kind))?;
    if status.success() {
        Ok(Some(command.kind))
    } else {
        anyhow::bail!("{} exited with status {}", command.program, status);
    }
}

fn build_pane_launch_command(
    tmux: bool,
    zellij: bool,
    exe: &Path,
    session_id: &str,
    cli: &CliConfig,
) -> Option<PaneLaunchCommand> {
    if tmux {
        let mut args = vec![OsString::from("split-window"), OsString::from("-h")];
        args.extend(tui_resume_command_args(exe, session_id, cli));
        return Some(PaneLaunchCommand {
            kind: "tmux",
            program: "tmux",
            args,
        });
    }
    if zellij {
        let mut args = vec![
            OsString::from("action"),
            OsString::from("new-pane"),
            OsString::from("--direction"),
            OsString::from("right"),
            OsString::from("--"),
        ];
        args.extend(tui_resume_command_args(exe, session_id, cli));
        return Some(PaneLaunchCommand {
            kind: "Zellij",
            program: "zellij",
            args,
        });
    }
    None
}

fn build_warp_open_command(config_name: &str) -> PaneLaunchCommand {
    let uri = format!("warp://tab_config/{config_name}");
    if cfg!(target_os = "macos") {
        PaneLaunchCommand {
            kind: "Warp",
            program: "open",
            args: vec![OsString::from(uri)],
        }
    } else if cfg!(target_os = "windows") {
        PaneLaunchCommand {
            kind: "Warp",
            program: "cmd",
            args: vec![
                OsString::from("/C"),
                OsString::from("start"),
                OsString::from(""),
                OsString::from(uri),
            ],
        }
    } else {
        PaneLaunchCommand {
            kind: "Warp",
            program: "xdg-open",
            args: vec![OsString::from(uri)],
        }
    }
}

fn tui_resume_command_args(exe: &Path, session_id: &str, cli: &CliConfig) -> Vec<OsString> {
    let mut args = vec![exe.as_os_str().to_os_string(), OsString::from("tui")];
    // TUI defaults to async; only emit an explicit mode flag when opting out.
    if !cli.async_agent {
        args.push(OsString::from("--sync"));
    }
    args.extend([
        OsString::from("resume"),
        OsString::from(session_id),
        OsString::from("--user"),
        OsString::from(cli.user_id.clone()),
        OsString::from("--name"),
        OsString::from(cli.username.clone()),
    ]);
    args
}

fn warp_tab_config_dir() -> anyhow::Result<PathBuf> {
    if cfg!(target_os = "macos") {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        return Ok(PathBuf::from(home).join(".warp").join("tab_configs"));
    }
    if cfg!(target_os = "windows") {
        let appdata = std::env::var_os("APPDATA").context("APPDATA is not set")?;
        return Ok(PathBuf::from(appdata)
            .join("warp")
            .join("Warp")
            .join("data")
            .join("tab_configs"));
    }
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .context("XDG_DATA_HOME and HOME are not set")?;
    Ok(data_home.join("warp-terminal").join("tab_configs"))
}

fn warp_tab_config_name(session_id: &str) -> String {
    let suffix = session_id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(12)
        .collect::<String>();
    if suffix.is_empty() {
        "remi_cat_fork".to_string()
    } else {
        format!("remi_cat_fork_{suffix}")
    }
}

fn warp_tab_config_toml(
    config_name: &str,
    exe: &Path,
    session_id: &str,
    cli: &CliConfig,
) -> String {
    let command = shell_join_command(&tui_resume_command_args(exe, session_id, cli));
    format!(
        "name = {}\ntitle = {}\n\n[[panes]]\nid = \"main\"\ntype = \"terminal\"\ncommands = [{}]\nis_focused = true\n",
        toml_string(&format!("Remi fork {config_name}")),
        toml_string("Remi fork"),
        toml_string(&command)
    )
}

fn shell_join_command(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| shell_quote(&arg.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote(value: &str) -> String {
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | ':' | '='))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn toml_string(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!("\"{escaped}\"")
}

fn is_tui_fork_command(command: &str) -> bool {
    command == "/fork"
}

fn is_tui_new_command(command: &str) -> bool {
    command == "/new"
}

fn is_tui_exit_command(command: &str) -> bool {
    matches!(command, "/exit" | "/quit")
}

/// Returns `true` when the TUI session should be deleted on exit.
/// Sessions that saw no user activity *and* were created fresh in this run
/// (not resumed) are considered throwaway and cleaned up automatically.
fn should_cleanup_session_on_exit(has_activity: bool, is_resume: bool) -> bool {
    !has_activity && !is_resume
}

/// Returns `true` when the *previous* session should be deleted after `/new`.
fn should_cleanup_old_session_on_switch(has_activity: bool) -> bool {
    !has_activity
}

fn wrap_text(text: &str, width: u16) -> Vec<String> {
    let width = width.max(1) as usize;
    let text = sanitize_tui_text(text);
    text.lines()
        .flat_map(|line| {
            if line.is_empty() {
                vec![String::new()]
            } else {
                textwrap::wrap(line, width)
                    .into_iter()
                    .map(|line| line.into_owned())
                    .collect::<Vec<_>>()
            }
        })
        .collect()
}

fn normalize_input_history(items: Vec<String>) -> Vec<String> {
    let mut normalized = Vec::new();
    for item in items {
        let item = item.trim().to_string();
        if item.is_empty() || normalized.last() == Some(&item) {
            continue;
        }
        normalized.push(item);
    }
    if normalized.len() > 100 {
        normalized.split_off(normalized.len() - 100)
    } else {
        normalized
    }
}

fn recall_input_history(
    input_history: &[String],
    history_index: Option<usize>,
    history_draft: Option<String>,
    current_input: &str,
    direction: isize,
) -> (Option<usize>, Option<String>, String) {
    if input_history.is_empty() {
        return (history_index, history_draft, current_input.to_string());
    }

    let draft = if direction < 0 && history_index.is_none() {
        Some(current_input.to_string())
    } else {
        history_draft
    };
    let current = history_index.unwrap_or(input_history.len());
    let next = if direction < 0 {
        current.saturating_sub(1)
    } else {
        (current + 1).min(input_history.len())
    };
    if next < input_history.len() {
        (
            Some(next),
            draft,
            input_history.get(next).cloned().unwrap_or_default(),
        )
    } else {
        (None, None, draft.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_resource_rendering_allows_paths_outside_the_workspace() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let image = root.path().join("outside.png");
        std::fs::write(&image, b"image").unwrap();
        let mut protocol = handoff_protocol();
        protocol.workspace = workspace;
        protocol.context.capabilities.images = OutputCapability::Native;
        let rendered = protocol.render("![outside](remi-resource:../outside.png)");
        assert_eq!(
            rendered,
            format!("![outside](<{}>)", image.canonicalize().unwrap().display())
        );
    }

    fn handoff_protocol() -> TuiOutputProtocol {
        let mut context = OutputProtocolContext::new("tui", "c1", "p2p", "a0");
        context.capabilities = OutputCapabilities {
            user_mentions: OutputCapability::Text,
            agent_mentions: OutputCapability::Native,
            broadcast_all: OutputCapability::Text,
            agent_handoff: true,
            ..OutputCapabilities::default()
        };
        let mut agents = HashMap::new();
        for (reference, profile_id) in [("a0", "local"), ("a1", "one"), ("a2", "two")] {
            context.entities.push(OutputEntity::new(
                reference,
                OutputEntityKind::Agent,
                profile_id,
            ));
            agents.insert(
                reference.to_string(),
                TuiMentionAgent {
                    reference: reference.to_string(),
                    profile_reference: (reference != "a0").then(|| format!("@{profile_id}")),
                    profile_id: profile_id.to_string(),
                    label: profile_id.to_string(),
                },
            );
        }
        context
            .entities
            .push(OutputEntity::new("u0", OutputEntityKind::User, "user"));
        TuiOutputProtocol {
            context,
            agents,
            workspace: PathBuf::from("/workspace"),
        }
    }

    #[test]
    fn agent_handoffs_are_fifo_deduplicated_and_exclude_self() {
        let protocol = handoff_protocol();
        let mut queue = VecDeque::new();
        let mut sequence = 1;
        enqueue_agent_handoffs(
            &mut queue,
            &protocol,
            "a0",
            None,
            &mut sequence,
            "m1".into(),
            "@[self](remi-mention:a0) @[one](remi-mention:a1) @[two](remi-mention:a2) @[one](remi-mention:a1) @[user](remi-mention:u0)".into(),
        );
        assert_eq!(
            queue
                .iter()
                .map(|handoff| handoff.target_reference.as_str())
                .collect::<Vec<_>>(),
            vec!["a1", "a2"]
        );
    }

    #[test]
    fn tui_structured_chart_uses_a_readable_data_table() {
        let mut protocol = handoff_protocol();
        protocol.context.capabilities.charts = OutputCapability::Text;
        let rendered = protocol.render("before\n```remi-chart\n{\"kind\":\"bar\",\"points\":[{\"label\":\"A\",\"value\":7}]}\n```\nafter");
        assert!(rendered.contains("A |  | 7"));
        assert!(rendered.contains("before") && rendered.contains("after"));
        assert!(!rendered.contains("remi-chart"));
    }

    #[test]
    fn tui_final_render_distinguishes_mention_kinds() {
        let protocol = handoff_protocol();
        assert_eq!(
            protocol.render(
                "@[user](remi-mention:u0) @[one](remi-mention:a1) @[所有人](remi-mention:all)"
            ),
            "**@user** `@one` **@所有人**"
        );
    }

    #[test]
    fn handoff_queue_has_no_eight_hop_protocol_limit() {
        let mut protocol = handoff_protocol();
        for index in 3..=10 {
            let reference = format!("a{index}");
            protocol.context.entities.push(OutputEntity::new(
                &reference,
                OutputEntityKind::Agent,
                &reference,
            ));
            protocol.agents.insert(
                reference.clone(),
                TuiMentionAgent {
                    reference: reference.clone(),
                    profile_reference: Some(format!("@{reference}")),
                    profile_id: reference.clone(),
                    label: reference,
                },
            );
        }
        let text = (1..=10)
            .map(|index| format!("@[a{index}](remi-mention:a{index})"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut queue = VecDeque::new();
        let mut sequence = 1;
        enqueue_agent_handoffs(
            &mut queue,
            &protocol,
            "a0",
            None,
            &mut sequence,
            "m1".into(),
            text,
        );
        assert_eq!(queue.len(), 10);
        assert_eq!(queue.back().map(|item| item.sequence), Some(10));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tui_background_tasks_do_not_require_a_local_set() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        spawn_tui_task(async move {
            let _ = tx.send("completed");
        });

        assert_eq!(rx.await.unwrap(), "completed");
    }

    #[test]
    fn composer_visual_lines_wrap_to_available_width() {
        let mut input = ComposerInput::default();
        input.insert_text("abcdef");

        let lines = composer_visual_lines(&input, 6);
        assert_eq!(rendered_lines(&lines), vec!["›  abc", "   def"]);
        assert_eq!(composer_visual_line_count(&input, 6), 2);
        assert_eq!(composer_visual_position("abcdef", 6), (1, 6));
    }

    #[test]
    fn composer_visual_position_tracks_newlines_and_wide_chars() {
        assert_eq!(composer_visual_position("你a\nb", 7), (1, 4));
        assert_eq!(composer_visual_position("你好吗", 7), (1, 5));
    }

    #[test]
    fn composer_display_expands_tabs() {
        let mut input = ComposerInput::default();
        input.insert_text("a\tb");

        assert_eq!(rendered_lines(&input.display_lines()), vec!["›  a    b"]);
        assert_eq!(composer_visual_position(&expand_tabs("a\tb"), 20), (0, 9));
    }

    #[test]
    fn static_commands_include_skill_commands() {
        let commands = static_commands();
        assert!(commands.iter().any(|command| command.value == "/fork"));
        assert!(commands.iter().any(|command| command.value == "/new"));
        assert!(commands.iter().any(|command| command.value == "/exit"));
        assert!(commands
            .iter()
            .any(|command| command.value == "/skill list"));
        assert!(commands.iter().any(|command| command.value == "/tasks"));
        assert!(!commands.iter().any(|command| command.value == "/tasks all"));
        assert!(commands
            .iter()
            .any(|command| command.value == "/tasks get "));
        assert!(commands
            .iter()
            .any(|command| command.value == "/model status"));
    }

    #[test]
    fn tui_exit_command_accepts_exit_and_quit() {
        assert!(is_tui_exit_command("/exit"));
        assert!(is_tui_exit_command("/quit"));
        assert!(!is_tui_exit_command("/exit now"));
    }

    #[test]
    fn command_filter_matches_skill_prefix_syntax() {
        let command = CommandEntry {
            value: "/skill:code-review ".to_string(),
            description: "Review code".to_string(),
            accepts_arguments: true,
            searchable: "skill code-review 技能 .agents/skills".to_string(),
        };

        let colon_terms = command_filter_terms("/skill:code");
        assert_eq!(colon_terms, vec!["skill", "code"]);
        assert!(command_matches_filter(&command, &colon_terms));

        let space_terms = command_filter_terms("/skill code");
        assert_eq!(space_terms, vec!["skill", "code"]);
        assert!(command_matches_filter(&command, &space_terms));
    }

    #[test]
    fn command_filter_matches_workflow_names() {
        let command = CommandEntry {
            value: "/review-loop ".to_string(),
            description: "启动 workflow: Review Loop".to_string(),
            accepts_arguments: true,
            searchable: "/review-loop Review Loop Verify changes workflow review-loop".to_string(),
        };

        let id_terms = command_filter_terms("/review");
        assert!(command_matches_filter(&command, &id_terms));

        let name_terms = command_filter_terms("/Review Loop");
        assert_eq!(name_terms, vec!["review", "loop"]);
        assert!(command_matches_filter(&command, &name_terms));
    }

    #[test]
    fn command_hierarchy_selects_direct_children() {
        let commands = static_commands();
        let root = commands
            .iter()
            .filter(|command| command_is_direct_child(command, &[]))
            .map(|command| command.value.as_str())
            .collect::<Vec<_>>();
        assert!(root.contains(&"/model "));
        assert!(root.contains(&"/workflow "));
        assert!(!root.contains(&"/model status"));

        let model_scope = command_hierarchy_scope("/model ").unwrap();
        let model_children = commands
            .iter()
            .filter(|command| command_is_direct_child(command, &model_scope))
            .map(|command| command.value.as_str())
            .collect::<Vec<_>>();
        assert!(model_children.contains(&"/model status"));
        assert!(model_children.contains(&"/model reasoning "));
        assert!(!model_children.contains(&"/agent status"));

        let workflow = CommandEntry {
            value: "/workflow start review-loop ".to_string(),
            description: "启动 workflow: Review Loop".to_string(),
            accepts_arguments: true,
            searchable: "/workflow start review-loop Review Loop workflow".to_string(),
        };
        let workflow_scope = command_hierarchy_scope("/workflow start ").unwrap();
        assert!(command_is_direct_child(&workflow, &workflow_scope));
        assert!(!command_is_direct_child(&workflow, &model_scope));
    }

    #[test]
    fn model_profile_menu_can_drill_down_to_reasoning_efforts() {
        let profile = ModelProfileConfig {
            id: "mimo-v2.5-pro".to_string(),
            name: "MiMo V2.5 Pro".to_string(),
            description: None,
            provider: Some("mimo".to_string()),
            model: "mimo-v2.5-pro".to_string(),
            base_url: Some("https://api.xiaomimimo.com/v1".to_string()),
            thinking: None,
            reasoning_effort: None,
            max_output_tokens: 131_072,
            context_tokens: 1_000_000,
            supports_images: false,
            legacy_short_term_tokens: None,
            overflow_bytes: 32_000,
            context_compaction: bot_core::ContextCompactionMode::Hard,
            extra_options: serde_json::Map::new(),
        };
        let profile_command = CommandEntry {
            value: format!("/model {} ", profile.id),
            description: "Model: MiMo V2.5 Pro".to_string(),
            accepts_arguments: true,
            searchable: "mimo".to_string(),
        };
        let mut commands = vec![profile_command];
        commands.extend(reasoning_effort_menu_entries(&profile));

        let model_scope = command_hierarchy_scope("/model ").unwrap();
        assert!(commands
            .iter()
            .any(|command| command_is_direct_child(command, &model_scope)
                && command.value == "/model mimo-v2.5-pro "));

        let profile_scope = command_hierarchy_scope("/model mimo-v2.5-pro ").unwrap();
        let reason_children = commands
            .iter()
            .filter(|command| command_is_direct_child(command, &profile_scope))
            .map(|command| command.value.as_str())
            .collect::<Vec<_>>();
        assert_eq!(reason_children, vec!["/model mimo-v2.5-pro auto"]);
    }

    #[test]
    fn parses_tui_fork_command() {
        assert!(is_tui_fork_command("/fork"));
        assert!(!is_tui_fork_command("/fork now"));
        assert!(!is_tui_fork_command("/new"));
    }

    #[test]
    fn parses_tui_new_command() {
        assert!(is_tui_new_command("/new"));
        assert!(!is_tui_new_command("/new now"));
        assert!(!is_tui_new_command("/fork"));
    }

    #[test]
    fn tmux_pane_launch_command_resumes_session() {
        let cli = test_async_cli_config();
        let command =
            build_pane_launch_command(true, true, Path::new("/tmp/remi-cat"), "session-1", &cli)
                .expect("tmux should be preferred");

        assert_eq!(command.kind, "tmux");
        assert_eq!(command.program, "tmux");
        assert_eq!(
            os_args_to_strings(&command.args),
            vec![
                "split-window",
                "-h",
                "/tmp/remi-cat",
                "tui",
                "resume",
                "session-1",
                "--user",
                "u1",
                "--name",
                "Alice",
            ]
        );
    }

    #[test]
    fn zellij_pane_launch_command_resumes_session() {
        let cli = test_async_cli_config();
        let command =
            build_pane_launch_command(false, true, Path::new("/tmp/remi-cat"), "session-1", &cli)
                .expect("zellij should be supported");

        assert_eq!(command.kind, "Zellij");
        assert_eq!(command.program, "zellij");
        assert_eq!(
            os_args_to_strings(&command.args),
            vec![
                "action",
                "new-pane",
                "--direction",
                "right",
                "--",
                "/tmp/remi-cat",
                "tui",
                "resume",
                "session-1",
                "--user",
                "u1",
                "--name",
                "Alice",
            ]
        );
    }

    #[test]
    fn pane_launch_command_is_absent_without_supported_multiplexer() {
        let cli = test_async_cli_config();
        assert!(build_pane_launch_command(
            false,
            false,
            Path::new("/tmp/remi-cat"),
            "session-1",
            &cli
        )
        .is_none());
    }

    #[test]
    fn warp_tab_config_runs_resume_command() {
        let cli = test_async_cli_config();
        let toml = warp_tab_config_toml(
            "remi_cat_fork_session1",
            Path::new("/tmp/remi cat"),
            "session-1",
            &cli,
        );

        assert!(toml.contains("name = \"Remi fork remi_cat_fork_session1\""));
        assert!(toml.contains("type = \"terminal\""));
        assert!(toml.contains("is_focused = true"));
        assert!(toml.contains("'/tmp/remi cat' tui resume session-1 --user u1 --name Alice"));
    }

    #[test]
    fn tui_resume_args_omit_async_flag_when_default_enabled() {
        let args = tui_resume_command_args(
            Path::new("/tmp/remi-cat"),
            "session-1",
            &test_async_cli_config(),
        );
        let rendered = os_args_to_strings(&args);

        assert_eq!(rendered[0], "/tmp/remi-cat");
        assert_eq!(rendered[1], "tui");
        assert_eq!(rendered[2], "resume");
        assert_eq!(rendered[3], "session-1");
    }

    #[test]
    fn tui_resume_args_preserve_sync_agent_flag() {
        let args =
            tui_resume_command_args(Path::new("/tmp/remi-cat"), "session-1", &test_cli_config());
        let rendered = os_args_to_strings(&args);

        assert_eq!(rendered[0], "/tmp/remi-cat");
        assert_eq!(rendered[1], "tui");
        assert_eq!(rendered[2], "--sync");
        assert_eq!(rendered[3], "resume");
        assert_eq!(rendered[4], "session-1");
    }

    #[test]
    fn input_history_recall_preserves_current_draft() {
        let history = vec![
            "/model status".to_string(),
            "plain message".to_string(),
            "/skill list".to_string(),
        ];
        let (index, draft, input) = recall_input_history(&history, None, None, "draft", -1);
        assert_eq!(index, Some(2));
        assert_eq!(draft.as_deref(), Some("draft"));
        assert_eq!(input, "/skill list");

        let (index, draft, input) = recall_input_history(&history, index, draft, "", -1);
        assert_eq!(index, Some(1));
        assert_eq!(draft.as_deref(), Some("draft"));
        assert_eq!(input, "plain message");

        let (index, draft, input) = recall_input_history(&history, index, draft, "", 1);
        assert_eq!(index, Some(2));
        assert_eq!(draft.as_deref(), Some("draft"));
        assert_eq!(input, "/skill list");

        let (index, draft, input) = recall_input_history(&history, index, draft, "", 1);
        assert_eq!(index, None);
        assert_eq!(draft, None);
        assert_eq!(input, "draft");
    }

    #[test]
    fn normalizes_command_history_like_other_input() {
        let history = normalize_input_history(vec![
            " /model status ".to_string(),
            "/model status".to_string(),
            "/skill list".to_string(),
        ]);
        assert_eq!(history, vec!["/model status", "/skill list"]);
    }

    #[test]
    fn char_boundaries_handle_utf8() {
        let text = "a你b";
        let cursor = "a你".len();
        assert_eq!(previous_char_boundary(text, cursor), 1);
        assert_eq!(next_char_boundary(text, 1), cursor);
    }

    #[test]
    fn input_line_ranges_and_char_offsets_handle_utf8() {
        let text = "ab\n你cd\nz";
        let ranges = input_line_ranges(text);
        assert_eq!(ranges, vec![(0, 2), (3, 8), (9, 10)]);
        assert_eq!(
            byte_index_for_char_offset(text, ranges[1].0, ranges[1].1, 0),
            3
        );
        assert_eq!(
            byte_index_for_char_offset(text, ranges[1].0, ranges[1].1, 1),
            6
        );
        assert_eq!(
            byte_index_for_char_offset(text, ranges[1].0, ranges[1].1, 99),
            8
        );
    }

    #[test]
    fn composer_collapses_large_paste_but_submits_full_text() {
        let paste = (0..10)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut input = ComposerInput::default();
        input.insert_text("before ");
        input.insert_paste(paste.clone());
        input.insert_text(" after");

        assert_eq!(input.to_text(), format!("before {paste} after"));
        assert!(input.display_text().contains("[pasted 10 lines,"));
        assert!(!input.display_text().contains("line 9"));
    }

    #[test]
    fn composer_keeps_short_paste_editable() {
        let mut input = ComposerInput::default();
        input.insert_paste("a\nb".to_string());

        assert_eq!(input.to_text(), "a\nb");
        assert_eq!(input.display_text(), "a\nb");
    }

    #[test]
    fn composer_collapses_more_than_three_pasted_lines() {
        let mut input = ComposerInput::default();
        input.insert_paste("a\nb\nc\nd".to_string());

        assert_eq!(input.to_text(), "a\nb\nc\nd");
        assert!(input.display_text().starts_with("[pasted 4 lines,"));
    }

    #[test]
    fn composer_moves_across_paste_as_atomic_chunk() {
        let paste = "x".repeat(PASTE_CHUNK_CHAR_THRESHOLD + 1);
        let mut input = ComposerInput::default();
        input.insert_text("a");
        input.insert_paste(paste);
        input.insert_text("b");

        input.move_home();
        input.move_right();
        let before_chunk = input.cursor;
        input.move_right();
        let after_chunk = input.cursor;
        input.move_right();

        assert_ne!(before_chunk, after_chunk);
        assert_eq!(input.cursor_display_byte(), input.display_text().len());
    }

    #[test]
    fn composer_deletes_paste_as_atomic_chunk() {
        let paste = "x".repeat(PASTE_CHUNK_CHAR_THRESHOLD + 1);
        let mut input = ComposerInput::default();
        input.insert_text("a");
        input.insert_paste(paste);
        input.insert_text("b");

        input.move_home();
        input.move_right();
        input.delete();

        assert_eq!(input.to_text(), "ab");
        assert_eq!(input.display_text(), "ab");
    }

    #[test]
    fn composer_backspace_deletes_paste_as_atomic_chunk() {
        let paste = "x".repeat(PASTE_CHUNK_CHAR_THRESHOLD + 1);
        let mut input = ComposerInput::default();
        input.insert_text("a");
        input.insert_paste(paste);
        input.insert_text("b");

        input.move_end();
        input.move_left();
        input.backspace();

        assert_eq!(input.to_text(), "ab");
        assert_eq!(input.display_text(), "ab");
    }

    #[test]
    fn composer_images_display_as_placeholder_and_submit_as_parts() {
        let mut input = ComposerInput::default();
        input.insert_text("describe ");
        input.insert_image(
            "image/png".to_string(),
            "YWJj".to_string(),
            Some("/tmp/screenshot.png"),
        );
        input.insert_text(" please");

        assert_eq!(
            input.display_text(),
            "describe [image png, 3 B, screenshot.png] please"
        );
        assert_eq!(
            input.to_text(),
            "describe [image png, 3 B, screenshot.png] please"
        );
        match input.to_content() {
            Content::Parts(parts) => {
                assert!(matches!(
                    parts.first(),
                    Some(ContentPart::Text { text }) if text == "describe "
                ));
                assert!(matches!(
                    parts.get(1),
                    Some(ContentPart::ImageBase64 { media_type, data })
                        if media_type == "image/png" && data == "YWJj"
                ));
                assert!(matches!(
                    parts.get(2),
                    Some(ContentPart::Text { text }) if text == " please"
                ));
            }
            other => panic!("expected multipart content, got {other:?}"),
        }
    }

    #[test]
    fn parses_data_url_image_paste() {
        let parts = data_url_image_parts("before data:image/png;base64,YWJj after").unwrap();

        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].media_type, "image/png");
        assert_eq!(parts[0].data, "YWJj");
    }

    #[test]
    fn shellish_tokens_unquotes_dragged_paths() {
        assert_eq!(
            shellish_tokens(r#""/tmp/a b.png" /tmp/c\ d.jpg"#),
            vec!["/tmp/a b.png", "/tmp/c d.jpg"]
        );
        assert_eq!(
            percent_decode_path("/tmp/a%20b.png"),
            "/tmp/a b.png".to_string()
        );
    }

    #[test]
    fn truncates_wide_text_with_ellipsis() {
        assert_eq!(truncate_for_width("abcdef", 4), "abc…");
        assert_eq!(truncate_for_width("你好世界", 5), "你好…");
    }

    #[test]
    fn history_gutter_has_stable_display_width() {
        for prefix in ["›", "•", "↳", "·", "?", "x", "!", "□", "Δ"] {
            assert_eq!(
                UnicodeWidthStr::width(history_gutter(prefix).as_str()),
                HISTORY_GUTTER_WIDTH as usize
            );
        }
    }

    #[test]
    fn thinking_cells_compact_blank_content_rows_but_keep_cell_spacing() {
        let main = HistoryCell::thinking("first\n\nsecond");
        let supervisor = HistoryCell::supervisor_stream(
            "supervisor-1:thinking".to_string(),
            "supervisor thinking".to_string(),
            "first\n\nsecond".to_string(),
            ToolVisualStatus::Running,
        );

        for cell in [main, supervisor] {
            let lines = cell.lines(80);
            // Two content rows plus the standard blank row separating cells.
            assert_eq!(lines.len(), 3);
        }
    }

    #[test]
    fn context_usage_uses_model_context_window() {
        assert_eq!(context_usage_percent(16_000, 0, 16_000, 128_000), Some(13));
        assert_eq!(context_usage_percent(260_000, 0, 64_000, 128_000), Some(50));
        assert_eq!(
            context_usage_percent(130_000, 0, 130_000, 128_000),
            Some(100)
        );
        assert_eq!(context_usage_percent(1, 0, 1, 0), None);
    }

    #[test]
    fn extracts_apply_patch_argument() {
        let args = serde_json::json!({
            "patch": "--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-old\n+new\n"
        })
        .to_string();
        let patch = extract_patch_arg(&args).expect("patch argument should parse");
        assert!(patch.contains("@@ -1 +1 @@"));
        assert!(patch.contains("+new"));
    }

    #[test]
    fn patch_diff_cell_renders_colored_diff_lines() {
        let cell = HistoryCell::patch_diff(
            "tool-1".to_string(),
            "--- a/file.txt\n+++ b/file.txt\n@@ -1 +1 @@\n-old\n+new\n".to_string(),
            "12ms".to_string(),
            ToolVisualStatus::Success,
        );
        let lines = cell.lines(80);
        assert!(lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content.as_ref() == "-old" && span.style.fg == Some(Color::Red))
        }));
        assert!(lines.iter().any(|line| line.spans.iter().any(|span| {
            span.content.as_ref() == "+new" && span.style.fg == Some(CODEX_GREEN)
        })));
        assert!(lines.iter().any(|line| line.spans.iter().any(|span| {
            span.content.as_ref() == "@@ -1 +1 @@" && span.style.fg == Some(CODEX_CYAN)
        })));
    }

    #[test]
    fn patch_diff_cell_lines_fit_render_width() {
        let cell = HistoryCell::patch_diff(
            "tool-1".to_string(),
            "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-\tlet old_value = \"你好🙂abcdefghijklmnopqrstuvwxyz\";\n+\tlet new_value = \"你好🙂abcdefghijklmnopqrstuvwxyz\";\n*** End Patch\n".to_string(),
            "12345ms · tokens +100p/+20c".to_string(),
            ToolVisualStatus::Success,
        );
        let width = 18_u16;
        for line in rendered_lines(&cell.lines(width)) {
            assert!(
                UnicodeWidthStr::width(line.as_str()) <= width as usize,
                "line exceeds width {width}: {line:?}"
            );
        }
    }

    #[test]
    fn assistant_cell_renders_markdown_styles() {
        let cell = HistoryCell::assistant("hello **bold** and `code`");
        let lines = cell.lines(80);
        assert!(lines.iter().any(|line| line.spans.iter().any(|span| {
            span.content.as_ref() == "bold" && span.style.add_modifier.contains(Modifier::BOLD)
        })));
        assert!(lines.iter().any(|line| line.spans.iter().any(|span| {
            span.content.as_ref() == "code" && span.style.fg == Some(Color::Yellow)
        })));
    }

    #[test]
    fn history_cells_strip_terminal_control_sequences() {
        let cells = [
            HistoryCell::user("hello\x1b[?7l wrapped"),
            HistoryCell::assistant("**ok**\x1b]0;bad\x07\u{202e}"),
            HistoryCell::tool(
                "tool-1".to_string(),
                "tool\x1b[31m".to_string(),
                "result\rb\x08\x07".to_string(),
                "meta\x1b[0m".to_string(),
                ToolVisualStatus::Success,
            ),
            HistoryCell::patch_diff(
                "patch-1".to_string(),
                "--- a\n+++ b\n+\x1b[32mnew\x1b[0m\n".to_string(),
                "1ms".to_string(),
                ToolVisualStatus::Success,
            ),
        ];

        for cell in cells {
            let rendered = rendered_text(&cell.lines(80));
            assert!(
                !contains_tui_control(&rendered),
                "rendered cell still contains controls: {rendered:?}"
            );
        }
    }

    #[test]
    fn persisted_supervisor_instruction_reloads_as_supervisor_cell() {
        let cell = history_cell(ThreadHistoryMessage {
            id: "supervisor-message-1".to_string(),
            role: "supervisor".to_string(),
            text: "Inspect the current node only.".to_string(),
            timestamp: None,
            tool_call_id: None,
            tool_calls: None,
            pretty: None,
        })
        .expect("supervisor history is visible");

        assert!(matches!(cell.kind, CellKind::SupervisorStream { .. }));
        assert_eq!(cell.title, "supervisor");
    }

    #[test]
    fn persisted_subagent_result_reloads_as_compact_sub_session_cell() {
        let pretty = PrettyToolCall::completed(
            "call-agent",
            "agent__explorer",
            &serde_json::json!({"task": "Inspect the repository"}),
            &serde_json::json!({
                "sub_session_id": "subagent:explorer-1",
                "agent": "explorer",
                "success": true,
                "final_output": "a very large report that must stay hidden"
            })
            .to_string(),
            true,
            42,
        );
        let cell = history_cell(ThreadHistoryMessage {
            id: "tool-message".to_string(),
            role: "tool".to_string(),
            text: pretty.response.clone().unwrap(),
            timestamp: None,
            tool_call_id: Some("call-agent".to_string()),
            tool_calls: None,
            pretty: Some(pretty),
        })
        .expect("subagent history is visible");

        assert!(matches!(cell.kind, CellKind::SubSession { .. }));
        assert_eq!(cell.title, "sub-agent · explorer · done");
        assert!(cell.body.contains("Inspect the repository"));
        assert!(!cell.body.contains("large report"));
    }

    #[test]
    fn composer_display_strips_controls_but_keeps_submitted_text() {
        let raw = "show\x1b[31m red\x1b[0m\nnext\x07";
        let mut input = ComposerInput::default();
        input.insert_paste(raw.to_string());

        assert_eq!(input.to_text(), raw);
        let rendered = rendered_text(&input.display_lines());
        assert!(!contains_tui_control(&rendered));
        assert!(rendered.contains("show red"));
        assert!(rendered.contains("next"));
    }

    #[test]
    fn approval_updates_reuse_one_history_cell() {
        let mut cells = Vec::new();
        upsert_approval_cell(
            &mut cells,
            HistoryCell::approval_with_title(
                "approval-1".to_string(),
                "approval · waiting".to_string(),
                "waiting".to_string(),
                ToolVisualStatus::Running,
            ),
        );
        upsert_approval_cell(
            &mut cells,
            HistoryCell::approval_with_title(
                "approval-1".to_string(),
                "approval · resolved".to_string(),
                String::new(),
                ToolVisualStatus::Success,
            ),
        );
        upsert_approval_cell(
            &mut cells,
            HistoryCell::approval_with_title(
                "approval-2".to_string(),
                "approval · waiting".to_string(),
                "other".to_string(),
                ToolVisualStatus::Running,
            ),
        );

        assert_eq!(cells.len(), 2);
        assert_eq!(cells[0].title, "approval · resolved");
        assert!(cells[0].body.is_empty());
        assert_eq!(cells[1].body, "other");
    }

    #[test]
    fn context_compaction_updates_reuse_one_history_cell() {
        let mut cells = Vec::new();
        let started = ContextCompactionEvent {
            id: "compact-1".to_string(),
            thread_id: "thread-1".to_string(),
            status: ContextCompactionStatus::Started,
            source: bot_core::ContextCompactionSource::Auto,
            compacted_messages: 4,
            remaining_messages: 3,
            before_tokens: Some(80_000),
            after_tokens: None,
            error: None,
        };
        assert!(context_compaction_cell(started.clone())
            .body
            .contains("80000"));
        let mut completed = started.clone();
        completed.status = ContextCompactionStatus::Completed;
        completed.remaining_messages = 2;
        completed.before_tokens = Some(80_000);
        completed.after_tokens = Some(42_000);
        upsert_context_compaction_cell(&mut cells, context_compaction_cell(started));
        upsert_context_compaction_cell(&mut cells, context_compaction_cell(completed));

        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].title, "context compressed");
        assert_eq!(
            cells[0].body,
            "compacted 4 messages; 2 raw messages in context; estimated tokens 80000 → 42000"
        );
        assert_eq!(cells[0].status, ToolVisualStatus::Success);
    }

    #[test]
    fn resolved_approval_cell_collapses_to_title_only() {
        let request = ToolApprovalRequest {
            id: "approval-1".to_string(),
            session_id: "session-1".to_string(),
            run_id: "run-1".to_string(),
            app_id: None,
            tool_call_id: "call-1".to_string(),
            tool_name: "fs_remove".to_string(),
            risk: bot_core::ToolRiskLevel::Medium,
            args_summary: "{\"path\":\"target/tmp\"}".to_string(),
            command_key: Some("test-command-key".to_string()),
            model_review_reason: None,
            platform: Some("tui".to_string()),
            review: Some(bot_core::ToolRiskReview {
                risk: bot_core::ToolRiskLevel::Medium,
                reason: "mutates files".to_string(),
                concerns: vec!["Deletes local data".to_string()],
                model: None,
                low_probability: None,
                requires_human_approval: false,
            }),
        };
        let pending = approval_cell(&request, "waiting", 1, None, None);
        assert!(pending.body.contains("› 2."));
        assert!(pending.body.contains("review: mutates files"));

        let resolved = approval_cell(
            &request,
            "resolved",
            1,
            None,
            Some(ToolApprovalDecision::AllowOnce),
        );
        let lines = resolved.lines(100);
        assert!(resolved.body.is_empty());
        assert_eq!(lines.len(), 2);
        assert!(lines[0].spans.iter().any(|span| {
            span.content
                .contains("approval · resolved · fs_remove · AllowOnce")
        }));
    }

    #[test]
    fn active_tool_cells_are_marked_cancelled() {
        let mut cells = vec![
            HistoryCell::tool(
                "call-1".to_string(),
                "执行 bash".to_string(),
                "$ sleep 10".to_string(),
                "12.3s".to_string(),
                ToolVisualStatus::Running,
            ),
            HistoryCell::tool(
                "call-2".to_string(),
                "读取当前时间".to_string(),
                "获取系统时间".to_string(),
                "11.9s".to_string(),
                ToolVisualStatus::Running,
            ),
        ];
        mark_tool_cells_cancelled(
            &mut cells,
            &["call-1".to_string(), "call-2".to_string()],
            "tool approval denied by user",
        );

        assert!(cells
            .iter()
            .all(|cell| cell.status == ToolVisualStatus::Error));
        assert!(cells.iter().all(|cell| cell.meta.contains("cancelled")));
        assert!(cells
            .iter()
            .all(|cell| cell.body.contains("tool approval denied by user")));
    }

    #[test]
    fn steer_discards_only_unexecuted_tool_proposals() {
        let mut args = std::collections::HashMap::from([
            ("proposal".to_string(), "{\"path\":\".\"}".to_string()),
            ("executing".to_string(), "{\"path\":\"src\"}".to_string()),
        ]);
        let mut names = std::collections::HashMap::from([
            ("proposal".to_string(), "fs_read".to_string()),
            ("executing".to_string(), "fs_read".to_string()),
        ]);
        let executing =
            std::collections::HashMap::from([("executing".to_string(), Instant::now())]);

        retain_executing_tool_proposals(&mut args, &mut names, &executing);

        assert!(!args.contains_key("proposal"));
        assert!(!names.contains_key("proposal"));
        assert!(args.contains_key("executing"));
        assert!(names.contains_key("executing"));
    }

    #[test]
    fn supervisor_state_keeps_recent_events_and_report_summary() {
        let mut state = SupervisorUiState::default();
        for index in 0..5 {
            state.push_event(SupervisorEventDisplay {
                kind: "tool_call",
                label: format!("calling tool{index}"),
                body: format!("args{index}"),
            });
        }
        assert_eq!(state.events.len(), 3);
        assert_eq!(state.events[0].label, "calling tool2");

        let report = WorkflowReport {
            workflow_id: "goal".to_string(),
            workflow_name: "Goal".to_string(),
            from_node: "review".to_string(),
            edge: Some("continue".to_string()),
            to_node: "work".to_string(),
            path_edges: Vec::new(),
            path_nodes: Vec::new(),
            status: bot_core::supervisor_workflow::WorkflowStatus::Active,
            reason: "Need another step".to_string(),
            agent_message: None,
            next_node_message: None,
            supervisor_trace: Vec::new(),
            round: 2,
            max_rounds: bot_core::supervisor_workflow::WorkflowMaxRounds::Limited(5),
            error: None,
        };
        state.apply_report(&report);
        assert_eq!(
            state.resolved_title(),
            "supervisor · Goal · review -> work · Active"
        );
        assert!(state.body().contains("transition: review -> work"));
    }

    #[test]
    fn resolved_supervisor_cell_keeps_report_body() {
        let cell = HistoryCell::supervisor(
            "supervisor-1".to_string(),
            "supervisor · Goal · review -> work · Error".to_string(),
            "transition: review -> work\nreason: failed".to_string(),
            "review -> work".to_string(),
            supervisor_visual_status(&WorkflowStatus::Error),
        );
        let lines = cell.lines(100);
        assert!(lines.len() >= 2);
        assert_eq!(cell.status, ToolVisualStatus::Error);
        assert!(lines[0]
            .spans
            .iter()
            .any(|span| span.content.contains("supervisor · Goal")));
        assert!(lines.iter().any(|line| line
            .spans
            .iter()
            .any(|span| span.content.contains("reason: failed"))));
    }

    #[test]
    fn paused_supervisor_is_not_rendered_as_running() {
        assert_eq!(
            supervisor_visual_status(&WorkflowStatus::Paused),
            ToolVisualStatus::Neutral
        );
    }

    #[test]
    fn supervisor_stream_cells_remain_separate_and_pretty_print_output() {
        let mut cells = Vec::new();

        let thinking_index = push_or_update_current_supervisor_stream_cell(
            &mut cells,
            "supervisor-1:thinking".to_string(),
            "supervisor thinking".to_string(),
            "line one\n".to_string(),
            true,
            ToolVisualStatus::Running,
        );
        let thinking_delta_index = push_or_update_current_supervisor_stream_cell(
            &mut cells,
            "supervisor-1:thinking".to_string(),
            "supervisor thinking".to_string(),
            "line two".to_string(),
            true,
            ToolVisualStatus::Running,
        );
        let output_index = push_or_update_current_supervisor_stream_cell(
            &mut cells,
            "supervisor-1:output".to_string(),
            "supervisor output".to_string(),
            "{\"target_node\"".to_string(),
            true,
            ToolVisualStatus::Running,
        );
        cells.push(HistoryCell::tool(
            "tool-1".to_string(),
            "rg".to_string(),
            "query: needle".to_string(),
            "10ms".to_string(),
            ToolVisualStatus::Success,
        ));
        let output_after_tool_index = push_or_update_current_supervisor_stream_cell(
            &mut cells,
            "supervisor-1:output".to_string(),
            "supervisor output".to_string(),
            " after tool".to_string(),
            true,
            ToolVisualStatus::Running,
        );
        let next_thinking_index = push_or_update_current_supervisor_stream_cell(
            &mut cells,
            "supervisor-1:thinking".to_string(),
            "supervisor thinking".to_string(),
            "next phase".to_string(),
            true,
            ToolVisualStatus::Running,
        );
        let final_output_index = push_or_update_current_supervisor_stream_cell(
            &mut cells,
            "supervisor-1:output".to_string(),
            "supervisor output".to_string(),
            pretty_supervisor_output("{\"target_node\":\"done\",\"reason\":\"ok\"}"),
            false,
            ToolVisualStatus::Success,
        );
        cells.push(HistoryCell::supervisor(
            "supervisor-1".to_string(),
            "supervisor · Plan Code Test · code -> done · Completed".to_string(),
            "transition: code -> done\nreason: ok".to_string(),
            "code -> done".to_string(),
            ToolVisualStatus::Success,
        ));

        assert_eq!(thinking_index, 0);
        assert_eq!(thinking_delta_index, 0);
        assert_eq!(output_index, 1);
        assert_eq!(output_after_tool_index, 3);
        assert_eq!(next_thinking_index, 4);
        assert_eq!(final_output_index, 5);
        assert_eq!(cells.len(), 7);
        assert!(matches!(cells[0].kind, CellKind::SupervisorStream { .. }));
        assert!(matches!(cells[1].kind, CellKind::SupervisorStream { .. }));
        assert!(matches!(cells[2].kind, CellKind::Tool { .. }));
        assert!(matches!(cells[3].kind, CellKind::SupervisorStream { .. }));
        assert!(matches!(cells[4].kind, CellKind::SupervisorStream { .. }));
        assert!(matches!(cells[5].kind, CellKind::SupervisorStream { .. }));
        assert!(matches!(cells[6].kind, CellKind::Supervisor { .. }));
        assert_eq!(cells[0].body, "line one\nline two");
        assert_eq!(cells[1].body, "{\"target_node\"");
        assert_eq!(cells[3].body, " after tool");
        assert_eq!(cells[4].body, "next phase");
        assert!(cells[5].body.contains("\"target_node\": \"done\""));
        assert!(cells[5].body.contains('\n'));
        assert_eq!(cells[5].status, ToolVisualStatus::Success);
    }

    #[test]
    fn supervisor_tool_result_forwards_args_for_pretty_printing() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let progress = SupervisorTraceEvent::ToolResult {
            id: "call-1".to_string(),
            name: "rg".to_string(),
            args: serde_json::json!({"query": "needle"}),
            result: "src/lib.rs:1:needle".to_string(),
        };

        forward_supervisor_progress_to_tui_tools(&progress, &tx);
        let event = rx.try_recv().expect("tool event should be forwarded");

        match event {
            BotEvent::ToolDone {
                id,
                name,
                args,
                result,
                success,
                ..
            } => {
                assert_eq!(id, "call-1");
                assert_eq!(name, "rg");
                assert_eq!(args, "{\"query\":\"needle\"}");
                assert_eq!(result, "src/lib.rs:1:needle");
                assert!(success);
            }
            other => panic!("expected ToolDone, got {other:?}"),
        }
    }

    #[test]
    fn parses_and_formats_tool_metadata() {
        assert_eq!(format_elapsed(42), "42ms");
        assert_eq!(format_elapsed(1250), "1.2s");
        assert_eq!(format_elapsed(90_000), "1m30s");
        assert_eq!(format_elapsed(970_000), "16m10s");
        assert_eq!(format_elapsed(5_400_000), "1h30m");
        assert_eq!(format_elapsed(172_800_000), "2d00h");
        assert_eq!(parse_tool_args("").unwrap(), empty_tool_args());
        assert_eq!(
            parse_tool_args("{\"command\":\"cargo test\"}")
                .unwrap()
                .get("command")
                .and_then(|value| value.as_str()),
            Some("cargo test")
        );
    }

    #[test]
    fn tool_body_truncates_response_summaries() {
        let result = "x".repeat(MAX_TOOL_BODY_CHARS + 80);
        let pretty = PrettyToolCall::completed(
            "call-1",
            "unknown_tool",
            &empty_tool_args(),
            &result,
            true,
            10,
        );
        let body = tool_body(&pretty);
        assert!(body.chars().count() <= MAX_TOOL_BODY_CHARS);
        assert!(body.ends_with('…'));
        assert_ne!(body, result);
    }

    #[test]
    fn tool_body_omits_bash_output_preview() {
        let pretty = PrettyToolCall::completed(
            "call-1",
            "bash",
            &serde_json::json!({"command":"cargo test"}),
            "one\ntwo\nthree\nfour\n",
            true,
            10,
        );
        let body = tool_body(&pretty);

        assert_eq!(body, "$ cargo test");
        assert!(!body.contains("four"));
    }

    #[test]
    fn bash_tool_renders_command_in_one_row() {
        let cell = HistoryCell::tool(
            "bash-1".to_string(),
            "执行 bash".to_string(),
            "$ echo ok".to_string(),
            "42ms".to_string(),
            ToolVisualStatus::Success,
        );
        let lines = cell.lines(80);
        assert_eq!(lines.len(), 2);
        assert!(rendered_text(&lines).contains("执行 bash $ echo ok"));
    }

    #[test]
    fn tool_body_preserves_ssh_summary_lines() {
        let pretty = PrettyToolCall::completed(
            "call-1",
            "ssh",
            &serde_json::json!({"host":"example.com","command":"uptime"}),
            "up 10 days\nload 0.1\n",
            true,
            10,
        );
        let body = tool_body(&pretty);
        assert!(body.contains("ssh example.com $ uptime\n输出 2 行:\nup 10 days"));
    }

    #[test]
    fn background_tasks_use_the_same_semantic_formatter() {
        let task = bot_core::ToolTaskRecord {
            task_id: "task-1".to_string(),
            thread_id: "thread-1".to_string(),
            run_id: "run-1".to_string(),
            app_id: None,
            tool_call_id: "call-1".to_string(),
            tool_name: "fs_read".to_string(),
            args: serde_json::json!({"path":"src/lib.rs"}),
            status: "completed".to_string(),
            background: true,
            started_at: "2026-07-15T00:00:00Z".to_string(),
            completed_at: Some("2026-07-15T00:00:01Z".to_string()),
            elapsed_ms: Some(1_000),
            success: Some(true),
            result_preview: Some("content".to_string()),
            recent_output: Vec::new(),
            message: None,
            notify_on_finish: false,
            notification_delivered: true,
        };

        let pretty = pretty_background_tool_task(&task);
        assert_eq!(pretty.title, "查看 src/lib.rs");
        assert!(pretty.summary.contains("已读取 src/lib.rs"));
    }

    #[test]
    fn stream_events_merge_consecutive_output_blocks() {
        let mut body = String::new();
        append_stream_event(&mut body, "output\nhello ");
        append_stream_event(&mut body, "output\nworld");
        append_stream_event(&mut body, "thinking\nnext");

        assert_eq!(body, "output\nhello world\n\nthinking\nnext");
    }

    #[test]
    fn stream_events_merge_tool_argument_deltas_by_call_id() {
        let mut body = String::new();
        append_stream_event(&mut body, "tool args: call_1\n{");
        append_stream_event(&mut body, "tool args: call_1\n\"");
        append_stream_event(&mut body, "tool args: call_1\npath");
        append_stream_event(&mut body, "tool args: call_1\n\":\"");
        append_stream_event(&mut body, "tool args: call_1\nmemory");
        append_stream_event(&mut body, "tool args: call_1\n\"}");
        append_stream_event(&mut body, "tool call: fs_ls\ncall_id: call_2");

        assert_eq!(
            body,
            "tool args: call_1\n{\"path\":\"memory\"}\n\ntool call: fs_ls\ncall_id: call_2"
        );
    }

    #[test]
    fn stream_events_do_not_duplicate_tool_call_start() {
        let mut body = String::new();
        append_stream_event(&mut body, "tool call: fs_ls\ncall_id: call_1");
        append_stream_event(&mut body, "tool args: call_1\n{\"path\":\".\"}");
        append_stream_event(&mut body, "tool call: fs_ls\ncall_id: call_1");
        append_stream_event(&mut body, "tool result: fs_ls\ncall_id: call_1\nok");

        assert_eq!(body.matches("tool call: fs_ls").count(), 1);
        assert_eq!(
            body,
            "tool call: fs_ls\ncall_id: call_1\n\ntool args: call_1\n{\"path\":\".\"}\n\ntool result: fs_ls\ncall_id: call_1\nok"
        );
    }

    #[test]
    fn sub_session_format_preserves_hierarchy_context() {
        let event = SubSessionEvent::new(
            "parent-tool-call",
            remi_agentloop::prelude::ThreadId("thread-1234567890".to_string()),
            remi_agentloop::prelude::RunId("run-1234567890".to_string()),
            "coder",
            Some("Coder Agent".to_string()),
            2,
            ProtocolEvent::RunStart {
                thread_id: "thread-1234567890".to_string(),
                run_id: "run-1234567890".to_string(),
                metadata: None,
            },
        );

        assert_eq!(format_sub_session_title(&event), "    sub-agent · coder");
        let meta = format_sub_session_meta(&event);
        assert!(meta.contains("depth 2"));
        assert!(meta.contains("parent parent-tool…"));
        assert!(meta.contains("thread thread-1234…"));
        assert_eq!(sub_session_input(&event).as_deref(), Some("Coder Agent"));
        assert!(format_sub_session_event(&event).is_none());
    }

    #[test]
    fn sub_session_cell_id_is_stable_across_poll_runs() {
        let base = |run_id: &str| {
            SubSessionEvent::new(
                "parent-tool-call",
                remi_agentloop::prelude::ThreadId("thread-1".to_string()),
                remi_agentloop::prelude::RunId(run_id.to_string()),
                "acp",
                Some("Codex ACP".to_string()),
                1,
                ProtocolEvent::RunStart {
                    thread_id: "thread-1".to_string(),
                    run_id: run_id.to_string(),
                    metadata: None,
                },
            )
        };

        assert_eq!(
            sub_session_id(&base("run-1")),
            sub_session_id(&base("run-2"))
        );
    }

    #[test]
    fn repeated_named_subagent_runs_get_distinct_cell_ids() {
        let event = |run_id: &str| {
            SubSessionEvent::new(
                "parent-tool-call",
                remi_agentloop::prelude::ThreadId("subagent:explorer:research".to_string()),
                remi_agentloop::prelude::RunId(run_id.to_string()),
                "explorer",
                Some("Research".to_string()),
                0,
                ProtocolEvent::RunStart {
                    thread_id: "subagent:explorer:research".to_string(),
                    run_id: run_id.to_string(),
                    metadata: None,
                },
            )
        };

        let first = sub_session_id(&event("run-1"));
        let second = sub_session_id(&event("run-2"));
        assert_ne!(first, second);
        assert_eq!(first, "subagent:explorer:research::run:run-1");
        assert_eq!(second, "subagent:explorer:research::run:run-2");
    }

    #[test]
    fn sub_session_status_and_kind_are_persistable() {
        let acp = SubSessionEvent::new(
            "parent-tool-call",
            remi_agentloop::prelude::ThreadId("thread-1".to_string()),
            remi_agentloop::prelude::RunId("run-1".to_string()),
            "acp",
            Some("Codex ACP".to_string()),
            1,
            ProtocolEvent::RunStart {
                thread_id: "thread-1".to_string(),
                run_id: "run-1".to_string(),
                metadata: None,
            },
        );
        let agent = SubSessionEvent::new(
            "parent-tool-call",
            remi_agentloop::prelude::ThreadId("thread-2".to_string()),
            remi_agentloop::prelude::RunId("run-1".to_string()),
            "coder",
            None,
            1,
            ProtocolEvent::Error {
                message: "failed".to_string(),
                code: None,
            },
        );

        assert_eq!(sub_session_kind(&acp), SubSessionKind::Acp);
        assert_eq!(sub_session_kind(&agent), SubSessionKind::Agent);
        assert_eq!(sub_session_status_label(acp.event.as_ref()), "running");
        assert_eq!(sub_session_status_label(agent.event.as_ref()), "error");
    }

    #[test]
    fn sub_session_events_convert_to_child_history_messages() {
        let base = |event| {
            SubSessionEvent::new(
                "parent-tool-call",
                remi_agentloop::prelude::ThreadId("thread-1".to_string()),
                remi_agentloop::prelude::RunId("run-1".to_string()),
                "coder",
                Some("Investigate issue".to_string()),
                1,
                event,
            )
        };

        let start_messages = sub_session_history_messages(&base(ProtocolEvent::RunStart {
            thread_id: "thread-1".to_string(),
            run_id: "run-1".to_string(),
            metadata: None,
        }));
        assert_eq!(start_messages.len(), 1);
        assert_eq!(
            start_messages[0].content.text_content(),
            "Investigate issue"
        );

        let output_messages = sub_session_history_messages(&base(ProtocolEvent::Delta {
            content: "progress".to_string(),
            role: None,
        }));
        assert_eq!(output_messages.len(), 1);
        assert_eq!(output_messages[0].content.text_content(), "progress");

        let tool_messages = sub_session_history_messages(&base(ProtocolEvent::ToolResult {
            id: "tool-1".to_string(),
            name: "bash".to_string(),
            result: "ok".to_string(),
        }));
        assert!(tool_messages.is_empty());

        let done_messages = sub_session_history_messages(&base(ProtocolEvent::Custom {
            event_type: "sub_session_done".to_string(),
            extra: serde_json::json!({ "final_output": "final answer" }),
        }));
        assert_eq!(done_messages[0].content.text_content(), "final answer");
    }

    #[tokio::test]
    async fn acp_sub_session_event_log_round_trips_structured_events() {
        let dir = std::env::temp_dir().join(format!("remi-tui-acp-log-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let event = SubSessionEvent::new(
            "call-acp",
            remi_agentloop::prelude::ThreadId("acp-sub-1".to_string()),
            remi_agentloop::prelude::RunId("run-acp-1".to_string()),
            "acp",
            Some("Codex ACP".to_string()),
            1,
            ProtocolEvent::ToolCallStart {
                id: "tool-1".to_string(),
                name: "bash".to_string(),
            },
        );

        append_sub_session_event_log(&dir, "child-session", &event)
            .await
            .unwrap();
        let raw = tokio::fs::read_to_string(sub_session_event_log_path(&dir, "child-session"))
            .await
            .unwrap();
        let restored: SubSessionEvent = serde_json::from_str(raw.trim()).unwrap();

        assert_eq!(restored.agent_name, "acp");
        assert_eq!(restored.sub_thread_id.0, "acp-sub-1");
        assert_eq!(restored.sub_run_id.0, "run-acp-1");
        assert!(matches!(
            restored.event.as_ref(),
            ProtocolEvent::ToolCallStart { name, .. } if name == "bash"
        ));
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn reopening_sub_session_replays_tools_and_retains_direct_followup_after_multiple_pages()
    {
        use crate::application::{ApplicationBuilder, ChannelConfig};
        use axum::routing::post;
        use remi_agentloop::prelude::{RunId, ThreadId};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().route("/v1/chat/completions", post(|| async {
                ([("content-type", "text/event-stream")], "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"CONTINUED_REPLY\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            }))).await.unwrap();
        });
        let directory = tempfile::tempdir().unwrap();
        let model = bot_core::ModelProfileConfig {
            id: "replay-test".into(),
            name: "Replay test".into(),
            model: "mock".into(),
            base_url: Some(format!("http://{address}/v1")),
            provider: Some("openai".into()),
            thinking: None,
            reasoning_effort: None,
            max_output_tokens: 1024,
            context_tokens: 16_384,
            supports_images: false,
            legacy_short_term_tokens: None,
            overflow_bytes: 16_384,
            context_compaction: bot_core::ContextCompactionMode::Off,
            description: None,
            extra_options: serde_json::Map::new(),
        };
        let agent = AgentProfile {
            id: "default".into(),
            name: "Default".into(),
            description: String::new(),
            model: Some("mock".into()),
            base_url: None,
            models: AgentModelBindings::default(),
            tools: Vec::new(),
            delegates: Vec::new(),
            max_turns: Some(2),
            persistent_sessions: true,
            system_prompt: "Reply briefly.".into(),
        };
        let application = ApplicationBuilder::new(directory.path())
            .workspace(directory.path())
            .default_model("replay-test")
            .model_profile(model)
            .agent_profile(agent)
            .credentials(std::collections::BTreeMap::from([(
                "OPENAI_API_KEY".into(),
                "test".into(),
            )]))
            .discover_hooks(false)
            .include_default_skills(false)
            .file_skills(false)
            .spawn()
            .await
            .unwrap();
        let channel = application.handle().channel(ChannelConfig::new("tui"));
        let parent = channel.resolve_session("parent").await.unwrap();
        let child_event = |protocol| {
            SubSessionEvent::new(
                "parent-tool",
                ThreadId("child".into()),
                RunId("run".into()),
                "default",
                Some("display title".into()),
                1,
                protocol,
            )
        };
        let child_id = channel
            .record_sub_session(
                &parent.id,
                child_event(ProtocolEvent::RunStart {
                    thread_id: "child".into(),
                    run_id: "run".into(),
                    metadata: Some(serde_json::json!({"input":"Actual child task"})),
                }),
            )
            .await
            .unwrap();
        for _ in 0..257 {
            channel
                .record_sub_session(
                    &parent.id,
                    child_event(ProtocolEvent::ThinkingEnd {
                        content: String::new(),
                    }),
                )
                .await
                .unwrap();
        }
        for event in [
            ProtocolEvent::ToolCallStart {
                id: "read".into(),
                name: "fs_read".into(),
            },
            ProtocolEvent::ToolResult {
                id: "read".into(),
                name: "fs_read".into(),
                result: "contents".into(),
            },
            ProtocolEvent::Delta {
                content: "ORIGINAL_REPLY".into(),
                role: None,
            },
            ProtocolEvent::Custom {
                event_type: "sub_session_done".into(),
                extra: serde_json::json!({"final_output":"ORIGINAL_REPLY"}),
            },
        ] {
            channel
                .record_sub_session(&parent.id, child_event(event))
                .await
                .unwrap();
        }
        let mut run = channel
            .run(RunRequest::text(
                &child_id,
                "Continue the child conversation",
            ))
            .await
            .unwrap();
        while tokio::time::timeout(std::time::Duration::from_secs(10), run.recv())
            .await
            .unwrap()
            .is_some()
        {}
        let app = TuiApp::new(channel, test_cli_config(), child_id).await;
        let users = app
            .cells
            .iter()
            .filter(|cell| matches!(cell.kind, CellKind::User))
            .map(|cell| cell.body.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            users,
            ["Actual child task", "Continue the child conversation"]
        );
        let text = app
            .cells
            .iter()
            .filter(|cell| matches!(cell.kind, CellKind::Assistant))
            .map(|cell| cell.body.as_str())
            .collect::<Vec<_>>();
        assert_eq!(text, ["ORIGINAL_REPLY", "CONTINUED_REPLY"]);
        assert!(app.cells.iter().any(|cell| cell.tool_id() == Some("read")));
        assert!(app.sub_session_event_log_lines > 256);
        drop(app);
        application.shutdown().await.unwrap();
        server.abort();
    }

    #[test]
    fn interrupt_requested_system_cell_is_not_duplicated() {
        let mut requested = false;
        let mut cells = Vec::new();

        assert!(push_interrupt_requested_once(&mut requested, &mut cells));
        assert!(!push_interrupt_requested_once(&mut requested, &mut cells));

        let count = cells
            .iter()
            .filter(|cell| cell.title == "system" && cell.body == "Interrupt requested.")
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn sub_session_parent_summary_hides_model_output() {
        let base = |event| {
            SubSessionEvent::new(
                "parent-tool-call",
                remi_agentloop::prelude::ThreadId("thread-1".to_string()),
                remi_agentloop::prelude::RunId("run-1".to_string()),
                "coder",
                None,
                1,
                event,
            )
        };

        assert!(format_sub_session_event(&base(ProtocolEvent::Delta {
            content: "streaming text".to_string(),
            role: None,
        }))
        .is_none());
        assert!(format_sub_session_event(&base(ProtocolEvent::ThinkingStart)).is_none());
        assert!(
            format_sub_session_event(&base(ProtocolEvent::ToolCallStart {
                id: "call-1".to_string(),
                name: "fs_ls".to_string(),
            }))
            .is_some_and(|body| body.contains("tool call: fs_ls"))
        );
        assert_eq!(
            format_sub_session_event(&base(ProtocolEvent::Custom {
                event_type: "sub_session_done".to_string(),
                extra: serde_json::json!({ "final_output": "final answer" }),
            }))
            .as_deref(),
            Some("done")
        );
    }

    #[test]
    fn sub_session_state_prints_input_and_latest_three_tools() {
        let mut state = SubSessionUiState::from_event(&SubSessionEvent::new(
            "parent-tool-call",
            remi_agentloop::prelude::ThreadId("thread-1".to_string()),
            remi_agentloop::prelude::RunId("run-1".to_string()),
            "explorer",
            Some("Explore this workspace in detail".to_string()),
            1,
            ProtocolEvent::RunStart {
                thread_id: "thread-1".to_string(),
                run_id: "run-1".to_string(),
                metadata: None,
            },
        ));
        for index in 0..5 {
            state.upsert_tool(SubToolDisplay {
                id: format!("call-{index}"),
                title: format!("查看目录 path-{index}"),
                summary: format!("列出 {index} 项"),
                status: ToolVisualStatus::Success,
            });
            let tool = state.tools.last().expect("tool just inserted").clone();
            state.upsert_activity(SubSessionActivity::from_tool(
                &format!("call-{index}"),
                &tool,
            ));
        }

        assert_eq!(
            state.title(),
            " sub-agent · explorer · calling 5 tools · running"
        );
        let body = state.body();
        assert!(body.contains(" input: Explore this workspace in detail"));
        assert!(!body.contains("path-1"));
        assert!(body.contains("path-2"));
        assert!(body.contains("path-4"));
    }

    #[test]
    fn sub_session_parent_body_does_not_print_final_output() {
        let mut state = SubSessionUiState::from_event(&SubSessionEvent::new(
            "parent-tool-call",
            remi_agentloop::prelude::ThreadId("thread-1".to_string()),
            remi_agentloop::prelude::RunId("run-1".to_string()),
            "explorer",
            Some("Explore".to_string()),
            0,
            ProtocolEvent::RunStart {
                thread_id: "thread-1".to_string(),
                run_id: "run-1".to_string(),
                metadata: None,
            },
        ));
        state.done = true;
        state.final_output = Some("final answer".to_string());

        let body = state.body();
        assert!(!body.contains("final answer"));
        assert!(body.contains("input: Explore"));
    }

    #[test]
    fn formats_todo_state_for_tui_card() {
        let items = vec![
            bot_core::todo::TodoItem {
                id: 1,
                content: "Draft release notes".to_string(),
                description: Some("Include migration notes".to_string()),
                done: false,
                batch_id: Some(7),
                batch_title: Some("Release".to_string()),
                batch_index: Some(0),
            },
            bot_core::todo::TodoItem {
                id: 2,
                content: "Ship".to_string(),
                description: None,
                done: true,
                batch_id: None,
                batch_title: None,
                batch_index: None,
            },
        ];
        let rendered = format_todo_state(&items);
        assert!(rendered.contains("[ ] #1 Draft release notes · Release"));
        assert!(rendered.contains("Include migration notes"));
        assert!(rendered.contains("[x] #2 Ship"));
    }

    #[test]
    fn latest_active_todo_label_uses_first_unfinished_item() {
        let items = vec![
            bot_core::todo::TodoItem {
                id: 1,
                content: "Draft release notes".to_string(),
                description: None,
                done: true,
                batch_id: Some(7),
                batch_title: Some("Release".to_string()),
                batch_index: Some(0),
            },
            bot_core::todo::TodoItem {
                id: 2,
                content: "Ship".to_string(),
                description: None,
                done: true,
                batch_id: None,
                batch_title: None,
                batch_index: None,
            },
            bot_core::todo::TodoItem {
                id: 3,
                content: "Verify install".to_string(),
                description: None,
                done: false,
                batch_id: Some(7),
                batch_title: Some("Release".to_string()),
                batch_index: Some(1),
            },
            bot_core::todo::TodoItem {
                id: 4,
                content: "Publish release".to_string(),
                description: None,
                done: false,
                batch_id: Some(7),
                batch_title: Some("Release".to_string()),
                batch_index: Some(2),
            },
        ];

        assert_eq!(
            latest_active_todo_label(&items).as_deref(),
            Some("todo #3 Verify install · Release")
        );
    }

    #[test]
    fn compact_workspace_label_uses_final_path_component() {
        assert_eq!(compact_workspace_label("/home/skye/remi-cat"), "remi-cat");
        assert_eq!(compact_workspace_label("/"), "/");
        assert_eq!(compact_workspace_label(""), ".");
    }

    #[test]
    fn per_cell_token_meta_is_omitted() {
        let mut cell = HistoryCell::assistant("hello");
        append_token_meta(
            &mut cell,
            TokenDelta {
                prompt_tokens: 12,
                completion_tokens: 3,
            },
        );

        assert!(cell.meta.is_empty());
    }

    #[test]
    fn tool_meta_replacement_omits_prior_token_meta() {
        let meta = preserve_token_meta("120ms".to_string(), "tokens +12p/+3c");
        assert_eq!(meta, "120ms");
    }

    #[test]
    fn preprocessing_depth_constant_remains_available() {
        assert!(crate::MAX_COMMAND_PREPROCESS_DEPTH >= 1);
        assert_eq!(crate::CLI_CHANNEL, "cli");
        assert_eq!(crate::CLI_USERNAME, "local-user");
    }

    #[test]
    fn default_tui_start_uses_fresh_channel_id() {
        let first = tui_start_channel_id(crate::CLI_CHAT_ID);
        let second = tui_start_channel_id(crate::CLI_CHAT_ID);

        assert!(first.starts_with("tui:"));
        assert!(second.starts_with("tui:"));
        assert_ne!(first, second);
        assert_eq!(tui_start_channel_id("desk"), "desk");
    }

    fn test_session(
        id: &str,
        platform: &str,
        channel_id: &str,
        updated_at: &str,
        workspace_dir: Option<&str>,
    ) -> Session {
        let mut metadata = serde_json::Map::new();
        if let Some(workspace_dir) = workspace_dir {
            metadata.insert(
                TUI_WORKSPACE_DIR_METADATA_KEY.to_string(),
                serde_json::Value::String(workspace_dir.to_string()),
            );
        }
        Session {
            id: id.to_string(),
            channel_binding: ChannelBinding {
                platform: platform.to_string(),
                channel_id: channel_id.to_string(),
            },
            root_agent_id: "default".to_string(),
            title: Some(format!("Session {id}")),
            metadata,
            sub_sessions: Vec::new(),
            created_at: updated_at.to_string(),
            updated_at: updated_at.to_string(),
        }
    }

    fn test_model(id: &str, context_tokens: u32) -> ModelProfileConfig {
        ModelProfileConfig {
            id: id.to_string(),
            name: id.to_string(),
            model: id.to_string(),
            base_url: None,
            thinking: None,
            reasoning_effort: None,
            max_output_tokens: 1024,
            context_tokens,
            supports_images: false,
            legacy_short_term_tokens: None,
            overflow_bytes: 1024,
            context_compaction: bot_core::ContextCompactionMode::Hard,
            description: None,
            provider: None,
            extra_options: serde_json::Map::new(),
        }
    }

    fn test_agent(id: &str, primary_model: Option<&str>) -> AgentProfile {
        AgentProfile {
            id: id.to_string(),
            name: id.to_string(),
            description: String::new(),
            model: None,
            base_url: None,
            models: AgentModelBindings {
                primary: primary_model.map(str::to_string),
                helper: None,
                vision: None,
            },
            tools: Vec::new(),
            delegates: Vec::new(),
            max_turns: None,
            persistent_sessions: true,
            system_prompt: String::new(),
        }
    }

    #[test]
    fn tui_status_uses_runtime_default_instead_of_first_catalog_model() {
        let catalog = ApplicationCatalog {
            default_model_profile_id: Some("local-qwen".to_string()),
            models: vec![
                test_model("deepseek", 128_000),
                test_model("local-qwen", 65_536),
            ],
            agents: vec![test_agent("default", None)],
            ..ApplicationCatalog::default()
        };
        assert_eq!(
            effective_tui_model_status(&catalog, None),
            ("default".to_string(), "local-qwen".to_string(), 65_536)
        );
        let mut session = test_session("session", TUI_CHANNEL, "tui:1", "now", None);
        session.metadata.insert(
            SESSION_MODEL_PROFILE_METADATA_KEY.to_string(),
            serde_json::json!("removed-model"),
        );
        assert_eq!(
            effective_tui_model_status(&catalog, Some(&session)),
            ("default".to_string(), "local-qwen".to_string(), 65_536)
        );
    }

    #[test]
    fn tui_status_uses_session_agent_and_model_overrides() {
        let catalog = ApplicationCatalog {
            models: vec![
                test_model("deepseek", 64_000),
                test_model("mimo", 1_000_000),
            ],
            agents: vec![
                test_agent("coder", Some("deepseek")),
                test_agent("default", None),
            ],
            ..ApplicationCatalog::default()
        };
        let mut session = test_session("session", TUI_CHANNEL, "tui:1", "now", None);
        session.metadata.insert(
            SESSION_AGENT_ID_METADATA_KEY.to_string(),
            serde_json::json!("default"),
        );
        session.metadata.insert(
            SESSION_MODEL_PROFILE_METADATA_KEY.to_string(),
            serde_json::json!("mimo"),
        );

        assert_eq!(
            effective_tui_model_status(&catalog, Some(&session)),
            ("default".to_string(), "mimo".to_string(), 1_000_000)
        );
    }

    #[test]
    fn tui_status_uses_agent_primary_model_without_session_override() {
        let catalog = ApplicationCatalog {
            models: vec![
                test_model("default-model", 64_000),
                test_model("coder-model", 128_000),
            ],
            agents: vec![test_agent("coder", Some("coder-model"))],
            ..ApplicationCatalog::default()
        };
        let mut session = test_session("session", TUI_CHANNEL, "tui:1", "now", None);
        session.root_agent_id = "coder".to_string();

        assert_eq!(
            effective_tui_model_status(&catalog, Some(&session)),
            ("coder".to_string(), "coder-model".to_string(), 128_000)
        );
    }

    #[test]
    fn resume_sessions_for_workspace_filters_to_current_tui_sessions_and_legacy() {
        let current_workspace = PathBuf::from("/repo/current");
        let sessions = vec![
            test_session(
                "current-old",
                TUI_CHANNEL,
                "tui:1",
                "2026-01-01T00:00:00Z",
                Some("/repo/current"),
            ),
            test_session(
                "other-workspace",
                TUI_CHANNEL,
                "tui:2",
                "2026-01-04T00:00:00Z",
                Some("/repo/other"),
            ),
            test_session("legacy", TUI_CHANNEL, "tui:3", "2026-01-03T00:00:00Z", None),
            test_session(
                "web",
                "web",
                "web:1",
                "2026-01-05T00:00:00Z",
                Some("/repo/current"),
            ),
            test_session(
                "current-new",
                TUI_CHANNEL,
                "tui:4",
                "2026-01-02T00:00:00Z",
                Some("/repo/current"),
            ),
        ];

        let ids = resume_sessions_for_workspace(sessions, &current_workspace)
            .into_iter()
            .map(|session| session.id)
            .collect::<Vec<_>>();

        assert_eq!(ids, vec!["current-new", "current-old", "legacy"]);
    }

    #[test]
    fn resume_workspace_mismatch_only_reports_different_bound_workspace() {
        let current_workspace = PathBuf::from("/repo/current");
        let same = test_session(
            "same",
            TUI_CHANNEL,
            "tui:1",
            "2026-01-01T00:00:00Z",
            Some("/repo/current"),
        );
        let other = test_session(
            "other",
            TUI_CHANNEL,
            "tui:2",
            "2026-01-01T00:00:00Z",
            Some("/repo/other"),
        );
        let legacy = test_session("legacy", TUI_CHANNEL, "tui:3", "2026-01-01T00:00:00Z", None);

        assert_eq!(resume_workspace_mismatch(&same, &current_workspace), None);
        assert_eq!(
            resume_workspace_mismatch(&other, &current_workspace).as_deref(),
            Some("/repo/other")
        );
        assert_eq!(resume_workspace_mismatch(&legacy, &current_workspace), None);
    }

    fn test_cli_config() -> CliConfig {
        CliConfig {
            enabled: true,
            tui: true,
            resume: false,
            resume_session_id: None,
            once: None,
            pure_prompt: false,
            channel_id: "desk".to_string(),
            user_id: "u1".to_string(),
            username: "Alice".to_string(),
            wait_background_tasks: false,
            async_agent: false,
            permissions: None,
        }
    }

    fn test_async_cli_config() -> CliConfig {
        CliConfig {
            async_agent: true,
            ..test_cli_config()
        }
    }

    fn os_args_to_strings(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn rendered_text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn rendered_lines(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn input_waiting_only_on_background_tasks_queues_for_next_turn() {
        assert!(should_queue_for_next_turn(true, true));
    }

    #[test]
    fn input_during_foreground_execution_remains_a_steer() {
        assert!(!should_queue_for_next_turn(true, false));
        assert!(!should_queue_for_next_turn(false, true));
    }

    #[test]
    fn git_watcher_ignores_head_reads_but_accepts_head_changes() {
        let head = PathBuf::from("/repo/.git/HEAD");
        let read = notify::Event::new(EventKind::Access(notify::event::AccessKind::Read))
            .add_path(head.clone());
        let modify =
            notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any)).add_path(head);
        let unrelated = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(PathBuf::from("/repo/.git/index"));

        assert!(!git_event_affects_head(&read));
        assert!(git_event_affects_head(&modify));
        assert!(!git_event_affects_head(&unrelated));
    }

    #[test]
    fn cancelled_run_promotes_pending_steers_in_submission_order() {
        let mut pending = VecDeque::from([
            PendingSteer {
                steer_id: "steer-1".to_string(),
                display_text: "first".to_string(),
                content: Content::text("first"),
                next_turn: false,
            },
            PendingSteer {
                steer_id: "steer-2".to_string(),
                display_text: "second".to_string(),
                content: Content::text("second"),
                next_turn: false,
            },
        ]);
        let mut queued = VecDeque::from([SubmittedInput {
            display_text: "already queued".to_string(),
            content: Content::text("already queued"),
        }]);

        promote_pending_steers_to_queued_inputs(&mut pending, &mut queued);

        assert!(pending.is_empty());
        assert_eq!(
            queued
                .iter()
                .map(|input| input.display_text.as_str())
                .collect::<Vec<_>>(),
            ["first", "second", "already queued"]
        );
    }

    // ── Empty-session cleanup decision logic ──────────────────────────────

    #[test]
    fn cleanup_on_exit_skips_resume_sessions() {
        // resumed session with no new activity → keep (user may re-resume later)
        assert!(!should_cleanup_session_on_exit(false, true));
    }

    #[test]
    fn cleanup_on_exit_skips_active_sessions() {
        // fresh session that saw user interaction → keep
        assert!(!should_cleanup_session_on_exit(true, false));
        // resumed session that saw new interaction → keep
        assert!(!should_cleanup_session_on_exit(true, true));
    }

    #[test]
    fn cleanup_on_exit_removes_empty_fresh_sessions() {
        // brand-new session, user never typed anything → delete
        assert!(should_cleanup_session_on_exit(false, false));
    }

    #[test]
    fn cleanup_old_on_switch_removes_empty_session() {
        assert!(should_cleanup_old_session_on_switch(false));
    }

    #[test]
    fn cleanup_old_on_switch_keeps_active_session() {
        assert!(!should_cleanup_old_session_on_switch(true));
    }
}
