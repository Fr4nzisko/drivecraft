//! The pages of the app with the files online (`crate::browse`), for an
//! account with files on demand. Photos and the folders come from the index of
//! Finder (`store`), without a request. Recent (`recent`) and the others ask
//! Microsoft Graph for information only, never for the content of a file.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::delta::{Graph, error, item_id};
use super::shared::{SELECT, SHARED, address, entry, is_gone, is_shared};
use super::store::{Item, ROOT, Store};
use super::{Files, Shared, not_found};
use crate::browse::{CloudItem, Kind, View, join, sort_folder};
use crate::i18n::t;
use crate::settings::nfc;
use crate::snapshot::is_junk;

const PHOTOS: usize = 300;
pub(super) const DELETED: usize = 200;
/// The most items whose people DriveCraft asks for.
const PEOPLE: usize = 400;
/// The most folders that "Shared by me" looks into.
const FOLDERS: usize = 200;

impl Shared {
    /// `root` is the location of the account on this Mac.
    pub(super) fn browse(
        &self,
        account: &str,
        view: &View,
        root: Option<&Path>,
    ) -> Result<Vec<CloudItem>> {
        let files = self.files(account).ok_or_else(not_found)?;
        let files = files.as_ref();
        let mut items = match view {
            View::Recent => self.recent(account, root)?,
            View::Photos => newest(&files.store(), PHOTOS, |name| {
                (Kind::of(name) == Kind::Image).then_some(0)
            })?,
            View::Folder(path) => self.folder_page(files, path)?,
            View::SharedWithMe => self.with_me(files)?,
            View::SharedByMe => self.by_me(files)?,
            View::Bin => self.bin(files)?,
        };
        // The check never downloads, also not the list of a folder.
        if let Some(root) = root
            && *view != View::Bin
            && crate::storage::no_downloads()
        {
            // An item without a path is in no folder of this account.
            let files = items.iter_mut().filter(|i| !i.is_dir && !i.path.is_empty());
            for i in files {
                i.here = crate::storage::is_here(&root.join(&i.path));
            }
        }
        Ok(items)
    }

    /// Lists a folder online when Finder does not know its content yet, as
    /// Finder does it when the user opens the folder there.
    fn list_once(&self, files: &Files, id: &str) -> Result<()> {
        if files.store().is_listed(id)? {
            return Ok(());
        }
        let folder = [id.to_string()];
        let changed = match is_shared(id) {
            true => self.refresh_shared(files, &folder)?,
            false => self.refresh(files, &folder)?,
        };
        if changed {
            self.changed(files);
        }
        Ok(())
    }

    fn folder_page(&self, files: &Files, path: &str) -> Result<Vec<CloudItem>> {
        let mut id = ROOT.to_string();
        for name in path.split('/').filter(|n| !n.is_empty()) {
            self.list_once(files, &id)?;
            let inside = files.store().children(&id, "", i64::MAX as usize)?;
            let name = nfc(name);
            let found = inside
                .into_iter()
                .find(|i| i.is_dir && nfc(&i.name) == name);
            id = found.context(t("This folder does not exist any more."))?.id;
        }
        self.list_once(files, &id)?;
        let inside = files.store().children(&id, "", i64::MAX as usize)?;
        let mut items: Vec<_> = inside
            .iter()
            .filter(|i| !is_junk(&i.name) && !super::is_nav(&i.id))
            .map(|i| cloud_item(i, join(path, &i.name)))
            .collect();
        sort_folder(&mut items);
        Ok(items)
    }

    fn with_me(&self, files: &Files) -> Result<Vec<CloudItem>> {
        self.list_once(files, SHARED)?;
        let mut items = {
            let store = files.store();
            let name = store.get(SHARED)?.map_or_else(String::new, |i| i.name);
            let inside = store.children(SHARED, "", i64::MAX as usize)?;
            let items = inside
                .iter()
                .map(|i| cloud_item(i, join(&name, &i.name)))
                .collect();
            newest_first(items)
        };
        let most = items.len().min(PEOPLE);
        let urls = items[..most]
            .iter()
            .map(|i| Ok(format!("{}?$select=id,shared,createdBy", address(&i.id)?)))
            .collect::<Result<Vec<_>>>()?;
        // Without the people, the list is still useful.
        let answers = match urls.is_empty() {
            true => Vec::new(),
            false => self
                .graph(files)
                .and_then(|(graph, _)| graph.batch(&urls))
                .unwrap_or_default(),
        };
        for (item, (status, body)) in items.iter_mut().zip(answers) {
            if status == 200 {
                item.people = owner(&body).into_iter().collect();
                if let Some(time) = millis(&body["shared"]["sharedDateTime"]) {
                    item.time = time;
                }
            }
        }
        Ok(newest_first(items))
    }

    /// Graph has no list of these items. DriveCraft looks at the items in the
    /// top folder and in the folders there, with a small number of requests.
    fn by_me(&self, files: &Files) -> Result<Vec<CloudItem>> {
        let (graph, drive) = self.graph(files)?;
        let list = |address: &str| format!("{address}/children?$top=200&{SELECT},shared");
        let top = graph
            .pages(&list(&format!("drives/{drive}/root")), usize::MAX)?
            .context("OneDrive does not give the top folder")?;
        let mut found = Vec::new();
        let mut open = Vec::new();
        for v in &top {
            // A link to a folder of a different person is not an item of the user.
            let Some(item) = entry(ROOT, v).filter(|_| !v["remoteItem"].is_object()) else {
                continue;
            };
            let id = item_id(v).unwrap_or_default();
            if v["shared"].is_object() {
                found.push((id, cloud_item(&item, item.name.clone())));
            } else if item.is_dir && open.len() < FOLDERS {
                // An item in a shared folder is not shared by itself.
                open.push((address(&id)?, item.name));
            }
        }
        let urls: Vec<_> = open.iter().map(|(address, _)| list(address)).collect();
        let answers = match urls.is_empty() {
            true => Vec::new(),
            false => graph.batch(&urls)?,
        };
        for ((_, folder), (status, body)) in open.iter().zip(answers) {
            // The Personal Vault refuses its list.
            if status != 200 {
                continue;
            }
            let mut inside = body["value"].as_array().cloned().unwrap_or_default();
            if let Some(next) = body["@odata.nextLink"].as_str() {
                inside.extend(graph.pages(next, usize::MAX)?.unwrap_or_default());
            }
            for v in inside.iter().filter(|v| v["shared"].is_object()) {
                if let Some(item) = entry(ROOT, v) {
                    let id = item_id(v).unwrap_or_default();
                    found.push((id, cloud_item(&item, join(folder, &item.name))));
                }
            }
        }
        for (id, item) in &mut found {
            item.id.clone_from(id);
        }
        let mut items = newest_first(found.into_iter().map(|(_, item)| item).collect());
        let most = items.len().min(PEOPLE);
        let urls = items[..most]
            .iter()
            .map(|i| Ok(format!("{}/permissions", address(&i.id)?)))
            .collect::<Result<Vec<_>>>()?;
        let answers = match urls.is_empty() {
            true => Vec::new(),
            false => graph.batch(&urls).unwrap_or_default(),
        };
        for (item, (status, body)) in items.iter_mut().zip(answers) {
            if status == 200 {
                (item.people, item.by_link) = readers(&body);
            }
        }
        Ok(items)
    }

    /// Graph has no list of the recycle bin. DriveCraft knows the items that
    /// Finder had, and asks if they are really gone: an item can also have
    /// moved to a folder that Finder does not know.
    fn bin(&self, files: &Files) -> Result<Vec<CloudItem>> {
        let mut gone = files.store().gone(DELETED)?;
        gone.retain(|(i, _)| {
            !super::is_nav(&i.id)
                && !is_shared(&i.id)
                && !is_junk(&i.name)
                && address(&i.id).is_ok()
        });
        if gone.is_empty() {
            return Ok(Vec::new());
        }
        let urls = gone
            .iter()
            .map(|(i, _)| Ok(format!("{}?$select=id", address(&i.id)?)))
            .collect::<Result<Vec<_>>>()?;
        let answers = self.graph(files)?.0.batch(&urls)?;
        let store = files.store();
        let mut items = Vec::new();
        for ((i, time), (status, body)) in gone.iter().zip(answers) {
            match status {
                200 => continue,
                s if is_gone(s) => {}
                s => bail!(error(s, &body)),
            }
            let folder = store.path(&i.parent)?.unwrap_or_default();
            items.push(CloudItem {
                time: *time,
                ..cloud_item(i, join(&folder, &i.name))
            });
        }
        Ok(items)
    }

    pub(super) fn restore(&self, account: &str, id: &str) -> Result<()> {
        let files = self.files(account).ok_or_else(not_found)?;
        if files.business {
            bail!(t(
                "OneDrive for work or school does not let other apps restore a file. Restore it on the OneDrive website."
            ));
        }
        // It also checks the characters of the identifier.
        let address = address(id)?;
        let item = address.rsplit('/').next().unwrap_or_default();
        self.graph(&files)?.0.restore(item)?;
        self.look_now.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Pictures of files, as JPEG or PNG data. `found` gets each one. `size`
    /// is a size of Graph: "medium" (176 pixels) or "large" (800 pixels).
    pub(super) fn thumbnails(
        &self,
        account: &str,
        ids: &[String],
        size: &str,
        found: &mut dyn FnMut(&str, Option<Vec<u8>>),
    ) -> Result<()> {
        let files = self.files(account).ok_or_else(not_found)?;
        let ids: Vec<_> = ids
            .iter()
            .filter_map(|id| Some((id, address(id).ok()?)))
            .collect();
        let urls: Vec<_> = ids
            .iter()
            .map(|(_, address)| format!("{address}/thumbnails/0/{size}"))
            .collect();
        let graph: Graph = self.graph(&files)?.0;
        for ((id, _), (status, body)) in ids.into_iter().zip(graph.batch(&urls)?) {
            let url = body["url"].as_str().filter(|_| status == 200);
            found(id, url.and_then(|url| graph.picture(url)));
        }
        Ok(())
    }
}

pub(super) fn cloud_item(i: &Item, path: String) -> CloudItem {
    CloudItem {
        id: i.id.clone(),
        name: i.name.clone(),
        path,
        is_dir: i.is_dir,
        size: u64::try_from(i.size).ok(),
        time: i.mtime,
        ..CloudItem::default()
    }
}

fn newest_first(mut items: Vec<CloudItem>) -> Vec<CloudItem> {
    items.sort_by_key(|i| std::cmp::Reverse(i.time));
    items
}

/// True for a path that the user did not write: a hidden folder, or the
/// packages of a project.
pub(super) fn is_hidden(path: &str) -> bool {
    path.split('/')
        .any(|name| name.starts_with('.') || name.starts_with("~$") || name == "node_modules")
}

pub(super) fn newest(
    store: &Store,
    most: usize,
    group: impl Fn(&str) -> Option<u8>,
) -> Result<Vec<CloudItem>> {
    let visible = |name: &str| !is_junk(name) && !is_hidden(name);
    let now = jiff::Timestamp::now().as_millisecond();
    // More than necessary: the path shows which ones are hidden.
    let found = store.newest(most * 4, now, |name| group(name).filter(|_| visible(name)))?;
    let mut counts = [0; 8];
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for i in found {
        let Some(number) = group(&i.name).map(usize::from) else {
            continue;
        };
        if counts[number] == most {
            continue;
        }
        // An item in two shared folders has two identifiers.
        let online = super::online_id(&i.id).to_ascii_lowercase();
        if let Some(path) = store.path(&i.id)?.filter(|p| !is_hidden(p))
            && seen.insert(online)
        {
            counts[number] += 1;
            items.push(cloud_item(&i, path));
        }
    }
    Ok(items)
}

pub(super) fn millis(v: &Value) -> Option<i64> {
    let time: jiff::Timestamp = v.as_str()?.parse().ok()?;
    Some(time.as_millisecond())
}

fn name_of(identity: &Value) -> Option<String> {
    let user = &identity["user"];
    let name = user["displayName"].as_str().or(user["email"].as_str())?;
    (!name.is_empty()).then(|| name.to_string())
}

/// The person who shares an item with the user.
fn owner(v: &Value) -> Option<String> {
    let shared = &v["shared"];
    [&shared["sharedBy"], &shared["owner"], &v["createdBy"]]
        .into_iter()
        .find_map(name_of)
}

/// The people who can open an item of the user, and true when each person
/// with a link can.
fn readers(v: &Value) -> (Vec<String>, bool) {
    let mut people = Vec::new();
    let mut by_link = false;
    for p in v["value"].as_array().into_iter().flatten() {
        let roles = p["roles"].as_array().into_iter().flatten();
        if roles.into_iter().any(|r| r == "owner") {
            continue;
        }
        by_link |= p["link"]["scope"] == "anonymous";
        // The fields with "V2" replace the others. Not all accounts have them.
        let one = [&p["grantedToV2"], &p["grantedTo"]]
            .into_iter()
            .find_map(name_of);
        people.extend(one);
        let many = [&p["grantedToIdentitiesV2"], &p["grantedToIdentities"]]
            .into_iter()
            .find_map(Value::as_array);
        people.extend(many.into_iter().flatten().filter_map(name_of));
        people.extend(p["invitation"]["email"].as_str().map(String::from));
    }
    people.sort();
    people.dedup();
    (people, by_link)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_owner_is_the_person_who_shares() {
        let user = |name: &str| json!({ "user": { "displayName": name } });
        let item = json!({ "shared": { "owner": user("Ana") }, "createdBy": user("Luis") });
        assert_eq!(owner(&item).as_deref(), Some("Ana"));
        assert_eq!(
            owner(&json!({ "createdBy": user("Luis") })).as_deref(),
            Some("Luis")
        );
        assert_eq!(owner(&json!({ "shared": { "owner": user("") } })), None);
    }

    #[test]
    fn the_readers_are_the_people_without_the_owner() {
        let user = |name: &str| json!({ "user": { "displayName": name } });
        let answer = json!({ "value": [
            { "roles": ["owner"], "grantedToV2": user("Me") },
            { "roles": ["read"], "grantedToV2": user("Luis"), "grantedTo": user("Luis") },
            { "roles": ["read"], "link": { "scope": "users" },
              "grantedToIdentitiesV2": [user("Ana"), user("Luis")] },
            { "roles": ["read"], "link": { "scope": "anonymous" } },
        ]});
        assert_eq!(
            readers(&answer),
            (vec!["Ana".to_string(), "Luis".to_string()], true)
        );
    }

    #[test]
    fn hidden_files_are_not_recent() {
        assert!(is_hidden("Code/.git/objects/ab"));
        assert!(is_hidden("Web/node_modules/a/index.js"));
        assert!(is_hidden("~$Budget.xlsx"));
        assert!(!is_hidden("Docs/a.b.docx"));
    }
}
