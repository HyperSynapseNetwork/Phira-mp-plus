//! Generic modal dialog component for the `pmp` TUI.
//!
//! A [`Modal`] is plain view data (title, sanitized body lines, choices and
//! the selected index) plus a pure key handler and a renderer. It is not tied
//! to command confirmation: the same component can render a dangerous-command
//! confirmation or a host-side request with approve/reject/later choices.
//!
//! Body and labels are sanitized to plain text (ANSI and control characters
//! removed, line count and line length bounded) so daemon- or caller-supplied
//! text cannot corrupt the terminal layout.
//!
//! Keys: `Up`/`Down` move the selection, `Enter` activates the selected
//! choice, `Esc` dismisses (choosing `later` when present, otherwise
//! `cancel`; never `reject`), and single-character shortcuts (for example
//! `y`/`n`) activate the matching choice directly.

use crate::terminal::strip_ansi;
use crate::ui_client::tui::truncate_display;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

/// Upper bound for the number of body lines kept in a modal.
pub const MAX_BODY_LINES: usize = 16;
/// Upper bound for the character count of one body line.
pub const MAX_BODY_LINE_CHARS: usize = 240;
/// Upper bound for the character count of a title.
pub const MAX_TITLE_CHARS: usize = 120;
/// Upper bound for the character count of a choice label.
pub const MAX_CHOICE_LABEL_CHARS: usize = 80;

/// Visual style for a modal choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceStyle {
    Primary,
    Danger,
    Default,
}

/// One selectable choice in a modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModalChoice {
    pub id: String,
    pub label: String,
    pub style: ChoiceStyle,
    /// Optional single-key shortcut (matched case-insensitively).
    pub shortcut: Option<char>,
}

impl ModalChoice {
    pub fn new(id: impl Into<String>, label: impl Into<String>, style: ChoiceStyle) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            style,
            shortcut: None,
        }
    }

    pub fn primary(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(id, label, ChoiceStyle::Primary)
    }

    pub fn danger(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(id, label, ChoiceStyle::Danger)
    }

    pub fn default_choice(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self::new(id, label, ChoiceStyle::Default)
    }

    pub fn shortcut(mut self, shortcut: char) -> Self {
        self.shortcut = Some(shortcut);
        self
    }
}

/// Outcome of feeding one key press to a modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModalInput {
    /// The key is not meaningful for the modal; nothing changed.
    Ignored,
    /// The selection or modal content changed; redraw.
    Updated,
    /// A choice was activated; the value is its id.
    Chosen(String),
    /// The modal was dismissed without a matching choice.
    Dismissed,
}

/// Modal state: title, body lines, choices and the current selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Modal {
    id: Option<String>,
    title: String,
    body: Vec<String>,
    choices: Vec<ModalChoice>,
    selected: usize,
}

impl Modal {
    /// Build a modal, sanitizing title/body/labels and dropping empty choices.
    pub fn new(
        title: impl Into<String>,
        body: impl IntoIterator<Item = impl Into<String>>,
        choices: Vec<ModalChoice>,
    ) -> Self {
        let title = sanitize_line(&title.into(), MAX_TITLE_CHARS);
        let body = sanitize_body(body);
        let choices: Vec<ModalChoice> = choices
            .into_iter()
            .filter_map(|choice| {
                let label = sanitize_line(&choice.label, MAX_CHOICE_LABEL_CHARS);
                if label.is_empty() {
                    return None;
                }
                Some(ModalChoice { label, ..choice })
            })
            .collect();
        Self {
            id: None,
            title,
            body,
            choices,
            selected: 0,
        }
    }

    /// Attach a caller identifier (e.g. the pending confirmation id).
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Preselect a choice (clamped to the available choices).
    pub fn with_selected(mut self, index: usize) -> Self {
        self.selected = if self.choices.is_empty() {
            0
        } else {
            index.min(self.choices.len() - 1)
        };
        self
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    /// Optional caller identifier (for example a host confirmation id).
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    pub fn body(&self) -> &[String] {
        &self.body
    }

    pub fn choices(&self) -> &[ModalChoice] {
        &self.choices
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn selected_choice(&self) -> Option<&ModalChoice> {
        self.choices.get(self.selected)
    }

    /// Feed one key press. `Esc` selects `later` when present, then `cancel`,
    /// and never maps to `reject` so dismissal cannot approve or reject a
    /// host request by accident.
    pub fn handle_key(&mut self, key: KeyEvent) -> ModalInput {
        if key.kind == KeyEventKind::Release {
            return ModalInput::Ignored;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Up => self.move_selection(true),
            KeyCode::Down => self.move_selection(false),
            KeyCode::Enter => match self.selected_choice() {
                Some(choice) => ModalInput::Chosen(choice.id.clone()),
                None => ModalInput::Ignored,
            },
            KeyCode::Esc => match self.dismiss_choice() {
                Some(id) => ModalInput::Chosen(id.to_string()),
                None => ModalInput::Dismissed,
            },
            KeyCode::Char(ch) if !ctrl && !alt => {
                let matched = self
                    .choices
                    .iter()
                    .find(|choice| {
                        choice
                            .shortcut
                            .is_some_and(|shortcut| shortcut.eq_ignore_ascii_case(&ch))
                    })
                    .map(|choice| choice.id.clone());
                match matched {
                    Some(id) => ModalInput::Chosen(id),
                    None => ModalInput::Ignored,
                }
            }
            _ => ModalInput::Ignored,
        }
    }

    fn move_selection(&mut self, up: bool) -> ModalInput {
        let len = self.choices.len();
        if len == 0 {
            return ModalInput::Ignored;
        }
        let next = if up {
            (self.selected + len - 1) % len
        } else {
            (self.selected + 1) % len
        };
        if next == self.selected {
            return ModalInput::Updated;
        }
        self.selected = next;
        ModalInput::Updated
    }

    fn dismiss_choice(&self) -> Option<&str> {
        self.choices
            .iter()
            .find(|choice| choice.id == "later")
            .or_else(|| self.choices.iter().find(|choice| choice.id == "cancel"))
            .map(|choice| choice.id.as_str())
    }

    /// Render as a centered overlay (full TUI), using `Clear` + a bordered
    /// block like the command palette.
    pub fn render_popup(&self, frame: &mut Frame, area: Rect, colors: bool) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let needed_lines =
            self.body.len() + usize::from(!self.choices.is_empty()) + self.choices.len();
        let available_width = area.width.saturating_sub(4);
        let width = if available_width == 0 {
            area.width
        } else {
            available_width.min(64)
        };
        let height = (needed_lines as u16 + 2)
            .min(area.height.saturating_sub(2).max(1))
            .max(3.min(area.height));
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let popup = Rect::new(x, y, width, height);
        frame.render_widget(Clear, popup);
        let border_style = if colors {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default()
        };
        let title = format!(
            " {} ",
            truncate_display(&self.title, width.saturating_sub(4) as usize)
        );
        frame.render_widget(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(border_style),
            popup,
        );
        let inner_area = inner(popup);
        let lines = self.lines(inner_area.width as usize, colors, true);
        frame.render_widget(Paragraph::new(Text::from(lines)), inner_area);
    }

    /// Render as an inline panel inside the main area (compat TUI): no
    /// overlay, no borders and no colors, same keys and layout.
    pub fn render_inline(&self, frame: &mut Frame, area: Rect, colors: bool) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let width = area.width as usize;
        let title = format!(
            "== {} ==",
            truncate_display(&self.title, width.saturating_sub(6).max(1))
        );
        let title_style = if colors {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let mut lines = vec![Line::from(Span::styled(
            truncate_display(&title, width),
            title_style,
        ))];
        lines.extend(self.lines(width, colors, false));
        frame.render_widget(Paragraph::new(Text::from(lines)), area);
    }

    fn lines(&self, width: usize, colors: bool, popup: bool) -> Vec<Line<'static>> {
        let mut lines: Vec<Line<'static>> = Vec::new();
        for body_line in &self.body {
            lines.push(Line::raw(truncate_display(body_line, width)));
        }
        if !self.choices.is_empty() {
            if !self.body.is_empty() {
                lines.push(Line::raw(""));
            }
            for (index, choice) in self.choices.iter().enumerate() {
                let selected = index == self.selected;
                let marker = if selected { "> " } else { "  " };
                let label = truncate_display(&choice.label, width.saturating_sub(2));
                let style = choice_style(choice.style, selected, colors, popup);
                lines.push(Line::from(Span::styled(format!("{marker}{label}"), style)));
            }
        }
        lines
    }
}

fn choice_style(style: ChoiceStyle, selected: bool, colors: bool, popup: bool) -> Style {
    if !popup {
        return Style::default();
    }
    let mut result = Style::default();
    if colors {
        result = match style {
            ChoiceStyle::Danger => result.fg(Color::Red),
            ChoiceStyle::Primary => result.fg(Color::Cyan),
            ChoiceStyle::Default => result,
        };
    }
    if selected {
        result = result.add_modifier(Modifier::REVERSED | Modifier::BOLD);
    }
    result
}

fn inner(area: Rect) -> Rect {
    Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    }
}

/// Strip ANSI/control characters from one line and bound its character count.
fn sanitize_line(text: &str, max_chars: usize) -> String {
    let cleaned = strip_ansi(text);
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in cleaned.chars() {
        let ch = if ch == '\t' { ' ' } else { ch };
        if ch.is_control() {
            continue;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    if truncated && max_chars > 1 {
        out.pop();
        out.push('…');
    }
    out.trim().to_string()
}

fn sanitize_body(lines: impl IntoIterator<Item = impl Into<String>>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut truncated = false;
    'outer: for line in lines {
        let raw = line.into();
        let cleaned = strip_ansi(&raw);
        for part in cleaned.split(['\n', '\r']) {
            let line = sanitize_line(part, MAX_BODY_LINE_CHARS);
            if line.is_empty() {
                continue;
            }
            if out.len() >= MAX_BODY_LINES {
                truncated = true;
                break 'outer;
            }
            out.push(line);
        }
    }
    if truncated {
        out.truncate(MAX_BODY_LINES - 1);
        out.push("…".to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn char_key(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
    }

    fn dangerous_modal() -> Modal {
        Modal::new(
            "Confirm command",
            vec!["Command: exit", "This stops the server."],
            vec![
                ModalChoice::default_choice("cancel", "Cancel").shortcut('n'),
                ModalChoice::danger("confirm", "Execute").shortcut('y'),
            ],
        )
    }

    #[test]
    fn selection_enter_escape_and_shortcuts() {
        let mut modal = dangerous_modal();
        assert_eq!(modal.selected(), 0);
        // Up wraps to the last choice, Down wraps back to the first.
        assert_eq!(modal.handle_key(key(KeyCode::Up)), ModalInput::Updated);
        assert_eq!(modal.selected(), 1);
        assert_eq!(modal.handle_key(key(KeyCode::Down)), ModalInput::Updated);
        assert_eq!(modal.selected(), 0);
        // Enter activates the selected choice.
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            ModalInput::Chosen("cancel".to_string())
        );
        // y/n shortcuts match case-insensitively.
        assert_eq!(
            modal.handle_key(char_key('Y')),
            ModalInput::Chosen("confirm".to_string())
        );
        assert_eq!(
            modal.handle_key(char_key('n')),
            ModalInput::Chosen("cancel".to_string())
        );
        // Unknown characters are ignored and leave the modal unchanged.
        assert_eq!(modal.handle_key(char_key('x')), ModalInput::Ignored);
        // Control-modified characters are not treated as shortcuts.
        let ctrl_y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(modal.handle_key(ctrl_y), ModalInput::Ignored);
        // Esc chooses cancel when no later choice exists.
        assert_eq!(
            modal.handle_key(key(KeyCode::Esc)),
            ModalInput::Chosen("cancel".to_string())
        );
    }

    #[test]
    fn escape_prefers_later_and_never_rejects() {
        let choices = vec![
            ModalChoice::primary("approve", "Approve").shortcut('y'),
            ModalChoice::danger("reject", "Reject").shortcut('n'),
            ModalChoice::default_choice("later", "Later"),
        ];
        let mut modal = Modal::new("Host request", ["Body"], choices);
        assert_eq!(
            modal.handle_key(key(KeyCode::Esc)),
            ModalInput::Chosen("later".to_string())
        );
        // Without later/cancel, Esc dismisses without picking any choice.
        let mut no_dismiss = Modal::new(
            "Host request",
            ["Body"],
            vec![
                ModalChoice::primary("approve", "Approve"),
                ModalChoice::danger("reject", "Reject"),
            ],
        );
        assert_eq!(
            no_dismiss.handle_key(key(KeyCode::Esc)),
            ModalInput::Dismissed
        );
        // Enter on a preselected choice is clamped and works with one choice.
        let choices = vec![ModalChoice::primary("approve", "Approve")];
        let single = Modal::new("One", ["Body"], choices);
        let mut single = single.with_selected(9);
        assert_eq!(single.selected(), 0);
        assert_eq!(
            single.handle_key(key(KeyCode::Enter)),
            ModalInput::Chosen("approve".to_string())
        );
        // An empty choice list ignores navigation and Enter.
        let mut empty = Modal::new("Empty", ["Body"], Vec::new());
        assert_eq!(empty.handle_key(key(KeyCode::Down)), ModalInput::Ignored);
        assert_eq!(empty.handle_key(key(KeyCode::Enter)), ModalInput::Ignored);
        assert_eq!(empty.handle_key(key(KeyCode::Esc)), ModalInput::Dismissed);
    }

    #[test]
    fn body_and_labels_are_plain_text_and_bounded() {
        let long = "x".repeat(MAX_BODY_LINE_CHARS + 20);
        let mut body = vec![
            "\x1b[31mred\x1b[0m and \x07bell".to_string(),
            "line one\nline two".to_string(),
            "tab\there".to_string(),
            long,
        ];
        for index in 0..(MAX_BODY_LINES + 5) {
            body.push(format!("extra {index}"));
        }
        let modal = Modal::new(
            "\x1b[1m Title \x07",
            body,
            vec![
                ModalChoice::danger("confirm", "\x1b[31mExecute\x1b[0m"),
                ModalChoice::default_choice("cancel", "   "),
            ],
        );
        assert_eq!(modal.title(), "Title");
        assert_eq!(modal.body().len(), MAX_BODY_LINES);
        assert_eq!(modal.body()[0], "red and bell");
        assert_eq!(modal.body()[1], "line one");
        assert_eq!(modal.body()[2], "line two");
        assert_eq!(modal.body()[3], "tab here");
        assert!(modal.body()[4].chars().count() <= MAX_BODY_LINE_CHARS);
        assert!(modal.body()[4].ends_with('…'));
        assert_eq!(modal.body().last().map(String::as_str), Some("…"));
        for line in modal.body() {
            assert!(!line.contains('\x1b'));
            assert!(!line.chars().any(char::is_control));
        }
        // Empty labels are dropped; ANSI is stripped from labels too.
        assert_eq!(modal.choices().len(), 1);
        assert_eq!(modal.choices()[0].label, "Execute");
        assert_eq!(modal.choices()[0].style, ChoiceStyle::Danger);
    }
}
