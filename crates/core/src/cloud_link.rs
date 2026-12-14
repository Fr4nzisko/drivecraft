//! The local folder of an account with files on demand.
//!
//! macOS keeps the files on demand in `~/Library/CloudStorage` and allows no
//! other place. So the folder that the user selected for the account becomes a
//! link to that location, as OneDrive does it: the folder then shows all files
//! of the account, and a file downloads only when a program opens it.
//!
//! Rules that protect the files:
//! - A folder with files never changes (`State::HasFiles`). Only system files
//!   (`snapshot::JUNK`) go, and the folder itself must be empty.
//! - `unlink` removes only a link to a location of DriveCraft, never a folder.
//! - The sync of the local folder never runs through the link:
//!   `check_local_dir` refuses each path in `CloudStorage`.

#[cfg(unix)]
use crate::snapshot::is_junk;
use std::fs;
use std::io;
use std::path::Path;

/// What the local folder of an account is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// It shows the files on demand.
    Linked,
    /// It has files of its own, so it stays as it is.
    HasFiles,
}

/// True for the location of a DriveCraft account: macOS makes the name from
/// the name of the app and the name of the account.
fn is_location(path: &Path, home: &Path) -> bool {
    let root = home.join("Library/CloudStorage");
    path.parent() == Some(&root)
        && path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("DriveCraft"))
}

/// True when `dir` is a link to a location of DriveCraft, also when that
/// location does not exist any more.
pub fn is_link(dir: &Path, home: &Path) -> bool {
    fs::read_link(dir).is_ok_and(|target| is_location(&target, home))
}

/// Makes `dir` a link to `location`.
#[cfg(unix)]
pub fn link(dir: &Path, location: &Path, home: &Path) -> io::Result<State> {
    if !is_location(location, home) {
        return Err(io::Error::other("not a location of DriveCraft"));
    }
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent() {
                fs::create_dir_all(parent)?;
            }
        }
        Err(e) => return Err(e),
        Ok(_) if is_link(dir, home) => {
            if fs::read_link(dir)? == location {
                return Ok(State::Linked);
            }
            fs::remove_file(dir)?;
        }
        Ok(m) if m.is_dir() => {
            let entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
            for e in &entries {
                if !is_junk(&e.file_name().to_string_lossy()) || !e.file_type()?.is_file() {
                    return Ok(State::HasFiles);
                }
            }
            for e in &entries {
                fs::remove_file(e.path())?;
            }
            // Not `remove_dir_all`: a file that comes now stays.
            match fs::remove_dir(dir) {
                Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {
                    return Ok(State::HasFiles);
                }
                done => done?,
            }
        }
        // A link of the user, or a file.
        Ok(_) => return Ok(State::HasFiles),
    }
    std::os::unix::fs::symlink(location, dir)?;
    Ok(State::Linked)
}

/// Removes the link of `link`. The files stay online and in their location.
/// Returns false when `dir` is no such link.
pub fn unlink(dir: &Path, home: &Path) -> io::Result<bool> {
    if !is_link(dir, home) {
        return Ok(false);
    }
    fs::remove_file(dir)?;
    Ok(true)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_a_folder_without_files_becomes_a_link() {
        let home = std::env::temp_dir().join("drivecraft-cloud-link");
        let _ = fs::remove_dir_all(&home);
        let cloud = home.join("Library/CloudStorage");
        let location = cloud.join("DriveCraft-OneDrive");
        fs::create_dir_all(&location).unwrap();
        fs::write(location.join("online.txt"), "1").unwrap();
        let dir = home.join("Files/OneDrive");

        // A missing folder, two times.
        assert_eq!(link(&dir, &location, &home).unwrap(), State::Linked);
        assert_eq!(link(&dir, &location, &home).unwrap(), State::Linked);
        assert!(dir.join("online.txt").exists());
        // A different name of the account.
        let renamed = cloud.join("DriveCraft-Work");
        assert_eq!(link(&dir, &renamed, &home).unwrap(), State::Linked);
        assert!(is_link(&dir, &home), "also when the location is missing");
        assert!(unlink(&dir, &home).unwrap());
        assert!(!unlink(&dir, &home).unwrap());
        assert!(location.join("online.txt").exists());

        // A folder with a file, or with a folder, stays.
        fs::create_dir_all(dir.join("Sub")).unwrap();
        fs::write(dir.join(".DS_Store"), "x").unwrap();
        assert_eq!(link(&dir, &location, &home).unwrap(), State::HasFiles);
        assert!(dir.join(".DS_Store").exists() && dir.join("Sub").exists());
        assert!(!unlink(&dir, &home).unwrap());
        fs::remove_dir(dir.join("Sub")).unwrap();
        // Only a system file: it becomes a link.
        assert_eq!(link(&dir, &location, &home).unwrap(), State::Linked);
        unlink(&dir, &home).unwrap();

        // A link of the user stays, and so does the location of another app.
        let other = cloud.join("OneDrive-Personal");
        std::os::unix::fs::symlink(&other, &dir).unwrap();
        assert_eq!(link(&dir, &location, &home).unwrap(), State::HasFiles);
        assert!(!unlink(&dir, &home).unwrap());
        assert!(link(&home.join("New"), &other, &home).is_err());
        let _ = fs::remove_dir_all(&home);
    }
}
