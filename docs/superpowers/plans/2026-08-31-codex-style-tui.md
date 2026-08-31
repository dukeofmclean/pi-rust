# Codex-Style Full-Screen TUI Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the line REPL as the default interactive frontend with a clean, codex-style full-screen TUI (alternate screen), while keeping `-p`/`--json` print mode and a `--repl` fallback.

**Architecture:** A new `src/tui/` module in `pi-coding-agent`. The TUI consumes the existing `AgentEvent` mpsc stream from `run_agent_with_history` and renders it with ratatui + crossterm. Permission prompts are routed through a `TuiPermission` policy that sends requests to the UI over a channel and awaits a decision. Pure UI logic (transcript model, slash-command parsing/dispatch, status line, key mapping) lives in `tui/state.rs` and is unit-tested; terminal rendering is manual-verified.

**Tech Stack:** ratatui 0.29, crossterm 0.29, tui-textarea 0.7 (already added).

**Spec:** design approved in chat 2026-08-31: codex-style full screen; defer diff pane and file tree; add ratatui/crossterm/tui-textarea; keep `--repl`.

## Global Constraints

- Rust edition 2021, MSRV 1.80, `cargo fmt`/`cargo clippy -D warnings`/`cargo test` must pass.
- Follow the existing crate style (`pi-coding-agent/src/*.rs`, `thiserror`/`anyhow` errors, `#[instrument]` where useful).
- Do not change `pi-agent` or `pi-ai` public APIs.
- Keep print mode (`-p`, `--json`) behavior unchanged.

---

### Task 1: Pure TUI state and command logic (TDD)

**Files:**
- Create: `crates/pi-coding-agent/src/tui/mod.rs` (declares `mod state;`)
- Create: `crates/pi-coding-agent/src/tui/state.rs`
- Test: `crates/pi-coding-agent/src/tui/state.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces: `Transcript`, `Command`, `CommandEffect`, `parse_command`, `execute_command`, `status_line`, `key_to_answer`, `PromptAnswer`.

- [ ] **Step 1: Write failing tests** for transcript building, slash-command parsing, command effects, status-line formatting, and permission key mapping in `state.rs` (`tests` module referencing not-yet-existing types).
- [ ] **Step 2: Run tests to verify they fail to compile** — `cargo test -p pi-coding-agent tui::state` — Expected: compile errors (missing types).
- [ ] **Step 3: Implement minimal code** so the tests compile and pass.
- [ ] **Step 4: Run tests to verify they pass** — `cargo test -p pi-coding-agent tui::state` — Expected: PASS.
- [ ] **Step 5: Commit** — `feat(tui): add pure transcript, command, status, and key-mapping logic`

### Task 2: TUI event loop and rendering (TDD where practical)

**Files:**
- Modify: `crates/pi-coding-agent/src/tui/mod.rs` (event loop, `run_tui`, drawing, `TuiPermission`, agent/compact spawning)
- Modify: `crates/pi-coding-agent/src/main.rs` (add `--repl` flag; route interactive mode to TUI or REPL)

**Interfaces:**
- Consumes: `Transcript`, `Command`, `CommandEffect`, `parse_command`, `execute_command`, `status_line`, `key_to_answer`, `PromptAnswer` from Task 1.
- Produces: `pub async fn run_tui(app: &AppConfig, yolo: bool, initial: Option<Session>) -> anyhow::Result<()>`.

- [ ] **Step 1: Add `--repl` flag** and route `(None, resume_id)` to `tui::run_tui` unless `--repl`; keep REPL fallback.
- [ ] **Step 2: Implement `run_tui`** with raw mode, alternate screen, ratatui terminal, input thread (crossterm `poll` loop), and tokio `select!` over UI events + input.
- [ ] **Step 3: Implement event handling** for agent events, permission requests, agent finish, and compact finish.
- [ ] **Step 4: Implement drawing** for status bar, transcript pane, input box, and permission modal.
- [ ] **Step 5: Run `cargo fmt --check`, `cargo clippy -p pi-coding-agent -- -D warnings`, `cargo test -p pi-coding-agent`** — Expected: all green.
- [ ] **Step 6: Manual smoke test** — run `./target/debug/pi` in a terminal and confirm streaming, slash commands, and permission prompts render; run `./target/debug/pi --repl` to confirm the fallback.
- [ ] **Step 7: Commit** — `feat(tui): add codex-style full-screen TUI with --repl fallback`

### Task 3: Polish and docs (optional, after Task 2 passes)

- [ ] Update `crates/pi-coding-agent/README.md` with TUI keys and `--repl`.
- [ ] Add `--repl` note to the docs site if present.
