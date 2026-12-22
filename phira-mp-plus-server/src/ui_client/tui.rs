//! Interactive TUI view for `pmp` over OpenUDS.
//!
//! The TUI is a thin view of the `pmpd` daemon: it replays the current
//! snapshot plus the daemon log ring on attach, then follows the live `logs`
//! stream and the room/user/round event subscription. Detaching or killing
//! `pmp` never affects the daemon or other attached viewers.
//!
//! The default attach mode is a read-only viewer; `--write` unlocks the
//! command prompt and the command palette.

use crate::terminal::{strip_ansi, ConsoleMode, TerminalProfile, TuiCapabilities};
use crate::ui_client::client::{ClientError, OpenUdsClient};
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
use std::io::{self, Stdout};
use std::time::Duration;
use unicode_width::UnicodeWidthChar;

/// How many daemon log lines are replayed when attaching.
const HISTORY_LIMIT: usize = 200;
/// Upper bound for the in-memory log view.
const MAX_LOG_LINES: usize = 2000;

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

/// One key press outcome for the TUI loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    None,
    Detach,
    Submit(String),
}

/// Pure TUI state: snapshot, log ring, input, palette and key handling.
pub struct TuiState {
    write: bool,
    colors: bool,
    plain_ui: bool,
    server_version: String,
    running: Option<bool>,
    rooms: Vec<RoomRow>,
    user_count: Option<usize>,
    lines: VecDeque<LogLine>,
    scroll_back: usize,
    input: String,
    commands: Vec<String>,
    palette_open: bool,
    palette_index: usize,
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
            ctrl_b: false,
            connected: false,
            status: String::new(),
        }
    }

    /// Install the daemon console command catalog used by the palette and
    /// `Tab` completion.
    fn set_commands(&mut self, commands: Vec<String>) {
        self.commands = commands;
        self.palette_index = 0;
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
        self.push_line(
            &format!("disconnected from pmpd: {error}"),
            Some(LineLevel::Error),
        );
        self.status = "disconnected; press Ctrl-B d (or q) to exit".to_string();
    }

    fn scroll_up(&mut self, amount: usize) {
        let max = self.lines.len().saturating_sub(1);
        self.scroll_back = (self.scroll_back + amount).min(max);
    }

    fn scroll_down(&mut self, amount: usize) {
        self.scroll_back = self.scroll_back.saturating_sub(amount);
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
                        self.input = command.clone();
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
        if !self.connected {
            parts.push("[disconnected]".to_string());
        }
        parts.join("  ")
    }

    fn footer_text(&self) -> String {
        if !self.connected {
            return "disconnected  Ctrl-B d / q exit".to_string();
        }
        if self.write {
            "Ctrl-P palette  Tab complete  Enter run  PgUp/PgDn scroll  Ctrl-B d detach".to_string()
        } else {
            "read-only viewer  PgUp/PgDn scroll  q / Ctrl-B d detach".to_string()
        }
    }

    fn input_text(&self) -> String {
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
        for (text, level) in self.log_rows(log_inner.height as usize, log_inner.width as usize) {
            log_lines.push(Line::from(Span::styled(text, level.style(self.colors))));
        }
        frame.render_widget(Paragraph::new(Text::from(log_lines)), log_inner);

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
            let text = format!(
                " {}",
                truncate_display(command, inner_area.width.saturating_sub(2) as usize)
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

fn complete_command(input: &str, commands: &[String]) -> Option<String> {
    let prefix = input.trim();
    if prefix.is_empty() {
        return None;
    }
    let mut matches = commands
        .iter()
        .filter(|command| command.starts_with(prefix));
    let first = matches.next()?;
    if first.as_str() == prefix || matches.next().is_some() {
        return None;
    }
    Some(first.clone())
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
fn truncate_display(text: &str, width: usize) -> String {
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
    let Some(commands) = command_names(&catalog) else {
        anyhow::bail!("commands RPC returned no command catalog");
    };
    state.set_commands(commands);
    Ok(())
}

/// Extract command names from the daemon `commands` RPC response.
fn command_names(value: &Value) -> Option<Vec<String>> {
    let items = value.get("commands")?.as_array()?;
    let mut names = Vec::with_capacity(items.len());
    for item in items {
        names.push(item.get("name")?.as_str()?.to_string());
    }
    Some(names)
}

async fn refresh_snapshot(client: &mut OpenUdsClient, state: &mut TuiState) {
    if let Ok(status) = client.server_status().await {
        state.apply_status(&status);
    }
    if let Ok(rooms) = client.room_list().await {
        state.apply_rooms(&rooms);
    }
    if let Ok(users) = client.users_list().await {
        state.apply_users(&users);
    }
}

async fn run_loop(
    client: &mut OpenUdsClient,
    state: &mut TuiState,
    guard: &mut TerminalGuard,
) -> anyhow::Result<()> {
    let mut dirty = true;
    let mut disconnected = false;
    loop {
        if !disconnected {
            loop {
                match client.try_next_event() {
                    Ok(Some(frame)) => {
                        let refresh = state.apply_frame(&frame);
                        dirty = true;
                        if refresh {
                            refresh_snapshot(client, state).await;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        state.mark_disconnected(&error);
                        disconnected = true;
                        dirty = true;
                        break;
                    }
                }
            }
        }
        if dirty {
            guard.draw(state)?;
            dirty = false;
        }
        if !event::poll(Duration::from_millis(40))? {
            continue;
        }
        loop {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    dirty = true;
                    match state.handle_key(key) {
                        TuiAction::None => {}
                        TuiAction::Detach => return Ok(()),
                        TuiAction::Submit(command) => {
                            state.submit_started(&command);
                            guard.draw(state)?;
                            dirty = false;
                            let result = client.exec(&command).await;
                            let closed = matches!(result.as_ref().err(), Some(ClientError::Closed));
                            state.apply_command_result(&command, result);
                            if closed {
                                state.mark_disconnected(&ClientError::Closed);
                                disconnected = true;
                            } else if !disconnected {
                                refresh_snapshot(client, state).await;
                            }
                        }
                    }
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}

/// Attach the interactive TUI to `client`.
///
/// The snapshot and daemon log ring are replayed before the terminal enters
/// raw/alternate mode, so a failed handshake never leaves the terminal dirty.
pub async fn run(mut client: OpenUdsClient, options: TuiOptions) -> anyhow::Result<()> {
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
    load_snapshot(&mut client, &mut state).await?;
    client.subscribe_logs().await?;
    client
        .subscribe_events(crate::ui_client::ATTACH_EVENTS)
        .await?;
    state.set_attached();
    let mut guard = TerminalGuard::enter(capabilities.alternate_screen)?;
    let result = run_loop(&mut client, &mut state, &mut guard).await;
    drop(guard);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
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
        state.set_commands(vec![
            "help".to_string(),
            "rooms".to_string(),
            "check-config".to_string(),
        ]);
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
        let commands = command_names(&catalog).expect("command catalog");
        let mut state = TuiState::new(true, false, false);
        state.set_commands(commands);
        state.set_attached();
        let names: Vec<&str> = state.commands.iter().map(String::as_str).collect();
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
        assert!(command_names(&json!({})).is_none());
        assert!(command_names(&json!({"commands": [{"group": "core"}]})).is_none());
        assert_eq!(
            command_names(&json!({"commands": [{"name": "help"}]})),
            Some(vec!["help".to_string()])
        );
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
