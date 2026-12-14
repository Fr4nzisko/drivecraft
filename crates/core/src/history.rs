//! The last files that DriveCraft synced, or could not sync. The list stays
//! on disk, so it is there again after a restart.

use std::fs;
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::snapshot::ChangeKind;

/// The number of files in the list.
const MAX: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// The id of the account.
    pub account: String,
    pub path: String,
    /// What the sync did, or tried to do when `error` has a value.
    pub kind: ChangeKind,
    /// Why the file did not sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Seconds since 1970 (UTC).
    pub time: i64,
}

/// The entries, the newest first.
#[derive(Debug, Default)]
pub struct History {
    entries: Vec<HistoryEntry>,
    unsaved: bool,
}

impl History {
    /// A missing or damaged file gives an empty list.
    pub fn load(file: &Path) -> History {
        let entries = fs::read(file)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        History {
            entries,
            unsaved: false,
        }
    }

    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    /// Adds entries in the order of their list: the first one is on top. The
    /// same error of the same file again only gets the new time: each sync
    /// tries the file again.
    pub fn add(&mut self, mut new: Vec<HistoryEntry>) {
        if new.is_empty() {
            return;
        }
        self.entries.retain(|old| {
            old.error.is_none()
                || !new
                    .iter()
                    .any(|n| n.account == old.account && n.path == old.path && n.error == old.error)
        });
        new.append(&mut self.entries);
        new.truncate(MAX);
        self.entries = new;
        self.unsaved = true;
    }

    /// Removes the entries of an account that signed out.
    pub fn forget(&mut self, account: &str) {
        let before = self.entries.len();
        self.entries.retain(|e| e.account != account);
        self.unsaved |= self.entries.len() != before;
    }

    /// Writes the list if it changed.
    pub fn save(&mut self, file: &Path) -> Result<()> {
        if self.unsaved {
            craft_atomic::atomic_write(file, &serde_json::to_vec(&self.entries)?)?;
            self.unsaved = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(account: &str, path: &str, error: Option<&str>, time: i64) -> HistoryEntry {
        HistoryEntry {
            account: account.into(),
            path: path.into(),
            kind: ChangeKind::Uploaded,
            error: error.map(String::from),
            time,
        }
    }

    #[test]
    fn the_newest_files_are_first_and_an_error_shows_once() {
        let mut h = History::default();
        h.add(vec![
            entry("a", "1", None, 1),
            entry("a", "2", Some("no"), 1),
        ]);
        h.add(vec![entry("a", "2", Some("no"), 5)]);
        h.add(vec![entry("a", "1", None, 6)]);
        let paths: Vec<_> = h
            .entries()
            .iter()
            .map(|e| (e.path.as_str(), e.time))
            .collect();
        assert_eq!(paths, vec![("1", 6), ("2", 5), ("1", 1)]);
        h.add(
            (0..500)
                .map(|i| entry("b", &i.to_string(), None, 7))
                .collect(),
        );
        assert_eq!(h.entries().len(), MAX);
        assert_eq!(h.entries()[0].path, "0");
    }

    #[test]
    fn the_list_survives_a_restart_and_a_sign_out_removes_its_files() {
        let dir = std::env::temp_dir().join(format!("dc-history-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("history.json");
        let mut h = History::load(&file);
        assert!(h.entries().is_empty());
        h.add(vec![
            entry("a", "1", None, 1),
            entry("b", "2", Some("no"), 2),
        ]);
        h.save(&file).unwrap();
        let mut again = History::load(&file);
        assert_eq!(again.entries(), h.entries());
        again.forget("a");
        assert_eq!(again.entries().len(), 1);
        again.save(&file).unwrap();
        assert_eq!(History::load(&file).entries()[0].account, "b");
        fs::write(&file, "{").unwrap();
        assert!(History::load(&file).entries().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }
}
