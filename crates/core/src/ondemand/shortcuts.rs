//! The shortcuts of OneDrive for work ("Add shortcut to My files"): a folder
//! of a different person, in a folder of the user. Graph hides them in the
//! list of a folder and in the delta API, so rclone does not list them. Only
//! the list of the drive in SharePoint has them, with the indexed column
//! `A2ODIsMountPoint`: one request gives all shortcuts of the drive.
//!
//! A shortcut shows as a shared folder ("shared/link-<shortcut>/<drive>#<item>").
//! The identifier is not the one in "Shared with me": the same folder can be
//! there too, and macOS allows one place for each identifier. So the shortcut
//! and everything in it are read-only, as the shared items
//! (`Request::refused`): a delete in Finder must never delete the folder of
//! the other person.

use std::collections::HashSet;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::Value;

use super::delta::{Graph, full_id, item_id};
use super::shared::{SELECT, SHARED, address, entry, is_gone};
use super::store::{Item, ROOT};
use super::{Files, Shared};
use crate::settings::nfc;

/// The time before DriveCraft reads the shortcuts again.
const LIST_TIME: Duration = Duration::from_secs(10 * 60);
/// The most shortcuts of one drive.
const MOST: usize = 1000;
const PREFIX: &str = "shared/link-";
const LIST: &str = "list/items?$top=200&$select=id\
    &$filter=fields/A2ODIsMountPoint%20eq%201\
    &$expand=driveItem($select=id,parentReference,remoteItem)";

/// The last look at the shortcuts: the time, and the shortcuts. None after an
/// error: the folders then keep the shortcuts that they have.
pub(super) type Found = Option<(Instant, Option<Vec<Item>>)>;

pub fn is_shortcut(id: &str) -> bool {
    id.starts_with(PREFIX)
}

/// A shortcut of the list, before the request for the folder that it shows:
/// its own identifier, the folder that has it, and the shared item.
fn link(v: &Value, root: &str) -> Option<(String, String, String)> {
    let item = &v["driveItem"];
    let own = item["id"].as_str()?;
    let parent = &item["parentReference"];
    let parent = full_id(parent["id"].as_str()?, &parent["driveId"])?;
    let parent = match parent.eq_ignore_ascii_case(root) {
        true => ROOT.to_string(),
        false => parent,
    };
    item["remoteItem"]["id"].as_str()?;
    let target = item_id(item)?;
    Some((own.to_string(), parent, target))
}

/// The shortcuts of the drive, as items in their folders.
fn read(graph: &Graph, drive: &str) -> Result<Vec<Item>> {
    let Some(list) = graph.pages(&format!("drives/{drive}/{LIST}"), MOST)? else {
        return Ok(Vec::new());
    };
    let root = graph.root(drive)?;
    let links: Vec<_> = list.iter().filter_map(|v| link(v, &root)).collect();
    let urls = links
        .iter()
        .map(|(_, _, target)| Ok(format!("{}?{SELECT}", address(target)?)))
        .collect::<Result<Vec<_>>>()?;
    let mut items = Vec::new();
    let answers = match urls.is_empty() {
        true => Vec::new(),
        false => graph.batch(&urls)?,
    };
    for ((own, parent, target), (status, body)) in links.iter().zip(answers) {
        match status {
            200 => {}
            // The owner removed the access, or deleted the folder.
            s if is_gone(s) => continue,
            s => bail!(super::delta::error(s, &body)),
        }
        if let Some(found) = entry(SHARED, &body) {
            items.push(Item {
                id: format!("{PREFIX}{own}/{target}"),
                parent: parent.clone(),
                ..found
            });
        }
    }
    items.sort_by_cached_key(|i| i.id.to_ascii_lowercase());
    Ok(items)
}

/// The shortcuts in a folder, with names that the items of the folder do not
/// have. A number goes after a name that is there already.
pub(super) fn place(items: &mut Vec<Item>, shortcuts: Vec<Item>) {
    let mut taken: HashSet<String> = items.iter().map(|i| nfc(&i.name).to_lowercase()).collect();
    for mut s in shortcuts {
        let name = s.name.clone();
        let mut number = 2;
        while !taken.insert(nfc(&s.name).to_lowercase()) {
            s.name = format!("{name} ({number})");
            number += 1;
        }
        items.push(s);
    }
}

impl Shared {
    /// All shortcuts of the drive. None: OneDrive did not give them.
    fn shortcuts(&self, files: &Files, again: bool) -> Option<Vec<Item>> {
        let lock = || {
            files
                .shortcuts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        };
        if let Some((at, found)) = &*lock()
            && !again
            && at.elapsed() < LIST_TIME
        {
            return found.clone();
        }
        let found = self
            .graph(files)
            .and_then(|(graph, drive)| read(&graph, &drive));
        // An error (no connection, an ended sign-in) changes nothing.
        let found = found.ok();
        *lock() = Some((Instant::now(), found.clone()));
        found
    }

    /// The shortcuts in a folder. Without an answer of OneDrive, the folder
    /// keeps the shortcuts that it has.
    pub(super) fn shortcuts_in(&self, files: &Files, folder: &str) -> Result<Vec<Item>> {
        if !files.business {
            return Ok(Vec::new());
        }
        Ok(match self.shortcuts(files, false) {
            Some(all) => all.into_iter().filter(|s| s.parent == folder).collect(),
            None => {
                let store = files.store();
                let inside = store.children(folder, "", usize::MAX >> 1)?;
                inside.into_iter().filter(|i| is_shortcut(&i.id)).collect()
            }
        })
    }

    /// Looks for new, changed, and removed shortcuts. The delta API does not
    /// give them, so this compares the index with the last list, and reads
    /// the list again after `LIST_TIME`. Returns true when something changed.
    pub(super) fn update_shortcuts(&self, files: &Files) -> Result<bool> {
        if !files.business {
            return Ok(false);
        }
        // A listing of a folder can have read the list already.
        let Some(all) = self.shortcuts(files, false) else {
            return Ok(false);
        };
        let mut folders: Vec<String> = {
            let store = files.store();
            let had = store.tops(PREFIX)?;
            let key = |i: &Item| (i.id.to_ascii_lowercase(), i.parent.clone(), i.mtime);
            let old: HashSet<_> = had.iter().map(key).collect();
            let new: HashSet<_> = all.iter().map(key).collect();
            let mut folders = HashSet::new();
            for (_, parent, _) in old.symmetric_difference(&new) {
                if store.is_listed(parent)? {
                    folders.insert(parent.clone());
                }
            }
            folders.into_iter().collect()
        };
        folders.sort();
        self.refresh_all(files, &folders)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shortcut(parent: &str) -> Value {
        json!({ "driveItem": {
            "id": "S1",
            "parentReference": { "driveId": "mine", "id": parent },
            "remoteItem": { "id": "R1", "folder": {}, "parentReference": { "driveId": "other" } }
        }})
    }

    #[test]
    fn a_shortcut_has_an_identifier_of_its_own() {
        let (own, parent, target) = link(&shortcut("P"), "mine#TOP").unwrap();
        assert_eq!((own.as_str(), parent.as_str()), ("S1", "mine#P"));
        assert_eq!(target, "other#R1");
        let id = format!("{PREFIX}{own}/{target}");
        // Read-only as the shared items, and OneDrive knows the folder.
        assert!(super::super::shared::is_shared(&id));
        assert_eq!(super::super::shared::online_id(&id), "other#R1");
        assert!(is_shortcut(&id));
    }

    #[test]
    fn a_shortcut_at_the_top_is_in_the_top_folder() {
        let (_, parent, _) = link(&shortcut("TOP"), "mine#TOP").unwrap();
        assert_eq!(parent, ROOT);
    }

    #[test]
    fn an_item_without_a_remote_item_is_no_shortcut() {
        let mut v = shortcut("P");
        v["driveItem"]["remoteItem"] = Value::Null;
        assert!(link(&v, "mine#TOP").is_none());
    }

    #[test]
    fn a_shortcut_never_takes_the_name_of_an_item() {
        let item = |id: &str, name: &str| Item {
            id: id.into(),
            parent: ROOT.into(),
            name: name.into(),
            is_dir: true,
            size: -1,
            mtime: 0,
            version: String::new(),
            rev: 0,
            deleted: false,
        };
        let mut items = vec![item("d#1", "Work")];
        place(
            &mut items,
            vec![
                item("shared/link-a/x#1", "work"),
                item("shared/link-b/x#2", "Work"),
            ],
        );
        let names: Vec<_> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["Work", "work (2)", "Work (3)"]);
    }
}
