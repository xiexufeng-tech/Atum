//! Paint terminal cells at their grid coordinates, independently of font advances.
use super::images::{self, Layer};
use super::{FrameData, CELL_HEIGHT, CELL_WIDTH};
use crate::protocol::{render_ansi::cell_width, CellData};
use gpui::{
    fill, font, point, px, rgb, size, App, Bounds, FontStyle, FontWeight, Pixels, Point,
    ShapedLine, Task, TextRun, Window,
};
use ratatui::style::Modifier;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

pub(super) fn background(light: bool) -> u32 {
    if light {
        0xf5f5f5
    } else {
        0x151515
    }
}

pub(super) fn foreground(light: bool) -> u32 {
    if light {
        0x202020
    } else {
        0xe4e4e4
    }
}

const ANSI: [u32; 16] = [
    0x141414, 0xc84646, 0x65aa73, 0xcbab62, 0x648dc9, 0xaf7ab8, 0x74acab, 0xcacaca, 0x737373,
    0xf27777, 0x94cf98, 0xe1c580, 0x95b9ef, 0xcca3d5, 0x96d7d4, 0xf1f1f1,
];

fn color(value: u32, default: u32) -> u32 {
    match value >> 24 {
        2 => value & 0xffffff,
        1 => match value & 255 {
            n @ 0..=15 => ANSI[n as usize],
            n @ 16..=231 => {
                let i = n - 16;
                let v = |n| if n == 0 { 0 } else { 55 + 40 * n };
                v(i / 36) << 16 | v(i / 6 % 6) << 8 | v(i % 6)
            }
            n => (8 + 10 * (n - 232)) * 0x010101,
        },
        _ if (1..=16).contains(&value) => ANSI[value as usize - 1],
        _ => default,
    }
}

fn rect(window: &mut Window, origin: Point<Pixels>, w: f32, h: f32, color: u32) {
    window.paint_quad(fill(Bounds::new(origin, size(px(w), px(h))), rgb(color)));
}

// Draw the pane borders all the way to each grid edge, including font leading.
fn paint_border(s: &str, p: Point<Pixels>, fg: u32, mods: Modifier, window: &mut Window) -> bool {
    let (left, right, up, down) = match s {
        "─" => (true, true, false, false),
        "│" => (false, false, true, true),
        "┌" => (false, true, false, true),
        "┐" => (true, false, false, true),
        "└" => (false, true, true, false),
        "┘" => (true, false, true, false),
        "├" => (false, true, true, true),
        "┤" => (true, false, true, true),
        "┬" => (true, true, false, true),
        "┴" => (true, true, true, false),
        "┼" => (true, true, true, true),
        _ => return false,
    };
    let stroke = if mods.contains(Modifier::BOLD) {
        2.
    } else {
        1.
    };
    let mid_x = ((CELL_WIDTH - stroke) / 2.).floor();
    let mid_y = ((CELL_HEIGHT - stroke) / 2.).floor();
    if left || right {
        let start = if left { 0. } else { mid_x };
        let end = if right { CELL_WIDTH } else { mid_x + stroke };
        rect(
            window,
            p + point(px(start), px(mid_y)),
            end - start,
            stroke,
            fg,
        );
    }
    if up || down {
        let start = if up { 0. } else { mid_y };
        let end = if down { CELL_HEIGHT } else { mid_y + stroke };
        rect(
            window,
            p + point(px(mid_x), px(start)),
            stroke,
            end - start,
            fg,
        );
    }
    true
}

fn shape(s: &str, fg: u32, mods: Modifier, window: &Window) -> ShapedLine {
    let mut face = font(if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(windows) {
        "Consolas"
    } else {
        "monospace"
    });
    if mods.contains(Modifier::BOLD) {
        face.weight = FontWeight::BOLD;
    }
    if mods.contains(Modifier::ITALIC) {
        face.style = FontStyle::Italic;
    }
    let run = TextRun {
        len: s.len(),
        font: face,
        color: rgb(fg).into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(s.to_owned().into(), px(15.), &[run], None)
}

// A wide grapheme owns the background and decorations of its continuation columns.
fn row_cells(row: &[CellData]) -> impl Iterator<Item = (usize, usize, &CellData)> {
    let mut x = 0;
    std::iter::from_fn(move || loop {
        let column = x;
        let cell = row.get(x)?;
        if cell.skip {
            x += 1;
            continue;
        }
        let width = cell_width(cell).clamp(1, row.len() - x);
        x += width;
        return Some((column, width, cell));
    })
}

struct Blink {
    epoch: Instant,
    elapsed_ms: u64,
    period_ms: Option<u64>,
}

impl Blink {
    fn now() -> Self {
        static EPOCH: OnceLock<Instant> = OnceLock::new();
        let epoch = *EPOCH.get_or_init(Instant::now);
        Self {
            epoch,
            elapsed_ms: epoch.elapsed().as_millis() as u64,
            period_ms: None,
        }
    }

    fn visible(&mut self, period_ms: u64) -> bool {
        self.period_ms = Some(self.period_ms.map_or(period_ms, |p| p.min(period_ms)));
        (self.elapsed_ms / period_ms).is_multiple_of(2)
    }

    fn schedule(&self, window: &mut Window, cx: &mut App) {
        let Some(period) = self.period_ms else { return };
        let next = self.epoch + Duration::from_millis((self.elapsed_ms / period + 1) * period);
        // Element state keeps a single timer alive across unrelated repaints.
        window.with_global_id("terminal-blink".into(), |id, window| {
            window.with_element_state(id, |pending: Option<(Instant, Task<()>)>, window| {
                if let Some(pending) = pending.filter(|(deadline, _)| *deadline == next) {
                    return ((), pending);
                }
                let delay = cx
                    .background_executor()
                    .timer(next.saturating_duration_since(Instant::now()));
                let view = window.current_view();
                let task = window.spawn(cx, async move |cx| {
                    delay.await;
                    let _ = cx.update(|_, cx| cx.notify(view));
                });
                ((), (next, task))
            });
        });
    }
}

pub(super) fn frame(
    frame: &FrameData,
    marked: &str,
    sprites: &[images::Sprite],
    light: bool,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    if frame.width == 0 || frame.height == 0 {
        return;
    }
    let rows = frame
        .cells
        .chunks(usize::from(frame.width))
        .take(frame.height.into());
    let origin = |x: usize, y: usize| {
        bounds.origin + point(px(x as f32 * CELL_WIDTH), px(y as f32 * CELL_HEIGHT))
    };
    let fg_default = foreground(light);
    let bg_default = background(light);
    let mut blink = Blink::now();
    let cursor = frame.cursor.as_ref().filter(|c| c.visible).and_then(|c| {
        let shape = if c.shape <= 6 { c.shape } else { 0 };
        (!matches!(shape, 1 | 3 | 5) || blink.visible(500)).then_some((
            usize::from(c.x.min(frame.width - 1)),
            usize::from(c.y.min(frame.height - 1)),
            shape,
        ))
    });

    images::paint(sprites, bounds.origin, Layer::BelowBackground, window);
    for (y, row) in rows.clone().enumerate() {
        let mut spans = row_cells(row)
            .filter_map(|(x, width, cell)| {
                let reversed =
                    Modifier::from_bits_truncate(cell.modifier).contains(Modifier::REVERSED);
                let bg = if reversed {
                    color(cell.fg, fg_default)
                } else {
                    color(cell.bg, bg_default)
                };
                (reversed || cell.bg != 0).then_some((x, width, bg))
            })
            .peekable();
        while let Some((x, mut width, bg)) = spans.next() {
            while let Some((next, w, color)) = spans.peek() {
                if *next != x + width || *color != bg {
                    break;
                }
                width += w;
                spans.next();
            }
            rect(
                window,
                origin(x, y),
                width as f32 * CELL_WIDTH,
                CELL_HEIGHT,
                bg,
            );
        }
    }
    images::paint(sprites, bounds.origin, Layer::BelowText, window);
    let mut glyphs = HashMap::new();
    for (y, row) in rows.enumerate() {
        for (x, columns, cell) in row_cells(row) {
            let mods = Modifier::from_bits_truncate(cell.modifier);
            let mut fg = color(cell.fg, fg_default);
            let mut bg = color(cell.bg, bg_default);
            if mods.contains(Modifier::REVERSED) {
                std::mem::swap(&mut fg, &mut bg);
            }
            let p = origin(x, y);
            let width = CELL_WIDTH * columns as f32;
            let cursor_shape = cursor
                .filter(|&(col, row, _)| row == y && (x..x + columns).contains(&col))
                .map(|c| c.2);
            if matches!(cursor_shape, Some(0..=2)) {
                if fg == bg {
                    let luminance =
                        ((bg >> 16) * 299 + ((bg >> 8) & 255) * 587 + (bg & 255) * 114) / 1000;
                    fg = if luminance >= 128 { 0 } else { 0xffffff };
                }
                rect(window, p, width, CELL_HEIGHT, fg);
                std::mem::swap(&mut fg, &mut bg);
            }
            let visible = !mods.contains(Modifier::HIDDEN)
                && if mods.contains(Modifier::RAPID_BLINK) {
                    blink.visible(250)
                } else {
                    !mods.contains(Modifier::SLOW_BLINK) || blink.visible(500)
                };
            if visible {
                if mods.contains(Modifier::DIM) {
                    // Per-channel midpoint of the resolved foreground and background.
                    fg = (fg & bg) + (((fg ^ bg) & 0xfefefe) >> 1);
                }
                if !cell.symbol.trim().is_empty()
                    && !cell.symbol.contains('\n')
                    && !paint_border(&cell.symbol, p, fg, mods, window)
                {
                    let face = mods & (Modifier::BOLD | Modifier::ITALIC);
                    let line = glyphs
                        .entry((cell.symbol.as_str(), fg, face.bits()))
                        .or_insert_with(|| shape(&cell.symbol, fg, face, window));
                    let _ = line.paint(p, px(CELL_HEIGHT), window, cx);
                }
                if mods.contains(Modifier::UNDERLINED) {
                    rect(
                        window,
                        p + point(px(0.), px(CELL_HEIGHT - 2.)),
                        width,
                        1.,
                        fg,
                    );
                }
                if mods.contains(Modifier::CROSSED_OUT) {
                    rect(
                        window,
                        p + point(px(0.), px(CELL_HEIGHT / 2.)),
                        width,
                        1.,
                        fg,
                    );
                }
            }
            match cursor_shape {
                Some(3 | 4) => rect(
                    window,
                    p + point(px(0.), px(CELL_HEIGHT - 2.)),
                    width,
                    2.,
                    fg_default,
                ),
                Some(5 | 6) => rect(window, p, 2., CELL_HEIGHT, fg_default),
                _ => {}
            }
        }
    }
    images::paint(sprites, bounds.origin, Layer::AboveText, window);
    if let (Some(c), Some(marked)) = (
        &frame.cursor,
        marked.lines().next().filter(|s| !s.is_empty()),
    ) {
        let p = origin(
            usize::from(c.x.min(frame.width - 1)),
            usize::from(c.y.min(frame.height - 1)),
        );
        rect(
            window,
            p,
            marked.width().max(1) as f32 * CELL_WIDTH,
            CELL_HEIGHT,
            0x424242,
        );
        let _ = shape(marked, 0xffffff, Modifier::empty(), window).paint(
            p,
            px(CELL_HEIGHT),
            window,
            cx,
        );
    }
    blink.schedule(window, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_terminal_colors_keep_reset_indexed_and_truecolor_distinct() {
        for light in [true, false] {
            assert_eq!(color(0, background(light)), background(light));
            assert_eq!(color(0x010000e8, foreground(light)), 0x080808);
            assert_eq!(color(0x010000c4, foreground(light)), 0xff0000);
            assert_eq!(color(0x02000102, foreground(light)), 0x000102);
        }
    }

    #[test]
    fn wide_graphemes_own_two_columns_and_combining_marks_stay_in_one() {
        let row: Vec<_> = ["界", "", "e\u{301}", "ｶﾞ", "", "A", "界"]
            .iter()
            .map(|s| CellData {
                symbol: s.to_string(),
                fg: 0,
                bg: 0,
                modifier: 0,
                skip: false,
                hyperlink: None,
            })
            .collect();
        let spans: Vec<_> = row_cells(&row)
            .map(|(col, width, _)| (col, width))
            .collect();
        assert_eq!(spans, [(0, 2), (2, 1), (3, 2), (5, 1), (6, 1)]);
    }
}
