//! Codex-style full-screen TUI for the `pi` coding agent.
//!
//! Consumes the same `AgentEvent` stream that print/repl modes use, renders it
//! with ratatui, and routes permission prompts back through the UI instead of
//! stdin. The old line REPL remains available behind `--repl`.

mod state;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use futures::StreamExt;
use pi_agent::{
    run_agent_with_history, tools::default_tools, AgentConfig, AgentEvent, AgentRun,
    AllowAllPolicy, PermissionDecision, PermissionPolicy,
};
use pi_ai::{AssistantMessageEvent, Context, Message, Model, StreamOptions, ThinkingLevel};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tui_textarea::TextArea;

use crate::config::AppConfig;
use crate::session::Session;
use crate::system_prompt::build_system_prompt;

use state::{
    execute_command, key_to_answer, parse_command, status_line, wrap_to_width, CommandEffect,
    PromptAnswer, Transcript,
};

/// Events the UI loop receives on a single channel.
enum UiEvent {
    Agent(AgentEvent),
    AgentFinished(anyhow::Result<AgentRun>),
    Permission(PermissionRequest, oneshot::Sender<PermissionDecision>),
    CompactFinished {
        messages: Vec<Message>,
        older_count: usize,
        error: Option<String>,
    },
}

struct PermissionRequest {
    tool_name: String,
    args: Value,
}

/// Permission policy that asks the TUI instead of stdin.
struct TuiPermission {
    tx: mpsc::UnboundedSender<UiEvent>,
}

#[async_trait]
impl PermissionPolicy for TuiPermission {
    async fn check(&self, tool_name: &str, args: &Value) -> PermissionDecision {
        let (reply_tx, reply_rx) = oneshot::channel();
        let request = PermissionRequest {
            tool_name: tool_name.to_string(),
            args: args.clone(),
        };
        if self
            .tx
            .send(UiEvent::Permission(request, reply_tx))
            .is_err()
        {
            return PermissionDecision::Deny {
                reason: "permission channel closed".into(),
            };
        }
        reply_rx.await.unwrap_or(PermissionDecision::Deny {
            reason: "permission prompt failed".into(),
        })
    }
}

struct PendingPermission {
    request: PermissionRequest,
    reply: oneshot::Sender<PermissionDecision>,
}

struct App {
    model: Model,
    system_prompt: String,
    config_dir: PathBuf,
    thinking_level: ThinkingLevel,
    max_turns: u32,
    permission: Arc<dyn PermissionPolicy>,
    tx: mpsc::UnboundedSender<UiEvent>,
    session: Session,
    turn: u32,
    cost: f64,
    transcript: Transcript,
    input: TextArea<'static>,
    running: bool,
    pending: Option<PendingPermission>,
    /// Follow the bottom of the transcript while streaming.
    follow: bool,
    should_quit: bool,
}

/// Run the TUI, restoring the terminal on the way out.
pub async fn run_tui(app: &AppConfig, yolo: bool, initial: Option<Session>) -> anyhow::Result<()> {
    let mut stdout = std::io::stdout();
    enable_raw_mode()?;
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result = run(app, yolo, initial, &mut terminal).await;

    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    disable_raw_mode()?;
    terminal.show_cursor()?;
    result
}

async fn run(
    app: &AppConfig,
    yolo: bool,
    initial: Option<Session>,
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
) -> anyhow::Result<()> {
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiEvent>();

    // Dedicated input thread: crossterm's blocking read must not run on a
    // tokio worker, so poll here and forward into the async loop.
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Event>();
    let stop_input = Arc::new(AtomicBool::new(false));
    {
        let stop = stop_input.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match event::poll(Duration::from_millis(50)) {
                    Ok(true) => match event::read() {
                        Ok(ev) => {
                            if input_tx.send(ev).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    },
                    Ok(false) => {}
                    Err(_) => break,
                }
            }
        });
    }

    let permission: Arc<dyn PermissionPolicy> = if yolo {
        Arc::new(AllowAllPolicy)
    } else {
        Arc::new(TuiPermission { tx: ui_tx.clone() })
    };

    let mut st = App {
        model: app.model.clone(),
        system_prompt: build_system_prompt(&app.config_dir),
        config_dir: app.config_dir.clone(),
        thinking_level: app.thinking_level,
        max_turns: app.max_turns,
        permission,
        tx: ui_tx,
        session: initial.unwrap_or_else(|| Session::new(&app.model)),
        turn: 0,
        cost: 0.0,
        transcript: Transcript::new(),
        input: TextArea::default(),
        running: false,
        pending: None,
        follow: true,
        should_quit: false,
    };

    loop {
        terminal.draw(|f| draw(f, &st))?;

        tokio::select! {
            biased;
            maybe = ui_rx.recv() => {
                match maybe {
                    Some(ev) => handle_ui_event(&mut st, ev),
                    None => break,
                }
            }
            maybe = input_rx.recv() => {
                match maybe {
                    Some(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                        handle_key(&mut st, key)
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        }

        if st.should_quit {
            break;
        }
    }

    stop_input.store(true, Ordering::Relaxed);
    let _ = crate::session::save(&st.config_dir, &st.session);
    Ok(())
}

fn handle_ui_event(st: &mut App, ev: UiEvent) {
    match ev {
        UiEvent::Agent(ae) => handle_agent_event(st, ae),
        UiEvent::AgentFinished(res) => {
            st.running = false;
            st.follow = true;
            match res {
                Ok(run) => {
                    st.session.replace_messages(run.messages);
                    if let Err(e) = crate::session::save(&st.config_dir, &st.session) {
                        st.transcript
                            .push_status(&format!("(warning: session save failed: {e})"));
                    }
                }
                Err(e) => {
                    st.transcript.push_status(&format!("error: {e}"));
                }
            }
        }
        UiEvent::Permission(request, reply) => {
            st.pending = Some(PendingPermission { request, reply });
        }
        UiEvent::CompactFinished {
            messages,
            older_count,
            error,
        } => match error {
            None => {
                st.session.replace_messages(messages);
                let _ = crate::session::save(&st.config_dir, &st.session);
                st.transcript
                    .push_status(&format!("compacted {older_count} messages"));
            }
            Some(e) => {
                st.transcript.push_status(&format!("compact failed: {e}"));
            }
        },
    }
}

fn handle_agent_event(st: &mut App, ev: AgentEvent) {
    match ev {
        AgentEvent::AgentStart
        | AgentEvent::UserMessage { .. }
        | AgentEvent::TurnEnd
        | AgentEvent::AgentEnd { .. } => {}
        AgentEvent::TurnStart => {
            st.turn += 1;
        }
        AgentEvent::TextDelta { delta } => {
            st.transcript.push_delta(&delta);
        }
        AgentEvent::ThinkingDelta { .. } => {}
        AgentEvent::AssistantMessage { message } => {
            st.transcript.finish_assistant();
            if let Message::Assistant(a) = &message {
                st.cost += a.usage.cost.total;
            }
        }
        AgentEvent::ToolExecutionStart {
            tool_name, args, ..
        } => {
            st.transcript
                .push_tool_start(&tool_name, &compact_args(&args));
        }
        AgentEvent::ToolExecutionEnd {
            tool_name,
            is_error,
            ..
        } => {
            st.transcript.push_tool_end(&tool_name, is_error);
        }
        AgentEvent::PermissionDenied { tool_name, reason } => {
            st.transcript.push_permission_denied(&tool_name, &reason);
        }
    }
}

fn handle_key(st: &mut App, key: KeyEvent) {
    if let Some(pending) = st.pending.take() {
        match key_to_answer(key) {
            Some(answer) => {
                let decision = match answer {
                    PromptAnswer::Allow => PermissionDecision::Allow,
                    PromptAnswer::AllowSession => PermissionDecision::AllowSession,
                    PromptAnswer::Deny => PermissionDecision::Deny {
                        reason: "user denied".into(),
                    },
                };
                let _ = pending.reply.send(decision);
            }
            None => {
                st.pending = Some(pending);
            }
        }
        return;
    }

    // Ctrl+C quits from anywhere.
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        st.should_quit = true;
        return;
    }

    if st.running {
        match key.code {
            KeyCode::PageUp => {
                st.follow = false;
                st.transcript.scroll = st.transcript.scroll.saturating_sub(5);
            }
            KeyCode::PageDown => {
                st.follow = false;
                st.transcript.scroll = st.transcript.scroll.saturating_add(5);
            }
            _ => {}
        }
        return;
    }

    match key.code {
        KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => {
            let text = st.input.lines().join("\n");
            if !text.trim().is_empty() {
                submit(st, text);
            }
        }
        KeyCode::Esc => {
            st.input = TextArea::default();
        }
        _ => {
            st.input.input(key);
        }
    }
}

fn submit(st: &mut App, text: String) {
    if let Some(cmd) = parse_command(&text) {
        let effect = execute_command(cmd, &app_config(st), &mut st.session);
        match effect {
            CommandEffect::Quit => st.should_quit = true,
            CommandEffect::Status(s) => st.transcript.push_status(&s),
            CommandEffect::Transcript(t) => st.transcript.push_status(&t),
            CommandEffect::Compact => start_compact(st),
        }
        st.input = TextArea::default();
        return;
    }
    start_agent(st, text);
}

fn app_config(st: &App) -> AppConfig {
    AppConfig {
        model: st.model.clone(),
        max_turns: st.max_turns,
        thinking_level: st.thinking_level,
        config_dir: st.config_dir.clone(),
    }
}

fn start_agent(st: &mut App, prompt: String) {
    st.transcript.push_user(&prompt);
    st.turn = 0;
    st.running = true;
    st.follow = true;
    st.input = TextArea::default();

    let cfg = AgentConfig::new(st.model.clone(), st.system_prompt.clone())
        .with_tools(default_tools())
        .with_max_turns(st.max_turns)
        .with_thinking(st.thinking_level)
        .with_permission(st.permission.clone());

    let user = Message::user_text(prompt);
    let mut history = st.session.messages.clone();
    history.push(user);

    let (agent_tx, mut agent_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let ui_tx = st.tx.clone();

    // Forward the agent's dedicated event channel into the single UI channel.
    let fwd_tx = ui_tx.clone();
    tokio::spawn(async move {
        while let Some(ev) = agent_rx.recv().await {
            if fwd_tx.send(UiEvent::Agent(ev)).is_err() {
                break;
            }
        }
    });

    let cfg_cloned = cfg.clone();
    tokio::spawn(async move {
        let res = run_agent_with_history(&cfg_cloned, history, Some(agent_tx))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"));
        let _ = ui_tx.send(UiEvent::AgentFinished(res));
    });
}

fn start_compact(st: &mut App) {
    if st.session.messages.len() < 4 {
        st.transcript.push_status("(nothing to compact)");
        return;
    }
    st.transcript.push_status("(compacting…)");

    let model = st.model.clone();
    let messages = st.session.messages.clone();
    let tx = st.tx.clone();
    tokio::spawn(async move {
        match compact(model, messages).await {
            Ok((new_messages, older_count)) => {
                let _ = tx.send(UiEvent::CompactFinished {
                    messages: new_messages,
                    older_count,
                    error: None,
                });
            }
            Err(e) => {
                let _ = tx.send(UiEvent::CompactFinished {
                    messages: Vec::new(),
                    older_count: 0,
                    error: Some(e.to_string()),
                });
            }
        }
    });
}

async fn compact(model: Model, messages: Vec<Message>) -> anyhow::Result<(Vec<Message>, usize)> {
    let keep_from = messages.len() - 4;
    let older = messages[..keep_from].to_vec();

    let ctx = Context {
        system_prompt: Some(
            "Summarize this conversation into a compact context-preserving recap. \
             Include files mentioned, decisions, and open todos."
                .into(),
        ),
        messages: older,
        tools: Vec::new(),
    };

    let mut stream = pi_ai::stream_simple(&model, &ctx, &StreamOptions::default()).await?;
    let mut summary = String::new();
    while let Some(event) = stream.next().await {
        if let AssistantMessageEvent::TextDelta { delta, .. } = event? {
            summary.push_str(&delta);
        }
    }

    let recap = Message::user_text(format!("[compacted summary]\n{summary}"));
    let mut new_messages = Vec::with_capacity(5);
    new_messages.push(recap);
    new_messages.extend(messages.into_iter().skip(keep_from));
    Ok((new_messages, keep_from))
}

fn draw(f: &mut Frame, st: &App) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(3),
        ])
        .split(area);

    let status = status_line(
        &st.model.name,
        &st.model.provider,
        &st.session.id,
        st.turn,
        st.max_turns,
        st.cost,
        st.running,
    );
    let status_widget =
        Paragraph::new(status).style(Style::default().bg(Color::DarkGray).fg(Color::Black));
    f.render_widget(status_widget, chunks[0]);

    let width = chunks[1].width.max(1) as usize;
    let wrapped = wrap_to_width(&st.transcript.text(), width);
    let total = wrapped.len();
    let viewport = chunks[1].height as usize;
    let max_offset = total.saturating_sub(viewport);
    let mut offset = st.transcript.scroll as usize;
    if st.follow || offset > max_offset {
        offset = max_offset;
    }
    let slice = &wrapped[offset.min(wrapped.len())..];
    let transcript_widget = Paragraph::new(slice.join("\n")).wrap(Wrap { trim: false });
    f.render_widget(transcript_widget, chunks[1]);

    f.render_widget(&st.input, chunks[2]);

    if let Some(pending) = &st.pending {
        let popup = centered_rect(60, 30, area);
        let mut lines = vec![Line::from(Span::styled(
            format!(
                "⚠ tool call requires permission: {}",
                pending.request.tool_name
            ),
            Style::default().add_modifier(Modifier::BOLD),
        ))];
        let args = serde_json::to_string_pretty(&pending.request.args)
            .unwrap_or_else(|_| pending.request.args.to_string());
        for l in args.lines() {
            lines.push(Line::from(l.to_string()));
        }
        lines.push(Line::from(""));
        lines.push(Line::from("[y] allow  [a] allow session  [n] deny"));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow));
        let popup_widget = Paragraph::new(lines).block(block);
        f.render_widget(Clear, popup);
        f.render_widget(popup_widget, popup);
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    let inner = popup_layout[1];

    let horizontal = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(inner);
    horizontal[1]
}

fn compact_args(args: &Value) -> String {
    let s = serde_json::to_string(args).unwrap_or_else(|_| args.to_string());
    let s = s.replace('\n', " ");
    if s.chars().count() <= 80 {
        s
    } else {
        let head: String = s.chars().take(80).collect();
        format!("{head}…")
    }
}
