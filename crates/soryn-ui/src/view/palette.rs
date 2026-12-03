//! Command palette state: Ctrl+K overlay over the capability catalog.

/// One selectable palette entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteEntry {
    /// Registry capability name, e.g. `search.query`.
    pub id: String,
    /// One-line description shown under the id.
    pub description: String,
}

/// What choosing an entry asks the shell to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    /// Fill the chat draft with a canned prompt for the capability.
    PromptChat(String),
    /// Fill the search box with the capability id.
    PromptSearch(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommandPalette {
    open: bool,
    query: String,
    entries: Vec<PaletteEntry>,
    selected: usize,
}

impl CommandPalette {
    pub fn new() -> Self {
        Self {
            open: false,
            query: String::new(),
            entries: Vec::new(),
            selected: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// Replace the catalog (loaded from the backend at boot).
    pub fn set_entries(&mut self, entries: Vec<PaletteEntry>) {
        self.entries = entries;
        self.selected = 0;
    }

    pub fn open(&mut self) {
        self.open = true;
        self.query = String::new();
        self.selected = 0;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query = String::new();
        self.selected = 0;
    }

    pub fn query_changed(&mut self, text: String) {
        self.query = text;
        self.selected = 0;
    }

    /// Entries matching the filter, case-insensitive on id + description.
    pub fn filtered(&self) -> Vec<PaletteEntry> {
        let needle = self.query.to_lowercase();
        self.entries
            .iter()
            .filter(|entry| {
                needle.is_empty()
                    || entry.id.to_lowercase().contains(&needle)
                    || entry.description.to_lowercase().contains(&needle)
            })
            .cloned()
            .collect()
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn move_selection(&mut self, delta: isize) {
        let count = self.filtered().len();
        if count == 0 {
            self.selected = 0;
            return;
        }
        // Wrapping navigation so Up at the top lands on the last entry.
        let current = self.selected.min(count - 1) as isize;
        self.selected = (current + delta).rem_euclid(count as isize) as usize;
    }

    /// Choose the highlighted entry: the action it maps to plus the
    /// palette closing. `None` when nothing is highlighted (empty filter).
    pub fn choose(&mut self) -> Option<PaletteAction> {
        let entry = self.filtered().into_iter().nth(self.selected)?;
        self.close();
        Some(Self::action_for(&entry))
    }

    /// Every capability is reachable from both panes: chat gets a canned
    /// prompt, search gets the capability id.
    fn action_for(entry: &PaletteEntry) -> PaletteAction {
        if entry.id.starts_with("search.") {
            PaletteAction::PromptSearch(entry.id.clone())
        } else {
            PaletteAction::PromptChat(entry.id.clone())
        }
    }
}

impl Default for CommandPalette {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<PaletteEntry> {
        vec![
            PaletteEntry {
                id: "search.query".to_string(),
                description: "hybrid search".to_string(),
            },
            PaletteEntry {
                id: "chat.respond".to_string(),
                description: "cited chat".to_string(),
            },
            PaletteEntry {
                id: "automation.run".to_string(),
                description: "run an automation".to_string(),
            },
        ]
    }

    #[test]
    fn open_resets_filter_and_selection() {
        let mut palette = CommandPalette::new();
        palette.set_entries(entries());
        palette.query_changed("chat".to_string());
        palette.open();
        assert!(palette.is_open());
        assert_eq!(palette.filtered().len(), 3);
        assert_eq!(palette.selected_index(), 0);
    }

    #[test]
    fn filter_matches_id_or_description() {
        let mut palette = CommandPalette::new();
        palette.set_entries(entries());
        palette.query_changed("SEARCH".to_string());
        assert_eq!(palette.filtered().len(), 1);
        palette.query_changed("automation".to_string());
        assert_eq!(palette.filtered().len(), 1);
        palette.query_changed("zzz".to_string());
        assert!(palette.filtered().is_empty());
    }

    #[test]
    fn selection_wraps_both_directions() {
        let mut palette = CommandPalette::new();
        palette.set_entries(entries());
        palette.move_selection(-1);
        assert_eq!(palette.selected_index(), 2);
        palette.move_selection(1);
        assert_eq!(palette.selected_index(), 0);
        palette.move_selection(1);
        assert_eq!(palette.selected_index(), 1);
    }

    #[test]
    fn choose_returns_action_and_closes() {
        let mut palette = CommandPalette::new();
        palette.set_entries(entries());
        palette.query_changed("search".to_string());
        let action = palette.choose().unwrap();
        assert_eq!(
            action,
            PaletteAction::PromptSearch("search.query".to_string())
        );
        assert!(!palette.is_open());
    }

    #[test]
    fn choosing_from_empty_filter_is_none() {
        let mut palette = CommandPalette::new();
        palette.open();
        palette.set_entries(entries());
        palette.query_changed("zzz".to_string());
        assert!(palette.choose().is_none());
        assert!(palette.is_open());
    }
}
