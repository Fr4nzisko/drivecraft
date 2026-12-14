//! Removes the local copy of folders that the user switched off, without a
//! full sync before. A full sync with the old selection would first download
//! all the files that the user does not want any more.
//!
//! The rule stays the same: a local file goes only when its content is also
//! online. The proof for each file is one of these:
//!
//! - It did not change since the last good sync: it is the same as in the
//!   file lists of bisync.
//! - It is the same as the file online now (size and time), for example a
//!   file that a stopped sync downloaded.
//! - DriveCraft uploads it now, and it shows online after that. This is only
//!   for a file that is not online, or whose online copy did not change since
//!   the last sync.
//!
//! A folder with any other file (it changed here and online) is not free. It
//! waits for the full sync, which keeps both versions.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::rclone::Client;
use crate::settings::{Account, Removed, nfc};
use crate::snapshot::{Snapshot, is_junk};

/// Size in bytes, and the modification time in nanoseconds since 1970.
pub type Stamp = (u64, i128);
/// The files by path (NFC).
type Files = HashMap<String, Stamp>;

/// Two times that are nearer are the same: some providers keep only seconds.
const SAME_TIME: i128 = 1_000_000_000;
/// A local file keeps its exact time. The lists can have rounded ones.
const SAME_LOCAL_TIME: i128 = 1_000_000;

pub struct Plan {
    pub removed: Vec<Removed>,
    pub local_dir: PathBuf,
    remote_fs: String,
    /// The local files of the folders that go, by their exact local path.
    files: HashMap<String, Stamp>,
    /// The files without a proof in the lists.
    unknown: BTreeSet<String>,
    /// The lists of this computer and of the provider after the last good
    /// sync. None when there was no good sync with this selection.
    lists: Option<[Files; 2]>,
    /// False for a provider without usable modification times.
    times: bool,
}

#[derive(Debug, PartialEq)]
enum Proof {
    Online,
    Upload,
    Conflict,
}

impl Plan {
    pub fn new(a: &Account, removed: Vec<Removed>, lists: Option<[Files; 2]>) -> Plan {
        let files = files_of(&a.local_dir, &removed);
        let unknown = files
            .iter()
            .filter(|(path, stamp)| {
                let path = nfc(path);
                !lists.as_ref().is_some_and(|[here, online]| {
                    online.contains_key(&path)
                        && here
                            .get(&path)
                            .is_some_and(|l| same(l, stamp, SAME_LOCAL_TIME))
                })
            })
            .map(|(path, _)| path.clone())
            .collect();
        Plan {
            removed,
            local_dir: a.local_dir.clone(),
            remote_fs: a.remote_fs(),
            files,
            unknown,
            lists,
            times: crate::providers::provider(&a.provider).is_some_and(|p| !p.computer_wins),
        }
    }

    /// True when the lists prove all files: no request is necessary.
    pub fn is_proved(&self) -> bool {
        self.unknown.is_empty()
    }

    /// The folders of the files in `paths`.
    fn folders<'a>(&self, paths: impl Iterator<Item = &'a String>) -> BTreeSet<String> {
        paths
            .filter_map(|p| folder_of(&self.removed, p))
            .map(|r| r.path.clone())
            .collect()
    }

    fn proof(&self, path: &str, online: &Files) -> Proof {
        let key = nfc(path);
        let here = &self.files[path];
        let Some(now) = online.get(&key) else {
            let rest = partial_of(&key).is_some_and(|whole| online.contains_key(whole));
            return if rest { Proof::Online } else { Proof::Upload };
        };
        if !self.times {
            return Proof::Conflict;
        }
        if same(now, here, SAME_TIME) {
            return Proof::Online;
        }
        let before = self.lists.as_ref().and_then(|[_, online]| online.get(&key));
        match before.is_some_and(|b| same(b, now, SAME_TIME)) {
            true => Proof::Upload,
            false => Proof::Conflict,
        }
    }

    /// Compares the unknown files with the provider, and uploads the changes
    /// of this computer. Returns the folders that are not free. `names` is a
    /// file for the names of the uploads. It runs in its own thread.
    pub(crate) fn check(&self, rc: &Client, names: &Path) -> Result<BTreeSet<String>> {
        if self.unknown.is_empty() {
            return Ok(BTreeSet::new());
        }
        let online = self.online(rc, &self.folders(self.unknown.iter()))?;
        let mut not_free = HashSet::new();
        let mut uploads = BTreeSet::new();
        for path in &self.unknown {
            match self.proof(path, &online) {
                Proof::Online => {}
                Proof::Upload => {
                    uploads.insert(path.clone());
                }
                Proof::Conflict => {
                    not_free.insert(path.clone());
                }
            }
        }
        // The full sync uploads the other files of such a folder too. A name
        // with a line break cannot be in the file of the names.
        let folders = self.folders(not_free.iter());
        uploads.retain(|p| !self.folders([p].into_iter()).is_subset(&folders));
        not_free.extend(uploads.iter().filter(|p| p.contains(['\n', '\r'])).cloned());
        uploads.retain(|p| !not_free.contains(p));
        if !uploads.is_empty() {
            let text: Vec<&str> = uploads.iter().map(String::as_str).collect();
            craft_atomic::atomic_write(names, text.join("\n").as_bytes())?;
            let result = job(
                rc,
                "sync/copy",
                json!({
                    "srcFs": self.local_dir,
                    "dstFs": self.remote_fs,
                    "_filter": { "FilesFromRaw": [names] },
                }),
            );
            let _ = fs::remove_file(names);
            result?;
            let online = self.online(rc, &self.folders(uploads.iter()))?;
            // Some providers change the size of a file (Office files).
            let arrived = |p: &String| {
                online.get(&nfc(p)).is_some_and(|now| {
                    let here = &self.files[p];
                    now.0 == here.0 || (self.times && (now.1 - here.1).abs() < SAME_TIME)
                })
            };
            not_free.extend(uploads.into_iter().filter(|p| !arrived(p)));
        }
        Ok(self.folders(not_free.iter()))
    }

    /// The files online in `folders`.
    fn online(&self, rc: &Client, folders: &BTreeSet<String>) -> Result<Files> {
        let mut files = Files::new();
        for folder in folders {
            if self.removed.iter().any(|r| r.file && r.path == *folder) {
                let params = json!({ "fs": self.remote_fs, "remote": folder });
                let item = job(rc, "operations/stat", params)?["item"].take();
                // null: the file is not online.
                if item["IsDir"].as_bool() == Some(false)
                    && let (Some(size), Some(time)) = (
                        item["Size"].as_i64(),
                        item["ModTime"].as_str().and_then(nanoseconds),
                    )
                {
                    files.insert(nfc(folder), (size.max(0) as u64, time));
                }
                continue;
            }
            let list = job(
                rc,
                "operations/list",
                json!({
                    "fs": self.remote_fs,
                    "remote": folder,
                    "opt": { "recurse": true, "filesOnly": true, "noMimeType": true },
                }),
            );
            let list = match list {
                Ok(v) => v,
                Err(e) if format!("{e:#}").contains("directory not found") => continue,
                Err(e) => return Err(e),
            };
            for f in list["list"].as_array().into_iter().flatten() {
                if let (Some(path), Some(size), Some(time)) = (
                    f["Path"].as_str(),
                    f["Size"].as_i64(),
                    f["ModTime"].as_str().and_then(nanoseconds),
                ) {
                    files.insert(nfc(path), (size.max(0) as u64, time));
                }
            }
        }
        Ok(files)
    }

    /// True when the local files are still the files of this plan.
    pub fn is_current(&self, removed: &[Removed]) -> bool {
        self.local_dir.is_dir() && {
            let now = files_of(&self.local_dir, removed);
            now.iter().all(|(p, s)| self.files.get(p) == Some(s))
        }
    }

    /// Removes the local copy of one folder. A file that changed after the
    /// check stays, and gives an error.
    pub fn remove(&self, folder: &Removed) -> std::io::Result<()> {
        for path in self.files.keys() {
            if folder_of(std::slice::from_ref(folder), path).is_none() {
                continue;
            }
            let file = self.local_dir.join(path);
            if stamp(&file).as_ref() == self.files.get(path) {
                fs::remove_file(&file)?;
            } else if folder.file && file.exists() {
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
        }
        if folder.file {
            return Ok(());
        }
        remove_empty(&self.local_dir, &folder.path, &folder.stays)
    }
}

/// Removes `path` and the folders in it: system files, links, and empty
/// folders. Not the folders `stays`. Any other file gives an error.
fn remove_empty(dir: &Path, path: &str, stays: &[String]) -> std::io::Result<()> {
    let name = nfc(path);
    if stays.iter().any(|s| nfc(s) == name) {
        return Ok(());
    }
    let folder = dir.join(path);
    if !folder.exists() {
        return Ok(());
    }
    let mut result = Ok(());
    for entry in fs::read_dir(&folder)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if kind.is_dir() {
            if let Err(e) = remove_empty(dir, &format!("{path}/{name}"), stays) {
                result = Err(e);
            }
        } else if kind.is_symlink() || is_junk(&name) {
            fs::remove_file(entry.path())?;
        }
    }
    result?;
    let inside = format!("{name}/");
    if stays.iter().any(|s| nfc(s).starts_with(&inside)) {
        let _ = fs::remove_dir(&folder);
        return Ok(());
    }
    fs::remove_dir(&folder)
}

/// The folder of `removed` that has the file `path` (or the file itself), and that does not keep
/// it (`Removed::stays`).
fn folder_of<'a>(removed: &'a [Removed], path: &str) -> Option<&'a Removed> {
    let path = nfc(path);
    let inside = |folder: &String| path.starts_with(&format!("{}/", nfc(folder)));
    removed.iter().find(|r| match r.file {
        true => nfc(&r.path) == path,
        false => inside(&r.path) && !r.stays.iter().any(inside),
    })
}

fn files_of(dir: &Path, removed: &[Removed]) -> HashMap<String, Stamp> {
    let files = Snapshot::take("", dir, |p| folder_of(removed, p).is_some()).files;
    files
        .into_iter()
        .map(|(p, (size, s, ns))| (p, (size, i128::from(s) * 1_000_000_000 + i128::from(ns))))
        .collect()
}

fn stamp(file: &Path) -> Option<Stamp> {
    let meta = fs::symlink_metadata(file).ok()?;
    let time = meta.modified().ok()?;
    let time = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some((meta.len(), time.as_nanos() as i128))
}

fn same(a: &Stamp, b: &Stamp, time: i128) -> bool {
    a.0 == b.0 && (a.1 - b.1).abs() < time
}

/// rclone downloads to "name.1a2b3c4d.partial". Such a file stays when rclone
/// stops hard. Returns "name".
fn partial_of(path: &str) -> Option<&str> {
    let (whole, id) = path.strip_suffix(".partial")?.rsplit_once('.')?;
    (id.len() == 8 && id.chars().all(|c| c.is_ascii_hexdigit())).then_some(whole)
}

fn nanoseconds(time: &str) -> Option<i128> {
    let time: jiff::Timestamp = time.parse().ok()?;
    Some(time.as_nanosecond())
}

/// Runs an rclone job to its end.
fn job(rc: &Client, method: &str, mut params: Value) -> Result<Value> {
    params["_async"] = json!(true);
    let id = rc.call(method, params)?["jobid"].clone();
    loop {
        thread::sleep(Duration::from_millis(200));
        let mut status = rc.call("job/status", json!({ "jobid": id }))?;
        if status["finished"].as_bool() != Some(true) {
            continue;
        }
        if status["success"].as_bool() != Some(true) {
            bail!("{}", status["error"].as_str().unwrap_or("unknown error"));
        }
        return Ok(status["output"].take());
    }
}

// ----- the file lists of bisync -----

/// One line of a list: `- size hash id time "path"`, with `d` for a folder.
fn line(text: &str) -> Option<(bool, String, Stamp)> {
    let (fields, path) = text.split_once(" \"")?;
    let path: String = serde_json::from_str(&format!("\"{path}")).ok()?;
    let mut fields = fields.split_whitespace();
    let folder = fields.next()? == "d";
    let size: i64 = fields.next()?.parse().ok()?;
    let time = nanoseconds(fields.last()?)?;
    Some((folder, path, (size.max(0) as u64, time)))
}

/// The lists that the next bisync uses: the current ones, else the backups.
fn list_files(dir: &Path, session: &str) -> Option<[PathBuf; 2]> {
    ["lst", "lst-old"].iter().find_map(|ext| {
        let files = ["path1", "path2"].map(|side| dir.join(format!("{session}.{side}.{ext}")));
        files.iter().all(|f| f.exists()).then_some(files)
    })
}

/// Reads both lists of the last good sync.
pub fn read_lists(dir: &Path, session: &str) -> Option<[Files; 2]> {
    let read = |file: &PathBuf| -> Option<Files> {
        let text = fs::read_to_string(file).ok()?;
        let lines = text.lines().filter_map(line);
        Some(
            lines
                .filter(|(folder, ..)| !folder)
                .map(|(_, path, stamp)| (nfc(&path), stamp))
                .collect(),
        )
    };
    let [here, online] = list_files(dir, session)?;
    Some([read(&here)?, read(&online)?])
}

/// Takes the paths that no longer sync out of both lists. Then bisync does
/// not see them as deleted, and the next sync needs no full resync.
/// `a` has the new selection.
pub fn forget(dir: &Path, session: &str, a: &Account) -> Result<()> {
    let Some(files) = list_files(dir, session) else {
        bail!("no file lists");
    };
    let mut new = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file)?;
        let mut out = String::with_capacity(text.len());
        for l in text.lines() {
            let keep = match line(l) {
                Some((false, path, _)) => a.is_synced_path(&path),
                Some((true, path, _)) => a.lists_folder(&path),
                None if l.starts_with('#') || l.is_empty() => true,
                None => bail!("unknown line in {}", file.display()),
            };
            if keep {
                out.push_str(l);
                out.push('\n');
            }
        }
        new.push(out);
    }
    for (side, text) in ["path1", "path2"].iter().zip(new) {
        for ext in ["lst-old", "lst"] {
            let file = dir.join(format!("{session}.{side}.{ext}"));
            craft_atomic::atomic_write(&file, text.as_bytes())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn removed(path: &str, stays: &[&str]) -> Removed {
        Removed {
            path: path.into(),
            stays: stays.iter().map(|s| s.to_string()).collect(),
            file: false,
        }
    }

    fn plan(here: Stamp, before: Option<Stamp>) -> Plan {
        Plan {
            removed: vec![removed("D", &[])],
            local_dir: PathBuf::new(),
            remote_fs: String::new(),
            files: [("D/a".to_string(), here)].into(),
            unknown: BTreeSet::new(),
            lists: before.map(|b| [(); 2].map(|()| [("D/a".to_string(), b)].into())),
            times: true,
        }
    }

    #[test]
    fn only_a_safe_file_goes() {
        let s = SAME_TIME;
        let online = |stamp: Stamp| Files::from([("D/a".to_string(), stamp)]);
        let check = |here, before, now: Files| plan(here, before).proof("D/a", &now);
        // A complete download of a stopped sync.
        assert_eq!(check((5, s), None, online((5, s + 1))), Proof::Online);
        assert_eq!(check((5, s), None, Files::new()), Proof::Upload);
        // Changed here, not online.
        assert_eq!(
            check((6, 9 * s), Some((5, s)), online((5, s))),
            Proof::Upload
        );
        // Changed on both sides, or an unknown state.
        assert_eq!(
            check((6, 9 * s), Some((5, s)), online((7, 4 * s))),
            Proof::Conflict
        );
        assert_eq!(check((6, 9 * s), None, online((5, s))), Proof::Conflict);
        // The same size, but a different time.
        assert_eq!(check((5, 9 * s), None, online((5, s))), Proof::Conflict);
        let mut p = plan((5, s), None);
        p.times = false;
        assert_eq!(p.proof("D/a", &online((5, s))), Proof::Conflict);
    }

    #[test]
    fn the_rest_of_a_download_is_not_a_file() {
        assert_eq!(partial_of("D/a.pdf.0a1b2c3d.partial"), Some("D/a.pdf"));
        assert_eq!(partial_of("D/a.partial"), None);
        assert_eq!(partial_of("D/a.homework.partial"), None);
    }

    #[test]
    fn a_folder_that_stays_keeps_its_files() {
        let r = [removed("DD", &["DD/Sierra"])];
        assert!(folder_of(&r, "DD/Delta/a").is_some());
        assert!(folder_of(&r, "DD/Sierra/a").is_none());
        assert!(folder_of(&r, "DD/Sierra 2/a").is_some());
        assert!(folder_of(&r, "DD2/a").is_none());
    }

    #[test]
    fn the_lists_forget_only_the_folders_that_go() {
        let dir = std::env::temp_dir().join(format!("dc-free-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let text = "# bisync listing v1 from 2026-12-13T02:56:06.502327000+0000\n\
            -        5 - - 2026-12-01T23:02:32.000000000+0000 \"DD/Delta/a \\\"b\\\".txt\"\n\
            -        5 - - 2026-12-01T23:02:32.000000000+0000 \"DD/Sierra/Técnico.txt\"\n\
            -        5 - - 2026-12-01T23:02:32.000000000+0000 \"root.txt\"\n\
            d       -1 - - 2026-12-13T01:40:25.766361403+0000 \"DD\"\n\
            d       -1 - - 2026-12-13T01:40:25.766361403+0000 \"DD/Delta\"\n\
            d       -1 - - 2026-12-13T01:40:25.766361403+0000 \"DD/Sierra\"\n";
        for side in ["path1", "path2"] {
            fs::write(dir.join(format!("s.{side}.lst-old")), text).unwrap();
        }
        let [here, online] = read_lists(&dir, "s").unwrap();
        assert_eq!(here, online);
        assert_eq!(here.len(), 3);
        assert_eq!(here["DD/Delta/a \"b\".txt"].0, 5);
        assert_eq!(here["root.txt"].1 % 1_000_000_000, 0);
        let a = Account {
            pinned: ["DD/Sierra".to_string()].into(),
            ..Account::default()
        };
        forget(&dir, "s", &a).unwrap();
        for file in ["s.path1.lst", "s.path2.lst", "s.path1.lst-old"] {
            let left = fs::read_to_string(dir.join(file)).unwrap();
            assert!(!left.contains("Delta"));
            assert_eq!(left.lines().count(), 5, "{left}");
        }
        // A line that DriveCraft does not know: nothing changes.
        fs::write(dir.join("s.path1.lst"), "x\n").unwrap();
        assert!(forget(&dir, "s", &a).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_file_stays() {
        let dir = std::env::temp_dir().join(format!("dc-free-rm-{}", std::process::id()));
        for d in ["DD/Delta/Empty", "DD/Sierra"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        for f in ["DD/Delta/a", "DD/Delta/.DS_Store", "DD/Sierra/b"] {
            fs::write(dir.join(f), f).unwrap();
        }
        let folder = removed("DD", &["DD/Sierra"]);
        let a = Account {
            local_dir: dir.clone(),
            ..Account::default()
        };
        let all = vec![folder.clone()];
        let plan = Plan::new(&a, all.clone(), None);
        assert!(!plan.is_proved() && plan.is_current(&all));
        fs::write(dir.join("DD/Delta/new"), "new").unwrap();
        assert!(!plan.is_current(&all));
        assert!(plan.remove(&folder).is_err());
        assert!(dir.join("DD/Delta/new").exists() && !dir.join("DD/Delta/a").exists());
        fs::remove_file(dir.join("DD/Delta/new")).unwrap();
        plan.remove(&folder).unwrap();
        assert!(!dir.join("DD/Delta").exists());
        assert!(dir.join("DD/Sierra/b").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
