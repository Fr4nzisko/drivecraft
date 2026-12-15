//! "Shared with me": the files and folders that other people share with the
//! user of a OneDrive account, as one folder in the Finder location.
//!
//! rclone cannot list them, so this module asks Microsoft Graph. The items
//! belong to other people: everything here is read-only. A delete in Finder
//! would delete the file of the other person.
//!
//! The identifier of an item is "shared/<shared item>/<drive>#<item>". The
//! part in the middle is necessary: a person can share a folder, and also a
//! folder inside it. macOS allows only one place for each identifier.

use std::collections::{BTreeMap, HashSet};
use std::net::TcpStream;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde_json::{Value, json};

use super::delta::{Graph, item_id};
use super::store::{Item, Listing, ROOT};
use super::write::is_office;
use super::{Code, Coded, Files, Shared, not_found, options, run_job};
use crate::finder::Access;
use crate::i18n::t;

/// The identifier of the folder with the shared items.
pub const SHARED: &str = "shared";
const PREFIX: &str = "shared/";
/// The time between two looks for new shared items.
const LIST_TIME: Duration = Duration::from_secs(10 * 60);
/// The shared folders that one look for changes lists again, the oldest
/// listing first. OneDrive gives no list of changes for them.
const FOLDERS: usize = 20;
/// A time in the first day of 1970 is no real time: Finder shows 1969.
const NO_TIME: i64 = 24 * 60 * 60 * 1000;
/// The most shared items. OneDrive gives the newest first.
const MOST: usize = 2000;
/// The time before DriveCraft reads the permission in a shared folder again,
/// in milliseconds.
const ACCESS_TIME: i64 = 60 * 60 * 1000;
pub(super) const SELECT: &str =
    "$select=id,name,size,file,folder,fileSystemInfo,parentReference,remoteItem";

pub fn is_shared(id: &str) -> bool {
    id == SHARED || id.starts_with(PREFIX)
}

/// The identifier that OneDrive knows ("<drive>#<item>").
pub fn online_id(id: &str) -> &str {
    match id.strip_prefix(PREFIX) {
        Some(rest) => rest.rsplit_once('/').map_or(rest, |(_, id)| id),
        None => id,
    }
}

fn child_id(folder: &str, id: &str) -> String {
    let share = match folder.strip_prefix(PREFIX) {
        Some(rest) => rest.split('/').next().unwrap_or(rest),
        None => id.rsplit('#').next().unwrap_or(id),
    };
    format!("{PREFIX}{share}/{id}")
}

/// The address of an item, after the address of Graph.
pub(super) fn address(id: &str) -> Result<String> {
    let (drive, item) = online_id(id).split_once('#').context("no drive")?;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"!-_".contains(&b);
    let valid = |s: &str| !s.is_empty() && s.bytes().all(plain);
    if !valid(drive) || !valid(item) {
        bail!("unexpected item identifier");
    }
    Ok(format!("drives/{drive}/items/{item}"))
}

/// Graph gives a hash in base64, and rclone in hexadecimal digits.
fn hex_hash(base64: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(base64);
    let hex: String = bytes.ok()?.iter().map(|b| format!("{b:02x}")).collect();
    (!hex.is_empty()).then_some(hex)
}

/// None for an entry that is no file and no folder, such as a notebook.
pub(super) fn entry(folder: &str, v: &Value) -> Option<Item> {
    let id = item_id(v)?;
    let v = match v["remoteItem"].is_object() {
        true => &v["remoteItem"],
        false => v,
    };
    let is_dir = v["folder"].is_object();
    if !is_dir && !v["file"].is_object() {
        return None;
    }
    let name = v["name"].as_str().filter(|n| !n.is_empty())?;
    let size = v["size"].as_i64().unwrap_or(-1);
    let mtime = v["fileSystemInfo"]["lastModifiedDateTime"]
        .as_str()
        .and_then(|t| t.parse::<jiff::Timestamp>().ok())
        .map_or(0, |t| t.as_millisecond());
    let hash = v["file"]["hashes"]["quickXorHash"]
        .as_str()
        .and_then(hex_hash);
    Some(Item {
        id: child_id(folder, &id),
        parent: folder.into(),
        name: name.replace('/', "_"),
        is_dir,
        size,
        mtime,
        version: match hash {
            _ if is_dir => String::new(),
            Some(hash) => hash,
            None => format!("{size}-{mtime}"),
        },
        rev: 0,
        deleted: false,
    })
}

/// Two people can share items with the same name, but a folder on a Mac has
/// each name once. `items` must have a fixed order, so that the names stay.
pub(super) fn unique_names(items: &mut [Item]) {
    let mut taken = HashSet::new();
    for i in items {
        let name = i.name.clone();
        let (stem, ext) = match name.rsplit_once('.') {
            Some((stem, ext)) if !i.is_dir && !stem.is_empty() => (stem, format!(".{ext}")),
            _ => (name.as_str(), String::new()),
        };
        let mut number = 2;
        while !taken.insert(crate::settings::nfc(&i.name).to_lowercase()) {
            i.name = format!("{stem} ({number}){ext}");
            number += 1;
        }
    }
}

/// The folder with the shared items. `names` are the other names in the top
/// folder of the account.
pub(super) fn folder<'a>(names: impl Iterator<Item = &'a str>, born: i64) -> Item {
    let names: HashSet<String> = names
        .map(|n| crate::settings::nfc(n).to_lowercase())
        .collect();
    let mut name = t("Shared with me").to_string();
    while names.contains(&name.to_lowercase()) {
        name += " (DriveCraft)";
    }
    Item {
        id: SHARED.into(),
        parent: ROOT.into(),
        name,
        is_dir: true,
        size: -1,
        mtime: born,
        version: String::new(),
        rev: 0,
        deleted: false,
    }
}

/// The user lost the access, or the item does not exist any more.
pub(super) fn is_gone(status: u16) -> bool {
    matches!(status, 403 | 404 | 410 | 423)
}

/// The owner can allow only the view in the browser, for example for the
/// recording of a meeting. OneDrive then gives an address that refuses the
/// download. macOS must not try it again.
fn download_error(e: anyhow::Error) -> anyhow::Error {
    match format!("{e:#}").contains("403 Forbidden") {
        true => anyhow!(Coded(
            Code::Denied,
            "the owner does not allow the download of this file"
        )),
        false => e,
    }
}

/// The identifiers of the items in an answer, without the files of the user.
fn foreign<'a>(
    ids: impl Iterator<Item = String> + 'a,
    own_drive: &'a str,
) -> impl Iterator<Item = (String, String)> + 'a {
    ids.filter(move |id| {
        let drive = id.split_once('#').map(|(drive, _)| drive);
        drive.is_some_and(|d| !d.eq_ignore_ascii_case(own_drive))
    })
    .map(|id| (id.to_ascii_lowercase(), id))
}

/// "drives/<drive>/items/<item>" in the form of rclone. None for a shared
/// attachment of a mail.
fn reference(v: &Value) -> Option<String> {
    let id = v["resourceReference"]["id"].as_str()?;
    let (drive, item) = id.strip_prefix("drives/")?.split_once("/items/")?;
    Some(format!("{drive}#{item}"))
}

/// The items that other people share with the user. An error means that the
/// list is not complete.
fn shared_items(graph: &Graph, own_drive: &str, business: bool) -> Result<Vec<Item>> {
    let direct = graph.pages("me/drive/sharedWithMe?allowexternal=true", MOST)?;
    // For work accounts, `sharedWithMe` gives only a few items. The OneDrive
    // website shows the items of `insights`. Personal accounts do not have it.
    let insights = match business {
        true => graph.pages("me/insights/shared?$top=100", MOST)?,
        false => None,
    };
    if direct.is_none() && insights.is_none() {
        bail!("OneDrive does not give the shared items");
    }
    let mut ids = BTreeMap::new();
    let direct = direct.unwrap_or_default();
    ids.extend(foreign(direct.iter().filter_map(item_id), own_drive));
    let insights = insights.unwrap_or_default();
    ids.extend(foreign(insights.iter().filter_map(reference), own_drive));
    // The lists also have items that do not exist any more.
    let urls: Vec<_> = ids
        .values()
        .filter_map(|id| Some(format!("{}?{SELECT}", address(id).ok()?)))
        .collect();
    let mut items = Vec::new();
    for (status, body) in graph.batch(&urls)? {
        match status {
            200 => items.extend(entry(SHARED, &body)),
            s if is_gone(s) => {}
            s => bail!(super::delta::error(s, &body)),
        }
    }
    items.sort_by_cached_key(|i| i.id.to_ascii_lowercase());
    items.dedup_by(|a, b| a.id.eq_ignore_ascii_case(&b.id));
    unique_names(&mut items);
    Ok(items)
}

/// The user, as the permissions of OneDrive name the user: the owner of the
/// own drive. The token of rclone cannot read `me`.
#[derive(Debug, PartialEq)]
pub(super) struct Me {
    email: String,
    id: String,
}

impl Me {
    fn from_drive(drive: &Value) -> Option<Me> {
        let user = &drive["owner"]["user"];
        let email = user["email"].as_str().unwrap_or_default().to_lowercase();
        let id = user["id"].as_str().unwrap_or_default().to_lowercase();
        (!email.is_empty() || !id.is_empty()).then_some(Me { email, id })
    }

    /// `set` is an identity set of a permission (`grantedToV2`).
    fn is_in(&self, set: &Value) -> bool {
        ["user", "siteUser"].iter().any(|kind| {
            let who = &set[*kind];
            let email = who["email"].as_str().unwrap_or_default().to_lowercase();
            let login = who["loginName"].as_str().unwrap_or_default().to_lowercase();
            let id = who["id"].as_str().unwrap_or_default().to_lowercase();
            let email_is = |e: &str| !self.email.is_empty() && e == self.email;
            email_is(&email)
                || login.rsplit_once('|').is_some_and(|(_, e)| email_is(e))
                || (*kind == "user" && !self.id.is_empty() && id == self.id)
        })
    }
}

/// The identity sets of a permission: one person, a group, or the people of a
/// link.
fn granted(p: &Value) -> Vec<&Value> {
    let one = ["grantedToV2", "grantedTo"].map(|k| &p[k]);
    let many = ["grantedToIdentitiesV2", "grantedToIdentities"];
    let many = many.iter().filter_map(|k| p[*k].as_array()).flatten();
    one.into_iter()
        .chain(many)
        .filter(|v| v.is_object())
        .collect()
}

/// The permission of the user from the permissions of an item. A group can
/// give a permission, but OneDrive does not tell who is in it: then the
/// answer is `Unknown`, never `View`.
pub(super) fn access(permissions: &[Value], me: &Me, complete: bool) -> Access {
    let (mut edit, mut view, mut group_edit) = (false, false, false);
    for p in permissions {
        let roles = p["roles"].as_array().into_iter().flatten();
        let writes = roles
            .filter_map(Value::as_str)
            .any(|r| matches!(r, "write" | "owner"));
        let sets = granted(p);
        // These links let each person in the organization, or each person,
        // open the item.
        let everyone = matches!(
            p["link"]["scope"].as_str(),
            Some("organization" | "anonymous")
        );
        let group = sets
            .iter()
            .any(|s| s["group"].is_object() || s["siteGroup"].is_object());
        if everyone || sets.iter().any(|s| me.is_in(s)) {
            edit |= writes;
            view |= !writes;
        } else if group && writes {
            group_edit = true;
        }
    }
    match () {
        _ if edit => Access::Edit,
        _ if group_edit || !complete => Access::Unknown,
        _ if view => Access::View,
        _ => Access::Unknown,
    }
}

/// The content of shared folders, in the same order. None: the folder is gone.
fn children(graph: &Graph, folders: &[String]) -> Result<Vec<Option<Vec<Item>>>> {
    let urls = folders
        .iter()
        .map(|id| Ok(format!("{}/children?$top=200&{SELECT}", address(id)?)))
        .collect::<Result<Vec<_>>>()?;
    let answers = graph.batch(&urls)?;
    let lists = folders.iter().zip(answers).map(|(folder, (status, body))| {
        if is_gone(status) {
            return Ok(None);
        }
        if status != 200 {
            bail!(super::delta::error(status, &body));
        }
        let mut entries = body["value"].as_array().cloned().context("no list")?;
        if let Some(next) = body["@odata.nextLink"].as_str() {
            let more = graph.pages(next, usize::MAX)?;
            entries.extend(more.context("a part of the list is missing")?);
        }
        Ok(Some(
            entries.iter().filter_map(|v| entry(folder, v)).collect(),
        ))
    });
    lists.collect()
}

impl Shared {
    /// Lists shared folders online and records the result. Returns true when
    /// something changed. An error records nothing at all.
    pub(super) fn refresh_shared(&self, files: &Files, folders: &[String]) -> Result<bool> {
        let started = files.store().begin_listing()?;
        let (graph, drive) = self.graph(files)?;
        let mut listings = Vec::new();
        let (top, folders): (Vec<_>, Vec<_>) = folders.iter().cloned().partition(|id| id == SHARED);
        if !top.is_empty() {
            let items = shared_items(&graph, &drive, files.business)?;
            *files.shared.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
            listings.push(Listing {
                folder: SHARED.into(),
                started,
                items,
            });
        }
        let lists = children(&graph, &folders)?;
        if let ([_], [None]) = (folders.as_slice(), lists.as_slice())
            && top.is_empty()
        {
            return Err(not_found());
        }
        // The listing of the folder above a missing folder removes it.
        for (folder, items) in folders.into_iter().zip(lists) {
            listings.extend(items.map(|items| Listing {
                folder,
                started,
                items,
            }));
        }
        let changed = files.store().apply(&listings)?;
        // The permission only selects a text: an error here stops nothing.
        let access = self.read_access(files, &graph, &listings);
        Ok(changed | access.unwrap_or(false))
    }

    /// Reads the permission of the user in the listed folders, and in the
    /// shared folders at the top. Returns true when one changed.
    fn read_access(&self, files: &Files, graph: &Graph, listings: &[Listing]) -> Result<bool> {
        let now = jiff::Timestamp::now().as_millisecond();
        let folders: Vec<String> = listings
            .iter()
            .flat_map(|l| match l.folder == SHARED {
                true => l
                    .items
                    .iter()
                    .filter(|i| i.is_dir)
                    .map(|i| i.id.clone())
                    .collect(),
                false => vec![l.folder.clone()],
            })
            .collect();
        let due = files.store().access_due(&folders, now, ACCESS_TIME)?;
        if due.is_empty() {
            return Ok(false);
        }
        let me = self.me(files, graph)?;
        let urls = due
            .iter()
            .map(|id| Ok(format!("{}/permissions", address(id)?)))
            .collect::<Result<Vec<_>>>()?;
        let mut changed = false;
        for (id, (status, body)) in due.iter().zip(graph.batch(&urls)?) {
            let found = match status {
                200 => {
                    let list = body["value"].as_array().cloned().unwrap_or_default();
                    let complete = body["@odata.nextLink"].is_null();
                    access(&list, &me, complete)
                }
                // A person without the right to see the permissions.
                403 => Access::Unknown,
                _ => continue,
            };
            changed |= files.store().set_access(id, found, now)?;
        }
        Ok(changed)
    }

    /// The user of the account. It never changes, so the store keeps it.
    fn me(&self, files: &Files, graph: &Graph) -> Result<Me> {
        let known = files.store().meta("me")?;
        if let Some((email, id)) = known.as_deref().and_then(|m| m.split_once('\n')) {
            return Ok(Me {
                email: email.into(),
                id: id.into(),
            });
        }
        let (status, body) = graph.item("me/drive?$select=owner")?;
        let me = Me::from_drive(&body)
            .filter(|_| status == 200)
            .ok_or_else(|| anyhow!(super::delta::error(status, &body)))?;
        files
            .store()
            .set_meta("me", &format!("{}\n{}", me.email, me.id))?;
        Ok(me)
    }

    /// Looks for changes in the shared items that Finder knows.
    pub(super) fn update_shared(&self, files: &Files) -> Result<bool> {
        if !files.onedrive {
            return Ok(false);
        }
        let mut changed = false;
        let mut folders: Vec<String> = {
            let mut store = files.store();
            let name = t("Shared with me");
            if store
                .get(SHARED)?
                .is_none_or(|i| i.mtime < NO_TIME || !i.name.starts_with(name))
            {
                let born = super::nav::born(&store)?;
                let others = store.children(ROOT, "", usize::MAX >> 1)?;
                let others = others.iter().filter(|i| i.id != SHARED);
                changed = store.put(&folder(others.map(|i| i.name.as_str()), born))?;
            }
            let listed = store.listed()?.into_iter();
            listed
                .filter(|id| id.starts_with(PREFIX))
                .take(FOLDERS)
                .collect()
        };
        let last = *files.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if last.is_none_or(|at| at.elapsed() >= LIST_TIME) {
            folders.push(SHARED.into());
        }
        let listed = match folders.as_slice() {
            [] => Ok(false),
            some => self.refresh_shared(files, some),
        };
        match listed {
            Ok(more) => Ok(changed || more),
            // Finder must know the new folder, also without its content.
            Err(_) if changed => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// The shared file online now, and the address of its content.
    fn look_shared(&self, files: &Files, item: &Item) -> Result<Option<(Item, String)>> {
        let (graph, _) = self.graph(files)?;
        let (status, body) = graph.item(&address(&item.id)?)?;
        match status {
            200 => {}
            403 => bail!(Coded(Code::Denied, "the owner does not allow it")),
            s if is_gone(s) => return Ok(None),
            s => bail!(super::delta::error(s, &body)),
        }
        let Some(mut now) = entry(&item.parent, &body).filter(|n| !n.is_dir) else {
            return Ok(None);
        };
        // The name can have a number (`unique_names`).
        if item.parent == SHARED {
            now.name.clone_from(&item.name);
        }
        now.id.clone_from(&item.id);
        let url = body["@microsoft.graph.downloadUrl"].as_str();
        // The owner can allow only the view in the browser.
        let url = url.filter(|u| u.starts_with("https://")).ok_or_else(|| {
            anyhow!(Coded(
                Code::Denied,
                "the owner does not allow the download of this file"
            ))
        })?;
        Ok(Some((now, url.into())))
    }

    /// Downloads a shared file into the staging folder. Gives its name there,
    /// and the version of the content.
    pub(super) fn fetch_shared(
        &self,
        files: &Files,
        item: &Item,
        stream: &mut TcpStream,
    ) -> Result<(String, Item)> {
        let Some((before, url)) = self.look_shared(files, item)? else {
            if self.refresh_shared(files, std::slice::from_ref(&item.parent))? {
                self.changed(files);
            }
            return Err(not_found());
        };
        let client = self.client();
        let name = self.next_file.fetch_add(1, Ordering::Relaxed).to_string();
        let result = run_job(
            &client,
            "operations/copyurl",
            json!({ "fs": self.staging, "remote": name, "url": url }),
            stream,
        )
        .map_err(download_error)
        .and_then(|()| {
            let after = self.look_shared(files, item)?.map(|(now, _)| now);
            if after.as_ref() != Some(&before) {
                bail!("the file changed online during the download");
            }
            // OneDrive for work writes properties into an Office file.
            if files.business && is_office(&before.name) {
                return Ok(());
            }
            let file = client.call(
                "operations/stat",
                json!({ "fs": self.staging, "remote": name, "opt": options(files) }),
            )?;
            let file = super::entry("", "", &file["item"])?;
            let hash = before.version != format!("{}-{}", before.size, before.mtime);
            if file.size != before.size || (hash && file.version != before.version) {
                bail!("the downloaded file is different from the file online");
            }
            Ok(())
        });
        if let Err(e) = result {
            let _ = std::fs::remove_file(self.staging.join(&name));
            return Err(e);
        }
        Ok((name, before))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(drive: &str, id: &str, name: &str) -> Value {
        json!({ "id": id, "name": name, "size": 3, "file": { "hashes": { "quickXorHash": "PAYV2pV6MyEEjBwVVRc/MmAoYy4=" } },
                "fileSystemInfo": { "lastModifiedDateTime": "2026-12-12T10:00:00Z" },
                "parentReference": { "driveId": drive } })
    }

    #[test]
    fn an_item_in_two_shared_folders_has_two_identifiers() {
        let one = child_id(SHARED, "b!d#A");
        assert_eq!(one, "shared/A/b!d#A");
        let two = child_id(SHARED, "b!d#B");
        let (x, y) = (child_id(&one, "b!d#X"), child_id(&two, "b!d#X"));
        assert_eq!(
            (x.as_str(), y.as_str()),
            ("shared/A/b!d#X", "shared/B/b!d#X")
        );
        // Also for a folder at a lower level.
        assert_eq!(child_id(&x, "b!d#Y"), "shared/A/b!d#Y");
        assert_eq!(online_id(&x), "b!d#X");
        assert_eq!(address(&x).unwrap(), "drives/b!d/items/X");
        assert!(address("shared/A/b!d#../me").is_err());
        assert!(is_shared(SHARED) && is_shared(&x) && !is_shared("b!d#X"));
        assert_eq!(online_id("path:a/b"), "path:a/b");
    }

    #[test]
    fn a_shared_item_has_the_version_of_its_content() {
        let item = entry(SHARED, &file("d", "A", "a.docx")).unwrap();
        // As `operations/stat` gives it for the downloaded file.
        let hash = "3c0615da957a3321048c1c1555173f326028632e";
        assert_eq!((item.version.as_str(), item.size), (hash, 3));
        assert_eq!(item.parent, SHARED);
        let remote = json!({ "id": "local", "remoteItem": file("d", "A", "a.docx") });
        assert_eq!(entry(SHARED, &remote), Some(item));
        let notebook = json!({ "id": "N", "name": "Notes", "package": {},
                               "parentReference": { "driveId": "d" } });
        assert_eq!(entry(SHARED, &notebook), None);
    }

    #[test]
    fn a_refused_download_is_not_tried_again() {
        let code = |text: &str| super::super::code(&download_error(anyhow!("{text}")));
        assert_eq!(code("CopyURL failed: 403 Forbidden"), Code::Denied);
        assert_eq!(
            code("CopyURL failed: 503 Service Unavailable"),
            Code::Unreachable
        );
    }

    #[test]
    fn equal_names_get_a_number() {
        let names = [
            "Informe.docx",
            "informe.docx",
            "Archivo",
            "Archivo",
            "Archivo (2)",
        ];
        let mut items: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, n)| entry(SHARED, &file("d", &format!("I{i}"), n)).unwrap())
            .collect();
        unique_names(&mut items);
        let names: Vec<_> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Informe.docx",
                "informe (2).docx",
                "Archivo",
                "Archivo (2)",
                "Archivo (2) (2)"
            ]
        );
    }

    #[test]
    fn the_files_of_the_user_and_attachments_are_no_shared_files() {
        let insight = |id: &str| json!({ "resourceReference": { "id": id } });
        let list = [
            insight("drives/b!Own/items/A"),
            insight("drives/b!other/items/B"),
            insight("me/messages/1/attachments/2"),
            json!({}),
        ];
        let ids: Vec<_> = foreign(list.iter().filter_map(reference), "b!own")
            .map(|(_, id)| id)
            .collect();
        assert_eq!(ids, ["b!other#B"]);
    }

    fn me() -> Me {
        Me::from_drive(&json!({ "owner": { "user": { "email": "Ana@Example.com", "id": "U1" } } }))
            .unwrap()
    }

    fn person(email: &str, id: &str) -> Value {
        json!({ "user": { "displayName": "A", "id": id },
                "siteUser": { "email": email, "loginName": format!("i:0#.f|membership|{email}") } })
    }

    #[test]
    fn a_permission_of_the_user_gives_the_access() {
        let read = json!({ "roles": ["read"], "grantedToV2": person("ana@example.com", "") });
        let write = json!({ "roles": ["write"], "grantedToV2": person("bob@example.com", "") });
        assert_eq!(
            access(&[read.clone(), write.clone()], &me(), true),
            Access::View
        );
        let mine = json!({ "roles": ["write"], "grantedToIdentitiesV2": [person("x@example.com", ""), person("", "u1")] });
        assert_eq!(access(&[read, write, mine], &me(), true), Access::Edit);
        let owner = json!({ "roles": ["owner"], "grantedTo": { "user": { "id": "U1" } } });
        assert_eq!(access(&[owner], &me(), true), Access::Edit);
    }

    #[test]
    fn a_link_for_all_people_counts() {
        let link =
            json!({ "roles": ["write"], "link": { "scope": "organization", "type": "edit" } });
        assert_eq!(access(&[link], &me(), true), Access::Edit);
        let link = json!({ "roles": ["read"], "link": { "scope": "anonymous", "type": "view" } });
        assert_eq!(access(&[link], &me(), true), Access::View);
        // A link for some people, without the user.
        let link = json!({ "roles": ["write"], "link": { "scope": "users", "type": "edit" },
                           "grantedToIdentitiesV2": [person("bob@example.com", "")] });
        assert_eq!(access(&[link], &me(), true), Access::Unknown);
    }

    #[test]
    fn a_group_or_a_part_of_the_list_never_gives_view() {
        let read = json!({ "roles": ["read"], "grantedToV2": person("ana@example.com", "") });
        let group = json!({ "roles": ["write"], "grantedToV2": { "siteGroup": { "displayName": "Members" } } });
        assert_eq!(access(&[read.clone(), group], &me(), true), Access::Unknown);
        assert_eq!(
            access(std::slice::from_ref(&read), &me(), false),
            Access::Unknown
        );
        assert_eq!(access(&[], &me(), true), Access::Unknown);
    }

    #[test]
    fn a_login_name_with_a_similar_email_is_not_the_user() {
        let other = json!({ "roles": ["write"], "grantedToV2": { "siteUser": { "loginName": "i:0#.f|membership|xana@example.com" } } });
        assert_eq!(access(&[other], &me(), true), Access::Unknown);
    }
}
