//! The sections of the OneDrive website as folders in Finder: Recent (with a
//! folder for each type), Photos, Shared with me, Shared by me, People, and
//! Recycle bin, in one folder at the top of the location.
//!
//! macOS allows only one place for each item, so the sections hold symbolic
//! links to the real items. A link has no content: it needs no download, and
//! an app that opens it changes the real file. The sections are read-only
//! (`Request::refused`): a delete of a link must never delete a file.
//!
//! "Photos" is different: macOS makes no picture of a link, so it has the
//! photos themselves, only to look at them. A photo that the user opens there
//! has a local copy of its own, which "Free Up Space" and `idle` free.
//!
//! The deleted items are not online any more, so there they are items without
//! a content, only to restore them.
//!
//! An identifier is "nav/<section>", "nav/<section>/<part>", or one of them
//! with "|" and the identifier of the real item.
//!
//! Nothing here runs before the user opens a section for the first time.
//! After that, `update_nav` keeps the local sections correct after a change,
//! and asks OneDrive for the others only when Finder shows them again.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::atomic::Ordering;

use anyhow::{Result, anyhow};

use super::browse::DELETED;
use super::recent::RECENT;
use super::shared::unique_names;
use super::store::{Item, Listing, ROOT, Store};
use super::{Code, Coded, Files, Shared, not_found};
use crate::browse::{CloudItem, Kind, Section, View};
use crate::i18n::t;
use crate::settings::nfc;

/// The identifier of the folder with the sections.
pub const NAV: &str = "nav";
const PREFIX: &str = "nav/";
/// A new number after a change of the icons or of the rights in the extension
/// (Item.swift): macOS then gets the sections again.
const LOOK: &str = "5";
/// "_" is before all letters, so the folder is at the top in Finder.
const NAME: &str = "_DriveCraft";
const MINUTE: i64 = 60 * 1000;
/// The shortest time between two looks into the index after changes.
const LOCAL_TIME: i64 = 5 * MINUTE;
/// The sections that need requests: the shortest time between two looks, when
/// Finder shows the section, and when nobody asks for it.
const SEEN_TIME: i64 = 10 * MINUTE;
const ONLINE_TIME: i64 = 24 * 60 * MINUTE;

const RECENTS: &str = "recent";
const PHOTOS: &str = "photos";
const PHOTO: &str = "nav/photos/file|";
const BY_ME: &str = "by";
const PEOPLE: &str = "people";
const BIN: &str = "bin";
const SECTIONS: [&str; 5] = [RECENTS, PHOTOS, BY_ME, PEOPLE, BIN];

pub fn is_nav(id: &str) -> bool {
    id == NAV || id.starts_with(PREFIX)
}

/// The identifier of the item behind a link or a deleted item.
pub fn real_id(id: &str) -> &str {
    match id.split_once('|') {
        Some((nav, real)) if is_nav(nav) => real,
        _ => id,
    }
}

/// A deleted item in the section "Recycle bin".
pub fn is_deleted(id: &str) -> bool {
    section(id) == Some(BIN) && id.contains('|')
}

/// A photo in the section "Photos": a file that the user can only read. The
/// identifier is different from the one of a link to the same file.
pub fn is_photo(id: &str) -> bool {
    id.starts_with(PHOTO)
}

/// The path that a link gives. `version` has it: a link has no content.
pub fn target(item: &Item) -> Option<&str> {
    (is_nav(&item.id) && !item.is_dir && !is_deleted(&item.id) && !is_photo(&item.id))
        .then_some(item.version.as_str())
}

/// The page of DriveCraft with the same content as a folder in Finder.
pub fn page(id: &str) -> Option<Section> {
    if id == super::SHARED || id == "nav/with" {
        return Some(Section::SharedWithMe);
    }
    if !is_nav(id) || id.contains('|') {
        return None;
    }
    Some(match section(id) {
        Some(PHOTOS) => Section::Photos,
        Some(BY_ME) => Section::SharedByMe,
        Some(PEOPLE) => Section::People,
        Some(BIN) => Section::Bin,
        _ => Section::Home,
    })
}

fn section(id: &str) -> Option<&'static str> {
    let name = id.strip_prefix(PREFIX)?.split(['/', '|']).next()?;
    SECTIONS.into_iter().find(|s| *s == name)
}

/// The time of the last look at a section, in the index of the account.
fn time_key(section: &str) -> String {
    format!("nav_{section}")
}

fn item(id: String, parent: &str, name: String, is_dir: bool) -> Item {
    Item {
        id,
        parent: parent.into(),
        name,
        is_dir,
        size: -1,
        mtime: 0,
        version: String::new(),
        rev: 0,
        deleted: false,
    }
}

/// The folder with the sections. `names` are the other names in the top
/// folder of the account.
pub(super) fn folder<'a>(names: impl Iterator<Item = &'a str>, born: i64) -> Item {
    let names: HashSet<String> = names.map(|n| nfc(n).to_lowercase()).collect();
    let mut name = NAME.to_string();
    while names.contains(&name.to_lowercase()) {
        name.insert(0, '_');
    }
    Item {
        mtime: born,
        ..item(NAV.into(), ROOT, name, true)
    }
}

/// A name that Finder shows and that is no path.
fn plain(name: &str) -> String {
    let name = name.replace(['/', ':'], "_");
    match name.trim().trim_start_matches('.') {
        "" => "_".into(),
        name => name.into(),
    }
}

/// FNV-1a: the identifier of a person must stay the same for ever.
fn key(name: &str) -> String {
    let hash = nfc(name).bytes().fold(0xcbf2_9ce4_8422_2325, |h: u64, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    format!("{hash:016x}")
}

/// Links to the items. `depth` is the number of folders from the top folder
/// of the account to `folder`.
fn links<'a>(folder: &str, depth: usize, items: impl Iterator<Item = &'a CloudItem>) -> Vec<Item> {
    let mut links: Vec<Item> = items
        .map(|i| Item {
            mtime: i.time,
            version: format!("{}{}", "../".repeat(depth), i.path),
            ..item(
                format!("{folder}|{}", i.id),
                folder,
                i.name.replace('/', "_"),
                false,
            )
        })
        .collect();
    finish(&mut links);
    links
}

fn photo(real: &Item, folder: &str) -> Item {
    Item {
        id: format!("{PHOTO}{}", real.id),
        parent: folder.into(),
        name: real.name.replace('/', "_"),
        ..real.clone()
    }
}

/// Each name once, always in the same order.
fn finish(items: &mut Vec<Item>) {
    items.sort_by_cached_key(|i| (!i.is_dir, i.id.to_ascii_lowercase()));
    items.dedup_by(|a, b| a.id.eq_ignore_ascii_case(&b.id));
    unique_names(items);
}

type Lists = Vec<(String, Vec<Item>)>;

fn top(born: i64, shared: &str) -> Vec<Item> {
    let folder = |section: &str, name: &str| Item {
        mtime: born,
        ..item(format!("{PREFIX}{section}"), NAV, name.into(), true)
    };
    let mut items = vec![
        folder(RECENTS, t("Recent")),
        folder(PHOTOS, t("Photos")),
        folder(BY_ME, t("Shared by me")),
        folder(PEOPLE, t("People")),
        folder(BIN, t("Recycle bin")),
        Item {
            mtime: born,
            version: format!("../{shared}"),
            ..item(
                format!("{PREFIX}with"),
                NAV,
                t("Shared with me").into(),
                false,
            )
        },
    ];
    unique_names(&mut items);
    items
}

fn recent(items: &[CloudItem], born: i64) -> Lists {
    let root = format!("{PREFIX}{RECENTS}");
    let kinds = [
        ("word", "Word", Some(Kind::Word)),
        ("excel", "Excel", Some(Kind::Excel)),
        ("powerpoint", "PowerPoint", Some(Kind::PowerPoint)),
        ("other", t("Other files"), None),
    ];
    let mut lists = Vec::new();
    // Only the folders: 50 files of all types around them were hard to read.
    let mut inside = Vec::new();
    for (id, name, kind) in kinds {
        let folder = format!("{root}/{id}");
        // A link needs a path: a file of a different drive has none.
        let here = items.iter().filter(|i| !i.path.is_empty());
        let of_kind = here.filter(|i| {
            let own = Kind::of(&i.name);
            match kind {
                Some(kind) => own == kind,
                None => !kinds.iter().any(|(_, _, k)| *k == Some(own)),
            }
        });
        lists.push((folder.clone(), links(&folder, 3, of_kind.take(RECENT))));
        inside.push(Item {
            mtime: born,
            ..item(folder, &root, name.into(), true)
        });
    }
    finish(&mut inside);
    lists.push((root, inside));
    lists
}

fn people(items: &[CloudItem], born: i64) -> Lists {
    let mut people: BTreeMap<&str, Vec<&CloudItem>> = BTreeMap::new();
    for i in items {
        for person in &i.people {
            people.entry(person).or_default().push(i);
        }
    }
    let root = format!("{PREFIX}{PEOPLE}");
    let mut lists = Vec::new();
    let mut inside = Vec::new();
    for (person, items) in people {
        let folder = format!("{root}/{}", key(person));
        lists.push((folder.clone(), links(&folder, 3, items.into_iter())));
        inside.push(Item {
            mtime: born,
            ..item(folder, &root, plain(person), true)
        });
    }
    finish(&mut inside);
    lists.push((root, inside));
    lists
}

fn bin(items: &[CloudItem]) -> Lists {
    let root = format!("{PREFIX}{BIN}");
    let mut inside: Vec<Item> = items
        .iter()
        .take(DELETED)
        .map(|i| Item {
            size: i.size.map_or(-1, |s| s as i64),
            mtime: i.time,
            version: format!("{}", i.time),
            ..item(format!("{root}|{}", i.id), &root, i.name.clone(), i.is_dir)
        })
        .collect();
    finish(&mut inside);
    // Nobody can look into a deleted folder.
    let folders = inside.iter().filter(|i| i.is_dir);
    let mut lists: Lists = folders.map(|i| (i.id.clone(), Vec::new())).collect();
    lists.push((root, inside));
    lists
}

/// The time when DriveCraft made these folders. Without a time, Finder shows
/// the year 1969.
pub(super) fn born(store: &Store) -> Result<i64> {
    if let Some(time) = store.meta("born")?.and_then(|t| t.parse().ok()) {
        return Ok(time);
    }
    let now = jiff::Timestamp::now().as_millisecond();
    store.set_meta("born", &now.to_string())?;
    Ok(now)
}

/// The next look makes "Recent" again.
pub(super) fn make_recent_again(files: &Files) -> Result<()> {
    files.store().set_meta(&time_key(RECENTS), "0")?;
    files.nav_changed.store(true, Ordering::Relaxed);
    Ok(())
}

/// True when it is time for a new look at a section.
fn is_due(section: &str, age: i64, changed: bool, seen: bool) -> bool {
    match section {
        RECENTS | PHOTOS => changed && age >= LOCAL_TIME,
        _ => age >= ONLINE_TIME || (seen && age >= SEEN_TIME),
    }
}

impl Shared {
    /// Makes the content of one folder of the sections. An error records
    /// nothing.
    pub(super) fn refresh_nav(&self, files: &Files, folder: &str) -> Result<bool> {
        let (born, started) = {
            let mut store = files.store();
            (born(&store)?, store.begin_listing()?)
        };
        let read = |view: &View| self.browse(&files.id, view, None);
        let section = section(folder);
        let lists = match section {
            None if folder == NAV => {
                let shared = files.store().get(super::SHARED)?;
                let name = shared.map_or_else(|| t("Shared with me").into(), |i| i.name);
                vec![(NAV.to_string(), top(born, &name))]
            }
            Some(RECENTS) => {
                let mut items = read(&View::Recent)?;
                let all = self.all.read().unwrap_or_else(|e| e.into_inner());
                if let Some(account) = all.iter().find(|a| a.id == files.id) {
                    items.retain(|i| !account.is_hidden_recent(i));
                }
                drop(all);
                recent(&items, born)
            }
            Some(PHOTOS) => {
                let id = format!("{PREFIX}{PHOTOS}");
                let found = read(&View::Photos)?;
                let store = files.store();
                let mut photos = Vec::new();
                for i in found {
                    if let Some(real) = store.get(&i.id)? {
                        photos.push(photo(&real, &id));
                    }
                }
                drop(store);
                finish(&mut photos);
                vec![(id, photos)]
            }
            Some(BY_ME) => {
                let id = format!("{PREFIX}{BY_ME}");
                let links = links(&id, 2, read(&View::SharedByMe)?.iter());
                vec![(id, links)]
            }
            Some(PEOPLE) => {
                let mut items = read(&View::SharedWithMe)?;
                items.extend(read(&View::SharedByMe)?);
                people(&items, born)
            }
            Some(BIN) => bin(&read(&View::Bin)?),
            _ => return Err(not_found()),
        };
        let listings: Vec<Listing> = lists
            .into_iter()
            .map(|(folder, items)| Listing {
                folder,
                started,
                items,
            })
            .collect();
        let mut store = files.store();
        let changed = store.apply(&listings)?;
        if let Some(section) = section {
            let now = jiff::Timestamp::now().as_millisecond();
            store.set_meta(&time_key(section), &now.to_string())?;
        }
        // A folder that the new lists do not have, such as a person.
        match store.is_listed(folder)? {
            true => Ok(changed),
            false => Err(not_found()),
        }
    }

    /// Finder shows a folder of the sections again.
    pub(super) fn see_nav(&self, files: &Files, folder: &str) {
        if let Some(section) = section(folder) {
            let seen = files.nav_seen.lock();
            seen.unwrap_or_else(|e| e.into_inner()).insert(section);
            let age = age(&files.store(), section);
            if is_due(
                section,
                age,
                files.nav_changed.load(Ordering::Relaxed),
                true,
            ) {
                self.look_now.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Makes the folder with the sections, and looks at the sections that
    /// Finder knows when it is time. Returns true when something changed.
    pub(super) fn update_nav(&self, files: &Files) -> Result<bool> {
        if !files.onedrive {
            return Ok(false);
        }
        let mut changed = {
            let mut store = files.store();
            let others = store.children(ROOT, "", usize::MAX >> 1)?;
            let others = others.iter().filter(|i| i.id != NAV);
            let born = born(&store)?;
            let mut changed = store.put(&folder(others.map(|i| i.name.as_str()), born))?;
            if store.meta("nav_look")?.as_deref() != Some(LOOK) {
                store.show_sections_again()?;
                store.set_meta("nav_look", LOOK)?;
                store.set_meta(&time_key(PHOTOS), "0")?;
                store.set_meta(&time_key(RECENTS), "0")?;
                changed = true;
            }
            changed
        };
        let seen = std::mem::take(&mut *files.nav_seen.lock().unwrap_or_else(|e| e.into_inner()));
        let files_changed = files.nav_changed.load(Ordering::Relaxed);
        let mut waits = false;
        for section in SECTIONS {
            let id = format!("{PREFIX}{section}");
            let age = {
                let store = files.store();
                if !store.is_listed(&id)? {
                    continue;
                }
                age(&store, section)
            };
            if is_due(section, age, files_changed, seen.contains(section)) {
                // Without a connection, the old list stays.
                changed |= self.refresh_nav(files, &id).unwrap_or(false);
            } else {
                waits |= matches!(section, RECENTS | PHOTOS);
            }
        }
        if !waits {
            files.nav_changed.store(false, Ordering::Relaxed);
        }
        Ok(changed)
    }

    /// The photos that have a local copy in the section.
    pub(super) fn local_photos(store: &Store, root: &Path) -> Result<Vec<String>> {
        let mut here = Vec::new();
        for i in store.children("nav/photos", "", i64::MAX as usize)? {
            let path = store.path(&i.id)?;
            if path.is_some_and(|p| crate::storage::is_here(&root.join(p))) {
                here.push(i.id);
            }
        }
        Ok(here)
    }

    /// "Restore" in the section "Recycle bin".
    pub(super) fn restore_nav(&self, files: &Files, id: &str) -> Result<()> {
        if !is_deleted(id) {
            return Err(anyhow!(Coded(Code::Denied, "the item is not deleted")));
        }
        self.restore(&files.id, real_id(id))?;
        files.store().remove(id)?;
        Ok(())
    }
}

/// Milliseconds since the last look.
fn age(store: &Store, section: &str) -> i64 {
    let time = store.meta(&time_key(section)).ok().flatten();
    let time = time.and_then(|t| t.parse::<i64>().ok()).unwrap_or(0);
    let age = jiff::Timestamp::now().as_millisecond() - time;
    // A time after now is from a wrong clock.
    if age < 0 { i64::MAX } else { age }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cloud(path: &str, people: &[&str]) -> CloudItem {
        CloudItem {
            id: format!("d#{path}"),
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
            time: 5,
            people: people.iter().map(|p| p.to_string()).collect(),
            ..CloudItem::default()
        }
    }

    fn list<'a>(lists: &'a Lists, folder: &str) -> &'a [Item] {
        &lists.iter().find(|(id, _)| id == folder).unwrap().1
    }

    #[test]
    fn a_link_knows_its_item_and_its_place() {
        let items = [cloud("Docs/a.docx", &[])];
        let links = links("nav/by", 2, items.iter());
        let link = &links[0];
        assert_eq!(real_id(&link.id), "d#Docs/a.docx");
        assert_eq!(target(link), Some("../../Docs/a.docx"));
        assert!(is_nav(&link.id) && !is_deleted(&link.id));
        assert_eq!(real_id("shared/A/d#A"), "shared/A/d#A");
        assert!(!is_nav("navy#1"));
        let real = Item {
            version: "hash".into(),
            size: 7,
            ..item("d#A".into(), "d#Docs", "a.png".into(), false)
        };
        let photo = photo(&real, "nav/photos");
        assert!(is_photo(&photo.id) && !is_photo(&link.id));
        assert_eq!((real_id(&photo.id), target(&photo)), ("d#A", None));
        assert_eq!((photo.size, photo.version.as_str()), (7, "hash"));
    }

    #[test]
    fn recent_has_a_folder_for_each_type() {
        let items = [
            cloud("a.docx", &[]),
            cloud("Docs/a.docx", &[]),
            cloud("b.xlsx", &[]),
            cloud("c.pdf", &[]),
            cloud("Word", &[]),
        ];
        let lists = recent(&items, 1);
        let names = |folder: &str| -> Vec<String> {
            list(&lists, folder)
                .iter()
                .map(|i| i.name.clone())
                .collect()
        };
        assert_eq!(names("nav/recent/word"), ["a.docx", "a (2).docx"]);
        assert_eq!(names("nav/recent/excel"), ["b.xlsx"]);
        assert_eq!(names("nav/recent/other").len(), 2);
        let top = names("nav/recent");
        assert_eq!(top.len(), 4);
        assert!(top.contains(&"Word".into()));
        let word = &list(&lists, "nav/recent/word")[0];
        assert!(target(word).unwrap().starts_with("../../../"));
    }

    #[test]
    fn each_person_has_a_folder() {
        let items = [cloud("a", &["Ana/Ruiz"]), cloud("b", &["Ana/Ruiz", ".x"])];
        let lists = people(&items, 1);
        let top = list(&lists, "nav/people");
        let names: HashSet<_> = top.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, HashSet::from(["Ana_Ruiz", "x"]));
        let ana = top.iter().find(|i| i.name == "Ana_Ruiz").unwrap();
        assert_eq!(list(&lists, &ana.id).len(), 2);
    }

    #[test]
    fn a_deleted_item_is_no_link() {
        let mut folder = cloud("Old", &[]);
        folder.is_dir = true;
        let lists = bin(&[cloud("a.txt", &[]), folder]);
        for i in list(&lists, "nav/bin") {
            assert!(is_deleted(&i.id) && target(i).is_none());
        }
        assert!(list(&lists, "nav/bin|d#Old").is_empty());
        assert!(!is_deleted("nav/bin"));
    }

    #[test]
    fn the_sections_do_not_look_without_a_reason() {
        assert!(!is_due(RECENTS, i64::MAX, false, true));
        assert!(!is_due(RECENTS, MINUTE, true, true));
        assert!(is_due(RECENTS, LOCAL_TIME, true, false));
        assert!(!is_due(BIN, SEEN_TIME, true, false));
        assert!(is_due(BIN, SEEN_TIME, false, true));
        assert!(is_due(BIN, ONLINE_TIME, false, false));
    }
}
