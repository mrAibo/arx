use std::path::PathBuf;

use crate::vfs::local::TrashEntry;

/// What Enter does with a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickTarget {
    /// Show this local file in the active pane.
    Show(PathBuf),
    /// Move this item from the trash back to where it was.
    Restore(TrashEntry),
}

/// A list the user picks one row from: search results or the trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickList {
    pub title: String,
    pub rows: Vec<(String, PickTarget)>,
    pub cursor: usize,
    pub loading: bool,
}
