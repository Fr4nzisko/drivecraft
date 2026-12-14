//! The files of bisync: the file lists of each account (`*.path1.lst`,
//! `*.path2.lst`, their backups) and the lock file.
//!
//! DriveCraft gives bisync its own folder (`workdir`, `Settings::bisync_dir`).
//! Before, bisync used the default cache folder of rclone, which the user's
//! own rclone shares, and an uninstall could not remove the files.
//! `move_old_listings` moves the files of the DriveCraft accounts once.
//! Without them, bisync stops and asks for a resync, and for a provider
//! without modification times (`computer_wins`), a resync lets the local
//! copy win.

use std::fs;
use std::path::Path;
use std::time::SystemTime;

/// The base name of the bisync files of one account, as rclone makes it
/// (`bilib.SessionName`): the canonical local path, "..", and the canonical
/// remote (`Account::remote_fs`, for example "onedrive:" or
/// "s3:bucket/folder"). Example: `Users_me_DriveCraft_OneDrive..onedrive_`.
pub fn session_name(local_dir: &Path, remote_fs: &str) -> String {
    let local = local_dir.to_string_lossy();
    // rclone gives a Windows network folder \\server\share as \\?\UNC\server\share.
    let local = match local.strip_prefix(r"\\?\") {
        Some(rest) => rest.to_string(),
        None => match local.strip_prefix(r"\\") {
            Some(share) => format!(r"UNC\{share}"),
            None => local.to_string(),
        },
    };
    format!(
        "{}..{}",
        without_braces(canonical(&local)),
        without_braces(canonical(remote_fs))
    )
}

/// rclone's `bilib.StripHexString`: if the first `}` comes after the first
/// `{`, it removes the text from that `{` to that `}`.
fn without_braces(name: String) -> String {
    match (name.find('{'), name.find('}')) {
        (Some(open), Some(close)) if close > open => {
            format!("{}{}", &name[..open], &name[close + 1..])
        }
        _ => name,
    }
}

/// rclone's `bilib.CanonicalPath`: no separator at the start or the end, and
/// `_` for each white space, separator, `:`, `?`, and `*`.
fn canonical(path: &str) -> String {
    path.trim_matches(['\\', '/'])
        .chars()
        .map(|c| {
            if c.is_ascii_whitespace() || matches!(c, '\\' | '/' | ':' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// True when a bisync of `session` stopped with a critical error and left no
/// usable file lists. Then rclone renamed the lists to `*.lst-err` (rclone
/// v1.76 `cmd/bisync/operations.go`), and the next bisync stops with "must
/// run --resync". With backups (`*.lst-old`), `recover` uses them instead.
/// The files stay on disk, so this is also true after a restart.
pub fn aborted(dir: &Path, session: &str) -> bool {
    let file = |side: &str, ext: &str| dir.join(format!("{session}.{side}.{ext}"));
    let err = file("path1", "lst-err").exists() || file("path2", "lst-err").exists();
    let usable = |side: &str| file(side, "lst").exists() || file(side, "lst-old").exists();
    err && !(usable("path1") && usable("path2"))
}

/// True when the bisync of `session` has a lock file: a job runs, or a
/// job stopped without its end (`Engine::release_stale_lock`). A lock file
/// that DriveCraft cannot check counts as a lock.
pub fn locked(dir: &Path, session: &str) -> bool {
    !matches!(dir.join(format!("{session}.lck")).try_exists(), Ok(false))
}

/// Puts the lists of a stopped bisync aside, as bisync does after a critical
/// error, so that `recover` uses the backups of `back_up`. rclone does not
/// always do it: after a stop at the start of the copies, it can skip them
/// ("There was nothing to transfer") and report a success. Its new lists are
/// wrong then: the next sync brings deleted files back, and deletes a new file
/// that it did not copy (tested with v1.76.0).
pub fn discard(dir: &Path, session: &str) {
    for side in ["path1", "path2"] {
        let file = |ext: &str| dir.join(format!("{session}.{side}.{ext}"));
        let _ = fs::rename(file("lst"), file("lst-err"));
    }
}

/// Prepares the file lists of `session` for the end of its bisync by
/// `job/stop`. bisync handles a stop as a critical error: it puts its lists
/// aside, and without backups the next sync is a resync, which forgets the
/// deletes that did not sync yet. With backups (`*.lst-old`), `recover`
/// continues from them (tested with v1.76.0). bisync makes backups too, but
/// they are from before the last sync. The lists do not change during a
/// bisync, so here they are the state of the last good sync.
///
/// `started` is the start of the bisync: a list that is newer is from its end.
/// Then bisync writes its lists now, and this changes nothing. Returns true
/// when both backups are there.
pub fn back_up(dir: &Path, session: &str, started: SystemTime) -> bool {
    let file = |side: &str, ext: &str| dir.join(format!("{session}.{side}.{ext}"));
    let sides = ["path1", "path2"];
    let stable = || {
        sides.iter().all(|side| {
            fs::metadata(file(side, "lst"))
                .and_then(|m| m.modified())
                .is_ok_and(|time| time < started)
        })
    };
    let copied = stable()
        && sides
            .iter()
            .all(|side| fs::copy(file(side, "lst"), file(side, "lst-stop")).is_ok())
        && stable();
    let done = copied
        && sides
            .iter()
            .all(|side| fs::rename(file(side, "lst-stop"), file(side, "lst-old")).is_ok());
    if !done {
        for side in sides {
            let _ = fs::remove_file(file(side, "lst-stop"));
        }
    }
    done
}

/// True if `file` is a file of the session `session`.
fn belongs_to(file: &str, session: &str) -> bool {
    file.strip_prefix(session)
        .is_some_and(|rest| rest.starts_with('.'))
}

/// Moves the files of the sessions `sessions` from the bisync folder `old` to
/// the bisync folder `new`. The files of other sessions (the user's own
/// rclone) stay. Then `old` and its parent are removed if they are empty.
/// Returns the number of moved files.
pub fn move_old_listings(old: &Path, new: &Path, sessions: &[String]) -> usize {
    let Ok(entries) = fs::read_dir(old) else {
        return 0;
    };
    let mut moved = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !sessions.iter().any(|s| belongs_to(name, s)) {
            continue;
        }
        let target = new.join(name);
        if target.exists() {
            continue;
        }
        // A rename fails across disks. Then copy and remove.
        let ok = fs::rename(entry.path(), &target).is_ok()
            || (fs::copy(entry.path(), &target).is_ok() && fs::remove_file(entry.path()).is_ok());
        if ok {
            moved += 1;
        }
    }
    // remove_dir removes only an empty folder.
    if fs::remove_dir(old).is_ok()
        && let Some(parent) = old.parent()
    {
        let _ = fs::remove_dir(parent);
    }
    moved
}

/// Removes the files of the session `session` from the bisync folder `dir`.
pub fn remove_listings(dir: &Path, session: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| belongs_to(name, session))
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarded_lists_leave_the_backups() {
        let dir = std::env::temp_dir().join(format!("dc-discard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for side in ["path1", "path2"] {
            fs::write(dir.join(format!("s.{side}.lst")), "wrong").unwrap();
            fs::write(dir.join(format!("s.{side}.lst-old")), "good").unwrap();
        }
        discard(&dir, "s");
        for side in ["path1", "path2"] {
            assert!(!dir.join(format!("s.{side}.lst")).exists());
            let old = fs::read(dir.join(format!("s.{side}.lst-old"))).unwrap();
            assert_eq!(old, b"good");
        }
        // The next bisync recovers: it needs no resync.
        assert!(!aborted(&dir, "s"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn aborted_lists_are_found() {
        let dir = std::env::temp_dir().join(format!("dc-aborted-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let touch = |name: &str| fs::write(dir.join(format!("s.{name}")), "").unwrap();
        let clear = || {
            for e in fs::read_dir(&dir).unwrap() {
                fs::remove_file(e.unwrap().path()).unwrap();
            }
        };
        // Normal lists.
        touch("path1.lst");
        touch("path2.lst");
        assert!(!aborted(&dir, "s"));
        // A critical error after the first sync: no backups.
        clear();
        touch("path1.lst-err");
        touch("path2.lst-err");
        assert!(aborted(&dir, "s"));
        assert!(!aborted(&dir, "other"));
        // With backups, `recover` uses them.
        touch("path1.lst-old");
        touch("path2.lst-old");
        assert!(!aborted(&dir, "s"));
        // A lock file: a job can still run.
        assert!(!locked(&dir, "s"));
        fs::write(dir.join("s.lck"), "").unwrap();
        assert!(locked(&dir, "s"));
        assert!(!locked(&dir, "other"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stop_keeps_the_lists_of_the_last_sync() {
        let dir = std::env::temp_dir().join(format!("dc-backup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| dir.join(format!("s.{name}"));
        let later = SystemTime::now() + std::time::Duration::from_secs(60);
        // No lists: the first sync of an account.
        assert!(!back_up(&dir, "s", later));
        for side in ["path1", "path2"] {
            fs::write(file(&format!("{side}.lst")), format!("{side} new")).unwrap();
            fs::write(file(&format!("{side}.lst-old")), "old").unwrap();
        }
        // The lists are newer than the start: bisync writes them now.
        let earlier = SystemTime::now() - std::time::Duration::from_secs(60);
        assert!(!back_up(&dir, "s", earlier));
        assert_eq!(fs::read_to_string(file("path1.lst-old")).unwrap(), "old");

        assert!(back_up(&dir, "s", later));
        for side in ["path1", "path2"] {
            let old = fs::read_to_string(file(&format!("{side}.lst-old"))).unwrap();
            assert_eq!(old, format!("{side} new"));
            // bisync puts its lists aside: no resync with the backups.
            fs::rename(
                file(&format!("{side}.lst")),
                file(&format!("{side}.lst-err")),
            )
            .unwrap();
        }
        assert!(!aborted(&dir, "s"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 4);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_session_name_is_the_one_of_rclone() {
        // Names from the bisync folder of rclone v1.76.0.
        assert_eq!(
            session_name(Path::new("/Users/fab/DriveCraft/OneDrive"), "onedrive:"),
            "Users_fab_DriveCraft_OneDrive..onedrive_"
        );
        assert_eq!(
            session_name(
                Path::new("/Users/fab/DriveCraft/iCloud Drive"),
                "iclouddrive:"
            ),
            "Users_fab_DriveCraft_iCloud_Drive..iclouddrive_"
        );
        // rclone gives the local root of Windows as \\?\C:\..., and removes
        // the prefix.
        assert_eq!(
            session_name(Path::new(r"C:\Users\me\DriveCraft\OneDrive"), "onedrive-2:"),
            "C__Users_me_DriveCraft_OneDrive..onedrive-2_"
        );
        assert_eq!(
            session_name(
                Path::new(r"\\?\C:\Users\me\DriveCraft\OneDrive"),
                "onedrive-2:"
            ),
            "C__Users_me_DriveCraft_OneDrive..onedrive-2_"
        );
        // rclone gives a network folder as \\?\UNC\nas\home\..., and removes
        // only \\?\.
        assert_eq!(
            session_name(Path::new(r"\\nas\home\DriveCraft\OneDrive"), "onedrive:"),
            "UNC_nas_home_DriveCraft_OneDrive..onedrive_"
        );
        // Names from the bundled rclone v1.76.0: it removes the first {...}.
        assert_eq!(
            session_name(Path::new("/Users/me/DriveCraft/a{x}b}c"), "mega:"),
            "Users_me_DriveCraft_ab}c..mega_"
        );
        assert_eq!(
            session_name(Path::new("/Users/me/DriveCraft/two{1}m{2}n"), "mega:"),
            "Users_me_DriveCraft_twom{2}n..mega_"
        );
        assert_eq!(
            session_name(Path::new("/Users/me/DriveCraft/a}b{c}d"), "mega:"),
            "Users_me_DriveCraft_a}b{c}d..mega_"
        );
        // An S3 account syncs a bucket or a folder in it (rclone v1.76.0).
        assert_eq!(
            session_name(Path::new("/Users/me/DriveCraft/S3"), "s3:dc-bucket/sub"),
            "Users_me_DriveCraft_S3..s3_dc-bucket_sub"
        );
    }

    fn touch(dir: &Path, names: &[&str]) {
        for name in names {
            fs::write(dir.join(name), name).unwrap();
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn only_the_files_of_drivecraft_move() {
        let base = std::env::temp_dir().join("drivecraft-listings-move");
        let _ = fs::remove_dir_all(&base);
        let old = base.join("rclone/bisync");
        let new = base.join("drivecraft/rclone/bisync");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        let ours = "Users_me_DriveCraft_OneDrive..onedrive_";
        touch(
            &old,
            &[
                &format!("{ours}.path1.lst"),
                &format!("{ours}.path2.lst-old"),
                &format!("{ours}.lck"),
                // A different remote with the same start.
                "Users_me_DriveCraft_OneDrive..onedrive_2_.path1.lst",
                // The user's own rclone.
                "Users_me_Documents..mydrive_.path1.lst",
            ],
        );
        let moved = move_old_listings(&old, &new, &[ours.to_string()]);
        assert_eq!(moved, 3);
        assert_eq!(
            names(&new),
            vec![
                format!("{ours}.lck"),
                format!("{ours}.path1.lst"),
                format!("{ours}.path2.lst-old"),
            ]
        );
        assert_eq!(
            names(&old),
            vec![
                "Users_me_Documents..mydrive_.path1.lst",
                "Users_me_DriveCraft_OneDrive..onedrive_2_.path1.lst",
            ]
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn an_empty_old_folder_is_removed() {
        let base = std::env::temp_dir().join("drivecraft-listings-empty");
        let _ = fs::remove_dir_all(&base);
        let old = base.join("rclone/bisync");
        let new = base.join("new");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        let ours = "home_me_DriveCraft_Dropbox..dropbox_";
        touch(&old, &[&format!("{ours}.path1.lst")]);
        assert_eq!(move_old_listings(&old, &new, &[ours.to_string()]), 1);
        assert!(!base.join("rclone").exists());
        // A file in the new folder is newer: it stays, the old one too.
        fs::create_dir_all(&old).unwrap();
        touch(&old, &[&format!("{ours}.path1.lst")]);
        assert_eq!(move_old_listings(&old, &new, &[ours.to_string()]), 0);
        assert!(old.join(format!("{ours}.path1.lst")).exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_sign_out_removes_only_its_files() {
        let dir = std::env::temp_dir().join("drivecraft-listings-remove");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ours = "home_me_DriveCraft_MEGA..mega_";
        touch(
            &dir,
            &[
                &format!("{ours}.path1.lst"),
                &format!("{ours}.path2.lst"),
                "home_me_DriveCraft_MEGA..mega_2_.path1.lst",
            ],
        );
        remove_listings(&dir, ours);
        assert_eq!(
            names(&dir),
            vec!["home_me_DriveCraft_MEGA..mega_2_.path1.lst"]
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
