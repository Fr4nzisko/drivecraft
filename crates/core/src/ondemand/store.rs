//! The items that Finder knows, in one SQLite file for each account.
//!
//! macOS addresses an item by its identifier, also after a restart, so the
//! file maps each identifier to its parent and name. Each change of an item
//! gets the next revision. Finder asks for the changes since a revision
//! (its "sync anchor"); a deleted item stays as a tombstone for that.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;

use super::browse::{cloud_item, is_hidden};
use super::delta::Change;
use crate::browse::{CloudItem, Kind};
use crate::finder::{Access, Mode, Place};
use crate::settings::nfc;
use crate::snapshot::is_junk;

/// The identifier of the top folder.
pub const ROOT: &str = "root";

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS items (
        id      TEXT PRIMARY KEY COLLATE NOCASE,
        parent  TEXT NOT NULL COLLATE NOCASE,
        name    TEXT NOT NULL,
        is_dir  INTEGER NOT NULL,
        size    INTEGER NOT NULL,
        mtime   INTEGER NOT NULL,
        version TEXT NOT NULL,
        rev     INTEGER NOT NULL,
        deleted INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS items_parent ON items (parent, deleted);
    CREATE INDEX IF NOT EXISTS items_rev ON items (rev);
    -- The folders whose content the file knows, with the revision at the
    -- start of their last listing.
    CREATE TABLE IF NOT EXISTS listed (
        id  TEXT PRIMARY KEY COLLATE NOCASE,
        rev INTEGER NOT NULL
    );
    -- The items with a mode of their own (`Mode`). A row stays when its item
    -- is deleted: the item can come back.
    CREATE TABLE IF NOT EXISTS modes (
        id   TEXT PRIMARY KEY COLLATE NOCASE,
        mode TEXT NOT NULL
    );
    -- The time of each delete, in milliseconds (the recycle bin page).
    CREATE TABLE IF NOT EXISTS gone (
        id   TEXT PRIMARY KEY COLLATE NOCASE,
        time INTEGER NOT NULL
    );
    -- The documents of the drive and all folders, also the ones that Finder
    -- did not list (`recent`). Finder never gets them.
    CREATE TABLE IF NOT EXISTS docs (
        id     TEXT PRIMARY KEY COLLATE NOCASE,
        parent TEXT NOT NULL COLLATE NOCASE,
        name   TEXT NOT NULL,
        is_dir INTEGER NOT NULL,
        size   INTEGER NOT NULL,
        mtime  INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS docs_files ON docs (is_dir, mtime);
    -- The permission of the user in the shared folders that Finder listed
    -- (`finder::Access`), and the time of the reading in milliseconds. An item
    -- without a row has the permission of the folder above it.
    CREATE TABLE IF NOT EXISTS access (
        id     TEXT PRIMARY KEY COLLATE NOCASE,
        access TEXT NOT NULL,
        time   INTEGER NOT NULL
    );
    CREATE TRIGGER IF NOT EXISTS items_gone AFTER UPDATE OF deleted ON items
    WHEN NEW.deleted = 1 AND OLD.deleted = 0 BEGIN
        INSERT OR REPLACE INTO gone (id, time)
        VALUES (NEW.id, CAST(strftime('%s', 'now') AS INTEGER) * 1000);
    END;
";

/// A file or folder, as Finder gets it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Item {
    pub id: String,
    pub parent: String,
    pub name: String,
    pub is_dir: bool,
    pub size: i64,
    /// Milliseconds since 1970 (UTC).
    pub mtime: i64,
    /// The version of the content: the hash, or the size and the time.
    pub version: String,
    #[serde(skip)]
    pub rev: i64,
    #[serde(skip)]
    pub deleted: bool,
}

/// A complete listing of one folder. Its items have the folder as `parent`.
pub struct Listing {
    pub folder: String,
    /// The answer of `begin_listing`, from before the request.
    pub started: i64,
    pub items: Vec<Item>,
}

pub struct Store {
    db: Connection,
    /// The items that a change on this Mac wrote, with the revision of the
    /// change. A listing that started before it does not know it.
    written: HashMap<String, i64>,
}

fn item(row: &Row) -> rusqlite::Result<Item> {
    Ok(Item {
        id: row.get("id")?,
        parent: row.get("parent")?,
        name: row.get("name")?,
        is_dir: row.get("is_dir")?,
        size: row.get("size")?,
        mtime: row.get("mtime")?,
        version: row.get("version")?,
        rev: row.get("rev")?,
        deleted: row.get("deleted")?,
    })
}

impl Store {
    pub fn open(file: &Path) -> Result<Store> {
        let db = Connection::open(file).with_context(|| file.display().to_string())?;
        Self::with(db)
    }

    fn with(db: Connection) -> Result<Store> {
        db.execute_batch(SCHEMA)?;
        let mut store = Store {
            db,
            written: HashMap::new(),
        };
        if store.meta("epoch")?.is_none() {
            let mut bytes = [0u8; 8];
            getrandom::fill(&mut bytes).expect("the OS random source does not work");
            store.set_meta("epoch", &u64::from_ne_bytes(bytes).to_string())?;
            store.set_meta("rev", "1")?;
            store.set_meta("writable", "2")?;
        }
        // Before, all items were read-only, and the parent of some items had
        // the wrong case. macOS must read all items again.
        if store.meta("writable")?.as_deref() != Some("2") {
            let tx = store.db.transaction()?;
            let rev = next_rev(&tx)?;
            tx.execute(
                "UPDATE items SET rev = ?1 + rowid,
                 parent = COALESCE((SELECT p.id FROM items p WHERE p.id = items.parent), parent)
                 WHERE deleted = 0",
                [rev],
            )?;
            tx.execute(
                "UPDATE meta SET value = (SELECT MAX(rev) FROM items) WHERE key = 'rev'
                 AND EXISTS (SELECT 1 FROM items WHERE rev > ?1)",
                [rev],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('writable', '2')",
                [],
            )?;
            tx.commit()?;
        }
        Ok(store)
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            [key, value],
        )?;
        Ok(())
    }

    /// The current sync anchor: the identity of this file, and the revision.
    /// A new file has a different identity, so an old anchor is not valid.
    pub fn anchor(&self) -> Result<String> {
        let epoch = self.meta("epoch")?.context("no epoch")?;
        let rev = self.meta("rev")?.context("no revision")?;
        Ok(format!("{epoch}:{rev}"))
    }

    /// The item, if it exists and is not deleted.
    pub fn get(&self, id: &str) -> Result<Option<Item>> {
        Ok(self
            .db
            .query_row(
                "SELECT * FROM items WHERE id = ?1 AND deleted = 0",
                [id],
                item,
            )
            .optional()?)
    }

    /// The path from the top folder, with "/" separators. "" is the top
    /// folder. None when the item or a folder above it does not exist.
    pub fn path(&self, id: &str) -> Result<Option<String>> {
        let mut names = Vec::new();
        let mut id = id.to_string();
        while id != ROOT {
            // A damaged file could have a loop.
            if names.len() > 1000 {
                return Ok(None);
            }
            let Some(item) = self.get(&id)? else {
                return Ok(None);
            };
            names.push(item.name);
            id = item.parent;
        }
        names.reverse();
        Ok(Some(names.join("/")))
    }

    /// The item with this path. "" is the top folder.
    pub fn find(&self, path: &str) -> Result<Option<String>> {
        let mut id = ROOT.to_string();
        for name in path.split('/').filter(|n| !n.is_empty()) {
            let name = nfc(name);
            let inside = self.children(&id, "", i64::MAX as usize)?;
            match inside.into_iter().find(|i| nfc(&i.name) == name) {
                Some(item) => id = item.id,
                None => return Ok(None),
            }
        }
        Ok(Some(id))
    }

    /// The items with the mode `Keep` of their own, and all folders above
    /// them.
    pub fn keeps(&self) -> Result<HashSet<String>> {
        let mut query = self.db.prepare("SELECT id FROM modes WHERE mode = ?1")?;
        let ids = query.query_map([Mode::Keep.as_str()], |r| r.get(0))?;
        let mut keeps = HashSet::new();
        for id in ids.collect::<rusqlite::Result<Vec<String>>>()? {
            let mut id = id;
            while keeps.insert(id.clone()) {
                match self.get(&id)? {
                    Some(item) => id = item.parent,
                    None => break,
                }
            }
        }
        Ok(keeps)
    }

    /// The mode that the item has itself, not from a folder above it.
    pub fn own_mode(&self, id: &str) -> Result<Option<Mode>> {
        let mode: Option<String> = self
            .db
            .query_row("SELECT mode FROM modes WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        Ok(mode.and_then(|m| Mode::parse(&m)))
    }

    /// The mode of the item, or of the nearest folder above it with one.
    pub fn mode(&self, id: &str) -> Result<Mode> {
        let mut id = id.to_string();
        // A damaged file could have a loop.
        for _ in 0..1000 {
            if let Some(mode) = self.own_mode(&id)? {
                return Ok(mode);
            }
            match self.get(&id)? {
                Some(item) => id = item.parent,
                None => break,
            }
        }
        Ok(Mode::Demand)
    }

    /// Sets the mode of an item and of everything in it. Each of these items
    /// gets a new revision, so that Finder reads it again.
    pub fn set_mode(&mut self, id: &str, mode: Mode) -> Result<()> {
        let item = self.get(id)?.context("the item does not exist")?;
        let inherited = self.mode(&item.parent)? == mode;
        let tx = self.db.transaction()?;
        let mut open = vec![item.id.clone()];
        while let Some(id) = open.pop() {
            open.extend(child_ids(&tx, &id)?);
            tx.execute("DELETE FROM modes WHERE id = ?1", [&id])?;
            let rev = next_rev(&tx)?;
            tx.execute("UPDATE items SET rev = ?2 WHERE id = ?1", params![id, rev])?;
        }
        if !inherited {
            tx.execute(
                "INSERT INTO modes (id, mode) VALUES (?1, ?2)",
                [item.id.as_str(), mode.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The top-level folders, and the items with a mode of their own. Not the
    /// folder with the shared items: it has no mode.
    pub fn places(&self) -> Result<Vec<Place>> {
        let mut query = self.db.prepare(
            "SELECT id FROM items WHERE deleted = 0
             AND id <> ?2 AND id <> ?3 AND ((parent = ?1 AND is_dir = 1) OR id IN (SELECT id FROM modes))",
        )?;
        let ids = query.query_map([ROOT, super::shared::SHARED, super::NAV], |r| r.get(0))?;
        let mut places = Vec::new();
        for id in ids.collect::<rusqlite::Result<Vec<String>>>()? {
            if let Some(path) = self.path(&id)? {
                let mode = self.mode(&id)?;
                places.push(Place { id, path, mode });
            }
        }
        places.sort_by_cached_key(|p| p.path.to_lowercase());
        Ok(places)
    }

    pub fn is_listed(&self, folder: &str) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT 1 FROM listed WHERE id = ?1", [folder], |_| Ok(()))
            .optional()?
            .is_some())
    }

    pub fn listed(&self) -> Result<Vec<String>> {
        let mut query = self.db.prepare("SELECT id FROM listed ORDER BY rev")?;
        let ids = query.query_map([], |r| r.get(0))?;
        Ok(ids.collect::<rusqlite::Result<_>>()?)
    }

    /// The items of a folder with an identifier after `after`.
    pub fn children(&self, folder: &str, after: &str, limit: usize) -> Result<Vec<Item>> {
        let mut query = self.db.prepare(
            "SELECT * FROM items WHERE parent = ?1 AND deleted = 0 AND id > ?2
             ORDER BY id LIMIT ?3",
        )?;
        let items = query.query_map(params![folder, after, limit as i64], item)?;
        Ok(items.collect::<rusqlite::Result<_>>()?)
    }

    /// The items whose identifier starts with `prefix`, in folders whose
    /// identifier does not.
    pub fn tops(&self, prefix: &str) -> Result<Vec<Item>> {
        let mut query = self.db.prepare(
            "SELECT * FROM items WHERE deleted = 0
             AND substr(id, 1, length(?1)) = ?1 AND substr(parent, 1, length(?1)) <> ?1",
        )?;
        let items = query.query_map([prefix], item)?;
        Ok(items.collect::<rusqlite::Result<_>>()?)
    }

    /// The newest files of each group, at most `most` of each, the newest
    /// first. `group` gives the group of a name, or None to skip it. A file
    /// with a time after `now` (a wrong clock) would stay on top, so it does
    /// not count.
    pub fn newest(
        &self,
        most: usize,
        now: i64,
        group: impl Fn(&str) -> Option<u8>,
    ) -> Result<Vec<Item>> {
        let mut query = self.db.prepare(
            "SELECT rowid, name, mtime FROM items WHERE deleted = 0 AND is_dir = 0
             AND mtime <= ?1 AND id NOT LIKE 'nav/%'",
        )?;
        let mut rows = query.query([now])?;
        // Only the numbers stay in memory: an account can have 250,000 files.
        let mut groups: HashMap<u8, BinaryHeap<Reverse<(i64, i64)>>> = HashMap::new();
        while let Some(row) = rows.next()? {
            let Some(group) = group(row.get_ref(1)?.as_str()?) else {
                continue;
            };
            let heap = groups.entry(group).or_default();
            heap.push(Reverse((row.get(2)?, row.get(0)?)));
            if heap.len() > most {
                heap.pop();
            }
        }
        let mut newest: Vec<_> = groups.into_values().flatten().map(|r| r.0).collect();
        newest.sort_unstable_by(|a, b| b.cmp(a));
        let mut query = self.db.prepare("SELECT * FROM items WHERE rowid = ?1")?;
        let items = newest
            .iter()
            .map(|(_, rowid)| query.query_row([rowid], item));
        Ok(items.collect::<rusqlite::Result<_>>()?)
    }

    /// Records changes of the drive in `docs`. `root` is the identifier of the
    /// top folder online, and `wanted` tells if a name is a document.
    pub fn record_docs(
        &mut self,
        root: &str,
        changes: &[Change],
        wanted: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        {
            let mut add = tx.prepare(
                "INSERT OR REPLACE INTO docs (id, parent, name, is_dir, size, mtime)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut remove = tx.prepare("DELETE FROM docs WHERE id = ?1")?;
            for c in changes {
                let parent = match c.parent.eq_ignore_ascii_case(root) {
                    true => ROOT,
                    false => c.parent.as_str(),
                };
                match &c.name {
                    Some(name) if c.is_dir || wanted(name) => add.execute(params![
                        c.id,
                        parent,
                        name,
                        c.is_dir,
                        c.size.unwrap_or(-1),
                        c.mtime.unwrap_or(0)
                    ])?,
                    _ => remove.execute([&c.id])?,
                };
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_docs(&self) -> Result<()> {
        self.db.execute("DELETE FROM docs", [])?;
        Ok(())
    }

    /// The path of an item in `docs`. None when a folder is not there.
    fn doc_path(&self, parent: &str, name: &str) -> Result<Option<String>> {
        let mut query = self
            .db
            .prepare_cached("SELECT parent, name FROM docs WHERE id = ?1")?;
        let mut names = vec![name.to_string()];
        let mut id = parent.to_string();
        while id != ROOT {
            // A damaged file could have a loop.
            if names.len() > 1000 {
                return Ok(None);
            }
            let up = query.query_row([&id], |r| Ok((r.get(0)?, r.get(1)?)));
            let Some((parent, name)) = up.optional()? else {
                return Ok(None);
            };
            names.push(name);
            id = parent;
        }
        names.reverse();
        Ok(Some(names.join("/")))
    }

    /// The newest documents of each type, at most `most` of each.
    pub fn newest_docs(&self, most: usize, kind: impl Fn(&str) -> Kind) -> Result<Vec<CloudItem>> {
        let now = jiff::Timestamp::now().as_millisecond();
        let mut query = self.db.prepare(
            "SELECT id, parent, name, size, mtime FROM docs
             WHERE is_dir = 0 AND mtime <= ?1 ORDER BY mtime DESC",
        )?;
        let mut rows = query.query([now])?;
        let mut counts: HashMap<Kind, usize> = HashMap::new();
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            let name: String = row.get(2)?;
            let count = counts.entry(kind(&name)).or_default();
            if *count == most || is_junk(&name) {
                continue;
            }
            if let Some(item) = self.doc(row)?.filter(|i| !is_hidden(&i.path)) {
                *count += 1;
                found.push(item);
            }
        }
        Ok(found)
    }

    fn doc(&self, row: &Row) -> Result<Option<CloudItem>> {
        let (parent, name): (String, String) = (row.get("parent")?, row.get("name")?);
        let path = self.doc_path(&parent, &name)?;
        let size: i64 = row.get("size")?;
        let (id, time) = (row.get("id")?, row.get("mtime")?);
        Ok(path.map(|path| CloudItem {
            id,
            name,
            path,
            size: u64::try_from(size).ok(),
            time,
            ..CloudItem::default()
        }))
    }

    /// A file with this identifier online, in Finder's index or in `docs`.
    pub fn known(&self, id: &str) -> Result<Option<CloudItem>> {
        if let Some(item) = self.get(id)?.filter(|i| !i.is_dir)
            && let Some(path) = self.path(&item.id)?
        {
            return Ok(Some(cloud_item(&item, path)));
        }
        let mut query = self
            .db
            .prepare("SELECT * FROM docs WHERE id = ?1 AND is_dir = 0")?;
        let mut rows = query.query([id])?;
        match rows.next()? {
            Some(row) => self.doc(row),
            None => Ok(None),
        }
    }

    /// The documents in the folders that Finder listed: only these can have a
    /// copy on this Mac.
    pub fn documents(&self, wanted: impl Fn(&str) -> bool) -> Result<Vec<CloudItem>> {
        let mut query = self.db.prepare(
            "SELECT * FROM items WHERE deleted = 0 AND is_dir = 0 AND id NOT LIKE 'nav/%'",
        )?;
        let mut rows = query.query([])?;
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            if !wanted(row.get_ref("name")?.as_str()?) {
                continue;
            }
            let item = item(row)?;
            if let Some(path) = self.path(&item.id)? {
                found.push(cloud_item(&item, path));
            }
        }
        Ok(found)
    }

    /// The last deleted items, with the time of the delete (0: not known). An
    /// item in a deleted folder is not in the list: the folder is.
    pub fn gone(&self, most: usize) -> Result<Vec<(Item, i64)>> {
        let mut query = self.db.prepare(
            "SELECT i.*, COALESCE(g.time, 0) AS time FROM items i LEFT JOIN gone g ON g.id = i.id
             WHERE i.deleted = 1 AND i.id NOT LIKE 'nav%'
             AND NOT EXISTS (SELECT 1 FROM items p WHERE p.id = i.parent AND p.deleted = 1)
             ORDER BY time DESC, i.rev DESC LIMIT ?1",
        )?;
        let items = query.query_map([most as i64], |r| Ok((item(r)?, r.get("time")?)))?;
        Ok(items.collect::<rusqlite::Result<_>>()?)
    }

    /// The changes since an anchor, the new anchor, and true when more
    /// changes wait. None when the anchor is not from this file.
    pub fn changes(&self, anchor: &str, limit: usize) -> Result<Option<(Vec<Item>, String, bool)>> {
        let epoch = self.meta("epoch")?.context("no epoch")?;
        let Some(since) = anchor
            .split_once(':')
            .filter(|(e, _)| *e == epoch)
            .and_then(|(_, rev)| rev.parse::<i64>().ok())
        else {
            return Ok(None);
        };
        let current = self.anchor()?;
        let mut query = self
            .db
            .prepare("SELECT * FROM items WHERE rev > ?1 ORDER BY rev LIMIT ?2")?;
        let items: Vec<Item> = query
            .query_map(params![since, limit as i64], item)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some(match items.last() {
            Some(last) if items.len() == limit => {
                let anchor = format!("{epoch}:{}", last.rev);
                let more = anchor != current;
                (items, anchor, more)
            }
            _ => (items, current, false),
        }))
    }

    /// Call this before the request of a listing. Two listings of a folder
    /// can end in a different order; the revision shows which one is newer.
    pub fn begin_listing(&mut self) -> Result<i64> {
        let tx = self.db.transaction()?;
        let rev = next_rev(&tx)?;
        tx.commit()?;
        Ok(rev)
    }

    /// Records complete listings. An item that is not in the listing of its
    /// folder any more is deleted, after all items of all listings are in:
    /// so a move between two of the folders is no delete. Returns true when
    /// something changed. Never call this with the result of a listing that
    /// failed: the missing items would look deleted.
    pub fn apply(&mut self, listings: &[Listing]) -> Result<bool> {
        let tx = self.db.transaction()?;
        let written = &self.written;
        let too_old = |id: &str, l: &Listing| {
            let rev = written.get(&id.to_ascii_lowercase());
            rev.is_some_and(|rev| *rev > l.started)
        };
        let mut changed = false;
        let mut newest = Vec::new();
        for l in listings {
            let last: Option<i64> = tx
                .query_row("SELECT rev FROM listed WHERE id = ?1", [&l.folder], |r| {
                    r.get(0)
                })
                .optional()?;
            if last.is_some_and(|last| last > l.started) {
                continue;
            }
            tx.execute(
                "INSERT OR REPLACE INTO listed (id, rev) VALUES (?1, ?2)",
                params![l.folder, l.started],
            )?;
            for i in l.items.iter().filter(|i| !too_old(&i.id, l)) {
                changed |= upsert(&tx, i)?;
            }
            newest.push(l);
        }
        for l in newest {
            let seen: std::collections::HashSet<String> =
                l.items.iter().map(|i| i.id.to_ascii_lowercase()).collect();
            for id in child_ids(&tx, &l.folder)? {
                if !seen.contains(&id.to_ascii_lowercase()) && !too_old(&id, l) {
                    delete(&tx, &id)?;
                    changed = true;
                }
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Records the new size of a folder. OneDrive reports it for each folder
    /// above a changed file. Returns true when it changed.
    pub fn set_folder_size(&mut self, id: &str, size: i64) -> Result<bool> {
        let tx = self.db.transaction()?;
        let known = "id = ?1 AND is_dir = 1 AND deleted = 0 AND size <> ?2";
        let changed = tx
            .query_row(
                &format!("SELECT 1 FROM items WHERE {known}"),
                params![id, size],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if changed {
            let rev = next_rev(&tx)?;
            tx.execute(
                "UPDATE items SET size = ?2, rev = ?3 WHERE id = ?1",
                params![id, size, rev],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Records an item that a change on this Mac wrote online.
    pub fn record(&mut self, item: &Item) -> Result<()> {
        let tx = self.db.transaction()?;
        upsert(&tx, item)?;
        let rev = next_rev(&tx)?;
        tx.commit()?;
        self.written.insert(item.id.to_ascii_lowercase(), rev);
        Ok(())
    }

    /// Records that a change on this Mac deleted an item online.
    pub fn remove(&mut self, id: &str) -> Result<()> {
        let tx = self.db.transaction()?;
        delete(&tx, id)?;
        let rev = next_rev(&tx)?;
        tx.commit()?;
        self.written.insert(id.to_ascii_lowercase(), rev);
        Ok(())
    }

    /// Records one item. Returns true when it changed.
    /// macOS gets the sections and the folder with the shared items again, for
    /// example because they have a new icon.
    pub fn show_sections_again(&mut self) -> Result<()> {
        let tx = self.db.transaction()?;
        let ids: Vec<String> = tx
            .prepare(
                "SELECT id FROM items WHERE deleted = 0 AND (id IN (?1, ?2) OR id LIKE 'nav/%')",
            )?
            .query_map([super::shared::SHARED, super::NAV], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in ids {
            let rev = next_rev(&tx)?;
            tx.execute("UPDATE items SET rev = ?2 WHERE id = ?1", params![id, rev])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The permission of the user in an item of a different person: its own,
    /// or the one of the nearest folder above it.
    pub fn access(&self, id: &str) -> Result<Access> {
        let mut id = id.to_string();
        // A loop in the parents must not stop the engine.
        for _ in 0..64 {
            let own: Option<String> = self
                .db
                .query_row("SELECT access FROM access WHERE id = ?1", [&id], |r| {
                    r.get(0)
                })
                .optional()?;
            if let Some(own) = own {
                return Ok(Access::parse(&own));
            }
            let parent: Option<String> = self
                .db
                .query_row("SELECT parent FROM items WHERE id = ?1", [&id], |r| {
                    r.get(0)
                })
                .optional()?;
            match parent {
                Some(parent) if parent != id && parent != ROOT => id = parent,
                _ => break,
            }
        }
        Ok(Access::Unknown)
    }

    /// The folders whose permission is not known, or older than `age`
    /// milliseconds.
    pub fn access_due(&self, ids: &[String], now: i64, age: i64) -> Result<Vec<String>> {
        let mut due = Vec::new();
        for id in ids {
            let time: Option<i64> = self
                .db
                .query_row("SELECT time FROM access WHERE id = ?1", [id], |r| r.get(0))
                .optional()?;
            if time.is_none_or(|t| now - t >= age || t > now) {
                due.push(id.clone());
            }
        }
        Ok(due)
    }

    /// Records the permission of the user in a folder. When it changed,
    /// macOS gets the folder and the items in it again: their permission is
    /// in `userInfo`. Returns true when it changed.
    pub fn set_access(&mut self, id: &str, access: Access, now: i64) -> Result<bool> {
        let tx = self.db.transaction()?;
        let old = tx
            .query_row("SELECT access FROM access WHERE id = ?1", [id], |r| {
                r.get::<_, String>(0)
            })
            .optional()?;
        tx.execute(
            "INSERT OR REPLACE INTO access (id, access, time) VALUES (?1, ?2, ?3)",
            params![id, access.as_str(), now],
        )?;
        let changed = old.is_none_or(|old| Access::parse(&old) != access);
        if changed {
            let ids: Vec<String> = tx
                .prepare("SELECT id FROM items WHERE deleted = 0 AND (id = ?1 OR parent = ?1)")?
                .query_map([id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for id in ids {
                let rev = next_rev(&tx)?;
                tx.execute("UPDATE items SET rev = ?2 WHERE id = ?1", params![id, rev])?;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn put(&mut self, item: &Item) -> Result<bool> {
        let tx = self.db.transaction()?;
        let changed = upsert(&tx, item)?;
        tx.commit()?;
        Ok(changed)
    }
}

fn next_rev(tx: &Transaction) -> Result<i64> {
    tx.execute(
        "UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'rev'",
        [],
    )?;
    Ok(tx.query_row(
        "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'rev'",
        [],
        |r| r.get(0),
    )?)
}

/// The identifier with the case that macOS got first. OneDrive ignores the
/// case, but for macOS another case is another item.
fn known_id(tx: &Transaction, id: &str) -> Result<String> {
    let known = tx
        .query_row("SELECT id FROM items WHERE id = ?1", [id], |r| r.get(0))
        .optional()?;
    Ok(known.unwrap_or_else(|| id.to_string()))
}

fn upsert(tx: &Transaction, i: &Item) -> Result<bool> {
    let i = &Item {
        id: known_id(tx, &i.id)?,
        parent: known_id(tx, &i.parent)?,
        ..i.clone()
    };
    let same = tx
        .query_row(
            "SELECT 1 FROM items WHERE id = ?1 AND parent = ?2 AND name = ?3 AND is_dir = ?4
             AND size = ?5 AND mtime = ?6 AND version = ?7 AND deleted = 0",
            params![i.id, i.parent, i.name, i.is_dir, i.size, i.mtime, i.version],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if same {
        return Ok(false);
    }
    let rev = next_rev(tx)?;
    tx.execute(
        "INSERT OR REPLACE INTO items
         (id, parent, name, is_dir, size, mtime, version, rev, deleted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)",
        params![
            i.id, i.parent, i.name, i.is_dir, i.size, i.mtime, i.version, rev
        ],
    )?;
    Ok(true)
}

fn child_ids(tx: &Transaction, folder: &str) -> Result<Vec<String>> {
    let mut query = tx.prepare("SELECT id FROM items WHERE parent = ?1 AND deleted = 0")?;
    let ids = query.query_map([folder], |r| r.get(0))?;
    Ok(ids.collect::<rusqlite::Result<_>>()?)
}

/// Marks an item, and everything in it, as deleted.
// The tombstones stay for ever. If a file gets too large, remove old ones
// and refuse the anchors before them.
fn delete(tx: &Transaction, id: &str) -> Result<()> {
    let mut open = vec![id.to_string()];
    while let Some(id) = open.pop() {
        open.extend(child_ids(tx, &id)?);
        let rev = next_rev(tx)?;
        tx.execute(
            "UPDATE items SET deleted = 1, rev = ?2 WHERE id = ?1",
            params![id, rev],
        )?;
        tx.execute("DELETE FROM listed WHERE id = ?1", [&id])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store::with(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn entry(parent: &str, id: &str, name: &str, is_dir: bool) -> Item {
        Item {
            id: id.into(),
            parent: parent.into(),
            name: name.into(),
            is_dir,
            size: 1,
            mtime: 0,
            version: "v1".into(),
            rev: 0,
            deleted: false,
        }
    }

    fn list(s: &mut Store, folder: &str, items: &[Item]) -> Listing {
        Listing {
            folder: folder.into(),
            started: s.begin_listing().unwrap(),
            items: items.to_vec(),
        }
    }

    /// root: Docs (a), Photos (b); Docs: Work (c); Work: x.txt (d).
    fn tree() -> Store {
        let mut s = store();
        for (folder, items) in [
            (
                ROOT,
                vec![
                    entry(ROOT, "a", "Docs", true),
                    entry(ROOT, "b", "Photos", true),
                ],
            ),
            ("a", vec![entry("a", "c", "Work", true)]),
            ("b", vec![]),
            ("c", vec![entry("c", "d", "x.txt", false)]),
        ] {
            let l = list(&mut s, folder, &items);
            assert!(s.apply(&[l]).unwrap() || items.is_empty());
        }
        s
    }

    #[test]
    fn tops_are_only_the_items_at_the_top_of_a_prefix() {
        let mut s = tree();
        let top = entry(ROOT, "shared/link-a/d#1", "A", true);
        let inner = entry("shared/link-a/d#1", "shared/link-a/d#2", "B", true);
        let other = entry(ROOT, "shared/b/d#3", "C", true);
        for i in [&top, &inner, &other] {
            s.put(i).unwrap();
        }
        let ids: Vec<_> = s
            .tops("shared/link-")
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["shared/link-a/d#1"]);
    }

    #[test]
    fn paths_follow_a_rename() {
        let mut s = tree();
        assert_eq!(s.path("d").unwrap().as_deref(), Some("Docs/Work/x.txt"));
        assert_eq!(s.path(ROOT).unwrap().as_deref(), Some(""));
        assert!(s.put(&entry(ROOT, "a", "Papers", true)).unwrap());
        assert_eq!(s.path("d").unwrap().as_deref(), Some("Papers/Work/x.txt"));
        assert_eq!(s.path("zzz").unwrap(), None);
    }

    #[test]
    fn the_newest_files_of_each_group_come_first() {
        let mut s = store();
        let file = |id: &str, name: &str, mtime| Item {
            mtime,
            ..entry(ROOT, id, name, false)
        };
        let items = [
            file("1", "old.doc", 1),
            file("2", "new.doc", 5),
            file("3", "mid.doc", 3),
            file("4", "a.txt", 2),
            file("5", "skip.bin", 4),
            file("6", "future.txt", 99),
            entry(ROOT, "7", "Folder.doc", true),
        ];
        let l = list(&mut s, ROOT, &items);
        s.apply(&[l]).unwrap();
        let newest = s.newest(2, 10, |name| match name.rsplit('.').next() {
            Some("doc") => Some(0),
            Some("txt") => Some(1),
            _ => None,
        });
        let ids: Vec<_> = newest.unwrap().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["2", "3", "4"]);
    }

    #[test]
    fn a_deleted_folder_shows_once_with_its_time() {
        let mut s = tree();
        s.remove("a").unwrap();
        let gone = s.gone(10).unwrap();
        let ids: Vec<_> = gone.iter().map(|(i, _)| i.id.as_str()).collect();
        assert_eq!(ids, ["a"]);
        assert!(gone[0].1 > 0);
        // It comes back.
        s.put(&entry(ROOT, "a", "Docs", true)).unwrap();
        let ids: Vec<_> = s.gone(10).unwrap().into_iter().map(|(i, _)| i.id).collect();
        assert_eq!(ids, ["c"]);
    }

    #[test]
    fn a_move_between_listed_folders_is_no_delete() {
        let mut s = tree();
        let anchor = s.anchor().unwrap();
        let from = list(&mut s, "a", &[]);
        let to = list(&mut s, "b", &[entry("b", "c", "Work", true)]);
        assert!(s.apply(&[from, to]).unwrap());
        assert_eq!(s.path("d").unwrap().as_deref(), Some("Photos/Work/x.txt"));
        let (changes, _, _) = s.changes(&anchor, 10).unwrap().unwrap();
        assert_eq!(changes.len(), 1);
        assert!(!changes[0].deleted);
    }

    #[test]
    fn a_deleted_folder_takes_its_content_with_it() {
        let mut s = tree();
        let anchor = s.anchor().unwrap();
        let l = list(&mut s, ROOT, &[entry(ROOT, "b", "Photos", true)]);
        assert!(s.apply(&[l]).unwrap());
        let (changes, _, _) = s.changes(&anchor, 10).unwrap().unwrap();
        let mut ids: Vec<_> = changes.iter().map(|i| i.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["a", "c", "d"]);
        assert!(changes.iter().all(|i| i.deleted));
        assert_eq!(s.listed().unwrap().len(), 2);
    }

    #[test]
    fn an_older_listing_that_ends_later_changes_nothing() {
        let mut s = tree();
        let old = list(&mut s, "c", &[]);
        let new = list(&mut s, "c", &[entry("c", "d", "x.txt", false)]);
        s.apply(&[new]).unwrap();
        assert!(!s.apply(&[old]).unwrap());
        assert!(s.get("d").unwrap().is_some());
    }

    #[test]
    fn a_listing_from_before_a_change_on_this_mac_does_not_undo_it() {
        let mut s = tree();
        let old = [
            list(&mut s, "a", &[entry("a", "c", "Work", true)]),
            list(&mut s, "c", &[entry("c", "d", "x.txt", false)]),
        ];
        s.record(&entry("c", "n", "new.txt", false)).unwrap();
        s.record(&entry("a", "d", "moved.txt", false)).unwrap();
        s.apply(&old).unwrap();
        assert_eq!(s.path("n").unwrap().as_deref(), Some("Docs/Work/new.txt"));
        assert_eq!(s.path("d").unwrap().as_deref(), Some("Docs/moved.txt"));
        let old = list(&mut s, "c", &[entry("c", "n", "new.txt", false)]);
        s.remove("n").unwrap();
        s.apply(&[old]).unwrap();
        assert!(s.get("n").unwrap().is_none());
        // A later listing counts again.
        let new = list(&mut s, "a", &[entry("a", "c", "Work", true)]);
        s.apply(&[new]).unwrap();
        assert!(s.get("d").unwrap().is_none());
    }

    #[test]
    fn an_old_read_only_file_reports_all_items_again() {
        let s = tree();
        let anchor = s.anchor().unwrap();
        s.db.execute("DELETE FROM meta WHERE key = 'writable'", [])
            .unwrap();
        let s = Store::with(s.db).unwrap();
        let (first, next, more) = s.changes(&anchor, 3).unwrap().unwrap();
        assert!(first.len() == 3 && more);
        let (rest, last, more) = s.changes(&next, 3).unwrap().unwrap();
        assert!(rest.len() == 1 && !more);
        assert_eq!(last, s.anchor().unwrap());
        let s = Store::with(s.db).unwrap();
        assert!(s.changes(&last, 3).unwrap().unwrap().0.is_empty());
    }

    #[test]
    fn macos_always_gets_the_same_case_of_an_identifier() {
        let mut s = store();
        s.put(&entry(ROOT, "D#A", "Docs", true)).unwrap();
        s.put(&entry("D#A", "D#F", "f.txt", false)).unwrap();
        // The folder has the case of the delta API here.
        let mut changed = entry("d#a", "d#f", "f.txt", false);
        changed.version = "v2".into();
        let l = list(&mut s, "d#a", &[changed]);
        assert!(s.apply(&[l]).unwrap());
        let file = s.get("d#f").unwrap().unwrap();
        assert_eq!((file.id.as_str(), file.parent.as_str()), ("D#F", "D#A"));
        // An older version stored the wrong case.
        s.db.execute("UPDATE items SET parent = 'd#a' WHERE id = 'D#F'", [])
            .unwrap();
        s.db.execute("UPDATE meta SET value = '1' WHERE key = 'writable'", [])
            .unwrap();
        let s = Store::with(s.db).unwrap();
        assert_eq!(s.get("D#F").unwrap().unwrap().parent, "D#A");
    }

    #[test]
    fn changes_come_in_parts_and_an_unknown_anchor_is_refused() {
        let mut s = store();
        let mut anchor = s.anchor().unwrap();
        let items: Vec<_> = (0..5)
            .map(|n| entry(ROOT, &format!("i{n}"), &format!("{n}"), false))
            .collect();
        let l = list(&mut s, ROOT, &items);
        s.apply(&[l]).unwrap();
        let mut seen = 0;
        loop {
            let (changes, next, more) = s.changes(&anchor, 2).unwrap().unwrap();
            seen += changes.len();
            anchor = next;
            if !more {
                break;
            }
        }
        assert_eq!(seen, 5);
        assert_eq!(anchor, s.anchor().unwrap());
        // The same listing again is no change.
        let l = list(&mut s, ROOT, &items);
        assert!(!s.apply(&[l]).unwrap());
        assert!(store().changes(&anchor, 2).unwrap().is_none());
        assert!(s.changes("nonsense", 2).unwrap().is_none());
    }

    #[test]
    fn a_mode_applies_to_everything_in_a_folder() {
        let mut s = tree();
        assert_eq!(s.mode("d").unwrap(), Mode::Demand);
        s.set_mode("c", Mode::Online).unwrap();
        let anchor = s.anchor().unwrap();
        // The new mode of "Docs" replaces the one of "Work" in it.
        s.set_mode("a", Mode::Keep).unwrap();
        assert_eq!(s.mode("d").unwrap(), Mode::Keep);
        assert_eq!(s.own_mode("c").unwrap(), None);
        assert_eq!(s.mode("b").unwrap(), Mode::Demand);
        let (changes, _, _) = s.changes(&anchor, 10).unwrap().unwrap();
        assert_eq!(changes.len(), 3);
        // One file can be different, and then the same as its folder again.
        s.set_mode("d", Mode::Online).unwrap();
        assert_eq!(s.mode("d").unwrap(), Mode::Online);
        let paths = |s: &Store| -> Vec<_> {
            let places = s.places().unwrap();
            places.into_iter().map(|p| (p.path, p.mode)).collect()
        };
        assert_eq!(
            paths(&s),
            [
                ("Docs".to_string(), Mode::Keep),
                ("Docs/Work/x.txt".to_string(), Mode::Online),
                ("Photos".to_string(), Mode::Demand),
            ]
        );
        s.set_mode("d", Mode::Keep).unwrap();
        assert_eq!(s.own_mode("d").unwrap(), None);
        // A new version of the file keeps the mode of the folder.
        s.put(&entry("c", "d", "y.txt", false)).unwrap();
        assert_eq!(s.mode("d").unwrap(), Mode::Keep);
        assert!(s.set_mode(ROOT, Mode::Keep).is_err());
    }

    #[test]
    fn a_path_finds_its_item() {
        let s = tree();
        assert_eq!(s.find("").unwrap().as_deref(), Some(ROOT));
        assert_eq!(s.find("Docs/Work/x.txt").unwrap().as_deref(), Some("d"));
        assert_eq!(s.find("Docs/Other").unwrap(), None);
    }

    #[test]
    fn children_come_in_pages() {
        let s = tree();
        let first = s.children(ROOT, "", 1).unwrap();
        assert_eq!(first[0].id, "a");
        let second = s.children(ROOT, "a", 1).unwrap();
        assert_eq!(second[0].id, "b");
        assert!(s.children(ROOT, "b", 1).unwrap().is_empty());
    }

    #[test]
    fn a_folder_gives_its_access_to_the_items_in_it() {
        let mut s = store();
        let top = entry(ROOT, "shared/a/d#1", "A", true);
        let inner = entry("shared/a/d#1", "shared/a/d#2", "B", true);
        let file = entry("shared/a/d#2", "shared/a/d#3", "c.xlsx", false);
        for i in [&top, &inner, &file] {
            s.put(i).unwrap();
        }
        assert_eq!(s.access(&file.id).unwrap(), Access::Unknown);
        assert!(s.set_access(&top.id, Access::Edit, 1000).unwrap());
        assert_eq!(s.access(&file.id).unwrap(), Access::Edit);
        assert!(s.set_access(&inner.id, Access::View, 1000).unwrap());
        assert_eq!(s.access(&file.id).unwrap(), Access::View);
        assert_eq!(s.access(&top.id).unwrap(), Access::Edit);
    }

    #[test]
    fn a_new_access_shows_the_folder_and_its_items_again() {
        let mut s = store();
        let top = entry(ROOT, "shared/a/d#1", "A", true);
        let file = entry("shared/a/d#1", "shared/a/d#3", "c.xlsx", false);
        s.put(&top).unwrap();
        s.put(&file).unwrap();
        let anchor = s.anchor().unwrap();
        assert!(s.set_access(&top.id, Access::View, 1000).unwrap());
        let (changed, _, _) = s.changes(&anchor, 100).unwrap().unwrap();
        assert_eq!(changed.len(), 2);
        // The same access again changes nothing.
        let anchor = s.anchor().unwrap();
        assert!(!s.set_access(&top.id, Access::View, 2000).unwrap());
        assert!(s.changes(&anchor, 100).unwrap().unwrap().0.is_empty());
    }

    #[test]
    fn the_access_is_read_again_after_an_hour() {
        let mut s = store();
        let ids = ["a".to_string(), "b".to_string()];
        s.set_access("a", Access::Edit, 1000).unwrap();
        assert_eq!(s.access_due(&ids, 2000, 3600).unwrap(), ["b"]);
        assert_eq!(s.access_due(&ids, 1000 + 3600, 3600).unwrap(), ids);
    }
}
