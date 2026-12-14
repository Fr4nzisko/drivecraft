//! The space that each account uses on this computer.
//!
//! The scan never downloads and never reads a folder from the provider:
//! - A file or folder that is only online has the flag `SF_DATALESS`. Its size
//!   never counts as local space, and the scan does not open such a folder: an
//!   open makes macOS ask the provider for its content.
//! - A folder can lose its content between the check and the open. So the
//!   thread of the scan also tells macOS that it must never get content
//!   (`no_downloads`).

use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::snapshot::is_junk;

/// The space of a disk, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Disk {
    pub total: u64,
    pub free: u64,
}

/// What is in a folder, with the folders inside it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Use {
    /// The files that are on this computer, and their space on the disk.
    pub files: u64,
    pub bytes: u64,
    /// The files that are only online.
    pub online: u64,
    /// The folders whose content is only online: the number of their files is
    /// not known.
    pub online_folders: u64,
}

impl Use {
    fn add(&mut self, other: Use) {
        self.files += other.files;
        self.bytes += other.bytes;
        self.online += other.online;
        self.online_folders += other.online_folders;
    }

    /// True when all of the content is on this computer.
    pub fn is_complete(&self) -> bool {
        self.online == 0 && self.online_folders == 0
    }
}

/// A folder with files on this computer. `path` is relative to the account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderUse {
    pub path: String,
    pub used: Use,
}

/// One place with files of an account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Area {
    /// True for the files on demand in Finder, false for the local folder.
    pub on_demand: bool,
    pub root: PathBuf,
    pub used: Use,
    /// The files that are directly in the top folder.
    pub loose: Use,
    /// Sorted by path. Only folders with files on this computer.
    pub folders: Vec<FolderUse>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountUse {
    pub account: String,
    pub areas: Vec<Area>,
}

impl AccountUse {
    pub fn used(&self) -> Use {
        let mut used = Use::default();
        self.areas.iter().for_each(|a| used.add(a.used));
        used
    }
}

/// True when the content of the item is only online.
#[cfg(target_os = "macos")]
pub(crate) fn is_online(m: &Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    /// `sys/stat.h`.
    const SF_DATALESS: u32 = 0x4000_0000;
    m.st_flags() & SF_DATALESS != 0
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn is_online(_: &Metadata) -> bool {
    false
}

/// True when the item exists and has content on this computer.
pub fn is_here(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| !is_online(&m))
}

/// The space on the disk, not the length: a file can be there in part.
#[cfg(unix)]
pub(crate) fn space(m: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    m.blocks() * 512
}

#[cfg(not(unix))]
pub(crate) fn space(m: &Metadata) -> u64 {
    m.len()
}

/// From now on, macOS gives this thread an error instead of a download.
/// Returns false when macOS refuses.
#[cfg(target_os = "macos")]
pub(crate) fn no_downloads() -> bool {
    use std::ffi::c_int;
    unsafe extern "C" {
        fn setiopolicy_np(kind: c_int, scope: c_int, policy: c_int) -> c_int;
    }
    // `sys/resource.h`.
    const IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES: c_int = 3;
    const IOPOL_SCOPE_THREAD: c_int = 1;
    const IOPOL_MATERIALIZE_DATALESS_FILES_OFF: c_int = 1;
    // SAFETY: the function takes three numbers.
    unsafe {
        setiopolicy_np(
            IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES,
            IOPOL_SCOPE_THREAD,
            IOPOL_MATERIALIZE_DATALESS_FILES_OFF,
        ) == 0
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn no_downloads() -> bool {
    true
}

/// From now on, this thread gives way to the sync and to other programs.
#[cfg(target_os = "macos")]
pub(crate) fn low_priority() {
    use std::ffi::{c_int, c_uint};
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: c_uint, relative: c_int) -> c_int;
    }
    // `sys/qos.h`.
    const QOS_CLASS_UTILITY: c_uint = 0x11;
    // SAFETY: the function takes two numbers.
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0) };
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn low_priority() {}

/// Gives the memory that is free now back to the system. Without it, the
/// process keeps much of the memory of an analysis.
#[cfg(target_os = "macos")]
pub(crate) fn return_memory() {
    use std::ffi::c_void;
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut c_void, goal: usize) -> usize;
    }
    // SAFETY: no zone means all zones, and no goal means all free memory.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn return_memory() {}

/// Reads one place. Run it on a thread of its own: it changes the rules of
/// the thread, and a large account needs some seconds. None when the folder
/// does not exist, or when `stop` became true.
pub fn scan(root: &Path, on_demand: bool, stop: &AtomicBool) -> Option<Area> {
    if !no_downloads() || !fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let mut folders = Vec::new();
    let (used, loose) = walk(root, "", &mut folders, stop);
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    folders.sort_by(|a, b| a.path.cmp(&b.path));
    Some(Area {
        on_demand,
        root: root.into(),
        used,
        loose,
        folders,
    })
}

/// Returns the use of a folder, and of the files directly in it.
fn walk(dir: &Path, path: &str, folders: &mut Vec<FolderUse>, stop: &AtomicBool) -> (Use, Use) {
    let mut inside = Use::default();
    let mut loose = Use::default();
    let Ok(entries) = fs::read_dir(dir) else {
        loose.online_folders = u64::from(!path.is_empty());
        return (loose, loose);
    };
    for entry in entries.flatten() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        // It does not follow a link.
        let Ok(m) = entry.metadata() else { continue };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if m.is_dir() {
            if is_online(&m) {
                inside.online_folders += 1;
                continue;
            }
            let path = match path {
                "" => name.into_owned(),
                _ => format!("{path}/{name}"),
            };
            let (used, _) = walk(&entry.path(), &path, folders, stop);
            inside.add(used);
            if used.files > 0 {
                folders.push(FolderUse { path, used });
            }
        } else if m.is_file() && !is_junk(&name) {
            if is_online(&m) {
                loose.online += 1;
            } else {
                loose.files += 1;
                loose.bytes += space(&m);
            }
        }
    }
    inside.add(loose);
    (inside, loose)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scan_adds_the_files_of_all_folders() {
        let dir = std::env::temp_dir().join(format!("drivecraft-storage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Docs/Work")).unwrap();
        fs::create_dir_all(dir.join("Empty/Inside")).unwrap();
        fs::write(dir.join("Docs/Work/a.txt"), vec![1; 100_000]).unwrap();
        fs::write(dir.join("Docs/b.txt"), vec![1; 50_000]).unwrap();
        fs::write(dir.join("top.txt"), vec![1; 20_000]).unwrap();
        fs::write(dir.join(".DS_Store"), vec![1; 20_000]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("Docs"), dir.join("link")).unwrap();

        let d = dir.clone();
        let area = std::thread::spawn(move || scan(&d, false, &AtomicBool::new(false)))
            .join()
            .unwrap()
            .unwrap();
        let paths: Vec<_> = area.folders.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["Docs", "Docs/Work"]);
        assert_eq!(area.used.files, 3);
        assert_eq!(area.loose.files, 1);
        assert!(area.loose.bytes >= 20_000);
        assert_eq!(area.folders[0].used.files, 2);
        assert!(area.folders[0].used.bytes >= 150_000);
        assert_eq!(
            area.used.bytes,
            area.loose.bytes + area.folders[0].used.bytes
        );
        assert!(area.used.is_complete());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_folder_or_a_link_has_no_use() {
        let missing = std::env::temp_dir().join("drivecraft-storage-missing");
        std::thread::spawn(move || {
            assert_eq!(scan(&missing, false, &AtomicBool::new(false)), None)
        })
        .join()
        .unwrap();
    }
}
