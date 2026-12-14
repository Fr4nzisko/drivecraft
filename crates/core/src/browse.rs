//! The pages that show the files online: Home, My files, Shared, Recycle bin,
//! People, and Photos.
//!
//! An account with files on demand has an index of its files on this computer
//! (`ondemand`), so most pages need no request. The other accounts list the
//! folder that the user opened. Nothing here downloads a file, and nothing
//! runs without a question of the UI.

use std::collections::HashSet;

use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::history::HistoryEntry;
use crate::i18n::t;
use crate::rclone::Client;
use crate::settings::Account;
use crate::snapshot::{ChangeKind, is_junk};

/// What the user wants to see.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum View {
    /// The files that the user opened or changed last, the documents first.
    Recent,
    /// The pictures, the newest first.
    Photos,
    /// The content of a folder, by its path. "" is the top folder.
    Folder(String),
    /// The items that other people share with the user.
    SharedWithMe,
    /// The items of the user that other people can open.
    SharedByMe,
    Bin,
}

/// A page of DriveCraft that is also a folder in Finder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Home,
    Photos,
    SharedWithMe,
    SharedByMe,
    People,
    Bin,
}

/// The type of a file, from its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Word,
    Excel,
    PowerPoint,
    OneNote,
    Pdf,
    Image,
    Video,
    Audio,
    Archive,
    Text,
    Other,
}

impl Kind {
    /// The types that the page with the recent files shows first.
    pub fn is_document(self) -> bool {
        use Kind::{Excel, OneNote, Pdf, PowerPoint, Word};
        matches!(self, Word | Excel | PowerPoint | OneNote | Pdf)
    }

    pub fn of(name: &str) -> Kind {
        let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
        // The longest extension here has 7 characters.
        if ext.len() > 8 {
            return Kind::Other;
        }
        match ext.to_ascii_lowercase().as_str() {
            "doc" | "docx" | "docm" | "dot" | "dotx" | "odt" | "rtf" => Kind::Word,
            "xls" | "xlsx" | "xlsm" | "xlsb" | "xlt" | "xltx" | "ods" | "csv" => Kind::Excel,
            "ppt" | "pptx" | "pptm" | "pps" | "ppsx" | "pot" | "potx" | "odp" => Kind::PowerPoint,
            "one" | "onetoc2" | "onepkg" => Kind::OneNote,
            "pdf" => Kind::Pdf,
            "jpg" | "jpeg" | "png" | "heic" | "heif" | "gif" | "webp" | "tif" | "tiff" | "bmp"
            | "dng" | "cr2" | "nef" | "arw" => Kind::Image,
            "mp4" | "mov" | "m4v" | "avi" | "mkv" | "webm" | "wmv" => Kind::Video,
            "mp3" | "m4a" | "wav" | "flac" | "aac" | "ogg" => Kind::Audio,
            "zip" | "7z" | "rar" | "gz" | "tgz" | "tar" | "xz" | "bz2" => Kind::Archive,
            "txt" | "md" | "markdown" | "json" | "xml" | "yaml" | "yml" | "log" => Kind::Text,
            _ => Kind::Other,
        }
    }
}

/// A file or a folder on a page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloudItem {
    /// The identifier online. Empty when the provider gives none.
    pub id: String,
    pub name: String,
    /// The path in the account, with the name. "" for a file of a different
    /// drive (Recent): it has only a page online, and `people` has its place.
    pub path: String,
    pub is_dir: bool,
    /// None when it is not known.
    pub size: Option<u64>,
    /// Milliseconds since 1970 (UTC): the last change, or the time of the
    /// share, of the delete, or of the last opening (Recent). 0 when it is not known.
    pub time: i64,
    /// Who shares the item, or who can open it.
    pub people: Vec<String>,
    /// Each person with the link can open it.
    pub by_link: bool,
    /// The content is on this computer.
    pub here: bool,
}

/// True when DriveCraft can show this page for the account.
pub fn supports(account: &Account, view: &View) -> bool {
    match view {
        View::Recent | View::Folder(_) => true,
        _ => cfg!(target_os = "macos") && account.provider == "onedrive" && account.in_finder,
    }
}

/// A page of an account without files on demand.
pub(crate) fn read(
    client: &Client,
    account: &Account,
    history: &[HistoryEntry],
    view: &View,
) -> Result<Vec<CloudItem>> {
    match view {
        View::Folder(path) => {
            let answer = client.call(
                "operations/list",
                json!({
                    "fs": account.remote_fs(),
                    "remote": path,
                    "opt": { "noMimeType": true },
                }),
            )?;
            let private = match path.as_str() {
                "" => crate::providers::provider(&account.provider)
                    .map_or(&[][..], |p| crate::sftp::private_folders(p.backend)),
                _ => &[],
            };
            let mut items = folder(&answer, path, private);
            for i in &mut items {
                i.here = !i.is_dir && account.local_dir.join(&i.path).is_file();
            }
            Ok(items)
        }
        View::Recent => Ok(recent(history, &account.id)),
        _ => bail!(t(
            "Only OneDrive accounts with files on demand have this page."
        )),
    }
}

fn folder(answer: &Value, path: &str, private: &[&str]) -> Vec<CloudItem> {
    let entries = answer["list"].as_array().into_iter().flatten();
    let mut items: Vec<_> = entries
        .filter_map(|e| {
            let name = e["Name"].as_str()?;
            let is_dir = e["IsDir"].as_bool().unwrap_or(false);
            if is_junk(name) || (is_dir && private.contains(&name)) {
                return None;
            }
            let time = e["ModTime"].as_str().and_then(|t| t.parse().ok());
            Some(CloudItem {
                id: e["ID"].as_str().unwrap_or_default().into(),
                name: name.into(),
                path: join(path, name),
                is_dir,
                size: e["Size"].as_u64(),
                time: time.map_or(0, |t: jiff::Timestamp| t.as_millisecond()),
                ..CloudItem::default()
            })
        })
        .collect();
    sort_folder(&mut items);
    items
}

/// The folders first, then the files, by name.
pub(crate) fn sort_folder(items: &mut [CloudItem]) {
    items.sort_by_cached_key(|i| (!i.is_dir, i.name.to_lowercase()));
}

pub(crate) fn join(folder: &str, name: &str) -> String {
    match folder {
        "" => name.into(),
        _ => format!("{folder}/{name}"),
    }
}

/// The files of the last syncs, each one time.
fn recent(history: &[HistoryEntry], account: &str) -> Vec<CloudItem> {
    let mut seen = HashSet::new();
    let deleted = |kind| matches!(kind, ChangeKind::DeletedHere | ChangeKind::DeletedOnline);
    history
        .iter()
        .filter(|e| e.account == account && e.error.is_none())
        // The newest entry decides: a deleted file does not show.
        .filter(|e| seen.insert(e.path.as_str()) && !deleted(e.kind))
        .map(|e| CloudItem {
            name: e.path.rsplit('/').next().unwrap_or(&e.path).into(),
            path: e.path.clone(),
            time: e.time * 1000,
            here: true,
            ..CloudItem::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_gives_the_kind() {
        for (name, kind) in [
            ("a.DOCX", Kind::Word),
            ("a.b.xlsx", Kind::Excel),
            ("a.pptx", Kind::PowerPoint),
            ("a.one", Kind::OneNote),
            ("a.HEIC", Kind::Image),
            ("docx", Kind::Other),
            ("a.", Kind::Other),
            ("a.docx.verylongpart", Kind::Other),
        ] {
            assert_eq!(Kind::of(name), kind, "{name}");
        }
    }

    #[test]
    fn a_folder_shows_its_folders_first_and_no_system_files() {
        let answer = json!({ "list": [
            { "Name": "b.txt", "IsDir": false, "Size": 3, "ID": "1", "ModTime": "1970-01-01T00:00:01Z" },
            { "Name": ".DS_Store", "IsDir": false, "Size": 3 },
            { "Name": ".ssh", "IsDir": true, "Size": -1 },
            { "Name": "Z", "IsDir": true, "Size": -1 },
        ]});
        let items = folder(&answer, "Docs", &[".ssh"]);
        let paths: Vec<_> = items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(paths, ["Docs/Z", "Docs/b.txt"]);
        assert_eq!((items[0].size, items[1].time), (None, 1000));
    }

    #[test]
    fn a_recent_file_shows_once_and_a_deleted_one_does_not() {
        let entry = |path: &str, kind, time| HistoryEntry {
            account: "one".into(),
            path: path.into(),
            kind,
            error: None,
            time,
        };
        let history = [
            entry("Docs/a.txt", ChangeKind::Uploaded, 3),
            entry("b.txt", ChangeKind::DeletedHere, 2),
            entry("b.txt", ChangeKind::Uploaded, 1),
            entry("Docs/a.txt", ChangeKind::Uploaded, 1),
        ];
        let items = recent(&history, "one");
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].name.as_str(), items[0].time), ("a.txt", 3000));
        assert!(recent(&history, "two").is_empty());
    }

    #[test]
    fn only_files_on_demand_have_all_pages() {
        let mut a = Account {
            provider: "onedrive".into(),
            ..Account::default()
        };
        assert!(supports(&a, &View::Recent) && !supports(&a, &View::Bin));
        a.in_finder = true;
        assert_eq!(supports(&a, &View::Bin), cfg!(target_os = "macos"));
    }
}
