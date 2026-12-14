//! "Always Keep on This Device" and "Free Up Space" in the context menu of
//! Finder (macOS).
//!
//! The menu comes from a small Finder extension (`macos/FinderMenu`). It
//! knows the selection of each account, and sends the paths back.
//! `Command::AlwaysKeep` and `Command::FreeUpSpace` then do the same as the
//! switches on the Folders tab. Before a local copy goes, its files must be
//! online.
//!
//! One file or folder in the folder of an account also has "Get Local Path",
//! and in a OneDrive account "Share Link" and "View Online" (`links`). These
//! requests do not come in a notification, because any program can send one,
//! also a program in a sandbox: it could share a file that it cannot read. The
//! extension writes them to a private folder, and the notification has only
//! the name of the file (`take_request`).
//!
//! Each folder of an account has the menu, not only the folders with a switch
//! of their own:
//!
//! - It syncs, with all folders inside it: the user can free its space.
//! - It syncs in part: the user can do both.
//! - It does not sync: no menu. The exception is a folder that the user just
//!   switched off and that is still here: the user can keep it.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::json;

use crate::i18n::t;
use crate::links::Action;
use crate::settings::{
    Account, Settings, is_safe_relative, is_strictly_under, link_on_path, nearest, nfc,
};

/// What the menu offers for a folder. `choices` in macos/FinderMenu/Menu.swift
/// has the same rules.
#[derive(Debug, Default, PartialEq)]
struct Choices {
    keep: bool,
    free: bool,
}

/// The waiting switch-offs of folders that still have a local copy.
fn leaving(account: &Account) -> impl Iterator<Item = &String> {
    account.pending_unpin.iter().filter(|p| account.keeps(p))
}

fn choices(account: &Account, path: &str) -> Choices {
    let on = nearest(path, account.next_entries());
    let inside = |state: bool| {
        let mut all = account.next_entries();
        all.any(|(p, on)| on == state && is_strictly_under(p, path))
    };
    let free = on || inside(true);
    let keep = if free {
        !on || inside(false)
    } else {
        leaving(account)
            .any(|p| p == path || is_strictly_under(p, path) || is_strictly_under(path, p))
    };
    Choices { keep, free }
}

/// The accounts whose local folder syncs: without a sync, a click in the menu
/// would change nothing.
fn syncing(settings: &Settings) -> impl Iterator<Item = &Account> {
    let all = settings.accounts.iter();
    all.filter(|a| a.local_sync && !a.awaiting_selection)
}

/// What the Finder extension needs, as JSON: the folders to watch, the
/// switches that are on and off, the folders that go at the next sync, and
/// the texts of the items.
pub fn state(settings: &Settings) -> String {
    let text = |p: &Path| p.to_string_lossy().into_owned();
    let roots: Vec<String> = settings
        .accounts
        .iter()
        .map(|a| text(&a.local_dir))
        .collect();
    let onedrive = settings
        .accounts
        .iter()
        .filter(|a| a.provider == "onedrive");
    let onedrive: Vec<String> = onedrive.map(|a| text(&a.local_dir)).collect();
    let (mut on, mut off, mut going) = (Vec::new(), Vec::new(), Vec::new());
    for a in syncing(settings) {
        for (path, keep) in a.next_entries() {
            let side = if keep { &mut on } else { &mut off };
            side.push(text(&a.local_dir.join(path)));
        }
        going.extend(leaving(a).map(|p| text(&a.local_dir.join(p))));
    }
    json!({
        "keep": t("Always Keep on This Device"),
        "free": t("Free Up Space"),
        "share": t("Share Link"),
        "online": t("View Online"),
        "path": t("Get Local Path"),
        "onedrive": onedrive,
        "roots": roots,
        "on": on,
        "off": off,
        "going": going,
    })
    .to_string()
}

/// The paths of a request of the Finder extension (a JSON list).
pub fn request(message: &str) -> Vec<PathBuf> {
    serde_json::from_str::<Vec<PathBuf>>(message).unwrap_or_default()
}

/// The path of the folder `path` in the account, with the spelling of the
/// selection: Finder can give a different Unicode form.
fn path_in(account: &Account, path: &Path) -> Option<String> {
    // The paths of the selection use "/", also on Windows.
    let form = |p: &Path| nfc(&p.to_string_lossy()).replace(std::path::MAIN_SEPARATOR, "/");
    let root = format!("{}/", form(&account.local_dir));
    let path = form(path);
    let path = path.strip_prefix(&root)?;
    let known = account
        .next_entries()
        .map(|(p, _)| (p, nfc(p)))
        .filter(|(_, form)| path == form || is_strictly_under(path, form))
        .max_by_key(|(_, form)| form.len());
    Some(match known {
        Some((p, form)) => format!("{p}{}", &path[form.len()..]),
        None => path.to_string(),
    })
}

/// The account ID and the path in the account of each folder in `paths`.
/// Any program can send a request, so a path gives nothing when it is not a
/// folder of an account, or when the menu does not offer the change `keep`.
pub fn resolve(settings: &Settings, paths: &[PathBuf], keep: bool) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for a in syncing(settings) {
        for path in paths.iter().filter_map(|p| path_in(a, p)) {
            let choices = choices(a, &path);
            if is_safe_relative(&path)
                && !link_on_path(&a.local_dir, &path)
                && a.local_dir.join(&path).is_dir()
                && (if keep { choices.keep } else { choices.free })
            {
                found.push((a.id.clone(), path));
            }
        }
    }
    found
}

/// "Share Link", "View Online", or "Get Local Path" for one path.
#[derive(Debug, PartialEq, Deserialize)]
pub struct ItemRequest {
    pub action: Action,
    pub path: PathBuf,
}

/// Reads the request in the file `name` of the private folder `folder`, and
/// deletes the file. `name` comes from a notification, so any program can
/// send it.
pub fn take_request(folder: &Path, name: &str) -> Option<ItemRequest> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return None;
    }
    let file = folder.join(name);
    let text = std::fs::read(&file).ok()?;
    let _ = std::fs::remove_file(&file);
    serde_json::from_slice(&text).ok()
}

/// The account ID and the path in the account of a file or folder that
/// exists. The path is "" for the folder of the account.
pub fn item(accounts: &[Account], path: &Path) -> Option<(String, String)> {
    accounts.iter().find_map(|a| {
        let same = |p: &Path| nfc(&p.to_string_lossy());
        if same(path) == same(&a.local_dir) {
            return a.local_dir.is_dir().then(|| (a.id.clone(), String::new()));
        }
        let path = path_in(a, path)?;
        (is_safe_relative(&path)
            && !link_on_path(&a.local_dir, &path)
            && a.local_dir.join(&path).exists())
        .then(|| (a.id.clone(), path))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const BOTH: Choices = Choices {
        keep: true,
        free: true,
    };
    const FREE: Choices = Choices {
        keep: false,
        free: true,
    };
    const KEEP: Choices = Choices {
        keep: true,
        free: false,
    };
    const NONE: Choices = Choices {
        keep: false,
        free: false,
    };

    fn account(pinned: &[&str], excluded: &[&str]) -> Account {
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        Account {
            id: "one".into(),
            pinned: set(pinned),
            excluded: set(excluded),
            awaiting_selection: false,
            ..Account::default()
        }
    }

    #[test]
    fn the_menu_follows_the_selection() {
        let mut a = account(&["Docs", "Notes/Draw", "Notes/Old"], &["Docs/Big"]);
        for (path, expected) in [
            ("Docs", BOTH),
            ("Docs/Work", FREE),
            ("Docs/Big", NONE),
            ("Docs/Big/x", NONE),
            ("Notes", BOTH),
            ("Notes/Draw", FREE),
            ("Notes/Other", NONE),
            ("Not", NONE),
        ] {
            assert_eq!(choices(&a, path), expected, "{path}");
        }

        // A folder that syncs in part: all the folders inside it go.
        a.set_keep_all("Notes", false);
        assert_eq!(choices(&a, "Notes"), KEEP);
        assert_eq!(choices(&a, "Notes/Draw"), KEEP);
        let gone = a.clone().apply_pending();
        let gone: Vec<&str> = gone.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(gone, ["Notes/Draw", "Notes/Old"]);

        // The user changes their mind: now the full folder syncs.
        a.set_keep_all("Notes", true);
        assert_eq!(choices(&a, "Notes"), FREE);
        // A folder that syncs, but not all of it.
        a.set_keep_all("Docs", true);
        assert_eq!(choices(&a, "Docs"), FREE);
        assert!(a.apply_pending().is_empty());
        assert!(a.keeps("Docs/Big") && a.keeps("Notes/Other"));
        assert!(a.excluded.is_empty());

        // One folder inside a synced folder.
        a.set_keep_all("Docs/Work", false);
        a.apply_pending();
        assert!(a.keeps("Docs/Big") && !a.keeps("Docs/Work"));
    }

    #[test]
    fn a_copy_of_a_folder_that_does_not_sync_stays() {
        // "A/B" does not sync, but "A/B/C" in it does.
        let mut a = account(&["A", "A/B/C"], &["A/B"]);
        a.set_keep_all("A", false);
        let gone = a.apply_pending();
        assert_eq!(gone.len(), 2);
        assert_eq!(
            (gone[0].path.as_str(), &gone[0].stays),
            ("A", &vec!["A/B".into()])
        );
        assert_eq!(gone[1].path, "A/B/C");
        assert!(a.pinned.is_empty());
    }

    #[test]
    fn only_folders_of_an_account_resolve() {
        let dir = std::env::temp_dir().join(format!("dc-finder-menu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for name in ["Docs/Work", "Off", "Cámara/Sub", "Notes/Draw"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        fs::write(dir.join("Docs/file"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("Off"), dir.join("Docs/Link")).unwrap();
        // "Gone" has no local copy.
        let mut a = account(&["Docs", "Off", "Cámara", "Gone", "Notes/Draw"], &[]);
        a.local_dir = dir.clone();
        a.provider = "onedrive".into();
        a.set_keep("Off", false);
        let mut settings = Settings::default();
        settings.accounts.push(a);

        let find = |s: &Settings, path: &str, keep| resolve(s, &[dir.join(path)], keep);
        let one = |path: &str| vec![("one".to_string(), path.to_string())];
        for path in ["Docs", "Docs/Work", "Notes", "Notes/Draw"] {
            assert_eq!(find(&settings, path, false), one(path));
        }
        // Finder can give the decomposed form of a name.
        #[cfg(target_os = "macos")]
        assert_eq!(
            find(&settings, "Ca\u{301}mara/Sub", false),
            one("Cámara/Sub")
        );
        for other in [
            "",
            "Off",
            "Gone",
            "Docs/file",
            "Docs/Link",
            "Docs/../Docs",
            "Docs/Work/../../Off",
            "../x",
        ] {
            assert!(find(&settings, other, false).is_empty(), "{other}");
        }
        assert!(resolve(&settings, std::slice::from_ref(&dir), false).is_empty());
        assert_eq!(find(&settings, "Notes", true), one("Notes"));
        assert_eq!(find(&settings, "Off", true), one("Off"));
        assert!(find(&settings, "Docs", true).is_empty());

        let json = |s: &Settings| serde_json::from_str::<serde_json::Value>(&state(s)).unwrap();
        let now = json(&settings);
        assert_eq!(now["roots"], json!([dir]));
        assert_eq!(now["on"].as_array().unwrap().len(), 4);
        assert_eq!(now["off"], json!([dir.join("Off")]));
        assert_eq!(now["going"], json!([dir.join("Off")]));
        assert!(request("not JSON").is_empty());

        // "Share Link" and the others: also for files, and without a switch.
        let found = |path: &str| item(&settings.accounts, &dir.join(path)).map(|(_, p)| p);
        for path in ["Docs", "Docs/file", "Off"] {
            assert_eq!(found(path).as_deref(), Some(path));
        }
        assert_eq!(
            item(&settings.accounts, &dir),
            Some(("one".into(), String::new()))
        );
        for path in ["Gone", "Docs/Link", "Docs/../Docs", "../x"] {
            assert_eq!(found(path), None, "{path}");
        }
        assert_eq!(now["onedrive"], json!([dir]));

        // Without a sync, the menu would change nothing.
        settings.accounts[0].local_sync = false;
        assert!(find(&settings, "Docs", false).is_empty());
        settings.accounts[0].local_sync = true;
        // Nothing syncs before the user selects the folders.
        settings.accounts[0].awaiting_selection = true;
        assert!(find(&settings, "Docs", false).is_empty());
        assert_eq!(json(&settings)["on"], json!([]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_request_comes_from_a_file_of_the_private_folder() {
        let dir = std::env::temp_dir().join(format!("dc-finder-request-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("in")).unwrap();
        let text = r#"{"action":"share","path":"/a/b.txt"}"#;
        fs::write(dir.join("in/A1-b"), text).unwrap();
        fs::write(dir.join("out"), text).unwrap();
        let take = |name: &str| take_request(&dir.join("in"), name);
        assert_eq!(
            take("A1-b"),
            Some(ItemRequest {
                action: Action::Share,
                path: "/a/b.txt".into()
            })
        );
        // One click, one link.
        assert_eq!(take("A1-b"), None);
        for name in ["", "../out", "/out", "missing"] {
            assert_eq!(take(name), None, "{name}");
        }
        assert!(dir.join("out").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
