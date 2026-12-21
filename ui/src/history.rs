//! Bounded back/forward history over selected graph paths.

/// Maximum number of entries kept; the oldest are dropped.
const MAX_ENTRIES: usize = 100;

/// A linear history with a cursor. Recording after going back drops the
/// forward entries, like a browser.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct History {
    entries: Vec<String>,
    /// Index of the current entry; `entries.len()` when nothing is current.
    index: usize,
}

impl History {
    /// Record a new current entry.
    pub fn record(&mut self, path: String) {
        if self.entries.get(self.index) == Some(&path) {
            return;
        }
        self.entries.truncate(self.index + 1);
        self.entries.push(path);
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.index = self.entries.len() - 1;
    }

    /// Step back, returning the entry to show.
    pub fn back(&mut self) -> Option<&str> {
        if self.index == 0 {
            return None;
        }
        self.index -= 1;
        self.entries.get(self.index).map(String::as_str)
    }

    /// Step forward, returning the entry to show.
    pub fn forward(&mut self) -> Option<&str> {
        if self.index + 1 >= self.entries.len() {
            return None;
        }
        self.index += 1;
        self.entries.get(self.index).map(String::as_str)
    }

    pub fn can_back(&self) -> bool {
        self.index > 0
    }

    pub fn can_forward(&self) -> bool {
        self.index + 1 < self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn back_and_forward_walk_entries() {
        let mut history = History::default();
        history.record("/a".to_string());
        history.record("/b".to_string());
        history.record("/c".to_string());

        assert_eq!(history.back(), Some("/b"));
        assert_eq!(history.back(), Some("/a"));
        assert_eq!(history.back(), None);
        assert_eq!(history.forward(), Some("/b"));
        assert_eq!(history.forward(), Some("/c"));
        assert_eq!(history.forward(), None);
    }

    #[test]
    fn recording_after_back_drops_the_forward_entries() {
        let mut history = History::default();
        history.record("/a".to_string());
        history.record("/b".to_string());
        history.back();
        history.record("/c".to_string());

        assert!(!history.can_forward());
        assert_eq!(history.back(), Some("/a"));
        assert_eq!(history.forward(), Some("/c"));
    }

    #[test]
    fn duplicate_current_entry_is_not_recorded() {
        let mut history = History::default();
        history.record("/a".to_string());
        history.record("/a".to_string());
        assert_eq!(history.back(), None);
    }

    #[test]
    fn oldest_entries_are_dropped_at_the_cap() {
        let mut history = History::default();
        for i in 0..(MAX_ENTRIES + 10) {
            history.record(format!("/{i}"));
        }
        let mut walked = 0;
        while history.back().is_some() {
            walked += 1;
        }
        assert_eq!(walked, MAX_ENTRIES - 1);
    }
}
