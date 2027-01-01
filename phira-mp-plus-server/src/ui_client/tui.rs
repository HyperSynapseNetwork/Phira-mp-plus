//! Interactive TUI view for `pmp` over OpenUDS.
//!
//! The TUI is a thin view of the `pmpd` daemon: it replays the current
//! snapshot plus the daemon log ring on attach, then follows the live `logs`
//! stream and the room/user/round event subscription. Detaching or killing
//! `pmp` never affects the daemon or other attached viewers.
//!
//! The default attach mode is a read-only viewer; `--write` unlocks the
//! command prompt and the command palette.

use crate::l10n::Language;
use crate::terminal::{strip_ansi, ConsoleMode, TerminalProfile, TuiCapabilities};
use crate::ui_client::client::{ClientError, OpenUdsClient};
use crate::ui_client::modal::{ChoiceStyle, Modal, ModalChoice, ModalInput};
use crate::ui_client::{
    client_language, translate_client as translate,
    translate_client_with_args as translate_with_args,
};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use serde_json::Value;
use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Stdout};
use std::path::Path;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthChar;

/// How many daemon log lines are replayed when attaching.
const HISTORY_LIMIT: usize = 200;
/// Upper bound for the in-memory log view.
const MAX_LOG_LINES: usize = 2000;
const CONFIRMATION_POLL_INTERVAL: Duration = Duration::from_secs(1);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const INPUT_TICK: Duration = Duration::from_millis(40);
const UNKNOWN_WRITE: &str = "write outcome unknown; verify on the daemon before retrying";

/// Attach options for the TUI.
#[derive(Debug, Clone, Copy, Default)]
pub struct TuiOptions {
    /// Allow interactive console commands (default: read-only viewer).
    pub write: bool,
}

/// Whether an attach should use the interactive TUI instead of line mode.
pub fn should_use_tui(plain: bool) -> bool {
    tui_selected(plain, TerminalProfile::detect().console_mode())
}

fn tui_selected(plain: bool, mode: ConsoleMode) -> bool {
    !plain && matches!(mode, ConsoleMode::Tui(_))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineLevel {
    Info,
    Warn,
    Error,
    Debug,
    Event,
    Command,
}

impl LineLevel {
    fn classify(text: &str) -> Self {
        if text.starts_with("[event]") {
            return Self::Event;
        }
        let upper = text.to_ascii_uppercase();
        if upper.contains("ERROR") || upper.contains("PANIC") || upper.contains("FATAL") {
            Self::Error
        } else if upper.contains("WARN") {
            Self::Warn
        } else if upper.contains("DEBUG") || upper.contains("TRACE") {
            Self::Debug
        } else {
            Self::Info
        }
    }

    fn style(self, colors: bool) -> Style {
        if !colors {
            return Style::default();
        }
        match self {
            Self::Error => Style::default().fg(Color::Red),
            Self::Warn => Style::default().fg(Color::Yellow),
            Self::Debug => Style::default().fg(Color::DarkGray),
            Self::Event => Style::default().fg(Color::Cyan),
            Self::Command => Style::default().fg(Color::Green),
            Self::Info => Style::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LogLine {
    text: String,
    level: LineLevel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoomRow {
    room_id: String,
    state: String,
    players: u64,
    chart: String,
    duration: String,
}

/// Compact chart-duration indicator for the Rooms panel: plausible seconds,
/// `…` while the probe is pending, `?` when it failed/was implausible, or `-`
/// when no chart is selected (or an older daemon does not report the fields).
fn room_duration_label(room: &Value) -> String {
    let state = room
        .get("chart_duration_state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let has_chart = room.get("chart_id").is_some_and(|value| !value.is_null());
    match state {
        "ready" => room
            .get("chart_duration_secs")
            .and_then(Value::as_f64)
            .map(|secs| format!("{secs:.1}s"))
            .unwrap_or_else(|| "?".to_string()),
        "pending" if has_chart => "…".to_string(),
        "unavailable" if has_chart => "?".to_string(),
        _ => "-".to_string(),
    }
}

/// One command from the daemon `commands` catalog (palette and completion).
#[derive(Debug, Clone, PartialEq, Eq)]
struct TuiCommand {
    name: String,
    dangerous: bool,
}

/// One pending host confirmation from the `confirmation.list` RPC.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingConfirmation {
    id: String,
    kind: String,
    origin: String,
    title: String,
    body_lines: Vec<String>,
    choices: Vec<ModalChoice>,
    expires_at_ms: u64,
    danger: bool,
}

/// What the TUI is doing with one host confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmationPhase {
    Pending,
    Deferred,
}

/// What the currently open modal is acting on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModalPurpose {
    /// Dangerous-command confirmation (client-side, no daemon state).
    CommandConfirm,
    /// Host confirmation from `confirmation.list`.
    HostConfirmation,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// One key press outcome for the TUI loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    None,
    Detach,
    Submit(String),
    Respond { id: String, choice: String },
}

/// Pure TUI state: snapshot, log ring, input, palette, modal and key handling.
pub struct TuiState {
    write: bool,
    colors: bool,
    plain_ui: bool,
    language: Language,
    server_version: String,
    running: Option<bool>,
    rooms: Vec<RoomRow>,
    user_count: Option<usize>,
    lines: VecDeque<LogLine>,
    scroll_back: usize,
    input: String,
    commands: Vec<TuiCommand>,
    palette_open: bool,
    palette_index: usize,
    modal: Option<Modal>,
    pending_command: Option<String>,
    /// What the current modal is acting on.
    modal_purpose: Option<ModalPurpose>,
    confirmations: Vec<PendingConfirmation>,
    confirmation_phase: Vec<ConfirmationPhase>,
    confirmations_unsupported: bool,
    last_confirmation_poll: Option<Instant>,
    now_ms: u64,
    ctrl_b: bool,
    connected: bool,
    status: String,
}

impl TuiState {
    fn new(write: bool, colors: bool, plain_ui: bool) -> Self {
        Self {
            write,
            colors,
            plain_ui,
            language: Language::default(),
            server_version: String::new(),
            running: None,
            rooms: Vec::new(),
            user_count: None,
            lines: VecDeque::new(),
            scroll_back: 0,
            input: String::new(),
            commands: Vec::new(),
            palette_open: false,
            palette_index: 0,
            modal: None,
            pending_command: None,
            modal_purpose: None,
            confirmations: Vec::new(),
            confirmation_phase: Vec::new(),
            confirmations_unsupported: false,
            last_confirmation_poll: None,
            now_ms: now_ms(),
            ctrl_b: false,
            connected: false,
            status: String::new(),
        }
    }

    /// Install the daemon console command catalog used by the palette and
    /// `Tab` completion.
    fn set_commands(&mut self, commands: Vec<TuiCommand>) {
        self.commands = commands;
        self.palette_index = 0;
    }

    fn set_language(&mut self, language: Language) {
        self.language = language;
    }

    fn set_attached(&mut self) {
        self.connected = true;
        self.status = if self.write {
            "attached (write mode)".to_string()
        } else {
            "attached (read-only viewer)".to_string()
        };
    }

    fn apply_status(&mut self, value: &Value) {
        if let Some(version) = value.get("version").and_then(Value::as_str) {
            self.server_version = version.to_string();
        }
        self.running = value.get("running").and_then(Value::as_bool);
    }

    fn apply_rooms(&mut self, value: &Value) {
        let Some(rooms) = value.get("rooms").and_then(Value::as_array) else {
            return;
        };
        self.rooms = rooms
            .iter()
            .map(|room| RoomRow {
                room_id: room
                    .get("room_id")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string(),
                state: room
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
                players: room
                    .get("player_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                chart: room
                    .get("chart_name")
                    .and_then(Value::as_str)
                    .unwrap_or("-")
                    .to_string(),
                duration: room_duration_label(room),
            })
            .collect();
    }

    fn apply_users(&mut self, value: &Value) {
        self.user_count = value.get("users").and_then(Value::as_array).map(Vec::len);
    }

    /// Replay the daemon log ring. The daemon returns newest-first entries;
    /// the viewer shows them oldest-first so the tail is at the bottom.
    fn apply_history(&mut self, value: &Value) {
        let Some(entries) = value.get("entries").and_then(Value::as_array) else {
            return;
        };
        let mut rows: Vec<(u64, &str)> = entries
            .iter()
            .filter_map(|entry| {
                let line = entry.get("line").and_then(Value::as_str)?;
                let seq = entry.get("seq").and_then(Value::as_u64).unwrap_or(0);
                Some((seq, line))
            })
            .collect();
        rows.sort_by_key(|(seq, _)| *seq);
        for (_, line) in rows {
            self.push_line(line, None);
        }
    }

    /// Apply one event/stream frame. Returns `true` when the snapshot (rooms or
    /// users) may have changed and should be refreshed.
    fn apply_frame(&mut self, frame: &Value) -> bool {
        match frame.get("type").and_then(Value::as_str) {
            Some("stream") => {
                if frame.get("stream").and_then(Value::as_str) == Some("logs") {
                    if let Some(line) = extract_log_line(frame) {
                        self.push_line(line, None);
                    }
                }
                false
            }
            Some("event") => {
                let event_type = frame
                    .get("event_type")
                    .and_then(Value::as_str)
                    .unwrap_or("event");
                let data = frame.get("data").cloned().unwrap_or(Value::Null);
                let text = format!("[event] {event_type} {}", compact_json(&data));
                self.push_line(&text, Some(LineLevel::Event));
                event_type.starts_with("room.")
                    || event_type.starts_with("user.")
                    || event_type.starts_with("round.")
            }
            _ => false,
        }
    }

    fn push_line(&mut self, text: &str, level: Option<LineLevel>) {
        let cleaned = strip_ansi(text);
        for raw in cleaned.split(['\n', '\r']) {
            let line = raw.trim_end();
            if line.is_empty() {
                continue;
            }
            let level = level.unwrap_or_else(|| LineLevel::classify(line));
            self.lines.push_back(LogLine {
                text: line.to_string(),
                level,
            });
            while self.lines.len() > MAX_LOG_LINES {
                self.lines.pop_front();
            }
        }
        let max = self.lines.len().saturating_sub(1);
        self.scroll_back = self.scroll_back.min(max);
    }

    fn submit_started(&mut self, command: &str) {
        self.push_line(&format!("> {command}"), Some(LineLevel::Command));
        self.status = format!("running `{command}`…");
    }

    fn apply_command_result(&mut self, command: &str, result: Result<Vec<String>, ClientError>) {
        match result {
            Ok(lines) => {
                for line in lines {
                    self.push_line(&line, None);
                }
                self.status = format!("`{command}` finished");
            }
            Err(error) => {
                self.push_line(&format!("error: {error}"), Some(LineLevel::Error));
                self.status = format!("`{command}` failed");
            }
        }
    }

    fn mark_disconnected(&mut self, error: &ClientError) {
        self.connected = false;
        self.modal = None;
        self.modal_purpose = None;
        self.pending_command = None;
        self.confirmations.clear();
        self.confirmation_phase.clear();
        self.set_commands(Vec::new());
        self.palette_open = false;
        self.input.clear();
        self.push_line(
            &format!("disconnected from pmpd: {error}"),
            Some(LineLevel::Error),
        );
        self.status = "disconnected".to_string();
    }

    fn scroll_up(&mut self, amount: usize) {
        let max = self.lines.len().saturating_sub(1);
        self.scroll_back = (self.scroll_back + amount).min(max);
    }

    fn scroll_down(&mut self, amount: usize) {
        self.scroll_back = self.scroll_back.saturating_sub(amount);
    }

    /// Handle a key press while a modal is open. `confirm` only executes in
    /// write mode; every other choice or dismissal cancels without running.
    fn handle_modal_key(&mut self, key: KeyEvent) -> TuiAction {
        let outcome = match self.modal.as_mut() {
            Some(modal) => modal.handle_key(key),
            None => return TuiAction::None,
        };
        match outcome {
            ModalInput::Ignored | ModalInput::Updated => TuiAction::None,
            ModalInput::Dismissed => {
                self.cancel_pending_command();
                TuiAction::None
            }
            ModalInput::Chosen(choice) => {
                if choice == "confirm" && self.write {
                    let Some(command) = self.pending_command.take() else {
                        self.modal = None;
                        self.modal_purpose = None;
                        return TuiAction::None;
                    };
                    self.modal = None;
                    self.modal_purpose = None;
                    self.input.clear();
                    self.status.clear();
                    TuiAction::Submit(command)
                } else {
                    self.cancel_pending_command();
                    TuiAction::None
                }
            }
        }
    }

    /// Routes modal key handling to whichever modal is open.
    fn handle_open_modal_key(&mut self, key: KeyEvent) -> TuiAction {
        match self.modal_purpose {
            Some(ModalPurpose::HostConfirmation) => self.handle_host_confirmation_key(key),
            _ => self.handle_modal_key(key),
        }
    }

    /// Handle a key while a host confirmation modal is open.
    fn handle_host_confirmation_key(&mut self, key: KeyEvent) -> TuiAction {
        if key.kind != KeyEventKind::Press {
            return TuiAction::None;
        }
        let outcome = match self.modal.as_mut() {
            Some(modal) => modal.handle_key(key),
            None => return TuiAction::None,
        };
        let choice = match outcome {
            ModalInput::Ignored | ModalInput::Updated => return TuiAction::None,
            ModalInput::Chosen(choice) if key.code != KeyCode::Esc => choice,
            ModalInput::Chosen(_) | ModalInput::Dismissed => "later".to_string(),
        };
        let index = self.modal_confirmation_index();
        self.modal = None;
        self.modal_purpose = None;
        let Some(index) = index else {
            return TuiAction::None;
        };
        let item = &self.confirmations[index];
        if choice == "later" && !item.choices.iter().any(|choice| choice.id == "later") {
            self.confirmation_phase[index] = ConfirmationPhase::Deferred;
            self.status = translate(&self.language, "tui-confirm-deferred");
            return TuiAction::None;
        }
        TuiAction::Respond {
            id: item.id.clone(),
            choice,
        }
    }

    /// Index in `self.confirmations` of the confirmation shown in the modal.
    fn modal_confirmation_index(&self) -> Option<usize> {
        self.modal
            .as_ref()
            .and_then(|modal| modal.id())
            .and_then(|id| self.confirmations.iter().position(|item| item.id == id))
    }

    /// Apply a `confirmation.list` response. Returns `true` when the modal
    /// opened or closed so the caller redraws.
    fn apply_confirmations(&mut self, value: &Value) -> bool {
        self.confirmations_unsupported = false;
        let existed =
            self.modal_purpose == Some(ModalPurpose::HostConfirmation) && self.modal.is_some();
        let Some(mut parsed) = confirmations_from_json(value) else {
            return false;
        };
        parsed.retain(|item| item.expires_at_ms == 0 || item.expires_at_ms > self.now_ms);
        let old_ids: Vec<String> = self
            .confirmations
            .iter()
            .map(|item| item.id.clone())
            .collect();
        let new_ids: Vec<String> = parsed.iter().map(|item| item.id.clone()).collect();
        // Keep the phase of confirmations that were already known.
        let old_phases = std::mem::take(&mut self.confirmation_phase);
        self.confirmation_phase = new_ids
            .iter()
            .map(|id| {
                old_ids
                    .iter()
                    .position(|old| old == id)
                    .and_then(|index| old_phases.get(index).copied())
                    .unwrap_or(ConfirmationPhase::Pending)
            })
            .collect();
        self.confirmations = parsed;

        let changed = old_ids != new_ids;
        if existed {
            let still_present = self
                .modal
                .as_ref()
                .and_then(|modal| modal.id())
                .is_some_and(|id| new_ids.iter().any(|new_id| new_id == id));
            if still_present {
                return changed;
            }
            self.modal = None;
            self.modal_purpose = None;
        }
        self.open_next_confirmation() || changed
    }

    /// Mark confirmations as unsupported (older daemon without the RPC).
    fn mark_confirmations_unsupported(&mut self) {
        self.confirmations_unsupported = true;
    }

    fn open_host_confirmation(&mut self, index: usize) {
        let Some(confirmation) = self.confirmations.get(index).cloned() else {
            return;
        };
        let title = if confirmation.title.is_empty() {
            translate(&self.language, "tui-confirm-host-title")
        } else {
            confirmation.title.clone()
        };
        let body: Vec<String> = confirmation.body_lines.clone();
        let mut modal = Modal::new(title.clone(), body.clone(), confirmation.choices);
        let selected = if let Some(index) = modal.choices().iter().position(|c| c.id == "later") {
            index
        } else if let Some(index) = modal.choices().iter().position(|c| c.id == "cancel") {
            index
        } else {
            let mut choices = modal.choices().to_vec();
            let index = choices.len();
            choices.push(ModalChoice::default_choice(
                "later",
                translate(&self.language, "tui-confirm-choice-later"),
            ));
            modal = Modal::new(title, body, choices);
            index
        };
        self.modal = Some(modal.with_selected(selected).with_id(confirmation.id));
        self.modal_purpose = Some(ModalPurpose::HostConfirmation);
        self.pending_command = None;
    }

    /// Number of pending confirmations shown in the header badge.
    fn pending_confirmation_count(&self) -> usize {
        self.confirmations.len()
    }

    /// Remove a confirmation whose response was accepted.
    fn finish_confirmation(&mut self, id: &str, choice: &str) {
        if let Some(index) = self.confirmations.iter().position(|item| item.id == id) {
            self.confirmations.remove(index);
            if index < self.confirmation_phase.len() {
                self.confirmation_phase.remove(index);
            }
        }
        self.status =
            translate_with_args(&self.language, "tui-confirm-result", &[("choice", choice)]);
    }

    /// Apply a `confirmation.respond` result. Returns `true` when another
    /// pending confirmation should be shown (the caller redraws).
    fn apply_confirmation_result(
        &mut self,
        id: &str,
        choice: &str,
        result: Result<Value, ClientError>,
    ) -> bool {
        match result {
            Ok(value) => {
                let resolved = value
                    .get("resolved")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if resolved {
                    self.finish_confirmation(id, choice);
                } else {
                    if let Some(index) = self.confirmations.iter().position(|item| item.id == id) {
                        if index < self.confirmation_phase.len() {
                            self.confirmation_phase[index] = ConfirmationPhase::Deferred;
                        }
                    }
                    self.status = translate(&self.language, "tui-confirm-deferred");
                }
            }
            Err(error) => {
                self.fail_confirmation(&error);
                return false;
            }
        }
        self.open_next_confirmation()
    }

    /// Open the first queued pending confirmation, if no modal is open.
    fn open_next_confirmation(&mut self) -> bool {
        if self.modal.is_some() {
            return false;
        }
        let next = self
            .confirmation_phase
            .iter()
            .position(|phase| *phase == ConfirmationPhase::Pending);
        if let Some(index) = next {
            self.open_host_confirmation(index);
            return true;
        }
        false
    }

    /// Record a failed `confirmation.respond` without losing the entry.
    fn fail_confirmation(&mut self, error: &ClientError) {
        let message = error.to_string();
        let text = translate_with_args(
            &self.language,
            "tui-confirm-error",
            &[("error", message.as_str())],
        );
        self.push_line(&text, Some(LineLevel::Error));
        self.status = text;
    }

    /// Whether the periodic confirmation poll is due (about 1s).
    fn confirmation_poll_due(&self, now: Instant) -> bool {
        self.connected
            && !self.confirmations_unsupported
            && self.last_confirmation_poll.is_none_or(|last| {
                now.saturating_duration_since(last) >= CONFIRMATION_POLL_INTERVAL
            })
    }

    fn cancel_pending_command(&mut self) {
        self.modal = None;
        self.modal_purpose = None;
        let Some(command) = self.pending_command.take() else {
            return;
        };
        // Leave the typed command in the input so focus returns to the prompt
        // and the user can edit or run it again.
        self.status = translate_with_args(
            &self.language,
            "tui-confirm-cancelled",
            &[("command", command.as_str())],
        );
    }

    /// Return the catalog command name that matches the typed command when
    /// that command is marked dangerous.
    fn matching_dangerous_command(&self, command: &str) -> Option<String> {
        let normalized = normalize_command_text(command);
        if normalized.is_empty() {
            return None;
        }
        self.commands
            .iter()
            .filter(|catalog| catalog.dangerous && command_matches(&normalized, &catalog.name))
            .max_by_key(|catalog| catalog.name.len())
            .map(|catalog| catalog.name.clone())
    }

    fn open_command_confirm(&mut self, command: &str, base: &str) {
        let title = translate(&self.language, "tui-confirm-title");
        let command_line = translate_with_args(
            &self.language,
            "tui-confirm-command",
            &[("command", command)],
        );
        let impact = translate(&self.language, danger_impact_key(base));
        let choices = vec![
            ModalChoice::default_choice(
                "cancel",
                translate(&self.language, "tui-confirm-choice-cancel"),
            )
            .shortcut('n'),
            ModalChoice::danger(
                "confirm",
                translate(&self.language, "tui-confirm-choice-execute"),
            )
            .shortcut('y'),
        ];
        self.modal = Some(Modal::new(title, [command_line, impact], choices));
        self.modal_purpose = Some(ModalPurpose::CommandConfirm);
        self.pending_command = Some(command.to_string());
        self.status.clear();
    }

    /// Handle one key press. Detach is `Ctrl-B d` (plus `Ctrl-C`/`Ctrl-D`/`q`
    /// shortcuts); commands are only accepted in write mode.
    fn handle_key(&mut self, key: KeyEvent) -> TuiAction {
        if key.kind == KeyEventKind::Release {
            return TuiAction::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let code = key.code;
        if ctrl && code == KeyCode::Char('b') {
            self.ctrl_b = true;
            return TuiAction::None;
        }
        if self.ctrl_b {
            self.ctrl_b = false;
            if matches!(code, KeyCode::Char('d') | KeyCode::Char('D'))
                || (ctrl && code == KeyCode::Char('c'))
            {
                return TuiAction::Detach;
            }
            return TuiAction::None;
        }
        if ctrl && code == KeyCode::Char('c') {
            return TuiAction::Detach;
        }
        if ctrl && code == KeyCode::Char('d') {
            if !self.write || self.input.is_empty() {
                return TuiAction::Detach;
            }
            return TuiAction::None;
        }
        if self.modal.is_some() {
            return self.handle_open_modal_key(key);
        }
        if ctrl && code == KeyCode::Char('p') {
            if self.write {
                self.palette_open = !self.palette_open;
                self.palette_index = 0;
                self.status = if self.palette_open {
                    "command palette: Up/Down select, Enter insert, Esc close".to_string()
                } else {
                    String::new()
                };
            } else {
                self.status =
                    "read-only viewer: start `pmp attach --write` to run commands".to_string();
            }
            return TuiAction::None;
        }
        if self.palette_open {
            let len = self.commands.len();
            match code {
                KeyCode::Up => {
                    if len > 0 {
                        self.palette_index = (self.palette_index + len - 1) % len;
                    }
                }
                KeyCode::Down => {
                    if len > 0 {
                        self.palette_index = (self.palette_index + 1) % len;
                    }
                }
                KeyCode::Enter => {
                    if let Some(command) = self.commands.get(self.palette_index) {
                        self.input = command.name.clone();
                    }
                    self.palette_open = false;
                    self.status = "selected command; press Enter to run".to_string();
                }
                KeyCode::Esc => {
                    self.palette_open = false;
                    self.status.clear();
                }
                _ => {}
            }
            return TuiAction::None;
        }
        if ctrl && code == KeyCode::Char('u') {
            if self.write {
                self.input.clear();
            }
            return TuiAction::None;
        }
        match code {
            KeyCode::PageUp => {
                self.scroll_up(10);
                return TuiAction::None;
            }
            KeyCode::PageDown => {
                self.scroll_down(10);
                return TuiAction::None;
            }
            _ => {}
        }
        if !self.write {
            match code {
                KeyCode::Char('q') | KeyCode::Char('Q') => return TuiAction::Detach,
                KeyCode::Up => self.scroll_up(1),
                KeyCode::Down => self.scroll_down(1),
                _ => {}
            }
            return TuiAction::None;
        }
        match code {
            KeyCode::Enter => {
                let command = self.input.trim().to_string();
                if command.is_empty() {
                    return TuiAction::None;
                }
                if let Some(base) = self.matching_dangerous_command(&command) {
                    self.open_command_confirm(&command, &base);
                    return TuiAction::None;
                }
                self.input.clear();
                self.status.clear();
                return TuiAction::Submit(command);
            }
            KeyCode::Esc => {
                self.input.clear();
                self.status.clear();
            }
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Tab => {
                if let Some(completed) = complete_command(&self.input, &self.commands) {
                    self.input = completed;
                }
            }
            KeyCode::Char(ch) if !ctrl => self.input.push(ch),
            _ => {}
        }
        TuiAction::None
    }

    // ── view models (also exercised by unit tests) ────────────────────

    fn header_text(&self) -> String {
        let version = if self.server_version.is_empty() {
            "?"
        } else {
            &self.server_version
        };
        let mut parts = vec![format!("Phira-mp+ v{version}")];
        if let Some(running) = self.running {
            parts.push(format!("running={running}"));
        }
        parts.push(format!("rooms={}", self.rooms.len()));
        if let Some(users) = self.user_count {
            parts.push(format!("users={users}"));
        }
        parts.push(if self.write {
            "[write]".to_string()
        } else {
            "[read-only]".to_string()
        });
        let pending = self.pending_confirmation_count();
        if pending > 0 {
            let count = pending.to_string();
            parts.push(translate_with_args(
                &self.language,
                "tui-confirm-pending-badge",
                &[("count", count.as_str())],
            ));
        }
        if !self.connected {
            parts.push("[disconnected]".to_string());
        }
        parts.join("  ")
    }

    fn footer_text(&self) -> String {
        if !self.connected {
            return "disconnected  Esc / Ctrl-C / Ctrl-B d detach".to_string();
        }
        if self.modal.is_some() {
            return translate(&self.language, "tui-confirm-hint");
        }
        if self.write {
            "Ctrl-P palette  Tab complete  Enter run  PgUp/PgDn scroll  Ctrl-B d detach".to_string()
        } else {
            "read-only viewer  PgUp/PgDn scroll  q / Ctrl-B d detach".to_string()
        }
    }

    fn input_text(&self) -> String {
        if !self.connected {
            return "commands unavailable while disconnected".to_string();
        }
        if self.write {
            format!("> {}", self.input)
        } else {
            "read-only viewer (start with --write to run commands)".to_string()
        }
    }

    fn room_rows(&self, width: usize) -> Vec<String> {
        if self.rooms.is_empty() {
            return vec!["(no active rooms)".to_string()];
        }
        self.rooms
            .iter()
            .map(|room| {
                let row = format!(
                    "{}  {}  {}p  {}  {}",
                    room.room_id, room.state, room.players, room.chart, room.duration
                );
                truncate_display(&row, width)
            })
            .collect()
    }

    fn log_rows(&self, height: usize, width: usize) -> Vec<(String, LineLevel)> {
        if height == 0 {
            return Vec::new();
        }
        if self.lines.is_empty() {
            return vec![("(no log lines yet)".to_string(), LineLevel::Info)];
        }
        let len = self.lines.len();
        let end = len.saturating_sub(self.scroll_back);
        let start = end.saturating_sub(height);
        self.lines
            .iter()
            .skip(start)
            .take(end - start)
            .map(|line| (truncate_display(&line.text, width), line.level))
            .collect()
    }

    // ── rendering ─────────────────────────────────────────────────────

    fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        if area.width < 20 || area.height < 6 {
            return;
        }
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(3),
                Constraint::Length(3),
                Constraint::Length(1),
            ])
            .split(area);
        let borders = if self.plain_ui {
            Borders::NONE
        } else {
            Borders::ALL
        };
        let header_style = if self.colors {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        frame.render_widget(
            Paragraph::new(truncate_display(&self.header_text(), area.width as usize))
                .style(header_style),
            chunks[0],
        );

        if let Some(modal) = self.modal.as_ref().filter(|_| self.plain_ui) {
            // Compat TUI: inline panel in the main area, no overlay/borders.
            modal.render_inline(frame, chunks[1], self.colors);
        } else {
            let panels = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(36), Constraint::Percentage(64)])
                .split(chunks[1]);

            // Rooms panel.
            frame.render_widget(Clear, panels[0]);
            frame.render_widget(
                Block::default()
                    .title(" Rooms ")
                    .borders(borders)
                    .border_style(self.border_style()),
                panels[0],
            );
            let room_inner = inner(panels[0]);
            let mut room_lines: Vec<Line> = Vec::new();
            for row in self.room_rows(room_inner.width as usize) {
                room_lines.push(Line::raw(row));
            }
            frame.render_widget(Paragraph::new(Text::from(room_lines)), room_inner);

            // Logs / events panel.
            frame.render_widget(Clear, panels[1]);
            frame.render_widget(
                Block::default()
                    .title(" Logs / Events ")
                    .borders(borders)
                    .border_style(self.border_style()),
                panels[1],
            );
            let log_inner = inner(panels[1]);
            let mut log_lines: Vec<Line> = Vec::new();
            for (text, level) in self.log_rows(log_inner.height as usize, log_inner.width as usize)
            {
                log_lines.push(Line::from(Span::styled(text, level.style(self.colors))));
            }
            frame.render_widget(Paragraph::new(Text::from(log_lines)), log_inner);
        }

        // Input / viewer panel.
        frame.render_widget(Clear, chunks[2]);
        frame.render_widget(
            Block::default()
                .title(if self.write { " Command " } else { " Viewer " })
                .borders(borders)
                .border_style(self.border_style()),
            chunks[2],
        );
        let input_inner = inner(chunks[2]);
        frame.render_widget(
            Paragraph::new(truncate_display(
                &self.input_text(),
                input_inner.width as usize,
            )),
            input_inner,
        );

        // Status / footer line.
        let footer = if self.status.is_empty() {
            format!(" {}", self.footer_text())
        } else {
            format!(" {}  |  {}", self.status, self.footer_text())
        };
        frame.render_widget(
            Paragraph::new(truncate_display(&footer, area.width as usize)),
            chunks[3],
        );

        if self.palette_open {
            self.render_palette(frame, area, borders);
        }
        if let Some(modal) = self.modal.as_ref().filter(|_| !self.plain_ui) {
            modal.render_popup(frame, area, self.colors);
        }
    }

    fn border_style(&self) -> Style {
        if self.colors {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default()
        }
    }

    fn palette_style(&self) -> Style {
        let base = Style::default().add_modifier(Modifier::REVERSED);
        if self.colors {
            base.fg(Color::White).bg(Color::Blue)
        } else {
            base
        }
    }

    fn render_palette(&self, frame: &mut Frame, area: Rect, borders: Borders) {
        let width = 44u16.min(area.width.saturating_sub(4)).max(20);
        let height = (self.commands.len() as u16 + 2).min(area.height.saturating_sub(2));
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let popup = Rect::new(x, y, width, height);
        frame.render_widget(Clear, popup);
        frame.render_widget(
            Block::default()
                .title(" Command palette ")
                .borders(borders)
                .border_style(self.border_style()),
            popup,
        );
        let inner_area = inner(popup);
        let rows = inner_area.height as usize;
        let start = self.palette_index.saturating_sub(rows.saturating_sub(1));
        let mut lines: Vec<Line> = Vec::new();
        for (index, command) in self.commands.iter().enumerate().skip(start).take(rows) {
            let style = if index == self.palette_index {
                self.palette_style()
            } else {
                Style::default()
            };
            let label = if command.dangerous {
                format!(
                    "{} {}",
                    translate(&self.language, "tui-palette-danger"),
                    command.name
                )
            } else {
                command.name.clone()
            };
            let text = format!(
                " {}",
                truncate_display(&label, inner_area.width.saturating_sub(2) as usize)
            );
            lines.push(Line::from(Span::styled(text, style)));
        }
        frame.render_widget(Paragraph::new(Text::from(lines)), inner_area);
    }
}

fn extract_log_line(frame: &Value) -> Option<&str> {
    if frame.get("type").and_then(Value::as_str) != Some("stream")
        || frame.get("stream").and_then(Value::as_str) != Some("logs")
    {
        return None;
    }
    let frames = frame.get("frames")?;
    if let Some(line) = frames.get("line").and_then(Value::as_str) {
        return Some(line);
    }
    frames
        .as_array()
        .and_then(|items| items.last())
        .and_then(|item| item.get("line"))
        .and_then(Value::as_str)
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

/// Parse a `confirmation.list` response into pending confirmations.
fn confirmations_from_json(value: &Value) -> Option<Vec<PendingConfirmation>> {
    let items = value.get("confirmations")?.as_array()?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id = item.get("id")?.as_str()?.trim().to_string();
        if id.is_empty() {
            return None;
        }
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let body_lines = item
            .get("body_lines")
            .and_then(Value::as_array)
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut choices = Vec::new();
        if let Some(raw_choices) = item.get("choices").and_then(Value::as_array) {
            for choice in raw_choices {
                let Some(choice_id) = choice.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let label = choice
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or(choice_id);
                let style = match choice.get("style").and_then(Value::as_str) {
                    Some("danger") => ChoiceStyle::Danger,
                    Some("primary") => ChoiceStyle::Primary,
                    _ => ChoiceStyle::Default,
                };
                let mut modal_choice = ModalChoice::new(choice_id, label, style);
                match choice_id {
                    "approve" | "confirm" => modal_choice = modal_choice.shortcut('y'),
                    "reject" => modal_choice = modal_choice.shortcut('n'),
                    _ => {}
                }
                choices.push(modal_choice);
            }
        }
        out.push(PendingConfirmation {
            id,
            kind: item
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("host_action")
                .to_string(),
            origin: item
                .get("origin")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            title,
            body_lines,
            choices,
            expires_at_ms: item
                .get("expires_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            danger: item.get("danger").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    Some(out)
}

fn normalize_command_text(command: &str) -> String {
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn command_matches(normalized: &str, name: &str) -> bool {
    normalized == name
        || normalized
            .strip_prefix(name)
            .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
}

/// Locale key for the impact summary of a dangerous command.
fn danger_impact_key(command: &str) -> &'static str {
    match command {
        "exit" => "tui-confirm-impact-exit",
        "room close" => "tui-confirm-impact-room-close",
        "kick" => "tui-confirm-impact-kick",
        "room kick" => "tui-confirm-impact-room-kick",
        "room force-move" => "tui-confirm-impact-room-force-move",
        "ban" => "tui-confirm-impact-ban",
        "broadcast all" => "tui-confirm-impact-broadcast-all",
        "broadcast room" => "tui-confirm-impact-broadcast-room",
        "update apply" => "tui-confirm-impact-update-apply",
        "update force" => "tui-confirm-impact-update-force",
        "update schedule" => "tui-confirm-impact-update-schedule",
        "plugin remove" => "tui-confirm-impact-plugin-remove",
        "plugin update" => "tui-confirm-impact-plugin-update",
        "plugin rollback" => "tui-confirm-impact-plugin-rollback",
        _ => "tui-confirm-impact-generic",
    }
}

fn complete_command(input: &str, commands: &[TuiCommand]) -> Option<String> {
    let prefix = input.trim();
    if prefix.is_empty() {
        return None;
    }
    let mut matches = commands
        .iter()
        .filter(|command| command.name.starts_with(prefix));
    let first = matches.next()?;
    if first.name == prefix || matches.next().is_some() {
        return None;
    }
    Some(first.name.clone())
}

fn inner(area: Rect) -> Rect {
    Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    }
}

/// Truncate to a display-cell budget (CJK wide characters count as two cells).
pub(crate) fn truncate_display(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut used = 0usize;
    let mut out = String::new();
    let mut truncated = false;
    for ch in text.chars() {
        let cell = if ch == '\t' {
            1
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(0)
        };
        if used + cell > width {
            truncated = true;
            break;
        }
        out.push(if ch == '\t' { ' ' } else { ch });
        used += cell;
    }
    if truncated && width > 1 {
        while used + 1 > width {
            let Some(last) = out.pop() else {
                break;
            };
            used = used.saturating_sub(UnicodeWidthChar::width(last).unwrap_or(0));
        }
        out.push('…');
    }
    out
}

// ── terminal session ─────────────────────────────────────────────────

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    alternate_screen: bool,
}

impl TerminalGuard {
    fn enter(alternate_screen: bool) -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if alternate_screen {
            execute!(stdout, EnterAlternateScreen)?;
        }
        execute!(stdout, Hide)?;
        install_panic_hook();
        let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
        terminal.clear()?;
        Ok(Self {
            terminal,
            alternate_screen,
        })
    }

    fn draw(&mut self, state: &TuiState) -> io::Result<()> {
        self.terminal.draw(|frame| state.render(frame))?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = self.terminal.show_cursor();
        let mut stdout = io::stdout();
        if self.alternate_screen {
            let _ = execute!(stdout, LeaveAlternateScreen);
        }
        let _ = execute!(stdout, Show);
    }
}

fn install_panic_hook() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
        }));
    });
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    let _ = execute!(stdout, LeaveAlternateScreen, Show);
}

async fn load_snapshot(client: &mut OpenUdsClient, state: &mut TuiState) -> anyhow::Result<()> {
    let status = client.server_status().await?;
    state.apply_status(&status);
    let rooms = client.room_list().await?;
    state.apply_rooms(&rooms);
    let users = client.users_list().await?;
    state.apply_users(&users);
    let history = client.logs_history(HISTORY_LIMIT).await?;
    state.apply_history(&history);
    let catalog = client.commands().await?;
    let Some(commands) = command_catalog(&catalog) else {
        anyhow::bail!("commands RPC returned no command catalog");
    };
    state.set_commands(commands);
    Ok(())
}

/// Extract the command catalog from the daemon `commands` RPC response.
///
/// `dangerous` is additive: daemons that do not send it are treated as
/// `false` so older daemons keep working without confirmation.
fn command_catalog(value: &Value) -> Option<Vec<TuiCommand>> {
    let items = value.get("commands")?.as_array()?;
    let mut commands = Vec::with_capacity(items.len());
    for item in items {
        commands.push(TuiCommand {
            name: item.get("name")?.as_str()?.to_string(),
            dangerous: item
                .get("dangerous")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    Some(commands)
}

async fn bounded_request<T>(
    request: impl Future<Output = Result<T, ClientError>>,
) -> Result<T, ClientError> {
    tokio::time::timeout(IO_TIMEOUT, request)
        .await
        .unwrap_or_else(|_| Err(ClientError::Protocol("request timed out".to_string())))
}

/// Ignore a rejected read while connected, but never keep a connection after
/// a transport error or timeout (the outgoing frame may have been partial).
fn optional_read<T>(result: Result<T, ClientError>) -> Result<Option<T>, ClientError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ClientError::Remote { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn refresh_confirmations(
    client: &mut OpenUdsClient,
    state: &mut TuiState,
) -> Result<bool, ClientError> {
    if state.confirmations_unsupported {
        return Ok(false);
    }
    let result = bounded_request(client.confirmation_list()).await;
    state.last_confirmation_poll = Some(Instant::now());
    state.now_ms = now_ms();
    match result {
        Ok(value) => Ok(state.apply_confirmations(&value)),
        Err(ClientError::Remote { code, .. }) if code == "UNKNOWN_COMMAND" => {
            state.mark_confirmations_unsupported();
            Ok(false)
        }
        Err(error) => optional_read::<Value>(Err(error)).map(|_| false),
    }
}

async fn refresh_snapshot(
    client: &mut OpenUdsClient,
    state: &mut TuiState,
) -> Result<(), ClientError> {
    if let Some(status) = optional_read(bounded_request(client.server_status()).await)? {
        state.apply_status(&status);
    }
    if let Some(rooms) = optional_read(bounded_request(client.room_list()).await)? {
        state.apply_rooms(&rooms);
    }
    if let Some(users) = optional_read(bounded_request(client.users_list()).await)? {
        state.apply_users(&users);
    }
    Ok(())
}

fn write_result<T>(result: Result<T, ClientError>) -> Result<Result<T, ClientError>, ClientError> {
    match result {
        ok @ (Ok(_) | Err(ClientError::Remote { .. })) => Ok(ok),
        Err(error) => Err(ClientError::Protocol(format!("{UNKNOWN_WRITE} ({error})"))),
    }
}

/// A connection is owned by this invocation only. Transport errors return
/// before a replacement is attempted, dropping the reader and queued frames.
async fn run_connected(
    mut client: OpenUdsClient,
    state: &mut TuiState,
    guard: &mut TerminalGuard,
) -> anyhow::Result<()> {
    let mut dirty = true;
    loop {
        if state.confirmation_poll_due(Instant::now()) {
            dirty |= refresh_confirmations(&mut client, state).await?;
        }
        let mut refresh = false;
        // A busy stream must not starve terminal input or reconnect detection.
        for _ in 0..64 {
            let Some(frame) = client.try_next_event()? else {
                break;
            };
            refresh |= state.apply_frame(&frame);
            dirty = true;
        }
        if refresh {
            refresh_snapshot(&mut client, state).await?;
        }
        if dirty {
            guard.draw(state)?;
            dirty = false;
        }
        if !event::poll(INPUT_TICK)? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                dirty = true;
                match state.handle_key(key) {
                    TuiAction::None => {}
                    TuiAction::Detach => return Ok(()),
                    TuiAction::Respond { id, choice } => {
                        let result = client.confirmation_respond(&id, &choice).await;
                        state.apply_confirmation_result(&id, &choice, write_result(result)?);
                        refresh_confirmations(&mut client, state).await?;
                    }
                    TuiAction::Submit(command) => {
                        state.submit_started(&command);
                        guard.draw(state)?;
                        let result = client.exec(&command).await;
                        state.apply_command_result(&command, write_result(result)?);
                        refresh_snapshot(&mut client, state).await?;
                        refresh_confirmations(&mut client, state).await?;
                    }
                }
            }
            Event::Resize(_, _) => dirty = true,
            _ => {}
        }
    }
}

fn reconnect_delay(attempt: usize) -> Duration {
    Duration::from_secs(match attempt {
        0 => 1,
        1 => 2,
        _ => 5,
    })
}

fn offline_detach(ctrl_b: &mut bool, key: KeyEvent) -> bool {
    if key.kind == KeyEventKind::Release {
        return false;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let prefix = std::mem::replace(ctrl_b, ctrl && key.code == KeyCode::Char('b'));
    matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'Q'))
        || (ctrl && matches!(key.code, KeyCode::Char('c' | 'd')))
        || (prefix && matches!(key.code, KeyCode::Char('d' | 'D')))
}

/// Drive a wait or a candidate connection without taking terminal input
/// away from the operator. Detaching drops the future and any client it owns.
async fn while_attached<T>(
    work: impl Future<Output = T>,
    mut detached: impl FnMut() -> io::Result<bool>,
) -> io::Result<Option<T>> {
    tokio::pin!(work);
    loop {
        if detached()? {
            return Ok(None);
        }
        tokio::select! {
            output = &mut work => return Ok((!detached()?).then_some(output)),
            _ = tokio::time::sleep(INPUT_TICK) => {}
        }
    }
}

async fn attach_connection(
    path: &Path,
    token: Option<&str>,
    mut state: TuiState,
) -> anyhow::Result<(OpenUdsClient, TuiState)> {
    let mut client = OpenUdsClient::connect(path, token).await?;
    load_snapshot(&mut client, &mut state).await?;
    client.subscribe_logs().await?;
    client
        .subscribe_events(crate::ui_client::ATTACH_EVENTS)
        .await?;
    match client.confirmation_list().await {
        Ok(value) if confirmations_from_json(&value).is_some() => {
            state.now_ms = now_ms();
            state.apply_confirmations(&value);
        }
        Ok(_) => anyhow::bail!("confirmation.list RPC returned an invalid list"),
        Err(ClientError::Remote { code, .. }) if code == "UNKNOWN_COMMAND" => {
            state.mark_confirmations_unsupported();
        }
        Err(error) => return Err(error.into()),
    }
    state.last_confirmation_poll = Some(Instant::now());
    state.set_attached();
    Ok((client, state))
}

fn poll_offline_input(
    ctrl_b: &mut bool,
    state: &TuiState,
    guard: &mut TerminalGuard,
) -> io::Result<bool> {
    // Bound the drain so repeated input cannot starve connection progress.
    for _ in 0..64 {
        if !event::poll(Duration::ZERO)? {
            break;
        }
        match event::read()? {
            Event::Key(key) if offline_detach(ctrl_b, key) => return Ok(true),
            Event::Resize(_, _) => guard.draw(state)?,
            _ => {}
        }
    }
    Ok(false)
}

enum ReconnectUpdate {
    Waiting(Duration),
    Connecting,
    Failed,
    PollInput,
}

async fn retry_connection<T, Wait, Attempt>(
    mut wait: impl FnMut(Duration) -> Wait,
    mut attempt: impl FnMut() -> Attempt,
    mut update: impl FnMut(ReconnectUpdate) -> io::Result<bool>,
) -> io::Result<Option<T>>
where
    Wait: Future<Output = ()>,
    Attempt: Future<Output = Option<T>>,
{
    let mut failures = 0usize;
    loop {
        let delay = reconnect_delay(failures);
        if update(ReconnectUpdate::Waiting(delay))?
            || while_attached(wait(delay), || update(ReconnectUpdate::PollInput))
                .await?
                .is_none()
            || update(ReconnectUpdate::Connecting)?
        {
            return Ok(None);
        }
        match while_attached(attempt(), || update(ReconnectUpdate::PollInput)).await? {
            None => return Ok(None),
            Some(Some(session)) => return Ok(Some(session)),
            Some(None) => {
                failures = failures.saturating_add(1);
                if update(ReconnectUpdate::Failed)? {
                    return Ok(None);
                }
            }
        }
    }
}

async fn reconnect(
    path: &Path,
    token: Option<&str>,
    state: &mut TuiState,
    guard: &mut TerminalGuard,
) -> anyhow::Result<Option<(OpenUdsClient, TuiState)>> {
    let mut ctrl_b = false;
    let (write, colors, plain_ui) = (state.write, state.colors, state.plain_ui);
    let language = state.language.clone();
    let session = retry_connection(
        tokio::time::sleep,
        || {
            let mut candidate = TuiState::new(write, colors, plain_ui);
            candidate.set_language(language.clone());
            async move {
                tokio::time::timeout(IO_TIMEOUT, attach_connection(path, token, candidate))
                    .await
                    .ok()
                    .and_then(Result::ok)
            }
        },
        |update| {
            match update {
                ReconnectUpdate::Waiting(delay) => {
                    state.status = format!("retry in {}s", delay.as_secs());
                }
                ReconnectUpdate::Connecting => state.status = "reconnecting…".to_string(),
                ReconnectUpdate::Failed => {
                    // A remote authentication error could contain credentials.
                    state.push_line(
                        "reconnect failed; check the daemon and its local endpoint",
                        Some(LineLevel::Warn),
                    );
                }
                ReconnectUpdate::PollInput => {
                    return poll_offline_input(&mut ctrl_b, state, guard);
                }
            }
            guard.draw(state)?;
            Ok(false)
        },
    )
    .await?;
    Ok(session.map(|(client, mut fresh)| {
        fresh.status = "reconnected; log history may have gaps".to_string();
        (client, fresh)
    }))
}

/// Attach the interactive TUI to the resolved OpenUDS endpoint.
///
/// The snapshot and daemon log ring are replayed before the terminal enters
/// raw/alternate mode, so a failed handshake never leaves the terminal dirty.
pub async fn run(path: &Path, token: Option<&str>, options: TuiOptions) -> anyhow::Result<()> {
    let profile = TerminalProfile::detect();
    let capabilities = match profile.console_mode() {
        ConsoleMode::Tui(capabilities) => capabilities,
        ConsoleMode::Line => TuiCapabilities {
            colors: false,
            alternate_screen: false,
            mouse_capture: false,
            bracketed_paste: false,
            ctrl_h_backspace: false,
            plain_ui: false,
        },
    };
    let mut state = TuiState::new(options.write, capabilities.colors, capabilities.plain_ui);
    state.set_language(client_language());
    let initial = tokio::time::timeout(IO_TIMEOUT, attach_connection(path, token, state));
    let (mut client, mut state) = initial.await??;
    let mut guard = TerminalGuard::enter(capabilities.alternate_screen)?;
    loop {
        let uncertain = match run_connected(client, &mut state, &mut guard).await {
            Ok(()) => return Ok(()),
            Err(error) => match error.downcast::<ClientError>() {
                Ok(error) => {
                    let uncertain = matches!(
                        &error,
                        ClientError::Protocol(message) if message.starts_with(UNKNOWN_WRITE)
                    );
                    state.mark_disconnected(&error);
                    uncertain
                }
                Err(error) => return Err(error),
            },
        };
        let Some((next, mut fresh)) = reconnect(path, token, &mut state, &mut guard).await? else {
            return Ok(());
        };
        if uncertain {
            fresh.push_line(UNKNOWN_WRITE, Some(LineLevel::Warn));
            fresh.status = format!("{UNKNOWN_WRITE}; logs may have gaps");
        }
        client = next;
        state = fresh;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_client::parse_client_language;
    use serde_json::json;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn ctrl(ch: char) -> KeyEvent {
        key(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    fn stream_frame(line: &str) -> Value {
        json!({
            "type": "stream",
            "stream": "logs",
            "user_id": 0,
            "frames": {"seq": 1, "line": line},
        })
    }

    fn catalog(entries: &[(&str, bool)]) -> Vec<TuiCommand> {
        entries
            .iter()
            .map(|(name, dangerous)| TuiCommand {
                name: (*name).to_string(),
                dangerous: *dangerous,
            })
            .collect()
    }

    fn full_catalog() -> Vec<TuiCommand> {
        catalog(&[
            ("help", false),
            ("rooms", false),
            ("banlist", false),
            ("unban", false),
            ("config reload", false),
            ("room set", false),
            ("room ready", false),
            ("room start", false),
            ("admin-id", false),
            ("logout", false),
            ("exit", true),
            ("room close", true),
            ("room kick", true),
            ("room force-move", true),
            ("kick", true),
            ("ban", true),
            ("broadcast all", true),
            ("broadcast room", true),
            ("broadcast user", false),
            ("update apply", true),
            ("update force", true),
            ("update schedule", true),
            ("plugin remove", true),
            ("plugin update", true),
            ("plugin rollback", true),
        ])
    }

    fn render_state(state: &TuiState, width: u16, height: u16) -> String {
        use ratatui::backend::TestBackend;
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| state.render(frame))
            .expect("draw TUI frame");
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn event_frame(event_type: &str) -> Value {
        json!({
            "type": "event",
            "event_type": event_type,
            "data": {"room_id": 1},
            "event_id": 7,
            "timestamp": 1,
        })
    }

    #[test]
    fn snapshot_history_and_frames_populate_the_view() {
        let mut state = TuiState::new(false, false, false);
        state.apply_status(&json!({"version": "2.0.0", "running": true}));
        state.apply_rooms(&json!({"rooms": [{
            "room_id": "1",
            "state": "playing",
            "player_count": 3,
            "chart_name": "Chart",
        }]}));
        state.apply_users(&json!({"users": [{"user_id": 1, "name": "a"}]}));
        // `logs.history` is newest-first; the viewer replays oldest-first.
        state.apply_history(&json!({"entries": [
            {"seq": 2, "line": "INFO second line"},
            {"seq": 1, "line": "INFO first line"},
        ]}));
        state.set_attached();

        let rows: Vec<String> = state
            .log_rows(10, 80)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert_eq!(rows, vec!["INFO first line", "INFO second line"]);
        assert!(state.header_text().contains("Phira-mp+ v2.0.0"));
        assert!(state.header_text().contains("running=true"));
        assert!(state.header_text().contains("rooms=1"));
        assert!(state.header_text().contains("users=1"));
        assert!(state.room_rows(80)[0].contains("playing"));

        assert!(!state.apply_frame(&stream_frame("WARN live warning")));
        assert!(state.apply_frame(&event_frame("room.updated")));
        assert!(state.apply_frame(&event_frame("round.completed")));
        assert!(!state.apply_frame(&event_frame("plugin.event")));
        let rows = state.log_rows(10, 80);
        let levels: Vec<LineLevel> = rows.iter().map(|(_, level)| *level).collect();
        assert_eq!(
            levels,
            vec![
                LineLevel::Info,
                LineLevel::Info,
                LineLevel::Warn,
                LineLevel::Event,
                LineLevel::Event,
                LineLevel::Event,
            ]
        );
        let texts: Vec<&str> = rows.iter().map(|(text, _)| text.as_str()).collect();
        assert!(texts[2].contains("WARN live warning"));
        assert!(texts[3].contains("[event] room.updated"));
        assert!(texts[4].contains("[event] round.completed"));
        assert!(texts[5].contains("[event] plugin.event"));
    }

    #[test]
    fn read_only_viewer_blocks_input_and_palette() {
        let mut state = TuiState::new(false, true, false);
        state.set_attached();
        assert_eq!(state.handle_key(ctrl('p')), TuiAction::None);
        assert!(!state.palette_open);
        assert!(state.status.contains("--write"));

        let action = state.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE));
        assert_eq!(action, TuiAction::None);
        assert!(state.input.is_empty());
        assert!(state.input_text().contains("read-only"));
        assert!(state.footer_text().contains("read-only"));
        assert!(state.header_text().contains("[read-only]"));
    }

    #[test]
    fn write_mode_palette_completion_and_submit() {
        let mut state = TuiState::new(true, true, false);
        state.set_commands(catalog(&[
            ("help", false),
            ("rooms", false),
            ("check-config", false),
        ]));
        state.set_attached();
        assert!(state.header_text().contains("[write]"));

        // Ctrl-P opens the palette; Down selects the second command; Enter
        // inserts it into the input.
        assert_eq!(state.handle_key(ctrl('p')), TuiAction::None);
        assert!(state.palette_open);
        state.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
        state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!state.palette_open);
        assert_eq!(state.input, "rooms");

        // Tab completes a unique prefix from the daemon command catalog.
        state.input.clear();
        for ch in "che".chars() {
            state.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        state.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(state.input, "check-config");

        // Enter submits and clears the prompt; output returns to the log view.
        let action = state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, TuiAction::Submit("check-config".to_string()));
        assert!(state.input.is_empty());
        state.submit_started("check-config");
        state.apply_command_result("check-config", Ok(vec!["config ok".to_string()]));
        let texts: Vec<String> = state
            .log_rows(10, 80)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert!(texts.iter().any(|line| line == "> check-config"));
        assert!(texts.iter().any(|line| line == "config ok"));
        assert!(state.status.contains("finished"));
    }

    #[test]
    fn palette_lists_daemon_commands_and_wraps_selection() {
        let catalog = json!({"commands": [{"name": "alpha"}, {"name": "beta"}]});
        let commands = command_catalog(&catalog).expect("command catalog");
        let mut state = TuiState::new(true, false, false);
        state.set_commands(commands);
        state.set_attached();
        let names: Vec<&str> = state
            .commands
            .iter()
            .map(|command| command.name.as_str())
            .collect();
        assert_eq!(names, vec!["alpha", "beta"]);
        assert_eq!(state.handle_key(ctrl('p')), TuiAction::None);
        assert!(state.palette_open);
        state.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(state.palette_index, 1);
        state.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(state.palette_index, 0);
        state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(state.input, "alpha");
        assert!(!state.palette_open);
    }

    #[test]
    fn empty_command_catalog_keeps_palette_navigation_safe() {
        let mut state = TuiState::new(true, false, false);
        state.set_attached();
        assert_eq!(state.handle_key(ctrl('p')), TuiAction::None);
        assert!(state.palette_open);
        state.handle_key(key(KeyCode::Up, KeyModifiers::NONE));
        state.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
        state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(state.input.is_empty());
        assert!(!state.palette_open);
        assert_eq!(complete_command("roo", &state.commands), None);
    }

    #[test]
    fn malformed_command_catalog_is_rejected() {
        assert!(command_catalog(&json!({})).is_none());
        assert!(command_catalog(&json!({"commands": [{"group": "core"}]})).is_none());
        assert_eq!(
            command_catalog(&json!({"commands": [{"name": "help"}]})),
            Some(vec![TuiCommand {
                name: "help".to_string(),
                dangerous: false,
            }])
        );
        // `dangerous` is additive: missing or non-boolean values default to
        // false; an explicit true marks the command.
        assert_eq!(
            command_catalog(&json!({"commands": [
                {"name": "exit", "dangerous": true},
                {"name": "rooms", "dangerous": false},
                {"name": "weird", "dangerous": "yes"},
            ]})),
            Some(vec![
                TuiCommand {
                    name: "exit".to_string(),
                    dangerous: true,
                },
                TuiCommand {
                    name: "rooms".to_string(),
                    dangerous: false,
                },
                TuiCommand {
                    name: "weird".to_string(),
                    dangerous: false,
                },
            ])
        );
    }

    #[test]
    fn client_language_detection_parses_posix_locales() {
        let simplified = parse_client_language("zh_CN.UTF-8").expect("zh-CN locale");
        assert_eq!(translate(&simplified, "tui-confirm-title"), "确认执行命令");
        let traditional = parse_client_language("zh_TW.UTF-8").expect("zh-TW locale");
        assert_eq!(translate(&traditional, "tui-confirm-title"), "確認執行命令");
        let english = parse_client_language("en_US.UTF-8").expect("en-US locale");
        assert_eq!(translate(&english, "tui-confirm-title"), "Confirm command");
        assert!(parse_client_language("C").is_none());
        assert!(parse_client_language("POSIX").is_none());
        assert!(parse_client_language("").is_none());
        // Unknown languages still resolve through the English bundle.
        let other = parse_client_language("fr_FR.UTF-8").expect("fr locale");
        assert_eq!(translate(&other, "tui-confirm-title"), "Confirm command");
    }

    #[test]
    fn confirmation_locale_keys_exist_in_all_three_languages() {
        for tag in ["en-US", "zh-CN", "zh-TW"] {
            let language = tag.parse::<Language>().expect("language");
            for key in [
                "tui-confirm-title",
                "tui-confirm-command",
                "tui-confirm-impact-generic",
                "tui-confirm-impact-exit",
                "tui-confirm-impact-room-close",
                "tui-confirm-impact-kick",
                "tui-confirm-impact-room-kick",
                "tui-confirm-impact-room-force-move",
                "tui-confirm-impact-ban",
                "tui-confirm-impact-broadcast-all",
                "tui-confirm-impact-broadcast-room",
                "tui-confirm-impact-update-apply",
                "tui-confirm-impact-update-force",
                "tui-confirm-impact-update-schedule",
                "tui-confirm-impact-plugin-remove",
                "tui-confirm-impact-plugin-update",
                "tui-confirm-impact-plugin-rollback",
                "tui-confirm-choice-execute",
                "tui-confirm-choice-cancel",
                "tui-confirm-choice-later",
                "tui-confirm-hint",
                "tui-confirm-cancelled",
                "tui-palette-danger",
            ] {
                let translated = translate(&language, key);
                assert_ne!(translated, key, "{tag} is missing locale key {key}");
                assert!(!translated.is_empty(), "{tag} key {key} is empty");
            }
        }
        let zh = "zh-CN".parse::<Language>().expect("language");
        let command_line = translate_with_args(&zh, "tui-confirm-command", &[("command", "exit")]);
        assert!(command_line.contains("exit"), "unexpected: {command_line}");
        assert!(command_line.contains('：'), "zh-CN must be localized");
    }

    #[test]
    fn reconnect_backoff_caps_and_offline_keys_only_detach() {
        let delays: Vec<u64> = (0..6)
            .map(|attempt| reconnect_delay(attempt).as_secs())
            .collect();
        assert_eq!(delays, [1, 2, 5, 5, 5, 5]);
        assert_eq!(reconnect_delay(usize::MAX), Duration::from_secs(5));
        let mut prefix = false;
        assert!(!offline_detach(&mut prefix, ctrl('b')));
        assert!(offline_detach(
            &mut prefix,
            key(KeyCode::Char('d'), KeyModifiers::NONE)
        ));
        assert!(!offline_detach(
            &mut prefix,
            key(KeyCode::Char('y'), KeyModifiers::NONE)
        ));
        assert!(offline_detach(
            &mut prefix,
            key(KeyCode::Esc, KeyModifiers::NONE)
        ));
    }

    #[tokio::test]
    async fn retry_driver_recovers_after_repeated_failures() {
        let mut delays = Vec::new();
        let mut attempts = 0;
        let session = retry_connection(
            |delay| {
                delays.push(delay.as_secs());
                std::future::ready(())
            },
            || {
                attempts += 1;
                std::future::ready((attempts == 4).then_some("session"))
            },
            |_| Ok(false),
        )
        .await
        .expect("retry driver");
        assert_eq!(session, Some("session"));
        assert_eq!(delays, [1, 2, 5, 5]);
        assert_eq!(attempts, 4);
    }

    #[tokio::test]
    async fn detach_drops_in_flight_candidate() {
        use std::cell::Cell;

        struct DropMark<'a>(&'a Cell<bool>);
        impl Drop for DropMark<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }

        let started = Cell::new(false);
        let dropped = Cell::new(false);
        let result = while_attached(
            async {
                let _guard = DropMark(&dropped);
                started.set(true);
                std::future::pending::<()>().await;
            },
            || Ok(started.get()),
        )
        .await
        .expect("detach");
        assert!(result.is_none());
        assert!(dropped.get(), "candidate future must not outlive detach");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacement_session_loads_fresh_state_without_replaying_a_write() {
        use crate::openuds::{protocol, session::Session, socket};
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("pmp-reconnect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).expect("create stub directory");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("private stub directory");
        let path = dir.join("pmp.sock");
        let listener = socket::bind(&path).expect("bind stub");
        let server = tokio::spawn(async move {
            for generation in 0..2 {
                let mut stream = listener.accept().await.expect("accept").stream;
                let auth = protocol::read_frame_async(&mut stream).await.expect("auth");
                assert_eq!(auth["type"], "authenticate");
                protocol::write_frame_async(&mut stream, &json!({"type": "authenticated"}))
                    .await
                    .expect("authenticated");
                for (method, data) in [
                    (
                        "server.status",
                        json!({"version": format!("gen-{generation}")}),
                    ),
                    ("room.list", json!({"rooms": []})),
                    ("users.list", json!({"users": []})),
                    ("logs.history", json!({"entries": []})),
                    (
                        "commands",
                        json!({"commands": [{"name": format!("cmd-{generation}")}]}),
                    ),
                    ("subscribe_stream", json!({"type": "stream_subscribed"})),
                    ("subscribe", json!({"type": "subscribed"})),
                    (
                        "confirmation.list",
                        json!({"confirmations": [
                            host_confirmation(&format!("cfm-{generation}"), "Test", 0)
                        ]}),
                    ),
                ] {
                    let frame = protocol::read_frame_async(&mut stream)
                        .await
                        .expect("request");
                    let reply = if method.starts_with("subscribe") {
                        assert_eq!(frame["type"], method);
                        data
                    } else {
                        assert_eq!(frame["command"], method);
                        Session::success_response(frame["id"].as_str(), data)
                    };
                    protocol::write_frame_async(&mut stream, &reply)
                        .await
                        .expect("reply");
                }
                if generation == 0 {
                    let frame = protocol::read_frame_async(&mut stream)
                        .await
                        .expect("old write");
                    assert_eq!(frame["command"], "confirmation.respond");
                    // Simulate a lost response after the write was received.
                } else {
                    assert!(protocol::read_frame_async(&mut stream).await.is_err());
                }
            }
        });
        let (mut client, mut old) =
            attach_connection(&path, None, TuiState::new(false, false, false))
                .await
                .expect("first attach");
        assert_eq!(old.modal.as_ref().and_then(Modal::id), Some("cfm-0"));
        let result = client.confirmation_respond("cfm-0", "approve").await;
        let error = write_result(result).expect_err("lost response");
        assert!(error.to_string().contains(UNKNOWN_WRITE));
        drop(client);
        old.mark_disconnected(&error);
        assert!(!old.connected);
        assert!(old.modal.is_none());
        assert!(old.confirmations.is_empty());
        let (client, fresh) = retry_connection(
            |_| std::future::ready(()),
            || async {
                Some(
                    attach_connection(&path, None, TuiState::new(old.write, false, false))
                        .await
                        .expect("replacement attach"),
                )
            },
            |_| Ok(false),
        )
        .await
        .expect("retry driver")
        .expect("replacement session");
        assert!(fresh.connected);
        assert!(!fresh.write);
        assert_eq!(fresh.server_version, "gen-1");
        assert_eq!(fresh.commands[0].name, "cmd-1");
        assert_eq!(fresh.modal.as_ref().and_then(Modal::id), Some("cfm-1"));
        drop(client);
        tokio::time::timeout(IO_TIMEOUT, server)
            .await
            .expect("stub deadline")
            .expect("stub completed without another write");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn load_snapshot_requires_the_daemon_command_catalog() {
        use crate::openuds::protocol;
        use crate::openuds::socket;
        use std::path::PathBuf;
        use tokio::io::AsyncWrite;

        async fn write_json(stream: &mut (impl AsyncWrite + Unpin), value: &Value) {
            protocol::write_frame_async(stream, value)
                .await
                .expect("write frame");
        }

        let id = uuid::Uuid::new_v4();
        let (endpoint, cleanup): (PathBuf, Option<PathBuf>) = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let dir = std::env::temp_dir().join(format!("pmp-tui-commands-{id}"));
                std::fs::create_dir_all(&dir).expect("create test dir");
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                    .expect("chmod test dir");
                (dir.join("pmp.sock"), Some(dir))
            }
            #[cfg(windows)]
            {
                let endpoint = PathBuf::from(format!(
                    r"\\.\pipe\pmp-tui-commands-{}-{id}",
                    std::process::id()
                ));
                (endpoint, None)
            }
        };
        let listener = socket::bind(&endpoint).expect("bind stub");
        let server = tokio::spawn(async move {
            let connection = listener.accept().await.expect("accept");
            let mut stream = connection.stream;
            while let Ok(frame) = protocol::read_frame_async(&mut stream).await {
                let Some(kind) = frame.get("type").and_then(Value::as_str) else {
                    continue;
                };
                match kind {
                    "authenticate" => {
                        write_json(
                            &mut stream,
                            &json!({"type": "authenticated", "session_id": "test"}),
                        )
                        .await;
                    }
                    "command" => {
                        let req_id = frame.get("id").and_then(Value::as_str);
                        let command = frame.get("command").and_then(Value::as_str).unwrap_or("");
                        let reply = if command == "commands" {
                            crate::openuds::session::Session::error_response(
                                req_id,
                                "COMMAND_ERROR",
                                "commands unavailable",
                            )
                        } else {
                            let data = match command {
                                "server.status" => json!({"version": "1.0.0", "running": true}),
                                "room.list" => json!({"rooms": []}),
                                "users.list" => json!({"users": []}),
                                "logs.history" => json!({"entries": []}),
                                _ => json!({}),
                            };
                            crate::openuds::session::Session::success_response(req_id, data)
                        };
                        write_json(&mut stream, &reply).await;
                    }
                    _ => {}
                }
            }
        });

        let mut client = OpenUdsClient::connect(&endpoint, None)
            .await
            .expect("connect");
        let mut state = TuiState::new(true, true, false);
        let error = load_snapshot(&mut client, &mut state)
            .await
            .expect_err("commands RPC failure must fail attach");
        assert!(
            error.to_string().contains("commands unavailable"),
            "unexpected error: {error}"
        );
        assert!(state.commands.is_empty());
        drop(client);
        server.abort();
        if let Some(dir) = cleanup {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn ctrl_b_prefix_detaches_and_swallows_the_next_key() {
        let mut state = TuiState::new(true, true, false);
        // Ctrl-B then d detaches.
        assert_eq!(state.handle_key(ctrl('b')), TuiAction::None);
        assert_eq!(
            state.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE)),
            TuiAction::Detach
        );
        // Ctrl-B then an unrelated key is consumed without editing the input.
        state.handle_key(ctrl('b'));
        assert_eq!(
            state.handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE)),
            TuiAction::None
        );
        assert!(state.input.is_empty());
        // Ctrl-C always detaches.
        assert_eq!(state.handle_key(ctrl('c')), TuiAction::Detach);
        // Ctrl-D detaches only when the prompt is empty (write mode).
        assert_eq!(
            state.handle_key(key(KeyCode::Char('h'), KeyModifiers::NONE)),
            TuiAction::None
        );
        assert_eq!(state.handle_key(ctrl('d')), TuiAction::None);
        state.input.clear();
        assert_eq!(state.handle_key(ctrl('d')), TuiAction::Detach);
        // Read-only `q` detaches.
        let mut viewer = TuiState::new(false, false, false);
        assert_eq!(
            viewer.handle_key(key(KeyCode::Char('q'), KeyModifiers::NONE)),
            TuiAction::Detach
        );
    }

    #[test]
    fn errors_and_disconnects_are_visible() {
        let mut state = TuiState::new(true, false, false);
        state.set_attached();
        state.submit_started("rooms");
        state.apply_command_result(
            "rooms",
            Err(ClientError::Remote {
                code: "BAD".to_string(),
                message: "nope".to_string(),
            }),
        );
        state.mark_disconnected(&ClientError::Closed);
        let texts: Vec<String> = state
            .log_rows(20, 120)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert!(texts
            .iter()
            .any(|line| line.contains("error: OpenUDS request failed")));
        assert!(texts
            .iter()
            .any(|line| line.contains("disconnected from pmpd")));
        assert!(state.header_text().contains("[disconnected]"));
        assert!(state.footer_text().contains("disconnected"));
    }

    #[test]
    fn log_ring_is_bounded_and_scroll_clamps() {
        let mut state = TuiState::new(false, false, false);
        for index in 0..(MAX_LOG_LINES + 25) {
            state.push_line(&format!("INFO line {index}"), None);
        }
        assert_eq!(state.lines.len(), MAX_LOG_LINES);
        assert_eq!(state.lines.front().unwrap().text, "INFO line 25");
        assert_eq!(
            state.lines.back().unwrap().text,
            format!("INFO line {}", MAX_LOG_LINES + 24)
        );

        state.handle_key(key(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(state.scroll_back, 10);
        state.handle_key(key(KeyCode::PageUp, KeyModifiers::NONE));
        assert_eq!(state.scroll_back, 20);
        let visible: Vec<String> = state
            .log_rows(3, 80)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert_eq!(
            visible,
            vec![
                format!("INFO line {}", MAX_LOG_LINES + 25 - 23),
                format!("INFO line {}", MAX_LOG_LINES + 25 - 22),
                format!("INFO line {}", MAX_LOG_LINES + 25 - 21),
            ]
        );
        state.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE));
        assert_eq!(state.scroll_back, 10);
        for _ in 0..10 {
            state.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE));
        }
        assert_eq!(state.scroll_back, 0);
        let tail = state.log_rows(2, 80);
        assert_eq!(tail.len(), 2);
        assert!(tail[1].0.ends_with(&format!("{}", MAX_LOG_LINES + 24)));
    }

    #[test]
    fn view_models_fit_narrow_widths_and_handle_empty_state() {
        let state = TuiState::new(false, false, true);
        assert_eq!(state.room_rows(40), vec!["(no active rooms)"]);
        assert_eq!(
            state.log_rows(5, 40),
            vec![("(no log lines yet)".to_string(), LineLevel::Info)]
        );
        let long = format!("中文{}", "x".repeat(80));
        let cut = truncate_display(&long, 10);
        assert!(cut.ends_with('…'));
        let width: usize = cut
            .chars()
            .map(|ch| UnicodeWidthChar::width(ch).unwrap_or(0))
            .sum();
        assert!(width <= 10);
        assert_eq!(truncate_display("abc", 0), "");
        assert_eq!(truncate_display("abc", 10), "abc");
    }

    #[test]
    fn room_rows_show_runtime_chart_duration_state() {
        let mut state = TuiState::new(false, false, false);
        state.apply_rooms(&json!({"rooms": [
            {
                "room_id": "a", "state": "playing", "player_count": 2,
                "chart_id": 7, "chart_name": "A",
                "chart_duration_state": "ready", "chart_duration_secs": 276.4
            },
            {
                "room_id": "b", "state": "playing", "player_count": 2,
                "chart_id": 8, "chart_name": "B",
                "chart_duration_state": "pending"
            },
            {
                "room_id": "c", "state": "playing", "player_count": 2,
                "chart_id": 9, "chart_name": "C",
                "chart_duration_state": "unavailable"
            },
            {"room_id": "d", "state": "selecting", "player_count": 0, "chart_name": null}
        ]}));
        let rows = state.room_rows(120);
        assert!(rows[0].contains("276.4s"), "ready row: {}", rows[0]);
        assert!(rows[1].ends_with("…"), "pending row: {}", rows[1]);
        assert!(rows[2].ends_with('?'), "unavailable row: {}", rows[2]);
        assert!(rows[3].ends_with('-'), "no-chart/legacy row: {}", rows[3]);
    }

    #[test]
    fn dangerous_commands_require_confirmation_in_write_mode() {
        let dangerous = [
            "exit",
            "room close 7",
            "room kick 7 5",
            "room force-move 7 5",
            "kick 5",
            "ban 5",
            "ban ip 192.0.2.1",
            "broadcast all hello",
            "broadcast room 7 hello",
            "update apply",
            "update force",
            "update schedule",
            "plugin remove demo",
            "plugin update demo --file x --sha256 abc",
            "plugin rollback demo",
        ];
        for command in dangerous {
            let mut state = TuiState::new(true, true, false);
            state.set_commands(full_catalog());
            state.set_attached();
            state.input = command.to_string();
            assert_eq!(
                state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
                TuiAction::None,
                "{command} must not execute before confirmation"
            );
            let modal = state
                .modal
                .as_ref()
                .unwrap_or_else(|| panic!("{command}: expected confirmation modal"));
            assert!(
                modal.title().contains("Confirm"),
                "{command}: {}",
                modal.title()
            );
            assert!(
                modal.body()[0].contains(command),
                "{command}: {}",
                modal.body()[0]
            );
            assert!(modal.body().len() >= 2, "{command}: impact summary missing");
            assert_eq!(modal.selected(), 0);
            assert_eq!(
                modal.selected_choice().map(|choice| choice.id.as_str()),
                Some("cancel"),
                "{command}: cancel must be preselected"
            );
            assert_eq!(state.pending_command.as_deref(), Some(command));
            // `y` confirms and submits the exact original command text.
            assert_eq!(
                state.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE)),
                TuiAction::Submit(command.to_string()),
                "{command}"
            );
            assert!(state.modal.is_none());
            assert!(state.pending_command.is_none());
            assert!(state.input.is_empty());
        }
    }

    #[test]
    fn modal_navigation_and_enter_confirms_or_cancels() {
        // Down selects Execute; Enter submits.
        let mut state = TuiState::new(true, false, false);
        state.set_commands(full_catalog());
        state.set_attached();
        state.input = "room close 7".to_string();
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Down, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert_eq!(state.modal.as_ref().map(Modal::selected), Some(1));
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::Submit("room close 7".to_string())
        );
        // The default selection is Cancel: Enter cancels without executing.
        let mut state = TuiState::new(true, false, false);
        state.set_commands(full_catalog());
        state.set_attached();
        state.input = "exit".to_string();
        state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert!(state.modal.is_none());
        assert_eq!(state.input, "exit");
        assert!(state.status.contains("Cancelled"));
    }

    #[test]
    fn cancelling_dangerous_confirmation_never_executes() {
        let cancellations = [
            key(KeyCode::Esc, KeyModifiers::NONE),
            key(KeyCode::Char('n'), KeyModifiers::NONE),
        ];
        for cancel in cancellations {
            let mut state = TuiState::new(true, false, false);
            state.set_commands(full_catalog());
            state.set_attached();
            state.input = "exit".to_string();
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
            assert!(state.modal.is_some());
            assert_eq!(state.handle_key(cancel), TuiAction::None);
            assert!(state.modal.is_none());
            assert!(state.pending_command.is_none());
            assert_eq!(state.input, "exit");
            assert!(state.status.contains("not executed"), "{}", state.status);
            // Focus returns to the prompt: typing edits the retained command.
            state.handle_key(key(KeyCode::Backspace, KeyModifiers::NONE));
            assert_eq!(state.input, "exi");
        }
    }

    #[test]
    fn safe_commands_run_without_confirmation() {
        for command in [
            "rooms",
            "banlist",
            "unban 5",
            "config reload",
            "room set 7 lock true",
            "room ready 7",
            "room start 7",
            "admin-id list",
            "broadcast user 5 hi",
            "logout",
            "no-such-command",
        ] {
            let mut state = TuiState::new(true, false, false);
            state.set_commands(full_catalog());
            state.set_attached();
            state.input = command.to_string();
            assert_eq!(
                state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
                TuiAction::Submit(command.to_string()),
                "{command} must run without confirmation"
            );
            assert!(state.modal.is_none(), "{command}");
            assert!(state.input.is_empty(), "{command}");
        }
    }

    #[test]
    fn old_daemon_catalog_without_dangerous_flag_does_not_confirm() {
        // `dangerous` is additive; catalogs from older daemons default to false.
        let commands = command_catalog(&json!({"commands": [{"name": "exit"}]}))
            .expect("legacy command catalog");
        let mut state = TuiState::new(true, false, false);
        state.set_commands(commands);
        state.set_attached();
        state.input = "exit".to_string();
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::Submit("exit".to_string())
        );
        assert!(state.modal.is_none());
    }

    #[test]
    fn palette_completion_and_detach_paths_with_dangerous_commands() {
        let mut state = TuiState::new(true, true, false);
        state.set_commands(catalog(&[("rooms", false), ("exit", true)]));
        state.set_attached();
        // Palette inserts the dangerous command; the following Enter asks for
        // confirmation instead of submitting.
        assert_eq!(state.handle_key(ctrl('p')), TuiAction::None);
        assert!(state.palette_open);
        assert_eq!(
            state.handle_key(key(KeyCode::Down, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert!(!state.palette_open);
        assert_eq!(state.input, "exit");
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert!(state.modal.is_some());
        assert_eq!(
            state.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert!(state.modal.is_none());

        // Tab completion reaches the same confirmation path.
        state.input.clear();
        for ch in "exi".chars() {
            state.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        state.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(state.input, "exit");
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert!(state.modal.is_some());

        // Ctrl-B d still detaches while the modal is open and never submits.
        assert_eq!(state.handle_key(ctrl('b')), TuiAction::None);
        assert_eq!(
            state.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE)),
            TuiAction::Detach
        );
        assert_eq!(state.pending_command.as_deref(), Some("exit"));
    }

    #[test]
    fn read_only_mode_never_confirms_or_executes_dangerous_commands() {
        let mut state = TuiState::new(false, true, false);
        state.set_commands(full_catalog());
        state.set_attached();
        for ch in "exit".chars() {
            assert_eq!(
                state.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE)),
                TuiAction::None
            );
        }
        assert!(state.input.is_empty());
        // Even with a pre-filled input, read-only mode neither opens a modal
        // nor submits the command.
        state.input = "exit".to_string();
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert!(state.modal.is_none());
        assert_eq!(state.input, "exit");
        assert_eq!(state.handle_key(ctrl('p')), TuiAction::None);
        assert!(!state.palette_open);
    }

    #[test]
    fn confirmation_modal_uses_selected_language() {
        let mut state = TuiState::new(true, false, false);
        state.set_language("zh-CN".parse::<Language>().expect("language"));
        state.set_commands(full_catalog());
        state.set_attached();
        state.input = "exit".to_string();
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::None
        );
        let modal = state.modal.as_ref().expect("modal");
        assert_eq!(modal.title(), "确认执行命令");
        assert!(modal.body()[0].contains("exit"));
        assert!(modal.body()[1].contains("优雅关闭"));
        let labels: Vec<&str> = modal
            .choices()
            .iter()
            .map(|choice| choice.label.as_str())
            .collect();
        assert_eq!(labels, vec!["取消", "执行"]);
        assert!(state.footer_text().contains("选择"));
        assert_eq!(
            state.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert!(state.status.contains("已取消"));
    }

    #[test]
    fn modal_renders_in_full_tui_and_compat_inline_panel() {
        // Full TUI: centered popup with title, command, impact and choices.
        let mut state = TuiState::new(true, true, false);
        state.set_commands(full_catalog());
        state.set_attached();
        state.input = "exit".to_string();
        state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        let frame = render_state(&state, 100, 30);
        assert!(frame.contains("Confirm command"), "frame:\n{frame}");
        assert!(frame.contains("Command: exit"), "frame:\n{frame}");
        assert!(frame.contains("shut down the server"), "frame:\n{frame}");
        assert!(frame.contains("> Cancel"), "frame:\n{frame}");
        assert!(frame.contains("Execute"), "frame:\n{frame}");
        assert!(frame.contains("Up/Down select"), "frame:\n{frame}");

        // Compat TUI: inline panel in the main area without overlay borders.
        let mut compat = TuiState::new(true, false, true);
        compat.set_commands(full_catalog());
        compat.set_attached();
        compat.input = "room close 7".to_string();
        compat.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        let frame = render_state(&compat, 100, 30);
        assert!(frame.contains("== Confirm command =="), "frame:\n{frame}");
        assert!(frame.contains("Command: room close 7"), "frame:\n{frame}");
        assert!(frame.contains("dissolves the room"), "frame:\n{frame}");
        assert!(frame.contains("> Cancel"), "frame:\n{frame}");
        assert!(
            !frame.contains('┌') && !frame.contains('│'),
            "compat frame must not draw overlay borders:\n{frame}"
        );

        // Cancelling closes the modal and shows the localized status line.
        compat.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
        let frame = render_state(&compat, 100, 30);
        assert!(frame.contains("not executed"), "frame:\n{frame}");
        assert!(!frame.contains("== Confirm command =="), "frame:\n{frame}");
    }

    #[test]
    fn palette_marks_dangerous_commands() {
        let mut state = TuiState::new(true, false, false);
        state.set_commands(catalog(&[("exit", true), ("rooms", false)]));
        state.set_attached();
        assert_eq!(state.handle_key(ctrl('p')), TuiAction::None);
        let frame = render_state(&state, 80, 24);
        assert!(frame.contains("[danger] exit"), "frame:\n{frame}");
        assert!(frame.contains(" rooms"), "frame:\n{frame}");
    }

    #[test]
    fn modal_render_survives_narrow_and_small_terminals() {
        let mut state = TuiState::new(true, false, false);
        state.set_commands(full_catalog());
        state.set_attached();
        state.input = "exit".to_string();
        state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        for (width, height) in [(10, 3), (20, 6), (24, 8), (80, 24)] {
            let _ = render_state(&state, width, height);
        }
        let mut compat = TuiState::new(true, false, true);
        compat.set_commands(full_catalog());
        compat.set_attached();
        compat.input = "exit".to_string();
        compat.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        for (width, height) in [(10, 3), (20, 6), (24, 8), (80, 24)] {
            let _ = render_state(&compat, width, height);
        }
    }

    #[test]
    fn host_confirmation_list_is_parsed_and_bad_shapes_ignored() {
        assert!(confirmations_from_json(&json!({})).is_none());
        assert!(confirmations_from_json(&json!({"confirmations": [{"title": "x"}]})).is_none());
        let parsed = confirmations_from_json(&json!({
            "confirmations": [{
                "id": "cfm-1",
                "kind": "plugin_update",
                "origin": "host:plugin_manager",
                "title": "Update plugin",
                "body_lines": ["old -> new"],
                "choices": [
                    {"id": "approve", "label": "Approve", "style": "primary"},
                    {"id": "reject", "label": "Reject", "style": "danger"},
                    {"id": "later", "label": "Later", "style": "default"}
                ],
                "expires_at_ms": 60,
                "danger": true
            }],
            "count": 1
        }))
        .expect("parse confirmations");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "cfm-1");
        assert_eq!(parsed[0].kind, "plugin_update");
        assert_eq!(parsed[0].choices[0].shortcut, Some('y'));
        assert_eq!(parsed[0].choices[1].shortcut, Some('n'));
        assert_eq!(parsed[0].choices[1].style, ChoiceStyle::Danger);
        assert_eq!(parsed[0].choices[2].shortcut, None);
        assert!(parsed[0].danger);
        // The modal maps approve/reject shortcuts and keeps labels.
        let modal = Modal::new(
            "Update plugin",
            parsed[0].body_lines.clone(),
            parsed[0].choices.clone(),
        );
        assert_eq!(modal.choices().len(), 3);
        let _ = render_state(&TuiState::new(false, false, false), 20, 6);
    }

    fn host_confirmation(id: &str, title: &str, expires_at_ms: u64) -> Value {
        json!({
            "id": id,
            "kind": "host_action",
            "origin": "host:action",
            "title": title,
            "body_lines": ["Impact line"],
            "choices": [
                {"id": "confirm", "label": "Confirm", "style": "primary"},
                {"id": "cancel", "label": "Cancel", "style": "default"},
                {"id": "later", "label": "Later", "style": "default"}
            ],
            "created_at_ms": 1,
            "expires_at_ms": expires_at_ms,
            "danger": false
        })
    }

    #[test]
    fn host_confirmations_open_modal_and_confirmed_choice_submits_response() {
        let mut state = TuiState::new(false, false, false);
        state.set_attached();
        let changed = state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-1", "Host action", 0)],
            "count": 1
        }));
        assert!(changed);
        assert_eq!(state.pending_confirmation_count(), 1);
        assert!(
            state.header_text().contains("[! pending 1]"),
            "{}",
            state.header_text()
        );
        let modal = state.modal.as_ref().expect("host modal");
        assert_eq!(modal.id(), Some("cfm-1"));
        assert_eq!(modal.title(), "Host action");
        assert_eq!(modal.body(), &["Impact line".to_string()]);
        assert_eq!(
            modal.selected_choice().map(|choice| choice.id.as_str()),
            Some("later")
        );
        // Approval requires an explicit choice.
        assert_eq!(
            state.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE)),
            TuiAction::Respond {
                id: "cfm-1".to_string(),
                choice: "confirm".to_string()
            }
        );
        assert!(state.modal.is_none());
        // Applying an accepted response removes the entry and its badge.
        let changed = state.apply_confirmation_result(
            "cfm-1",
            "confirm",
            Ok(json!({"id": "cfm-1", "choice": "confirm", "resolved": true, "status": "approved"})),
        );
        assert!(!changed);
        assert_eq!(state.pending_confirmation_count(), 0);
        assert!(!state.header_text().contains("[! pending"));
    }

    #[test]
    fn host_confirmation_escape_defers_and_expiry_removes_entry() {
        let mut state = TuiState::new(false, false, false);
        state.set_attached();
        state.now_ms = 100;
        state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-2", "Host action", 200)],
            "count": 1
        }));
        assert!(state.modal.is_some());
        // Esc picks `later` (the modal never maps Esc to a resolving choice):
        // the broker response returns resolved=false and keeps it pending.
        assert_eq!(
            state.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            TuiAction::Respond {
                id: "cfm-2".to_string(),
                choice: "later".to_string()
            }
        );
        assert!(state.modal.is_none());
        state.apply_confirmation_result(
            "cfm-2",
            "later",
            Ok(json!({
                "id": "cfm-2",
                "choice": "later",
                "resolved": false,
                "status": "deferred",
                "remaining_pending": 1
            })),
        );
        assert!(state.status.contains("Deferred"), "{}", state.status);
        assert_eq!(state.pending_confirmation_count(), 1);
        // While deferred, a refresh before expiry does not reopen it.
        let changed = state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-2", "Host action", 200)],
            "count": 1
        }));
        assert!(!changed);
        assert!(state.modal.is_none());
        // A stale snapshot cannot make an expired deferred entry reappear.
        state.now_ms = 200;
        let changed = state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-2", "Host action", 200)],
            "count": 1
        }));
        assert!(changed);
        assert!(state.modal.is_none());
        assert_eq!(state.pending_confirmation_count(), 0);
    }

    #[test]
    fn multiple_pending_confirmations_are_queued() {
        let mut state = TuiState::new(false, false, false);
        state.set_attached();
        state.apply_confirmations(&json!({
            "confirmations": [
                host_confirmation("cfm-a", "First", 0),
                host_confirmation("cfm-b", "Second", 0)
            ],
            "count": 2
        }));
        assert_eq!(state.pending_confirmation_count(), 2);
        assert!(state.header_text().contains("[! pending 2]"));
        let modal = state.modal.as_ref().expect("first modal");
        assert_eq!(modal.id(), Some("cfm-a"));
        assert_eq!(
            state.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE)),
            TuiAction::Respond {
                id: "cfm-a".to_string(),
                choice: "confirm".to_string()
            }
        );
        // Before the broker refresh, answering opens the next one when the
        // current modal is closed.
        state.apply_confirmation_result(
            "cfm-a",
            "confirm",
            Ok(json!({
                "id": "cfm-a",
                "resolved": true,
                "status": "approved",
                "remaining_pending": 1
            })),
        );
        // The next queued confirmation opens without waiting for a refresh.
        assert_eq!(state.modal.as_ref().and_then(Modal::id), Some("cfm-b"));
        // The following refresh (broker no longer lists cfm-a) keeps cfm-b open.
        let changed = state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-b", "Second", 0)],
            "count": 1
        }));
        assert!(!changed);
        assert_eq!(state.modal.as_ref().and_then(Modal::id), Some("cfm-b"));
        // y confirms the second.
        assert_eq!(
            state.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE)),
            TuiAction::Respond {
                id: "cfm-b".to_string(),
                choice: "confirm".to_string()
            }
        );
    }

    #[test]
    fn host_confirmation_later_keeps_entry_and_hides_until_expiry() {
        let mut state = TuiState::new(false, false, false);
        state.set_attached();
        state.now_ms = 10;
        state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-3", "Host action", 100)],
            "count": 1
        }));
        // Enter on the safe default sends later, not approval.
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::Respond {
                id: "cfm-3".to_string(),
                choice: "later".to_string()
            }
        );
        // Apply deferred response (resolved=false): entry stays listed, status
        // shows the localized deferred notice, hidden until expiry.
        state.apply_confirmation_result(
            "cfm-3",
            "later",
            Ok(json!({
                "id": "cfm-3",
                "choice": "later",
                "resolved": false,
                "status": "deferred",
                "remaining_pending": 1
            })),
        );
        assert_eq!(state.pending_confirmation_count(), 1);
        assert!(state.modal.is_none());
        assert!(state.status.contains("Deferred"), "{}", state.status);
        state.now_ms = 100;
        assert!(state.apply_confirmations(&json!({"confirmations": []})));
        assert!(state.modal.is_none());
        assert_eq!(state.pending_confirmation_count(), 0);
    }

    #[test]
    fn host_confirmation_modal_coexists_with_dangerous_command_confirmation() {
        let mut state = TuiState::new(true, false, false);
        state.set_commands(full_catalog());
        state.set_attached();
        state.input = "exit".to_string();
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert_eq!(state.modal_purpose, Some(ModalPurpose::CommandConfirm));
        // While a dangerous-command confirm is open, a host confirmation
        // arrives: it is queued but does not steal the modal.
        let changed = state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-4", "Host action", 0)],
            "count": 1
        }));
        assert!(changed);
        assert_eq!(state.modal_purpose, Some(ModalPurpose::CommandConfirm));
        assert_eq!(state.modal.as_ref().and_then(Modal::id), None);
        assert!(state.header_text().contains("[! pending 1]"));
        // Cancel the command confirm: focus returns and the host modal opens.
        assert_eq!(
            state.handle_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert!(state.modal.is_none());
        let changed = state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-4", "Host action", 0)],
            "count": 1
        }));
        assert!(changed);
        assert_eq!(state.modal_purpose, Some(ModalPurpose::HostConfirmation));
        // The earlier pending command confirm is no longer active.
        assert_eq!(state.pending_command, None);
    }

    #[test]
    fn host_confirmation_failure_is_shown_and_entry_kept() {
        let mut state = TuiState::new(false, false, true);
        state.set_attached();
        state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-5", "Host action", 0)],
            "count": 1
        }));
        assert_eq!(
            state.handle_key(key(KeyCode::Char('y'), KeyModifiers::NONE)),
            TuiAction::Respond {
                id: "cfm-5".to_string(),
                choice: "confirm".to_string()
            }
        );
        let changed = state.apply_confirmation_result(
            "cfm-5",
            "confirm",
            Err(ClientError::Remote {
                code: "CONFIRM_UNAVAILABLE".to_string(),
                message: "temporarily unavailable".to_string(),
            }),
        );
        // Wait for a fresh snapshot before offering the failed item again.
        assert!(!changed);
        assert!(state.modal.is_none());
        assert_eq!(state.pending_confirmation_count(), 1);
        assert!(state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-5", "Host action", 0)]
        })));
        assert_eq!(state.modal.as_ref().and_then(Modal::id), Some("cfm-5"));
        let texts: Vec<String> = state
            .log_rows(10, 120)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert!(
            texts
                .iter()
                .any(|line| line.contains("Failed to handle confirmation")),
            "{texts:?}"
        );
        assert!(
            state.status.contains("Failed to handle confirmation"),
            "failure status must stay visible: {}",
            state.status
        );
    }

    #[test]
    fn confirmation_poll_repeats_while_a_modal_is_open() {
        let mut state = TuiState::new(false, false, false);
        state.set_attached();
        let first = Instant::now();
        assert!(state.confirmation_poll_due(first));
        let snapshot = json!({"confirmations": [host_confirmation("cfm-1", "Test", 0)]});
        assert!(state.apply_confirmations(&snapshot));
        for round in 0..3 {
            let last = first + Duration::from_secs(round);
            state.last_confirmation_poll = Some(last);
            assert!(!state.confirmation_poll_due(last + Duration::from_millis(999)));
            assert!(state.confirmation_poll_due(last + Duration::from_secs(1)));
            assert!(!state.apply_confirmations(&snapshot));
            assert!(state.modal.is_some());
        }
    }

    #[test]
    fn expired_active_confirmation_closes_and_advances_the_queue() {
        let mut state = TuiState::new(false, false, false);
        state.set_attached();
        state.now_ms = 100;
        let snapshot = json!({"confirmations": [
            host_confirmation("cfm-old", "Old", 200),
            host_confirmation("cfm-next", "Next", 300)
        ]});
        assert!(state.apply_confirmations(&snapshot));
        assert_eq!(state.modal.as_ref().and_then(Modal::id), Some("cfm-old"));
        state.now_ms = 200;
        assert!(state.apply_confirmations(&snapshot));
        assert_eq!(state.modal.as_ref().and_then(Modal::id), Some("cfm-next"));
        state.now_ms = 300;
        assert!(state.apply_confirmations(&snapshot));
        assert!(state.modal.is_none());
        assert_eq!(state.pending_confirmation_count(), 0);
    }

    #[test]
    fn host_confirmation_without_later_has_a_safe_default() {
        let mut state = TuiState::new(false, false, false);
        state.set_attached();
        let mut item = host_confirmation("cfm-1", "Test", 0);
        item["choices"] = json!([{"id": "approve", "label": "Approve"}]);
        assert!(state.apply_confirmations(&json!({"confirmations": [item]})));
        assert_eq!(
            state.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            TuiAction::None
        );
        assert!(state.modal.is_none());
        assert_eq!(state.pending_confirmation_count(), 1);
    }

    #[test]
    fn older_daemon_without_confirmation_rpc_is_ignored() {
        let mut state = TuiState::new(true, false, false);
        state.set_attached();
        state.mark_confirmations_unsupported();
        assert!(!state.confirmation_poll_due(Instant::now()));
        assert_eq!(state.pending_confirmation_count(), 0);
        assert!(!state.header_text().contains("[! pending"));
    }

    #[test]
    fn host_confirmation_modal_renders_overlay_and_compat_inline() {
        let mut state = TuiState::new(false, true, false);
        state.set_attached();
        state.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-6", "Host action", 0)],
            "count": 1
        }));
        let frame = render_state(&state, 100, 30);
        assert!(frame.contains("Host action"), "frame:\n{frame}");
        assert!(frame.contains("Impact line"), "frame:\n{frame}");
        assert!(frame.contains("> Later"), "frame:\n{frame}");
        assert!(frame.contains("Cancel"), "frame:\n{frame}");
        assert!(frame.contains("[! pending 1]"), "frame:\n{frame}");

        let mut compat = TuiState::new(false, false, true);
        compat.set_attached();
        compat.apply_confirmations(&json!({
            "confirmations": [host_confirmation("cfm-7", "Host action", 0)],
            "count": 1
        }));
        let frame = render_state(&compat, 100, 30);
        assert!(frame.contains("== Host action =="), "frame:\n{frame}");
        assert!(frame.contains("> Later"), "frame:\n{frame}");
    }

    #[test]
    fn host_confirmation_locale_keys_exist_in_all_three_languages() {
        for tag in ["en-US", "zh-CN", "zh-TW"] {
            let language = tag.parse::<Language>().expect("language");
            for key in [
                "confirm-choice-approve",
                "confirm-choice-reject",
                "confirm-choice-confirm",
                "tui-confirm-host-title",
                "tui-confirm-pending-badge",
                "tui-confirm-result",
                "tui-confirm-error",
                "tui-confirm-deferred",
                "pmp-confirm-pending-notice",
                "pmp-confirm-pending-item",
                "pmp-confirm-pending-hint",
            ] {
                let translated = translate(&language, key);
                assert_ne!(translated, key, "{tag} is missing locale key {key}");
                assert!(!translated.is_empty(), "{tag} key {key} is empty");
            }
        }
    }

    #[test]
    fn tui_is_selected_only_for_interactive_non_plain_attach() {
        let tui_caps = TuiCapabilities {
            colors: true,
            alternate_screen: true,
            mouse_capture: true,
            bracketed_paste: true,
            ctrl_h_backspace: false,
            plain_ui: false,
        };
        assert!(tui_selected(false, ConsoleMode::Tui(tui_caps)));
        assert!(!tui_selected(true, ConsoleMode::Tui(tui_caps)));
        assert!(!tui_selected(false, ConsoleMode::Line));
        assert!(!tui_selected(true, ConsoleMode::Line));
    }
}
