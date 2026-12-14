//! The analysis of the whole disk for the Storage page: what each category
//! uses, the large folders and files, and the data that belongs to OneDrive.
//!
//! - It counts the blocks on the disk, not the length of a file. A file that
//!   is only online has no blocks, and its folder stays closed (`storage.rs`).
//! - Each block counts one time: a file with more hard links counts once, and
//!   of the copies that share their blocks (APFS clones) only the one with
//!   the first path counts in full.
//! - Each folder belongs to one category. A folder inside a different category
//!   (for example `~/Library/Developer`) does not count in the folder above.
//! - It only reads names and sizes. It never changes, opens, or sends a file.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime};

use crate::storage::{is_online, low_priority, no_downloads, space};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Applications,
    Documents,
    Photos,
    Downloads,
    OneDrive,
    Developer,
    Trash,
    /// The files of macOS itself, on volumes of their own.
    MacOs,
    System,
    Other,
}

/// What is in a folder, without the folders of other categories.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sum {
    /// The files with content on the disk, their blocks, and their length.
    pub files: u64,
    pub bytes: u64,
    pub length: u64,
    /// The files that are only online, and their length.
    pub online: u64,
    pub online_length: u64,
    /// The folders that are only online: their content is not known.
    pub online_folders: u64,
}

impl Sum {
    pub fn add(&mut self, other: Sum) {
        self.files += other.files;
        self.bytes += other.bytes;
        self.length += other.length;
        self.online += other.online;
        self.online_length += other.online_length;
        self.online_folders += other.online_folders;
    }
}

/// The top folder of a part of a category.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    pub path: PathBuf,
    pub kind: Kind,
    pub sum: Sum,
}

/// Data of a OneDrive app that is not a file of the user. It counts in
/// `Kind::System`, as macOS does it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Related {
    pub path: PathBuf,
    pub sum: Sum,
    /// The bytes of `sum` in caches, logs, and temporary folders.
    pub cache: u64,
}

/// A file or a folder in the explorer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub is_dir: bool,
    /// The content is only online.
    pub online: bool,
    /// `bytes` and `length` of a folder are None when it is small.
    pub bytes: Option<u64>,
    pub length: Option<u64>,
    /// The files of a folder that are only online.
    pub online_files: u64,
    /// Seconds since 1970.
    pub modified: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Seconds since 1970.
    pub at: i64,
    pub kinds: BTreeMap<Kind, Sum>,
    pub roots: Vec<Root>,
    /// The folders of `KEPT_SIZE` or more.
    folders: HashMap<PathBuf, Sum>,
    /// The files that use most space, the largest first.
    pub largest: Vec<Entry>,
    pub related: Vec<Related>,
    /// The folders that the system did not let DriveCraft read.
    pub unreadable: Vec<PathBuf>,
}

/// Smaller folders are not in the report: it would get too large.
const KEPT_SIZE: u64 = 1 << 20;
const LARGEST: usize = 300;
const THREADS: usize = 4;
const DATA: &str = "/System/Volumes/Data";

/// The places that the analysis reads, and what they are.
pub struct Places {
    pub home: PathBuf,
    /// The folders with the files of the OneDrive accounts.
    pub accounts: Vec<PathBuf>,
}

/// True for the name of a folder with temporary data.
fn is_cache(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let name = name.to_lowercase();
    matches!(&*name, "caches" | "httpstorages" | "tmp") || name.ends_with("logs")
}

/// Folders of developer tools in the home folder.
const DEVELOPER: &[&str] = &[
    ".android",
    ".cargo",
    ".docker",
    ".gradle",
    ".m2",
    ".npm",
    ".nvm",
    ".pyenv",
    ".rustup",
    ".swiftpm",
    "go",
    "Library/Developer",
];

impl Places {
    /// The category of a folder: its own, or the one of the folder above.
    fn kind(&self, path: &Path, above: Kind) -> Kind {
        if self.accounts.iter().any(|a| a == path) {
            return Kind::OneDrive;
        }
        let Ok(inside) = path.strip_prefix(&self.home) else {
            return match path.to_str() {
                Some("/Applications") => Kind::Applications,
                Some("/Library/Developer" | "/opt/homebrew") => Kind::Developer,
                Some("/Users") => Kind::Other,
                _ => above,
            };
        };
        // The names below use "/", also on Windows.
        let inside = inside
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        // Microsoft OneDrive and its old copies, for example
        // "OneDrive-Personal (2026-01-31 10:00 AM)".
        let name = inside
            .strip_prefix("Library/CloudStorage/")
            .unwrap_or(&inside);
        if name.starts_with("OneDrive") && !name.contains('/') {
            return Kind::OneDrive;
        }
        if DEVELOPER.contains(&&*inside) {
            return Kind::Developer;
        }
        match &*inside {
            "" => Kind::Other,
            "Applications" => Kind::Applications,
            "Documents" | "Desktop" | "Library/Mobile Documents" | "Library/CloudStorage" => {
                Kind::Documents
            }
            "Downloads" => Kind::Downloads,
            "Pictures" => Kind::Photos,
            ".Trash" => Kind::Trash,
            "Library" => Kind::System,
            hidden if hidden.starts_with('.') && !hidden.contains('/') => Kind::System,
            _ => above,
        }
    }

    /// True for a folder with data of a OneDrive app.
    fn is_related(&self, path: &Path) -> bool {
        let Ok(inside) = path.strip_prefix(self.home.join("Library")) else {
            return false;
        };
        let mut parts = inside.iter();
        let name = parts.nth(1).map(|n| n.to_string_lossy().to_lowercase());
        parts.next().is_none()
            && name.is_some_and(|n| n.contains("onedrive") || n.contains("drivecraft"))
            && !inside.starts_with("CloudStorage")
    }

    /// Where the analysis starts.
    fn starts(&self) -> Vec<(PathBuf, Kind)> {
        if !cfg!(target_os = "macos") {
            return vec![(self.home.clone(), Kind::Other)];
        }
        let Ok(entries) = fs::read_dir(DATA) else {
            return vec![(self.home.clone(), Kind::Other)];
        };
        entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| {
                // macOS shows most of these folders also at "/".
                let short = Path::new("/").join(e.file_name());
                let path = if same_item(&short, &e.path()) {
                    short
                } else {
                    e.path()
                };
                let kind = self.kind(&path, Kind::System);
                (path, kind)
            })
            .collect()
    }
}

#[cfg(unix)]
fn id(m: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}

#[cfg(not(unix))]
fn id(_: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

fn same_item(a: &Path, b: &Path) -> bool {
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => id(&a) == id(&b),
        _ => false,
    }
}

fn modified(m: &fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64)
}

/// A file that has blocks in common with other files. After the scan, the
/// first path gets the common blocks. The threads find the files in a
/// different order each time, so the first one that they find must not get
/// them: the categories would change with each analysis.
struct Shared {
    file: Entry,
    /// The number that all hard links of the file have.
    link: Option<(u64, u64)>,
    /// The number that all copies with the same blocks have, and the blocks
    /// that only this file has.
    clone: Option<(u64, u64)>,
    /// The blocks that the scan counted.
    counted: u64,
}

impl Shared {
    /// None when the file has all its blocks for itself.
    fn new(file: &Entry, m: &fs::Metadata) -> Option<Shared> {
        #[cfg(unix)]
        let links = std::os::unix::fs::MetadataExt::nlink(m);
        #[cfg(not(unix))]
        let links = 1;
        let bytes = space(m);
        // A small file has no effect on the result, and the question to
        // macOS takes time.
        let clone = (bytes >= 16 * 1024)
            .then(|| clone_of(&file.path))
            .flatten()
            .map(|(family, own)| (family, own.min(bytes)));
        let link = (links > 1).then(|| id(m));
        if link.is_none() && clone.is_none() {
            return None;
        }
        Some(Shared {
            file: file.clone(),
            link,
            clone,
            counted: match link {
                Some(_) => 0,
                None => clone.map_or(bytes, |(_, own)| own),
            },
        })
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// For a file that can share its blocks with a copy: the number that all
/// copies have, and the blocks that only this file has.
#[cfg(target_os = "macos")]
fn clone_of(path: &Path) -> Option<(u64, u64)> {
    use std::ffi::{CString, c_char, c_int, c_ulong, c_void};
    use std::os::unix::ffi::OsStrExt;
    #[repr(C)]
    #[derive(Default)]
    struct AttrList {
        count: u16,
        reserved: u16,
        common: u32,
        volume: u32,
        dir: u32,
        file: u32,
        fork: u32,
    }
    unsafe extern "C" {
        fn getattrlist(
            path: *const c_char,
            list: *mut c_void,
            buffer: *mut c_void,
            size: usize,
            options: c_ulong,
        ) -> c_int;
    }
    // `sys/attr.h`.
    const PRIVATE_SIZE: u32 = 0x8;
    const CLONE_ID: u32 = 0x100;
    const EXT_FLAGS: u32 = 0x200;
    const NO_FOLLOW_AND_EXTENDED: c_ulong = 0x1 | 0x20;
    const MAY_SHARE_BLOCKS: u64 = 0x1;
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let ask = |fork: u32| -> Option<[u8; 32]> {
        let mut list = AttrList {
            count: 5,
            fork,
            ..AttrList::default()
        };
        let mut buffer = [0u8; 32];
        // SAFETY: the list and the buffer live during the call, and macOS
        // writes at most `size` bytes.
        let result = unsafe {
            getattrlist(
                path.as_ptr(),
                (&raw mut list).cast(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                NO_FOLLOW_AND_EXTENDED,
            )
        };
        (result == 0).then_some(buffer)
    };
    // The answer starts with its length (4 bytes).
    let number = |b: &[u8; 32], at: usize| u64::from_ne_bytes(b[at..at + 8].try_into().unwrap());
    let flags = ask(CLONE_ID | EXT_FLAGS)?;
    if number(&flags, 12) & MAY_SHARE_BLOCKS == 0 {
        return None;
    }
    Some((number(&flags, 4), number(&ask(PRIVATE_SIZE)?, 4)))
}

#[cfg(not(target_os = "macos"))]
fn clone_of(_: &Path) -> Option<(u64, u64)> {
    None
}

/// What one thread found.
#[derive(Default)]
struct Found {
    /// Each folder with the files directly in it.
    folders: Vec<(PathBuf, Kind, Sum)>,
    largest: Vec<Entry>,
    shared: Vec<Shared>,
    unreadable: Vec<PathBuf>,
}

impl Found {
    /// Gives the common blocks to one file of each group. The result is the
    /// additional space of the folders with these files.
    fn share(&mut self) -> HashMap<PathBuf, Sum> {
        let mut shared = std::mem::take(&mut self.shared);
        shared.sort_by(|a, b| a.file.path.cmp(&b.file.path));
        let mut links = HashSet::new();
        let mut clones = HashSet::new();
        let mut folders: HashMap<PathBuf, Sum> = HashMap::new();
        let mut larger = HashMap::new();
        for Shared {
            mut file,
            link,
            clone,
            counted,
        } in shared
        {
            // The same file has a place already.
            if link.is_some_and(|link| !links.insert(link)) {
                continue;
            }
            let bytes = match clone {
                Some((family, own)) if !clones.insert(family) => own,
                _ => file.bytes.unwrap_or(0),
            };
            if bytes <= counted {
                continue;
            }
            if let Some(dir) = file.path.parent() {
                folders.entry(dir.to_path_buf()).or_default().bytes += bytes - counted;
            }
            if bytes >= KEPT_SIZE {
                file.bytes = Some(bytes);
                larger.insert(file.path.clone(), file);
            }
        }
        // A file can be in the list with only its own blocks.
        self.largest.retain(|e| !larger.contains_key(&e.path));
        self.largest.extend(larger.into_values());
        self.keep_largest();
        folders
    }

    fn keep_largest(&mut self) {
        self.largest.sort_by_key(|a| std::cmp::Reverse(a.bytes));
        self.largest.truncate(LARGEST);
    }
}

struct Scan<'a> {
    places: &'a Places,
    devices: HashSet<u64>,
    open: Mutex<Vec<(PathBuf, Kind)>>,
    /// The folders that wait or that a thread reads.
    left: AtomicUsize,
    files: AtomicU64,
    stop: &'a AtomicBool,
}

impl Scan<'_> {
    fn work(&self) -> Found {
        let mut found = Found::default();
        if !no_downloads() {
            return found;
        }
        low_priority();
        while self.left.load(Ordering::Acquire) > 0 && !self.stop.load(Ordering::Relaxed) {
            let Some((dir, kind)) = lock(&self.open).pop() else {
                thread::sleep(Duration::from_millis(1));
                continue;
            };
            self.read(dir, kind, &mut found);
            self.left.fetch_sub(1, Ordering::Release);
        }
        found.keep_largest();
        found
    }

    fn read(&self, dir: PathBuf, kind: Kind, found: &mut Found) {
        let Ok(entries) = fs::read_dir(&dir) else {
            found.unreadable.push(dir);
            return;
        };
        let mut sum = Sum::default();
        let mut inside = Vec::new();
        for e in entries.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                if is_online(&m) {
                    sum.online_folders += 1;
                } else if self.devices.contains(&id(&m).0) {
                    let path = e.path();
                    let kind = self.places.kind(&path, kind);
                    inside.push((path, kind));
                }
            } else if m.is_file() {
                if is_online(&m) {
                    sum.online += 1;
                    sum.online_length += m.len();
                    continue;
                }
                let path = e.path();
                let mut file = Entry {
                    path,
                    is_dir: false,
                    online: false,
                    bytes: Some(space(&m)),
                    length: Some(m.len()),
                    online_files: 0,
                    modified: modified(&m),
                };
                let mut bytes = space(&m);
                if let Some(shared) = Shared::new(&file, &m) {
                    bytes = shared.counted;
                    file.bytes = Some(bytes);
                    found.shared.push(shared);
                }
                sum.files += 1;
                sum.bytes += bytes;
                sum.length += m.len();
                if bytes >= KEPT_SIZE {
                    found.largest.push(file);
                    if found.largest.len() > LARGEST * 8 {
                        found.keep_largest();
                    }
                }
            }
        }
        self.files
            .fetch_add(sum.files + sum.online, Ordering::Relaxed);
        found.folders.push((dir, kind, sum));
        self.left.fetch_add(inside.len(), Ordering::Release);
        lock(&self.open).extend(inside);
    }
}

/// Reads the disk. `progress` gets the number of files now and then. None
/// when `stop` became true.
pub fn analyse(places: &Places, stop: &AtomicBool, progress: impl Fn(u64)) -> Option<Report> {
    let starts = places.starts();
    analyse_folders(places, starts, stop, progress)
}

fn analyse_folders(
    places: &Places,
    starts: Vec<(PathBuf, Kind)>,
    stop: &AtomicBool,
    progress: impl Fn(u64),
) -> Option<Report> {
    let devices = starts
        .iter()
        .filter_map(|(p, _)| fs::symlink_metadata(p).ok())
        .map(|m| id(&m).0)
        .collect();
    let tops: HashSet<PathBuf> = starts.iter().map(|(p, _)| p.clone()).collect();
    let scan = Scan {
        places,
        devices,
        left: AtomicUsize::new(starts.len()),
        open: Mutex::new(starts),
        files: AtomicU64::new(0),
        stop,
    };
    let found: Vec<Found> = thread::scope(|s| {
        let threads: Vec<_> = (0..THREADS).map(|_| s.spawn(|| scan.work())).collect();
        while threads.iter().any(|t| !t.is_finished()) {
            thread::sleep(Duration::from_millis(250));
            progress(scan.files.load(Ordering::Relaxed));
        }
        threads.into_iter().filter_map(|t| t.join().ok()).collect()
    });
    if stop.load(Ordering::Relaxed) || found.len() < THREADS {
        return None;
    }
    Some(report(places, &tops, found))
}

fn report(places: &Places, tops: &HashSet<PathBuf>, found: Vec<Found>) -> Report {
    let mut all = Found::default();
    for f in found {
        all.folders.extend(f.folders);
        all.largest.extend(f.largest);
        all.shared.extend(f.shared);
        all.unreadable.extend(f.unreadable);
    }
    let shared = all.share();
    all.unreadable.sort();
    let mut report = Report {
        at: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64),
        largest: all.largest,
        unreadable: all.unreadable,
        ..Report::default()
    };
    // The deepest folders first: each one then adds its total to the folder
    // above it, if both have the same category.
    let mut folders = all.folders;
    folders.sort_by_cached_key(|(path, ..)| std::cmp::Reverse(path.components().count()));
    // Borrowed paths: a disk can have hundreds of thousands of folders.
    let kinds: HashMap<&Path, Kind> = folders.iter().map(|(p, k, _)| (p.as_path(), *k)).collect();
    let mut totals: HashMap<&Path, Sum> = HashMap::new();
    let mut caches: Vec<(PathBuf, u64)> = Vec::new();
    for (path, kind, own) in &folders {
        let (path, kind) = (path.as_path(), *kind);
        let mut sum = totals.remove(path).unwrap_or_default();
        sum.add(*own);
        if let Some(shared) = shared.get(path) {
            sum.add(*shared);
        }
        if is_cache(path) && sum.bytes > 0 {
            caches.push((path.to_path_buf(), sum.bytes));
        }
        if places.is_related(path) && sum.files > 0 {
            report.related.push(Related {
                cache: 0,
                path: path.to_path_buf(),
                sum,
            });
        }
        let above = path.parent().filter(|_| !tops.contains(path));
        match above.filter(|p| kinds.get(p) == Some(&kind)) {
            Some(above) => totals.entry(above).or_default().add(sum),
            None => {
                report.kinds.entry(kind).or_default().add(sum);
                report.roots.push(Root {
                    path: path.to_path_buf(),
                    kind,
                    sum,
                });
            }
        }
        if sum.bytes >= KEPT_SIZE || sum.online_length >= KEPT_SIZE {
            report.folders.insert(path.to_path_buf(), sum);
        }
    }
    report.roots.sort_by_key(|a| std::cmp::Reverse(a.sum.bytes));
    for r in &mut report.related {
        // A cache in a different cache counts one time.
        let in_cache = |p: &Path| {
            let above = p.ancestors().skip(1);
            above.take_while(|a| a.starts_with(&r.path)).any(is_cache)
        };
        r.cache = if r.path.parent().is_some_and(is_cache) {
            r.sum.bytes
        } else {
            let inside = caches.iter().filter(|(p, _)| p.starts_with(&r.path));
            inside.filter(|(p, _)| !in_cache(p)).map(|c| c.1).sum()
        };
    }
    report
        .related
        .sort_by_key(|a| std::cmp::Reverse(a.sum.bytes));
    report
}

impl Report {
    pub fn folder(&self, path: &Path) -> Option<Sum> {
        self.folders.get(path).copied()
    }

    /// What is in a folder now. The folders of other categories are not in
    /// the list. It opens no folder that is only online.
    pub fn list(&self, dir: &Path) -> std::io::Result<Vec<Entry>> {
        no_downloads();
        if is_online(&fs::symlink_metadata(dir)?) {
            return Ok(Vec::new());
        }
        let roots: HashSet<&Path> = self.roots.iter().map(|r| r.path.as_path()).collect();
        let mut list = Vec::new();
        for e in fs::read_dir(dir)?.flatten() {
            let Ok(m) = e.metadata() else { continue };
            let path = e.path();
            if roots.contains(path.as_path()) || !(m.is_dir() || m.is_file()) {
                continue;
            }
            let online = is_online(&m);
            let (bytes, length, online_files) = if m.is_file() {
                let bytes = if online { 0 } else { space(&m) };
                (Some(bytes), Some(m.len()), 0)
            } else if online {
                (Some(0), None, 0)
            } else {
                match self.folder(&path) {
                    Some(s) => (Some(s.bytes), Some(s.length + s.online_length), s.online),
                    None => (None, None, 0),
                }
            };
            list.push(Entry {
                path,
                is_dir: m.is_dir(),
                online,
                bytes,
                length,
                online_files,
                modified: modified(&m),
            });
        }
        Ok(list)
    }

    /// The space of the system volumes of macOS, and of its swap files.
    /// The other numbers come from the files; these volumes are not readable.
    #[cfg(target_os = "macos")]
    pub fn add_volumes(&mut self) {
        use std::process::{Command, Stdio};
        let read = || -> Option<serde_json::Value> {
            let list = Command::new("/usr/sbin/diskutil")
                .args(["apfs", "list", "-plist"])
                .stdout(Stdio::piped())
                .spawn()
                .ok()?;
            let json = Command::new("/usr/bin/plutil")
                .args(["-convert", "json", "-o", "-", "-"])
                .stdin(list.stdout?)
                .output()
                .ok()?;
            serde_json::from_slice(&json.stdout).ok()
        };
        let Some(v) = read() else { return };
        for (kind, name, bytes) in volumes(&v) {
            let sum = Sum {
                bytes,
                ..Sum::default()
            };
            self.kinds.entry(kind).or_default().add(sum);
            self.roots.push(Root {
                path: name.into(),
                kind,
                sum,
            });
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn add_volumes(&mut self) {}
}

/// The volumes of macOS in the container with the user data.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn volumes(v: &serde_json::Value) -> Vec<(Kind, String, u64)> {
    let role = |v: &serde_json::Value| v["Roles"][0].as_str().unwrap_or("").to_string();
    let containers = v["Containers"].as_array().into_iter().flatten();
    containers
        .filter_map(|c| c["Volumes"].as_array())
        .find(|volumes| {
            let has = |r: &str| volumes.iter().any(|v| role(v) == r);
            has("System") && has("Data")
        })
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let bytes = v["CapacityInUse"].as_u64()?;
            let kind = match role(v).as_str() {
                "System" | "Preboot" | "Recovery" | "Update" => Kind::MacOs,
                "VM" => Kind::System,
                _ => return None,
            };
            Some((kind, v["Name"].as_str()?.to_string(), bytes))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("drivecraft-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: PathBuf, size: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![7; size]).unwrap();
    }

    const MB: usize = 1 << 20;

    #[test]
    fn each_file_counts_in_one_category() {
        let home = test_dir("disk");
        write(home.join("Documents/a.pdf"), 2 * MB);
        write(home.join("Library/Caches/com.microsoft.OneDrive/c"), 3 * MB);
        write(
            home.join("Library/Containers/com.microsoft.OneDrive-mac/d"),
            MB,
        );
        write(
            home.join("Library/Containers/com.microsoft.OneDrive-mac/Data/tmp/Logs/e"),
            MB,
        );
        write(home.join("Library/Developer/x"), 4 * MB);
        write(
            home.join("Library/CloudStorage/DriveCraft-OneDrive/Docs/b.pdf"),
            5 * MB,
        );
        write(home.join(".Trash/old"), MB);
        write(home.join("Movies/film.mov"), 6 * MB);
        let places = Places {
            accounts: vec![home.join("Library/CloudStorage/DriveCraft-OneDrive")],
            home: home.clone(),
        };
        let stop = AtomicBool::new(false);
        let starts = vec![(home.clone(), Kind::Other)];
        let r = analyse_folders(&places, starts, &stop, |_| {}).unwrap();
        let mb = |kind| r.kinds[&kind].bytes / MB as u64;
        assert_eq!(mb(Kind::Documents), 2);
        assert_eq!(mb(Kind::System), 5);
        assert_eq!(mb(Kind::Developer), 4);
        assert_eq!(mb(Kind::OneDrive), 5);
        assert_eq!(mb(Kind::Trash), 1);
        assert_eq!(mb(Kind::Other), 6);
        assert_eq!(
            r.folder(&home.join("Library")).unwrap().bytes / MB as u64,
            5
        );

        let related: Vec<_> = r
            .related
            .iter()
            .map(|r| (r.sum.bytes / MB as u64, r.cache / MB as u64))
            .collect();
        assert_eq!(related, [(3, 3), (2, 1)]);

        assert_eq!(r.largest[0].path, home.join("Movies/film.mov"));
        // The categories inside the home folder have their own lists.
        let list = r.list(&home).unwrap();
        let names: Vec<_> = list.iter().map(|e| e.path.file_name().unwrap()).collect();
        assert_eq!(names, ["Movies"]);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn a_hard_link_and_a_clone_count_one_time() {
        let home = test_dir("links");
        write(home.join("a"), 2 * MB);
        fs::hard_link(home.join("a"), home.join("b")).unwrap();
        #[cfg(target_os = "macos")]
        {
            // `cp -c` makes a copy that shares its blocks.
            let done = std::process::Command::new("/bin/cp")
                .args(["-c", "a", "c"])
                .current_dir(&home)
                .status()
                .unwrap();
            assert!(done.success());
        }
        let places = Places {
            home: home.clone(),
            accounts: Vec::new(),
        };
        let stop = AtomicBool::new(false);
        let starts = vec![(home.clone(), Kind::Other)];
        let r = analyse_folders(&places, starts, &stop, |_| {}).unwrap();
        assert_eq!(r.kinds[&Kind::Other].bytes, 2 * MB as u64);
        assert_eq!(r.largest.len(), 1);
        assert_eq!(r.largest[0].path, home.join("a"));
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn the_first_path_gets_the_blocks_in_each_analysis() {
        let home = test_dir("order");
        write(home.join("Downloads/z"), 2 * MB);
        fs::create_dir_all(home.join("Documents")).unwrap();
        fs::hard_link(home.join("Downloads/z"), home.join("Documents/z")).unwrap();
        let places = Places {
            home: home.clone(),
            accounts: Vec::new(),
        };
        let stop = AtomicBool::new(false);
        for _ in 0..5 {
            let starts = vec![(home.clone(), Kind::Other)];
            let r = analyse_folders(&places, starts, &stop, |_| {}).unwrap();
            assert_eq!(r.kinds[&Kind::Documents].bytes, 2 * MB as u64);
            assert_eq!(r.kinds[&Kind::Downloads].bytes, 0);
        }
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_stopped_analysis_gives_no_report() {
        let home = test_dir("stop");
        write(home.join("a"), MB);
        let places = Places {
            home: home.clone(),
            accounts: Vec::new(),
        };
        let stop = AtomicBool::new(true);
        let starts = vec![(home.clone(), Kind::Other)];
        assert!(analyse_folders(&places, starts, &stop, |_| {}).is_none());
        let dir = home.clone();
        let area = thread::spawn(move || crate::storage::scan(&dir, true, &AtomicBool::new(true)));
        assert_eq!(area.join().unwrap(), None);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_volumes_of_macos_come_from_the_container_with_the_data() {
        let volume = |role: &str, bytes: u64| serde_json::json!({ "Name": role, "Roles": [role], "CapacityInUse": bytes });
        let v = serde_json::json!({ "Containers": [
            { "Volumes": [volume("Recovery", 9)] },
            { "Volumes": [volume("System", 1), volume("Data", 2), volume("VM", 3)] },
        ]});
        let found = volumes(&v);
        assert_eq!(
            found,
            [
                (Kind::MacOs, "System".to_string(), 1),
                (Kind::System, "VM".to_string(), 3)
            ]
        );
    }

    /// Reads a real folder: `DISK_TEST=<folder> cargo test disk_speed -- --ignored`.
    #[test]
    #[ignore = "reads a folder of this computer"]
    fn disk_speed() {
        let dir = PathBuf::from(std::env::var("DISK_TEST").unwrap());
        let places = Places {
            home: dir.clone(),
            accounts: Vec::new(),
        };
        let stop = AtomicBool::new(false);
        let start = std::time::Instant::now();
        let r = analyse_folders(&places, vec![(dir, Kind::Other)], &stop, |_| {}).unwrap();
        println!(
            "{:?} {:?} folders {}",
            start.elapsed(),
            r.kinds,
            r.folders.len()
        );
    }
}
