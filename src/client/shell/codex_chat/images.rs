use std::collections::{HashMap, HashSet};

use image::Rgba;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::codex_transcript::ChatImage;

#[derive(Default)]
pub(super) struct ImagePreviews {
    layout: Option<(u16, Color)>,
    lines: HashMap<String, Vec<Line<'static>>>,
}

impl ImagePreviews {
    pub(super) fn prepare<'a>(
        &mut self,
        width: u16,
        background: Color,
        images: impl Iterator<Item = &'a ChatImage>,
    ) {
        let layout = (width.clamp(1, 36), background);
        if self.layout != Some(layout) {
            self.lines.clear();
            self.layout = Some(layout);
        }
        let visible: HashSet<_> = images.map(|image| image.png_base64.as_str()).collect();
        self.lines.retain(|key, _| visible.contains(key.as_str()));
    }

    pub(super) fn lines(&mut self, image: &ChatImage) -> &[Line<'static>] {
        if !self.lines.contains_key(&image.png_base64) {
            let (width, background) = self.layout.expect("prepared preview layout");
            let rows = thumbnail(image, width, background)
                .unwrap_or_else(|| vec![Line::raw("图片预览不可用")]);
            self.lines.insert(image.png_base64.clone(), rows);
        }
        &self.lines[&image.png_base64]
    }
}

fn thumbnail(image: &ChatImage, width: u16, background: Color) -> Option<Vec<Line<'static>>> {
    let pixels = image
        .decode_preview()?
        .thumbnail(u32::from(width), 16)
        .to_rgba8();
    let color = |pixel: &Rgba<u8>| {
        let [r, g, b, a] = pixel.0;
        if a == 0 {
            return background;
        }
        let (br, bg, bb) = match background {
            Color::Rgb(r, g, b) => (r, g, b),
            _ => (0, 0, 0),
        };
        let blend = |fg: u8, bg: u8| {
            ((u32::from(fg) * u32::from(a) + u32::from(bg) * u32::from(255 - a)) / 255) as u8
        };
        Color::Rgb(blend(r, br), blend(g, bg), blend(b, bb))
    };
    Some(
        (0..pixels.height())
            .step_by(2)
            .map(|y| {
                let spans: Vec<_> = (0..pixels.width())
                    .map(|x| {
                        let top = color(pixels.get_pixel(x, y));
                        let bottom = if y + 1 < pixels.height() {
                            color(pixels.get_pixel(x, y + 1))
                        } else {
                            background
                        };
                        Span::styled("▀", Style::default().fg(top).bg(bottom))
                    })
                    .collect();
                Line::from(spans)
            })
            .collect(),
    )
}
