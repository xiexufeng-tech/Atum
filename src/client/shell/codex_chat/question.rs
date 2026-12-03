use super::*;
use crate::codex_transcript::{ChatOption, ChatProvider, ChatQuestion};

pub(super) struct Picker {
    pub(super) id: String,
    pub(super) selected: Option<usize>,
    pub(super) pending: Option<crate::protocol::CodexChatAnswer>,
    pub(super) custom: Option<TextEditor>,
    offset: usize,
    reveal_selection: bool,
}

impl Picker {
    pub(super) fn new(question: &ChatQuestion) -> Self {
        Self {
            id: question.id.clone(),
            selected: crate::client::chat_controls::initial_option(question),
            pending: None,
            custom: None,
            offset: 0,
            reveal_selection: false,
        }
    }

    fn move_by(&mut self, amount: isize, count: usize) {
        self.selected = crate::client::chat_controls::step_option(self.selected, count, amount);
        self.reveal_selection = true;
    }

    pub(super) fn scroll(&mut self, amount: isize) {
        self.offset = self.offset.saturating_add_signed(amount);
        self.reveal_selection = false;
    }

    pub(super) fn handle_key(
        &mut self,
        key: &crate::input::TerminalKey,
        hit: &PickerHit,
    ) -> Option<usize> {
        if key.kind == KeyEventKind::Release || self.pending.is_some() {
            return None;
        }
        if let Some(custom) = &mut self.custom {
            if key.code == KeyCode::Enter
                && key.modifiers.is_empty()
                && key.kind == KeyEventKind::Press
            {
                return self.selected;
            }
            custom.handle_key(key);
            return None;
        }
        if !key.modifiers.is_empty() {
            return None;
        }
        match key.code {
            KeyCode::Up => self.move_by(-1, hit.count),
            KeyCode::Down => self.move_by(1, hit.count),
            KeyCode::PageUp => self.scroll(-(hit.rect.height as isize)),
            KeyCode::PageDown => self.scroll(hit.rect.height as isize),
            KeyCode::Enter | KeyCode::Char(' ')
                if key.kind == KeyEventKind::Press
                    && (key.code == KeyCode::Enter || hit.multi_select) =>
            {
                return self.selected
            }
            _ => {}
        }
        None
    }
}

pub(super) struct OptionHit {
    pub(super) index: usize,
    pub(super) rect: Rect,
}

pub(super) struct PickerHit {
    pub(super) id: String,
    pub(super) count: usize,
    pub(super) multi_select: bool,
    pub(super) rect: Rect,
    pub(super) options: Vec<OptionHit>,
}

// The chat snapshot and PTY frame can arrive separately during a resize or
// question change. Only attach a click to a row visibly showing this option.
pub(super) fn native_option_rect(
    frame: &FrameData,
    area: Rect,
    pane: &crate::protocol::PaneSurfacePane,
    provider: ChatProvider,
    index: usize,
    option: &ChatOption,
) -> Option<Rect> {
    if pane
        .scroll
        .is_some_and(|scroll| scroll.offset_from_bottom > 0)
    {
        return None;
    }
    let row = option.row.filter(|row| *row < pane.inner_rect.height)?;
    let rect = Rect::new(
        area.x.saturating_add(pane.inner_rect.x),
        area.y.saturating_add(pane.inner_rect.y).saturating_add(row),
        pane.inner_rect.width,
        1,
    )
    .intersection(area);
    if rect.is_empty() {
        return None;
    }
    let start = usize::from(rect.y) * usize::from(frame.width) + usize::from(rect.x);
    let cells = frame.cells.get(start..start + usize::from(rect.width))?;
    let mut text = String::new();
    let mut x = 0;
    while let Some(cell) = cells.get(x) {
        text.push_str(&cell.symbol);
        x += unicode_width::UnicodeWidthStr::width(cell.symbol.as_str()).max(1);
    }
    let matches = match provider {
        ChatProvider::Claude => crate::pane::claude_option_row_matches(&text, index, option),
        ChatProvider::Codex => {
            let text = text.trim_start().trim_start_matches('›').trim_start();
            let text = text.strip_prefix(&format!("{}.", index + 1))?.trim();
            crate::pane::codex_option_label_matches(text, &option.label)
        }
        ChatProvider::Antigravity => crate::pane::agy_question::row_matches(&text, index, option),
    };
    matches.then_some(rect)
}

pub(super) fn render(
    question: &ChatQuestion,
    picker: &mut Picker,
    body: Rect,
    buffer: &mut Buffer,
    palette: &Palette,
) -> PickerHit {
    let mut lines = vec![Line::styled(
        question.header.as_str(),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    lines.extend(question.question.lines().map(Line::raw));
    let wrap = Wrap { trim: false };
    let mut height = Paragraph::new(lines.clone())
        .wrap(wrap)
        .line_count(body.width);
    let mut ranges = Vec::with_capacity(question.options.len());
    for (index, option) in question.options.iter().enumerate() {
        let selected = picker.selected == Some(index);
        let style = if !crate::client::chat_option_enabled(question, index) {
            Style::default().fg(palette.overlay0)
        } else if selected {
            Style::default()
                .fg(palette.text)
                .bg(palette.surface0)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        let marker = if selected { "›" } else { " " };
        let mut option_lines = vec![Line::styled(
            format!(
                "{marker} {}. {}",
                index + 1,
                crate::client::chat_option_label(question, index)
            ),
            style,
        )];
        option_lines.extend(
            option.description.lines().map(|line| {
                Line::styled(format!("   {line}"), Style::default().fg(palette.subtext0))
            }),
        );
        let start = height;
        height += Paragraph::new(option_lines.clone())
            .wrap(wrap)
            .line_count(body.width);
        ranges.push(start..height);
        lines.extend(option_lines);
    }
    let visible = height.min(usize::from(body.height));
    let rect = Rect::new(
        body.x,
        body.bottom() - visible as u16,
        body.width,
        visible as u16,
    );
    if picker.reveal_selection {
        if let Some(range) = picker.selected.and_then(|index| ranges.get(index)) {
            picker.offset = picker
                .offset
                .max(range.end.saturating_sub(visible))
                .min(range.start);
        }
    }
    picker.offset = picker.offset.min(height.saturating_sub(visible));
    Paragraph::new(lines)
        .wrap(wrap)
        .scroll((u16::try_from(picker.offset).unwrap_or(u16::MAX), 0))
        .render(rect, buffer);
    let options = ranges
        .into_iter()
        .enumerate()
        .filter_map(|(index, range)| {
            let top = range.start.max(picker.offset);
            let end = range.end.min(picker.offset + visible);
            (end > top).then(|| OptionHit {
                index,
                rect: Rect::new(
                    rect.x,
                    rect.y + (top - picker.offset) as u16,
                    rect.width,
                    (end - top) as u16,
                ),
            })
        })
        .collect();
    PickerHit {
        id: question.id.clone(),
        count: question.options.len(),
        multi_select: question.multi_select,
        rect,
        options,
    }
}
