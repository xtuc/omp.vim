const LIMIT: usize = 100;

/// Prompt history in newest-first order, with the draft retained during navigation.
#[derive(Debug, Default)]
pub struct History {
    entries: Vec<String>,
    index: Option<usize>, // 1-based index of the entry currently displayed
    draft: Option<String>,
}

impl History {
    pub fn add(&mut self, text: &str) {
        if !text.bytes().any(|byte| !byte.is_ascii_whitespace()) {
            return;
        }
        self.entries.retain(|entry| entry != text);
        self.entries.insert(0, text.to_owned());
        self.entries.truncate(LIMIT);
        self.index = None;
        self.draft = None;
    }

    /// RPC session prompts arrive oldest first.
    pub fn restore(&mut self, prompts: &[String]) {
        self.entries.clear();
        self.index = None;
        self.draft = None;
        for prompt in prompts {
            self.add(prompt);
        }
    }

    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// CtrlP displays each multiline entry on one line, retaining surrounding whitespace.
    pub fn items(&self) -> Vec<String> {
        self.entries
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let mut item = format!("{} ", index + 1);
                let mut whitespace = false;
                for ch in text.chars() {
                    if ch.is_ascii_whitespace() {
                        if !whitespace {
                            item.push(' ');
                        }
                        whitespace = true;
                    } else {
                        item.push(ch);
                        whitespace = false;
                    }
                }
                item
            })
            .collect()
    }

    /// Look up the 1-based CtrlP selection without changing navigation state.
    pub fn select(&self, index: usize) -> Option<String> {
        self.entries.get(index.checked_sub(1)?).cloned()
    }

    /// Use this when accepting a CtrlP selection so Down can restore the old draft.
    pub fn select_with_draft(&mut self, index: usize, current: &str) -> Option<String> {
        let selected = self.select(index)?;
        if self
            .index
            .and_then(|position| position.checked_sub(1))
            .and_then(|position| self.entries.get(position))
            .is_none_or(|entry| entry != current)
        {
            self.draft = Some(current.to_owned());
        }
        self.index = Some(index);
        Some(selected)
    }

    /// Return replacement text and its 1-based row/byte column; None means move the cursor normally.
    /// At the oldest entry, Some(current, row, 0) consumes Up without changing the entry.
    pub fn navigate(
        &mut self,
        direction: i32,
        current: &str,
        row: usize,
        line_count: usize,
    ) -> Option<(String, usize, usize)> {
        if (direction < 0 && row > 1) || (direction > 0 && row < line_count) {
            return None;
        }

        let mut index = self.index;
        if index.is_some_and(|position| {
            self.entries
                .get(position - 1)
                .is_none_or(|entry| entry != current)
        }) {
            index = None;
            self.index = None;
            self.draft = None;
        }

        if direction < 0 {
            if self.entries.is_empty() {
                return None;
            }
            if index == Some(self.entries.len()) {
                return Some((current.to_owned(), row, 0));
            }
            if index.is_none() {
                self.draft = Some(current.to_owned());
            }
            let next = index.unwrap_or(0) + 1;
            self.index = Some(next);
            let text = self.entries.get(next - 1)?.clone();
            return Some((text, 1, 0));
        }

        let next = index?.checked_sub(1)?;
        if next == 0 {
            self.index = None;
            let draft = self.draft.take()?;
            let row = draft.split('\n').count();
            let column = draft.rsplit('\n').next()?.len();
            return Some((draft, row, column));
        }
        self.index = Some(next);
        let text = self.entries.get(next - 1)?.clone();
        let row = text.split('\n').count();
        let column = text.rsplit('\n').next()?.len();
        Some((text, row, column))
    }
}

#[cfg(test)]
mod tests {
    use super::History;

    #[test]
    fn restores_recent_unique_prompts_and_preserves_exact_text() {
        let mut history = History::default();
        let mut prompts: Vec<_> = (0..105).map(|n| format!("prompt {n}")).collect();
        prompts.extend([" \n\t ".into(), "prompt 50".into(), "  multiline\n  prompt\n".into()]);
        history.restore(&prompts);
        assert_eq!(history.entries().len(), 100);
        assert_eq!(history.select(1).as_deref(), Some("  multiline\n  prompt\n"));
        assert_eq!(history.select(2).as_deref(), Some("prompt 50"));
        assert_eq!(history.select(0), None);
        assert_eq!(history.select(101), None);
        assert_eq!(history.items().first().map(String::as_str), Some("1  multiline prompt "));
        assert_eq!(history.entries().iter().filter(|entry| *entry == "prompt 50").count(), 1);
    }

    #[test]
    fn navigation_preserves_draft_and_restarts_after_edits() {
        let mut history = History::default();
        history.add("older\nline");
        history.add("newer");
        assert_eq!(history.navigate(-1, "draft\nbody", 2, 2), None);
        assert_eq!(history.navigate(-1, "draft\nbody", 1, 2), Some(("newer".into(), 1, 0)));
        assert_eq!(history.navigate(-1, "newer", 1, 1), Some(("older\nline".into(), 1, 0)));
        assert_eq!(history.navigate(-1, "older\nline", 1, 2), Some(("older\nline".into(), 1, 0)));
        assert_eq!(history.navigate(1, "older\nline", 1, 2), None);
        assert_eq!(history.navigate(1, "older\nline", 2, 2), Some(("newer".into(), 1, 5)));
        assert_eq!(history.navigate(1, "newer", 1, 1), Some(("draft\nbody".into(), 2, 4)));
        assert_eq!(history.navigate(1, "draft\nbody", 2, 2), None);
        assert_eq!(history.navigate(-1, "edited", 1, 1), Some(("newer".into(), 1, 0)));
        assert_eq!(history.navigate(1, "newer", 1, 1), Some(("edited".into(), 1, 6)));
    }

    #[test]
    fn edited_selection_becomes_a_new_draft_and_blank_add_keeps_navigation() {
        let mut history = History::default();
        history.add("old");
        assert_eq!(history.navigate(-1, "draft", 1, 1), Some(("old".into(), 1, 0)));
        history.add(" \t\n");
        assert_eq!(history.navigate(1, "old", 1, 1), Some(("draft".into(), 1, 5)));
        assert_eq!(history.navigate(-1, "draft", 1, 1), Some(("old".into(), 1, 0)));
        assert_eq!(history.navigate(1, "changed", 1, 1), None);
        assert_eq!(history.navigate(-1, "changed", 1, 1), Some(("old".into(), 1, 0)));
        assert_eq!(history.navigate(1, "old", 1, 1), Some(("changed".into(), 1, 7)));
    }

    #[test]
    fn picker_selection_retains_draft_until_entry_is_edited() {
        let mut history = History::default();
        history.add("older");
        history.add("newer");
        assert_eq!(history.select_with_draft(2, "draft"), Some("older".into()));
        assert_eq!(history.select_with_draft(1, "older"), Some("newer".into()));
        assert_eq!(history.navigate(1, "newer", 1, 1), Some(("draft".into(), 1, 5)));
        assert_eq!(history.select_with_draft(2, "modified"), Some("older".into()));
        assert_eq!(history.navigate(1, "older", 1, 1), Some(("newer".into(), 1, 5)));
        assert_eq!(history.navigate(1, "newer", 1, 1), Some(("modified".into(), 1, 8)));
    }
}
