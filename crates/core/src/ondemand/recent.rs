//! The page with the recent files, as on the OneDrive website: the documents
//! that the user opened or changed last.
//!
//! Finder's index (`items`) has only the folders that Finder listed, so it
//! misses documents. `docs` is a list of its own: each document of the drive,
//! and the folders for its path. One look through the delta API fills it, and
//! the changes of each poll keep it up to date. It has names, sizes, and
//! times, never content, and Finder never gets it: macOS must not know items
//! of a folder that it did not list.
//!
//! The time of the last opening has these sources:
//! - A work account: `insights/used` of Graph.
//! - `drive/recent` of Graph. Microsoft retires it: in December 2026 it gave
//!   one file for each account.
//! - The time that macOS writes when the user opens a file on this Mac.
//!
//! A personal account has no source for a file that the user only opened on
//! the website. Each source can fail: the times of the changes then stay.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

use super::browse::{is_hidden, millis, newest};
use super::delta::{Delta, Graph, item_id};
use super::shared::{address, online_id};
use super::store::Store;
use super::{Files, Shared, idle, not_found};
use crate::browse::{CloudItem, Kind};

/// The files of each type on the page.
pub(super) const RECENT: usize = 100;
/// The state of `docs`: the address of the next part, or `DONE`.
const STATE: &str = "docs";
const DONE: &str = "done";
/// The wait after an error, for example when OneDrive wants fewer requests.
const WAIT: Duration = Duration::from_secs(300);
/// A token is valid for about an hour. A new one after this number of parts.
const PARTS: usize = 100;
/// The most opened files that DriveCraft does not know, for example in the
/// library of a team. Each one is a request in a batch.
const UNKNOWN: usize = 60;
/// The types of `insights/used`. A list for each one: pictures and web pages
/// would fill one list for all.
const TYPES: [&str; 5] = ["Word", "Excel", "PowerPoint", "OneNote", "Pdf"];

/// An opened file: the time, and the name of its place online.
struct Opened {
    time: i64,
    place: String,
}

/// The changes of the drive, for `docs`.
pub(super) fn record(files: &Files, root: &str, changes: &[super::delta::Change]) -> Result<()> {
    files.store().record_docs(root, changes, is_document)
}

/// The link for the changes is too old: the list starts again.
pub(super) fn start_again(store: &mut Store) -> Result<()> {
    store.clear_docs()?;
    store.set_meta(STATE, "")
}

fn is_document(name: &str) -> bool {
    Kind::of(name).is_document()
}

impl Shared {
    /// Fills `docs` on a thread of its own, when it is not complete. A large
    /// account needs some minutes. After a restart it continues.
    pub(super) fn read_docs(self: &Arc<Self>, files: &Arc<Files>) {
        let state = files.store().meta(STATE).ok().flatten();
        if !files.onedrive || state.as_deref() == Some(DONE) {
            return;
        }
        {
            let mut wait = files.docs_wait.lock().unwrap_or_else(|e| e.into_inner());
            if wait.is_some_and(|at| at > Instant::now()) {
                return;
            }
            // The thread sets the real time at its end.
            *wait = Some(Instant::now() + Duration::from_secs(24 * 3600));
        }
        let (shared, files) = (self.clone(), files.clone());
        std::thread::spawn(move || {
            crate::storage::low_priority();
            let done = shared.fill_docs(&files);
            let mut wait = files.docs_wait.lock().unwrap_or_else(|e| e.into_inner());
            *wait = Some(Instant::now() + WAIT);
            drop(wait);
            if done.unwrap_or(false) {
                files.nav_changed.store(true, Ordering::Relaxed);
                shared.changed(&files);
            }
        });
    }

    /// True when the list is complete.
    fn fill_docs(&self, files: &Files) -> Result<bool> {
        loop {
            let (graph, drive) = self.graph(files)?;
            let root = graph.root(&drive)?;
            for _ in 0..PARTS {
                if self.stop.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                let state = files.store().meta(STATE)?.unwrap_or_default();
                if state == DONE {
                    return Ok(true);
                }
                let Some((changes, next, last)) = graph.part(&drive, &state)? else {
                    start_again(&mut files.store())?;
                    continue;
                };
                record(files, &root, &changes)?;
                if last {
                    // The changes during the look: an old part must not
                    // bring a deleted file back.
                    if let Delta::Changes { changes, .. } = graph.changes(&next)? {
                        record(files, &root, &changes)?;
                    }
                }
                // `start_again` can run at the same time.
                let store = files.store();
                if store.meta(STATE)?.unwrap_or_default() == state {
                    store.set_meta(STATE, if last { DONE } else { &next })?;
                }
            }
        }
    }

    /// The documents first, the last opened or changed one on top. A backup
    /// of a project changes thousands of other files at one time.
    pub(super) fn recent(&self, account: &str, root: Option<&Path>) -> Result<Vec<CloudItem>> {
        let files = self.files(account).ok_or_else(not_found)?;
        let files = files.as_ref();
        let mut items = newest(&files.store(), RECENT, |name| {
            Some(match Kind::of(name) {
                Kind::Word => 0,
                Kind::Excel => 1,
                Kind::PowerPoint => 2,
                Kind::OneNote => 3,
                Kind::Pdf => 4,
                _ => 5,
            })
        })?;
        let mut known: HashSet<String> = items.iter().map(|i| key(&i.id)).collect();
        let mut times: HashMap<String, i64> = HashMap::new();
        let add = |found: Vec<CloudItem>, items: &mut Vec<CloudItem>, known: &mut HashSet<_>| {
            items.extend(found.into_iter().filter(|i| known.insert(key(&i.id))));
        };
        if files.onedrive {
            let found = files.store().newest_docs(RECENT, Kind::of)?;
            add(found, &mut items, &mut known);
            // Without a connection, the page still shows the changes.
            if let Ok((opened, found)) = self.opened(files, &known) {
                times.extend(opened.into_iter().map(|(id, o)| (id, o.time)));
                add(found, &mut items, &mut known);
            }
        }
        if let Some(root) = root
            && crate::storage::no_downloads()
        {
            let documents = files.store().documents(is_document)?;
            let mut found = Vec::new();
            for item in documents {
                if let Some(time) = idle::opened_here(&root.join(&item.path)) {
                    let last = times.entry(key(&item.id)).or_default();
                    *last = time.max(*last);
                    found.push(item);
                }
            }
            add(found, &mut items, &mut known);
        }
        // A wrong clock must not keep a file on top.
        let now = jiff::Timestamp::now().as_millisecond();
        for i in &mut items {
            if let Some(time) = times.get(&key(&i.id)).filter(|t| **t <= now) {
                i.time = i.time.max(*time);
            }
        }
        items.retain(|i| !is_hidden(&i.path) && !is_hidden(&i.name));
        items.sort_by_key(|i| (!is_document(&i.name), std::cmp::Reverse(i.time)));
        Ok(items)
    }

    /// The files that the user opened, from Graph, and the ones of them that
    /// are not in `known`.
    fn opened(
        &self,
        files: &Files,
        known: &HashSet<String>,
    ) -> Result<(HashMap<String, Opened>, Vec<CloudItem>)> {
        let (graph, _) = self.graph(files)?;
        let mut urls = vec!["me/drive/recent".to_string()];
        if files.business {
            // `$filter` needs `$orderby` to give the openings, not the changes.
            urls.extend(TYPES.iter().map(|kind| {
                format!(
                    "me/insights/used?$top={RECENT}&$orderby=lastUsed/lastAccessedDateTime%20desc\
                     &$filter=resourceVisualization/type%20eq%20'{kind}'"
                )
            }));
        }
        let mut opened: HashMap<String, Opened> = HashMap::new();
        for (status, body) in graph.batch(&urls)? {
            let entries = body["value"].as_array().filter(|_| status == 200);
            for (id, o) in entries.into_iter().flatten().filter_map(opening) {
                let last = opened.entry(key(&id)).or_insert(Opened {
                    time: 0,
                    place: String::new(),
                });
                if o.time > last.time {
                    *last = o;
                }
            }
        }
        let mut found = Vec::new();
        let mut unknown = Vec::new();
        {
            let store = files.store();
            for id in opened.keys().filter(|id| !known.contains(*id)) {
                match store.known(id)? {
                    Some(item) => found.push(item),
                    None => unknown.push(id.clone()),
                }
            }
        }
        unknown.sort_by_key(|id| std::cmp::Reverse(opened[id].time));
        unknown.truncate(UNKNOWN);
        found.extend(self.elsewhere(&graph, &unknown, &opened)?);
        Ok((opened, found))
    }

    /// Opened files that are in no list on this computer: files of other
    /// people, and new files. They have no path here, only a page online.
    fn elsewhere(
        &self,
        graph: &Graph,
        ids: &[String],
        opened: &HashMap<String, Opened>,
    ) -> Result<Vec<CloudItem>> {
        let urls = ids
            .iter()
            .map(|id| {
                let address = address(id)?;
                Ok(format!("{address}?$select=id,name,size,file"))
            })
            .collect::<Result<Vec<_>>>()?;
        if urls.is_empty() {
            return Ok(Vec::new());
        }
        let answers = graph.batch(&urls)?;
        // A deleted file, or one without access, does not show.
        let found = ids.iter().zip(answers).filter_map(|(id, (status, body))| {
            let name = body["name"].as_str().filter(|_| status == 200)?;
            body["file"].as_object()?;
            let o = &opened[id];
            Some(CloudItem {
                id: id.clone(),
                name: name.into(),
                size: body["size"].as_u64(),
                time: o.time,
                people: (!o.place.is_empty())
                    .then(|| o.place.clone())
                    .into_iter()
                    .collect(),
                ..CloudItem::default()
            })
        });
        Ok(found.collect())
    }
}

/// The same file can have identifiers with a different case, and one for each
/// shared folder.
fn key(id: &str) -> String {
    online_id(id).to_ascii_lowercase()
}

/// An entry of `drive/recent` or `insights/used`.
fn opening(v: &Value) -> Option<(String, Opened)> {
    if let Some(reference) = v["resourceReference"]["id"].as_str() {
        // "drives/<drive>/items/<item>"; a site has a different form.
        let (drive, item) = reference.strip_prefix("drives/")?.split_once("/items/")?;
        let place = &v["resourceVisualization"]["containerDisplayName"];
        return Some((
            format!("{drive}#{item}"),
            Opened {
                time: millis(&v["lastUsed"]["lastAccessedDateTime"])?,
                place: place.as_str().unwrap_or_default().into(),
            },
        ));
    }
    let time = [&v["fileSystemInfo"], &v["remoteItem"]["fileSystemInfo"]]
        .into_iter()
        .find_map(|i| millis(&i["lastAccessedDateTime"]))?;
    let place = String::new();
    Some((item_id(v)?, Opened { time, place }))
}

#[cfg(test)]
mod tests {
    use super::super::delta::Change;
    use super::*;
    use serde_json::json;

    fn change(id: &str, parent: &str, name: Option<&str>, is_dir: bool, mtime: i64) -> Change {
        Change {
            id: format!("d#{id}"),
            parent: format!("d#{parent}"),
            name: name.map(String::from),
            is_dir,
            size: Some(1),
            mtime: Some(mtime),
        }
    }

    #[test]
    fn a_document_in_a_folder_that_finder_never_listed_is_known() {
        let dir = std::env::temp_dir().join(format!("dc-docs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = Store::open(&dir.join("db")).unwrap();
        let mut record = |changes: &[Change]| {
            store.record_docs("D#ROOT", changes, is_document).unwrap();
            let found = store.newest_docs(9, Kind::of).unwrap();
            found.into_iter().map(|i| i.path).collect::<Vec<_>>()
        };
        // A part can give a file before its folder.
        assert!(record(&[change("F", "A", Some("f.xlsx"), false, 5)]).is_empty());
        let paths = record(&[
            change("A", "root", Some("Audit"), true, 1),
            change("C", "A", Some("main.cpp"), false, 9),
            change("W", "root", Some("w.docx"), false, 7),
        ]);
        assert_eq!(paths, ["w.docx", "Audit/f.xlsx"]);
        // Finder must not get these items.
        assert!(store.get("d#F").unwrap().is_none());
        assert_eq!(store.known("D#f").unwrap().unwrap().path, "Audit/f.xlsx");
        let mut record = |changes: &[Change]| {
            store.record_docs("d#root", changes, is_document).unwrap();
            let found = store.newest_docs(9, Kind::of).unwrap();
            found.into_iter().map(|i| i.path).collect::<Vec<_>>()
        };
        // A rename of the folder, a delete, and a name that is no document.
        let paths = record(&[
            change("A", "root", Some("Audit 2"), true, 1),
            change("W", "root", None, false, 0),
        ]);
        assert_eq!(paths, ["Audit 2/f.xlsx"]);
        assert!(record(&[change("F", "A", Some("f.tmp"), false, 5)]).is_empty());
    }

    #[test]
    fn graph_gives_the_time_of_the_opening() {
        let used = json!({
            "lastUsed": { "lastAccessedDateTime": "1970-01-01T00:00:02Z",
                          "lastModifiedDateTime": "0001-01-01T00:00:00Z" },
            "resourceVisualization": { "title": "a", "containerDisplayName": "Team" },
            "resourceReference": { "id": "drives/b!X/items/01A" }
        });
        let (id, o) = opening(&used).unwrap();
        assert_eq!(
            (id.as_str(), o.time, o.place.as_str()),
            ("b!X#01A", 2000, "Team")
        );
        let recent = json!({
            "id": "L", "parentReference": { "driveId": "own" },
            "fileSystemInfo": { "lastAccessedDateTime": "1970-01-01T00:00:03Z" },
            "remoteItem": { "id": "R", "parentReference": { "driveId": "d" } }
        });
        let (id, o) = opening(&recent).unwrap();
        assert_eq!((id.as_str(), o.time), ("d#R", 3000));
        let site = json!({ "resourceReference": { "id": "sites/x" } });
        assert!(opening(&site).is_none());
    }
}
