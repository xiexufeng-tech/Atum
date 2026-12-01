use super::{point, px, size, view::Desktop, CELL_HEIGHT, CELL_WIDTH};
use crate::input::{TerminalKey, TextCommit};
use crate::raw_input::RawInputEvent;
use crossterm::event::{
    KeyCode, KeyEventKind, KeyModifiers, MouseButton as TermButton, MouseEvent, MouseEventKind,
};
use gpui::{
    Bounds, Context, EntityInputHandler, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollWheelEvent,
    UTF16Selection, Window,
};
use std::ops::Range;

fn modifiers(m: Modifiers) -> KeyModifiers {
    let mut flags = KeyModifiers::empty();
    flags.set(KeyModifiers::SHIFT, m.shift);
    flags.set(KeyModifiers::CONTROL, m.control);
    flags.set(KeyModifiers::ALT, m.alt);
    flags.set(KeyModifiers::SUPER, m.platform);
    flags
}
fn keycode(s: &str) -> Option<KeyCode> {
    Some(match s {
        "enter" => KeyCode::Enter,
        "backspace" => KeyCode::Backspace,
        "tab" => KeyCode::Tab,
        "escape" => KeyCode::Esc,
        "space" => KeyCode::Char(' '),
        "delete" => KeyCode::Delete,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "insert" => KeyCode::Insert,
        s if s.chars().count() == 1 => KeyCode::Char(s.chars().next()?),
        s => KeyCode::F(s.strip_prefix('f')?.parse().ok()?),
    })
}
fn button(b: MouseButton) -> Option<TermButton> {
    match b {
        MouseButton::Left => Some(TermButton::Left),
        MouseButton::Right => Some(TermButton::Right),
        MouseButton::Middle => Some(TermButton::Middle),
        _ => None,
    }
}
impl Desktop {
    fn keyboard(&self, k: &Keystroke, kind: KeyEventKind) -> bool {
        let Some(code) = keycode(&k.key) else {
            return false;
        };
        self.send(RawInputEvent::Key(
            TerminalKey::new(code, modifiers(k.modifiers))
                .with_kind(kind)
                .with_generated_text(k.key_char.clone()),
        ));
        true
    }
    pub(super) fn key_down(&mut self, e: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let k = &e.keystroke;
        if k.key == "f6"
            && !e.is_held
            && k.modifiers == Modifiers::default()
            && self.panels.focus_chat(w, cx)
        {
            w.prevent_default();
            cx.stop_propagation();
            return;
        }
        if k.modifiers.platform && k.key == "w" {
            w.remove_window();
            cx.stop_propagation();
            return;
        }
        if (k.modifiers.platform || (k.modifiers.control && k.modifiers.shift)) && k.key == "v" {
            if let Some(s) = cx.read_from_clipboard().and_then(|c| c.text()) {
                self.send(RawInputEvent::Paste(s));
            } else {
                let _ = self.input.send(super::ClientLoopEvent::DesktopPasteImage);
            }
        } else {
            // Printable text goes through the platform input method. This also handles dead keys.
            if !self.command_keys.load(std::sync::atomic::Ordering::Acquire)
                && !k.modifiers.control
                && !k.modifiers.platform
                && k.key_char
                    .as_ref()
                    .is_some_and(|s| !s.is_empty() && !s.chars().any(char::is_control))
            {
                return;
            }
            if !self.keyboard(
                k,
                if e.is_held {
                    KeyEventKind::Repeat
                } else {
                    KeyEventKind::Press
                },
            ) {
                return;
            }
        }
        w.prevent_default();
        cx.stop_propagation();
    }
    pub(super) fn key_up(&mut self, e: &KeyUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.keyboard(&e.keystroke, KeyEventKind::Release);
    }
    fn mouse(&self, kind: MouseEventKind, p: Point<Pixels>, mods: Modifiers) {
        let column = (f32::from(p.x) / CELL_WIDTH).floor().max(0.) as u16;
        let row = (f32::from(p.y) / CELL_HEIGHT).floor().max(0.) as u16;
        self.send(RawInputEvent::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: modifiers(mods),
        }));
    }
    pub(super) fn mouse_down(&mut self, e: &MouseDownEvent, w: &mut Window, _: &mut Context<Self>) {
        self.focus.focus(w);
        if let Some(b) = button(e.button) {
            self.terminal_buttons.insert(e.button);
            self.mouse(MouseEventKind::Down(b), e.position, e.modifiers);
        }
    }
    pub(super) fn mouse_up(&mut self, e: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        if !self.terminal_buttons.remove(&e.button) {
            return;
        }
        if let Some(b) = button(e.button) {
            self.mouse(MouseEventKind::Up(b), e.position, e.modifiers);
        }
    }
    pub(super) fn mouse_move(&mut self, e: &MouseMoveEvent, _: &mut Window, _: &mut Context<Self>) {
        if e.pressed_button
            .is_some_and(|button| !self.terminal_buttons.contains(&button))
        {
            return;
        }
        self.mouse(
            e.pressed_button
                .and_then(button)
                .map_or(MouseEventKind::Moved, MouseEventKind::Drag),
            e.position,
            e.modifiers,
        );
    }
    pub(super) fn scroll(&mut self, e: &ScrollWheelEvent, _: &mut Window, _: &mut Context<Self>) {
        self.scroll_remainder += f32::from(e.delta.pixel_delta(px(CELL_HEIGHT)).y) / CELL_HEIGHT;
        let lines = self.scroll_remainder.trunc();
        self.scroll_remainder -= lines;
        for _ in 0..(lines.abs() as usize).min(64) {
            self.mouse(
                if lines > 0. {
                    MouseEventKind::ScrollUp
                } else {
                    MouseEventKind::ScrollDown
                },
                e.position,
                e.modifiers,
            );
        }
    }
}
// GPUI reports UTF-16 offsets; Rust strings require UTF-8 character boundaries.
fn position(text: &str, requested: usize) -> (usize, usize) {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        if units + ch.len_utf16() > requested {
            return (byte, units);
        }
        units += ch.len_utf16();
    }
    (text.len(), units)
}

fn update_marked(text: &mut String, range: Option<Range<usize>>, replacement: &str) -> usize {
    if let Some(r) = range {
        let (start, offset) = position(text, r.start);
        let (end, _) = position(text, r.end.max(r.start));
        text.replace_range(start..end, replacement);
        offset
    } else {
        text.clear();
        text.push_str(replacement);
        0
    }
}

impl Desktop {
    fn commit_marked(&mut self, cx: &mut Context<Self>) {
        let s = std::mem::take(&mut self.marked);
        self.insertion = 0..0;
        if s.len() == 1 && s.is_ascii() {
            let ch = s.as_bytes()[0] as char;
            let modifiers = if ch.is_ascii_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            self.send(RawInputEvent::Key(
                TerminalKey::new(KeyCode::Char(ch), modifiers).with_generated_text(Some(s.clone())),
            ));
        } else if !s.is_empty() {
            self.send(RawInputEvent::Text(TextCommit::new(s.clone())));
        }
        cx.notify();
    }
}

impl EntityInputHandler for Desktop {
    fn text_for_range(
        &mut self,
        r: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let (start, start16) = position(&self.marked, r.start);
        let (end, end16) = position(&self.marked, r.end.max(r.start));
        actual.replace(start16..end16);
        Some(self.marked[start..end].to_owned())
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.insertion.clone(),
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.marked.is_empty()).then(|| 0..self.marked.encode_utf16().count())
    }
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.commit_marked(cx);
    }
    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        s: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        update_marked(&mut self.marked, range, s);
        self.commit_marked(cx);
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        s: &str,
        sel: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start = update_marked(&mut self.marked, range, s);
        let n = s.encode_utf16().count();
        let selected = sel.unwrap_or(n..n);
        self.insertion = start + selected.start.min(n)..start + selected.end.min(n);
        cx.notify();
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        b: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let c = self.frame.as_ref().and_then(|f| f.cursor.as_ref());
        let p = c.map_or(b.origin, |c| {
            b.origin + point(px(c.x as f32 * CELL_WIDTH), px(c.y as f32 * CELL_HEIGHT))
        });
        Some(Bounds::new(p, size(px(CELL_WIDTH), px(CELL_HEIGHT))))
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.insertion.start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ime_can_replace_part_of_a_composition_after_a_surrogate_pair() {
        let mut marked = String::from("字😀abc");
        assert_eq!(update_marked(&mut marked, Some(3..5), "中"), 3);
        assert_eq!(marked, "字😀中c");
        assert_eq!(position(&marked, 2), (3, 1));
        update_marked(&mut marked, None, "");
        assert!(marked.is_empty());
    }
}
