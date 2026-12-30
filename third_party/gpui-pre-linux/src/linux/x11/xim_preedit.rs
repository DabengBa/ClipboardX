/// XIM draw offsets count Unicode characters, not bytes or UTF-16 code units.
#[derive(Default)]
pub(crate) struct Preedit {
    text: String,
}

impl Preedit {
    pub(crate) fn reset(&mut self) -> bool {
        let had_text = !self.text.is_empty();
        self.text = String::new();
        had_text
    }

    pub(crate) fn draw(&mut self, first: i32, removed: i32, replacement: &str) -> Option<String> {
        let first = usize::try_from(first).ok()?;
        let end = first.checked_add(usize::try_from(removed).ok()?)?;
        let at = |n| {
            self.text
                .char_indices()
                .map(|(offset, _)| offset)
                .chain(std::iter::once(self.text.len()))
                .nth(n)
        };
        let range = at(first)?..at(end)?;
        if self.text[range.clone()] == *replacement {
            return None;
        }
        self.text.replace_range(range, replacement);
        Some(self.text.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::Preedit;

    #[test]
    fn partial_edits_preserve_surrounding_multibyte_characters() {
        let mut p = Preedit::default();
        assert_eq!(p.draw(0, 0, "你😀界").as_deref(), Some("你😀界"));
        assert_eq!(p.draw(1, 1, "好").as_deref(), Some("你好界"));
        assert_eq!(p.draw(2, 0, "世").as_deref(), Some("你好世界"));
        assert_eq!(p.draw(2, 2, "").as_deref(), Some("你好"));
        assert_eq!(p.draw(0, 2, "").as_deref(), Some(""));
        assert!(!p.reset());
    }

    #[test]
    fn invalid_deltas_are_atomic_and_reset_discards_old_offsets() {
        let mut p = Preedit::default();
        assert_eq!(p.draw(0, 0, "n").as_deref(), Some("n"));
        for (first, len) in [(-1, 0), (0, -1), (0, 2), (2, 0), (1, i32::MAX)] {
            assert_eq!(p.draw(first, len, "x"), None);
        }
        assert_eq!(p.draw(1, 0, "i").as_deref(), Some("ni"));
        assert_eq!(p.draw(0, 2, "你").as_deref(), Some("你"));
        assert!(p.reset());
        assert_eq!(p.draw(1, 0, "i"), None);
        assert_eq!(p.draw(0, 0, "新").as_deref(), Some("新"));
    }
}
