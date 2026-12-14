//! Automatic storage management: frees the local copies of the files that the
//! user did not use for a number of days (`Settings::free_unused`).
//!
//! One short look each day, not a watcher: it reads the folders that are on
//! this Mac with a low priority, and never the content of a file that stays.
//!
//! Rules that protect the files. A copy goes only when all of them are true:
//! - The version online is the version that Finder has.
//! - The content on this Mac has the same hash as the version online. Where
//!   OneDrive changes the content itself (Office files of a work account), or
//!   where the provider has no hash, the time must be the same.
//! - The user did not select "Always keep" for the file or a folder above it.
//! - macOS agrees: it refuses to remove a copy with changes that are not
//!   online, or that a program uses.
//!
//! A file with a change that is not online yet stays, and macOS tries the
//! upload again. The next look is a day later.

use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;

use super::shared::{SELECT, address, entry};
use super::store::Item;
use super::write::{is_office, look};
use super::{Files, Shared};
use crate::finder::{Mode, Report};
use crate::settings::nfc;
use crate::snapshot::is_junk;
use crate::storage::{is_online, space};

const DAY: i64 = 24 * 60 * 60 * 1000;
/// The most files of one look. The others go the next day.
const MOST: usize = 1000;
/// The requests in one batch of Graph.
const BATCH: usize = 20;
/// The time of the last look, in the index of the account.
const LAST: &str = "idle_look";
/// The rule before the engine gives the one of the settings.
pub(super) const UNKNOWN: u32 = u32::MAX;

/// Forgets the time of the last look.
pub(super) fn look_again(files: &Files) {
    let _ = files.store().set_meta(LAST, "0");
}

/// A file on this Mac. The path is relative to the account.
#[derive(Debug)]
struct Idle {
    path: String,
    /// Milliseconds since 1970.
    used: i64,
    bytes: u64,
}

/// The last use that macOS knows: the last opening in Finder or a document
/// app, the last change, or the download. macOS does not record each read of
/// a program (APFS keeps the access time as it is).
fn last_use(path: &Path, m: &Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    let opened = opened(path).unwrap_or(0);
    [m.mtime(), m.atime(), m.ctime(), opened]
        .into_iter()
        .max()
        .unwrap_or(i64::MAX / 1000)
        .saturating_mul(1000)
}

/// The time when the user opened the file on this Mac, in milliseconds. None
/// when the file is only online.
pub(super) fn opened_here(path: &Path) -> Option<i64> {
    let here = crate::storage::is_here(path);
    here.then(|| opened(path))?.map(|s| s.saturating_mul(1000))
}

/// The attribute that macOS writes when the user opens a file: a `timespec`.
fn opened(path: &Path) -> Option<i64> {
    use std::ffi::{CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn getxattr(
            path: *const c_char,
            name: *const c_char,
            value: *mut c_void,
            size: usize,
            position: u32,
            options: c_int,
        ) -> isize;
    }
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut value = [0u8; 16];
    // SAFETY: the two texts end with a zero, and the buffer has its size.
    let read = unsafe {
        getxattr(
            path.as_ptr(),
            c"com.apple.lastuseddate#PS".as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    (read == 16).then(|| i64::from_le_bytes(value[..8].try_into().expect("8 bytes")))
}

/// The files on this Mac without a use since `before`, the oldest first.
fn find(root: &Path, before: i64, stop: &AtomicBool) -> Vec<Idle> {
    let mut found = Vec::new();
    let mut open = vec![String::new()];
    while let Some(folder) = open.pop() {
        let Ok(entries) = fs::read_dir(root.join(&folder)) else {
            continue;
        };
        for e in entries.flatten() {
            if stop.load(Ordering::Relaxed) {
                return Vec::new();
            }
            // It does not follow a link.
            let Ok(m) = e.metadata() else { continue };
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            if is_online(&m) || is_junk(&name) {
                continue;
            }
            let path = crate::browse::join(&folder, &name);
            if m.is_dir() {
                open.push(path);
            } else if m.is_file() && m.len() > 0 {
                let used = last_use(&e.path(), &m);
                if used < before {
                    let bytes = space(&m);
                    found.push(Idle { path, used, bytes });
                }
            }
        }
    }
    found.sort_by_key(|i| i.used);
    found.truncate(MOST);
    found
}

/// The hash of OneDrive, in hexadecimal digits as rclone gives it.
#[derive(Default)]
struct QuickXor {
    cells: [u64; 3],
    length: u64,
}

impl QuickXor {
    const BITS: u64 = 160;

    fn update(&mut self, data: &[u8]) {
        for &b in data {
            // Each byte goes 11 bits farther in a circle of 160 bits.
            let bit = (self.length * 11) % Self::BITS;
            let (cell, shift) = ((bit / 64) as usize, bit % 64);
            self.cells[cell] ^= u64::from(b) << shift;
            // The last cell has only 32 bits.
            let room = if cell == 2 { 32 } else { 64 };
            if shift + 8 > room {
                let next = (cell + 1) % 3;
                self.cells[next] ^= u64::from(b) >> (room - shift);
            }
            self.length += 1;
        }
    }

    fn finish(self) -> String {
        let mut bytes = [0u8; 20];
        bytes[..8].copy_from_slice(&self.cells[0].to_le_bytes());
        bytes[8..16].copy_from_slice(&self.cells[1].to_le_bytes());
        bytes[16..].copy_from_slice(&self.cells[2].to_le_bytes()[..4]);
        for (b, l) in bytes[12..].iter_mut().zip(self.length.to_le_bytes()) {
            *b ^= l;
        }
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn hash(path: &Path, stop: &AtomicBool) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hash = QuickXor::default();
    let mut buffer = vec![0; 256 * 1024];
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        match file.read(&mut buffer)? {
            0 => return Ok(hash.finish()),
            n => hash.update(&buffer[..n]),
        }
    }
}

/// How the copy on this Mac compares with the version online.
#[derive(Debug, PartialEq)]
enum Check {
    Same,
    /// A change on this Mac can wait for its upload.
    Different,
    /// The version online is new or gone, or the file changed just now.
    Skip,
}

/// `known` is the item as Finder has it, `online` the item online now.
fn check(
    path: &Path,
    known: &Item,
    online: Option<&Item>,
    business: bool,
    stop: &AtomicBool,
) -> Check {
    use std::os::unix::fs::MetadataExt;
    if online.is_none_or(|o| o.version != known.version || o.is_dir) {
        return Check::Skip;
    }
    let state = || {
        let m = fs::symlink_metadata(path).ok()?;
        let time = m.mtime() * 1000 + m.mtime_nsec() / 1_000_000;
        (m.is_file() && !is_online(&m)).then_some((m.len(), time))
    };
    let Some(before) = state() else {
        return Check::Skip;
    };
    let has_hash = known.version.len() == 40 && !known.version.contains('-');
    let same = if has_hash && !(business && is_office(&known.name)) {
        match hash(path, stop) {
            Ok(hash) => hash == known.version,
            Err(_) => return Check::Skip,
        }
    } else {
        // The extension gives the file the time of the version online.
        let size = business || i64::try_from(before.0) == Ok(known.size);
        size && (before.1 - known.mtime).abs() <= 1
    };
    match state() {
        Some(after) if after == before && same => Check::Same,
        Some(after) if after == before => Check::Different,
        _ => Check::Skip,
    }
}

impl Shared {
    /// Looks for unused files when the last look is a day old.
    pub(super) fn free_idle(self: &std::sync::Arc<Self>, files: &std::sync::Arc<Files>) {
        let days = self.idle_days.load(Ordering::Relaxed);
        if days == 0 || days == UNKNOWN {
            return;
        }
        let root = {
            let roots = self.roots.lock().unwrap_or_else(|e| e.into_inner());
            roots.get(&files.id).cloned()
        };
        let Some(root) = root else { return };
        let now = jiff::Timestamp::now().as_millisecond();
        let last = files.store().meta(LAST).ok().flatten();
        let last = last.and_then(|l| l.parse::<i64>().ok());
        // A time after now is from a wrong clock.
        if last.is_some_and(|l| l <= now && now - l < DAY)
            || files.idle_runs.swap(true, Ordering::Relaxed)
        {
            return;
        }
        let (shared, files) = (self.clone(), files.clone());
        std::thread::spawn(move || {
            crate::storage::low_priority();
            // An error (no connection) frees nothing. The next look is also a
            // day later: a failed look never repeats in a circle.
            let _ = files.store().set_meta(LAST, &now.to_string());
            if crate::storage::no_downloads() {
                let before = now - i64::from(days) * DAY;
                let _ = shared.free_unused(&files, &root, before);
            }
            files.idle_runs.store(false, Ordering::Relaxed);
            crate::storage::return_memory();
        });
    }

    fn free_unused(&self, files: &Files, root: &Path, before: i64) -> Result<()> {
        let idle = find(root, before, &self.stop);
        let known = known_items(files, idle)?;
        let mut free = Vec::new();
        let mut waits = false;
        for group in known.chunks(BATCH) {
            let online = self.online_now(files, group)?;
            for ((idle, item), online) in group.iter().zip(online) {
                // The user can switch it off during the look.
                let off = self.idle_days.load(Ordering::Relaxed) == 0;
                if off || self.stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let path: PathBuf = root.join(&idle.path);
                match check(&path, item, online.as_ref(), files.business, &self.stop) {
                    Check::Same => free.push((item.id.clone(), idle.bytes)),
                    Check::Different => waits = true,
                    Check::Skip => {}
                }
            }
        }
        if waits {
            (self.report)(Report::Retry(files.id.clone()));
        }
        if !free.is_empty() {
            (self.report)(Report::FreeUnused {
                account: files.id.clone(),
                items: free,
            });
        }
        Ok(())
    }

    /// The items online, in the same order. None: gone, or no answer.
    fn online_now(&self, files: &Files, group: &[(Idle, Item)]) -> Result<Vec<Option<Item>>> {
        if !files.onedrive {
            let client = self.client();
            return group
                .iter()
                .map(|(idle, i)| look(&client, files, &i.parent, &idle.path))
                .collect();
        }
        let urls = group
            .iter()
            .map(|(_, i)| Ok(format!("{}?{SELECT}", address(super::nav::real_id(&i.id))?)))
            .collect::<Result<Vec<_>>>()?;
        let answers = self.graph(files)?.0.batch(&urls)?;
        Ok(group
            .iter()
            .zip(answers)
            .map(|((_, i), (status, body))| match status {
                200 => entry(&i.parent, &body),
                _ => None,
            })
            .collect())
    }
}

/// The item of each file in the index. A file that Finder does not know, or
/// that must stay on this Mac, is not in the list.
fn known_items(files: &Files, idle: Vec<Idle>) -> Result<Vec<(Idle, Item)>> {
    let mut folders: HashMap<String, HashMap<String, Item>> = HashMap::new();
    let mut known = Vec::new();
    for i in idle {
        let (folder, name) = i.path.rsplit_once('/').unwrap_or(("", &i.path));
        if !folders.contains_key(folder) {
            let store = files.store();
            let inside = match store.find(folder)? {
                Some(id) => store.children(&id, "", i64::MAX as usize)?,
                None => Vec::new(),
            };
            let inside = inside.into_iter().map(|i| (nfc(&i.name), i)).collect();
            folders.insert(folder.to_string(), inside);
        }
        let item = folders[folder].get(&nfc(name)).cloned();
        if let Some(item) = item.filter(|i| !i.is_dir)
            && files.store().mode(&item.id)? != Mode::Keep
        {
            known.push((i, item));
        }
    }
    Ok(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quickxor(data: &[u8]) -> String {
        let mut h = QuickXor::default();
        // In parts, as from a file.
        data.chunks(7).for_each(|c| h.update(c));
        h.finish()
    }

    /// The values are from `rclone hashsum quickxor` (v1.76.0).
    #[test]
    fn the_hash_is_the_one_of_onedrive() {
        assert_eq!(quickxor(b""), "0".repeat(40));
        let data: Vec<u8> = (0..1000u32).map(|n| (n * 7 % 251) as u8).collect();
        assert_eq!(
            quickxor(b"hello world\n"),
            "6828031bd8f00610dce10d726c03191400000000"
        );
        assert_eq!(quickxor(&data), "84db06095291f74a6b1d63ff6491ce15567e4c89");
    }

    fn item(version: &str, mtime: i64) -> Item {
        Item {
            id: "d#1".into(),
            parent: "root".into(),
            name: "a.docx".into(),
            is_dir: false,
            size: 5,
            mtime,
            version: version.into(),
            rev: 0,
            deleted: false,
        }
    }

    #[test]
    fn only_a_copy_that_is_the_same_online_goes() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join("drivecraft-idle-check");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.docx");
        fs::write(&file, "hello").unwrap();
        let m = fs::metadata(&file).unwrap();
        let time = m.mtime() * 1000 + m.mtime_nsec() / 1_000_000;
        let stop = AtomicBool::new(false);
        let check = |known: &Item, online: Option<&Item>, business| {
            check(&file, known, online, business, &stop)
        };

        let good = item(&quickxor(b"hello"), 0);
        assert_eq!(check(&good, Some(&good), false), Check::Same);
        // Gone online, or a new version there.
        assert_eq!(check(&good, None, false), Check::Skip);
        let newer = item(&quickxor(b"hello!"), 0);
        assert_eq!(check(&good, Some(&newer), false), Check::Skip);
        // The user changed the copy, and the upload waits.
        assert_eq!(check(&newer, Some(&newer), false), Check::Different);
        // A work account changes Office files: the time decides.
        assert_eq!(check(&good, Some(&good), true), Check::Different);
        let same_time = item(&quickxor(b"x"), time);
        assert_eq!(check(&same_time, Some(&same_time), true), Check::Same);
        // A provider without a hash.
        let plain = item(&format!("5-{time}"), time);
        assert_eq!(check(&plain, Some(&plain), false), Check::Same);
        let other_size = Item {
            size: 6,
            ..plain.clone()
        };
        assert_eq!(
            check(&other_size, Some(&other_size), false),
            Check::Different
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_is_unused_after_the_last_use() {
        let dir = std::env::temp_dir().join("drivecraft-idle-find");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Docs")).unwrap();
        fs::write(dir.join("Docs/a.txt"), "1").unwrap();
        fs::write(dir.join(".DS_Store"), "1").unwrap();
        fs::write(dir.join("empty.txt"), "").unwrap();
        let stop = AtomicBool::new(false);
        let now = jiff::Timestamp::now().as_millisecond();
        // The file is new, also when its own time is old.
        let file = fs::File::options()
            .write(true)
            .open(dir.join("Docs/a.txt"))
            .unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        assert!(find(&dir, now - DAY, &stop).is_empty());
        let found = find(&dir, now + DAY, &stop);
        let paths: Vec<_> = found.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(paths, ["Docs/a.txt"]);
        stop.store(true, Ordering::Relaxed);
        assert!(find(&dir, now + DAY, &stop).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
