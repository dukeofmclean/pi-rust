//! Pure UI state and command logic for the codex-style TUI.
//!
//! Everything here is deterministic and unit-testable without a terminal:
//! transcript building, slash-command parsing/dispatch, the status line, and
//! the permission-prompt key mapping.

use crate::config::AppConfig;
use crate::session::Session;
use crossterm::event::{KeyCode, KeyEvent};
use pi_agent::tools::default_tools;
use pi_ai::Message;

/// A growing transcript of completed lines plus the live assistant stream.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    entries: Vec<String>,
    current: String,
    /// Scroll offset in visual rows, driven by PgUp/PgDn in the TUI.
    pub scroll: u16,
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_user(&mut self, text: &str) {
        self.entries.push(format!("❯ {}", text.trim()));
    }

    pub fn push_delta(&mut self, delta: &str) {
        self.current.push_str(delta);
    }

    pub fn finish_assistant(&mut self) {
        if !self.current.is_empty() {
            self.entries.push(std::mem::take(&mut self.current));
        }
    }

    pub fn push_tool_start(&mut self, name: &str, args: &str) {
        self.entries.push(format!("→ {}({})", name, args));
    }

    pub fn push_tool_end(&mut self, name: &str, is_error: bool) {
        self.entries.push(format!(
            "← {} {}",
            name,
            if is_error { "error" } else { "ok" }
        ));
    }

    pub fn push_permission_denied(&mut self, name: &str, reason: &str) {
        self.entries.push(format!("✗ {} denied: {}", name, reason));
    }

    pub fn push_status(&mut self, text: &str) {
        self.entries.push(text.to_string());
    }

    pub fn text(&self) -> String {
        let mut lines = self.entries.clone();
        if !self.current.is_empty() {
            lines.push(self.current.clone());
        }
        lines.join("\n")
    }
}

/// A slash command parsed from the input box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Quit,
    Help,
    Reset,
    Model,
    Tools,
    Cost,
    Sessions,
    Session,
    Resume(String),
    Compact,
    Unknown(String),
}

/// The UI-visible result of executing a slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandEffect {
    Quit,
    Status(String),
    Transcript(String),
    Compact,
}

/// Parse a slash command. Returns `None` for ordinary (non-slash) input.
pub fn parse_command(input: &str) -> Option<Command> {
    let trimmed = input.trim();
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return None;
    }
    let (cmd, rest) = match trimmed.split_once(' ') {
        Some((c, r)) => (c, r.trim()),
        None => (trimmed, ""),
    };
    Some(match cmd {
        "/quit" | "/exit" => Command::Quit,
        "/help" => Command::Help,
        "/reset" => Command::Reset,
        "/model" => Command::Model,
        "/tools" => Command::Tools,
        "/cost" => Command::Cost,
        "/sessions" => Command::Sessions,
        "/session" => Command::Session,
        "/resume" => Command::Resume(rest.to_string()),
        "/compact" => Command::Compact,
        _ => Command::Unknown(trimmed.to_string()),
    })
}

/// Execute a slash command against the current app config and session.
pub fn execute_command(cmd: Command, app: &AppConfig, session: &mut Session) -> CommandEffect {
    match cmd {
        Command::Quit => CommandEffect::Quit,
        Command::Help => CommandEffect::Transcript(
            [
                "/quit /exit          quit pi",
                "/help                show this help",
                "/reset               clear in-memory transcript (does not delete session file)",
                "/model               print current model",
                "/tools               list builtin tools",
                "/cost                print accumulated cost/usage so far",
                "/sessions            list saved sessions",
                "/resume <id>         load a saved session by id",
                "/session             print current session id",
                "/compact             summarize older messages into a recap",
            ]
            .join("\n"),
        ),
        Command::Reset => {
            *session = Session::new(&app.model);
            CommandEffect::Status(format!("(reset; new session id {})", session.id))
        }
        Command::Model => CommandEffect::Status(format!(
            "model: {} ({})",
            app.model.name, app.model.provider
        )),
        Command::Tools => {
            let mut lines = Vec::new();
            for t in default_tools() {
                lines.push(format!("- {}: {}", t.name(), t.description()));
            }
            CommandEffect::Transcript(lines.join("\n"))
        }
        Command::Cost => {
            let mut total_in = 0u64;
            let mut total_out = 0u64;
            let mut total_cost = 0.0f64;
            for m in &session.messages {
                if let Message::Assistant(a) = m {
                    total_in += a.usage.input;
                    total_out += a.usage.output;
                    total_cost += a.usage.cost.total;
                }
            }
            CommandEffect::Status(format!(
                "tokens: in={total_in} out={total_out}  cost: ${total_cost:.4}"
            ))
        }
        Command::Sessions => match crate::session::list(&app.config_dir) {
            Ok(list) if list.is_empty() => CommandEffect::Transcript("(no saved sessions)".into()),
            Ok(list) => {
                let mut lines = Vec::new();
                for s in list.into_iter().take(20) {
                    let first = s.first_message.replace('\n', " ");
                    let first = truncate(&first, 60);
                    lines.push(format!(
                        "{}  ({} msgs, {})  {}",
                        s.id, s.turns, s.model, first
                    ));
                }
                CommandEffect::Transcript(lines.join("\n"))
            }
            Err(e) => CommandEffect::Status(format!("sessions failed: {e}")),
        },
        Command::Session => CommandEffect::Status(session.id.clone()),
        Command::Resume(id) => {
            if id.is_empty() {
                CommandEffect::Status("usage: /resume <id>".into())
            } else {
                match crate::session::load(&app.config_dir, &id) {
                    Ok(s) => {
                        let n = s.messages.len();
                        let loaded_id = s.id.clone();
                        *session = s;
                        CommandEffect::Status(format!("loaded session {loaded_id} ({n} messages)"))
                    }
                    Err(e) => CommandEffect::Status(format!("load failed: {e}")),
                }
            }
        }
        Command::Compact => CommandEffect::Compact,
        Command::Unknown(s) => CommandEffect::Status(format!("unknown command: {s} — try /help")),
    }
}

/// Format the one-line status bar.
pub fn status_line(
    model: &str,
    provider: &str,
    session_id: &str,
    turn: u32,
    max_turns: u32,
    cost: f64,
    running: bool,
) -> String {
    let state = if running { "working…" } else { "idle" };
    format!(
        "pi — {model} ({provider})  •  {session_id}  •  turn {turn}/{max_turns}  •  ${cost:.4}  •  {state}"
    )
}

/// A permission-prompt answer chosen from a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptAnswer {
    Allow,
    AllowSession,
    Deny,
}

/// Map a key press to a permission answer while a prompt is showing.
pub fn key_to_answer(key: KeyEvent) -> Option<PromptAnswer> {
    match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') => Some(PromptAnswer::Allow),
        KeyCode::Char('a') | KeyCode::Char('A') => Some(PromptAnswer::AllowSession),
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(PromptAnswer::Deny),
        _ => None,
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let head: String = s.chars().take(n).collect();
        format!("{head}…")
    }
}

/// Greedy word-wrap each line to `width` display columns.
///
/// Words longer than `width` are not broken; they overflow the line rather
/// than split mid-word. The TUI viewport uses this to auto-follow the bottom
/// of the transcript.
pub fn wrap_to_width(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    if width == 0 {
        out.extend(text.lines().map(String::from));
        return out;
    }
    for line in text.lines() {
        if line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_len = 0usize;
        for word in line.split(' ') {
            let word_len = word.chars().count();
            if current_len == 0 {
                current.push_str(word);
                current_len = word_len;
            } else if current_len + 1 + word_len <= width {
                current.push(' ');
                current.push_str(word);
                current_len += 1 + word_len;
            } else {
                out.push(std::mem::take(&mut current));
                current.push_str(word);
                current_len = word_len;
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::session::Session;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use pi_ai::{Model, ThinkingLevel};
    use std::path::PathBuf;

    fn test_model() -> Model {
        let mut m = Model::openai_compat(
            "openrouter",
            "xiaomi/mimo-v2.5-pro",
            "https://openrouter.ai/api/v1",
            1_050_000,
            65_536,
        );
        m.name = "MiMo-V2.5-Pro".into();
        m
    }

    fn test_app(config_dir: PathBuf) -> AppConfig {
        AppConfig {
            model: test_model(),
            max_turns: 32,
            thinking_level: ThinkingLevel::Off,
            config_dir,
        }
    }

    fn temp_dir() -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pi-tui-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn transcript_streams_and_commits_blocks() {
        let mut t = Transcript::new();
        t.push_user("fix the bug");
        t.push_delta("ok");
        t.push_delta(" here");
        t.finish_assistant();
        t.push_tool_start("bash", "cargo test");
        t.push_tool_end("bash", false);
        t.push_permission_denied("write", "user denied");
        assert_eq!(
            t.text(),
            "❯ fix the bug\nok here\n→ bash(cargo test)\n← bash ok\n✗ write denied: user denied"
        );
    }

    #[test]
    fn transcript_includes_live_stream_after_deltas() {
        let mut t = Transcript::new();
        t.push_user("hi");
        t.push_delta("hel");
        t.push_delta("lo");
        assert_eq!(t.text(), "❯ hi\nhello");
    }

    #[test]
    fn status_line_formats_fields() {
        let s = status_line("MiMo-V2.5-Pro", "openrouter", "abc123", 2, 32, 0.0012, true);
        assert!(s.contains("MiMo-V2.5-Pro"));
        assert!(s.contains("openrouter"));
        assert!(s.contains("abc123"));
        assert!(s.contains("2/32"));
        assert!(s.contains("$0.0012"));
        assert!(s.contains("working"));
    }

    #[test]
    fn key_to_answer_maps_choices() {
        assert_eq!(
            key_to_answer(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
            Some(PromptAnswer::Allow)
        );
        assert_eq!(
            key_to_answer(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            Some(PromptAnswer::AllowSession)
        );
        assert_eq!(
            key_to_answer(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)),
            Some(PromptAnswer::Deny)
        );
        assert_eq!(
            key_to_answer(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Some(PromptAnswer::Deny)
        );
        assert_eq!(
            key_to_answer(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn parse_command_maps_slash_commands() {
        assert_eq!(parse_command("/quit"), Some(Command::Quit));
        assert_eq!(parse_command("/exit"), Some(Command::Quit));
        assert_eq!(parse_command("/help"), Some(Command::Help));
        assert_eq!(parse_command("/reset"), Some(Command::Reset));
        assert_eq!(parse_command("/model"), Some(Command::Model));
        assert_eq!(parse_command("/tools"), Some(Command::Tools));
        assert_eq!(parse_command("/cost"), Some(Command::Cost));
        assert_eq!(parse_command("/sessions"), Some(Command::Sessions));
        assert_eq!(parse_command("/session"), Some(Command::Session));
        assert_eq!(
            parse_command("/resume abc"),
            Some(Command::Resume("abc".into()))
        );
        assert_eq!(parse_command("/compact"), Some(Command::Compact));
        assert_eq!(
            parse_command("/bogus"),
            Some(Command::Unknown("/bogus".into()))
        );
        assert_eq!(parse_command("hello"), None);
        assert_eq!(parse_command("   "), None);
    }

    #[test]
    fn execute_command_quit() {
        let dir = temp_dir();
        let app = test_app(dir);
        let mut s = Session::new(&app.model);
        assert_eq!(
            execute_command(Command::Quit, &app, &mut s),
            CommandEffect::Quit
        );
    }

    #[test]
    fn execute_command_model_and_session() {
        let dir = temp_dir();
        let app = test_app(dir);
        let mut s = Session::new(&app.model);
        let id = s.id.clone();
        match execute_command(Command::Model, &app, &mut s) {
            CommandEffect::Status(msg) => assert!(msg.contains("MiMo-V2.5-Pro")),
            other => panic!("unexpected: {other:?}"),
        }
        match execute_command(Command::Session, &app, &mut s) {
            CommandEffect::Status(msg) => assert!(msg.contains(&id)),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn execute_command_unknown_is_status() {
        let dir = temp_dir();
        let app = test_app(dir);
        let mut s = Session::new(&app.model);
        match execute_command(Command::Unknown("/bogus".into()), &app, &mut s) {
            CommandEffect::Status(msg) => assert!(msg.contains("unknown command")),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn execute_command_reset_mutates_session() {
        let dir = temp_dir();
        let app = test_app(dir);
        let mut s = Session::new(&app.model);
        let old = s.id.clone();
        match execute_command(Command::Reset, &app, &mut s) {
            CommandEffect::Status(msg) => assert!(msg.contains("new session id")),
            other => panic!("unexpected: {other:?}"),
        }
        assert_ne!(s.id, old);
    }

    #[test]
    fn execute_command_cost_is_zero_for_empty_session() {
        let dir = temp_dir();
        let app = test_app(dir);
        let mut s = Session::new(&app.model);
        match execute_command(Command::Cost, &app, &mut s) {
            CommandEffect::Status(msg) => assert!(msg.contains("$0.0000")),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn execute_command_help_is_transcript() {
        let dir = temp_dir();
        let app = test_app(dir);
        let mut s = Session::new(&app.model);
        match execute_command(Command::Help, &app, &mut s) {
            CommandEffect::Transcript(t) => assert!(t.contains("/quit")),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn execute_command_sessions_lists_saved() {
        let dir = temp_dir();
        let app = test_app(dir.clone());
        let mut s = Session::new(&app.model);
        crate::session::save(&dir, &s).unwrap();
        match execute_command(Command::Sessions, &app, &mut s) {
            CommandEffect::Transcript(t) => assert!(t.contains(&s.id)),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn execute_command_resume_loads_session() {
        let dir = temp_dir();
        let app = test_app(dir.clone());
        let original = Session::new(&app.model);
        let id = original.id.clone();
        crate::session::save(&dir, &original).unwrap();

        let mut s2 = Session::new(&app.model);
        match execute_command(Command::Resume(id.clone()), &app, &mut s2) {
            CommandEffect::Status(msg) => assert!(msg.contains(&id)),
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(s2.id, id);
    }

    #[test]
    fn wrap_to_width_wraps_long_lines() {
        assert_eq!(
            wrap_to_width("hello world this is a test", 10),
            vec!["hello", "world this", "is a test"]
        );
    }

    #[test]
    fn wrap_to_width_keeps_empty_lines() {
        assert_eq!(wrap_to_width("a\n\nbb", 4), vec!["a", "", "bb"]);
    }
}
