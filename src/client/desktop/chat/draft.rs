use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// GPUI uses UTF-16 ranges. Keep the editor state on UTF-8 boundaries.
#[derive(Default)]
pub(super) struct Draft {
    pub text: String,
    pub anchor: usize,
    pub cursor: usize,
    pub marked: Option<Range<usize>>,
}

fn byte_index(text: &str, units: usize) -> usize {
    let mut offset = 0;
    for (i, ch) in text.char_indices() {
        offset += ch.len_utf16();
        if offset > units {
            return i;
        }
    }
    text.len()
}

impl Draft {
    pub fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    pub fn from_utf16(&self, range: Range<usize>) -> Range<usize> {
        byte_index(&self.text, range.start)..byte_index(&self.text, range.end.max(range.start))
    }

    pub fn to_utf16(&self, range: Range<usize>) -> Range<usize> {
        let start = self.text[..range.start].encode_utf16().count();
        start..start + self.text[range].encode_utf16().count()
    }

    pub fn move_to(&mut self, offset: usize, extend: bool) {
        self.cursor = offset;
        if !extend {
            self.anchor = offset;
        }
    }

    pub fn move_horizontal(&mut self, forward: bool, extend: bool) {
        let selection = self.selection();
        let offset = if !extend && !selection.is_empty() {
            if forward {
                selection.end
            } else {
                selection.start
            }
        } else if forward {
            self.text
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .find(|i| *i > self.cursor)
                .unwrap_or(self.text.len())
        } else {
            self.text
                .grapheme_indices(true)
                .rev()
                .map(|(i, _)| i)
                .find(|i| *i < self.cursor)
                .unwrap_or(0)
        };
        self.move_to(offset, extend);
    }

    pub fn replace(&mut self, range: Option<Range<usize>>, value: &str) -> Range<usize> {
        let range = range
            .map(|r| self.from_utf16(r))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        let inserted = range.start..range.start + value.len();
        self.text.replace_range(range, value);
        self.marked = None;
        self.move_to(inserted.end, false);
        inserted
    }

    pub fn compose(
        &mut self,
        range: Option<Range<usize>>,
        value: &str,
        selected: Option<Range<usize>>,
    ) {
        let inserted = self.replace(range, value);
        if let Some(s) = selected {
            self.anchor = inserted.start + byte_index(value, s.start);
            self.cursor = inserted.start + byte_index(value, s.end);
        }
        self.marked = (!inserted.is_empty()).then_some(inserted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composition_replaces_only_the_marked_text_after_emoji() {
        let mut d = Draft::default();
        d.replace(None, "😀AB");
        d.move_to("😀".len(), false);
        d.compose(None, "zh", Some(2..2));
        d.compose(None, "中文", Some(2..2));
        assert_eq!(d.to_utf16(d.marked.clone().unwrap()), 2..4);
        d.replace(None, "中文");
        assert_eq!(d.text, "😀中文AB");
        assert_eq!(d.to_utf16(d.selection()), 4..4);
    }

    #[test]
    fn backspace_deletes_a_grapheme() {
        let mut d = Draft::default();
        d.replace(None, "A👩‍💻");
        d.move_horizontal(false, true);
        d.replace(None, "");
        assert_eq!(d.text, "A");
    }
}
