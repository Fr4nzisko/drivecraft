//! The changes that the user makes in Finder: new files and folders, new
//! content, new names, moves, and deletes.
//!
//! These rules protect the files. Keep all of them:
//!
//! - An upload replaces only the version that the user had ("base"). When the
//!   file changed online since then, the version of the user gets a name of
//!   its own ("name.conflict1.ext"), and both stay.
//! - A new file, or a new name, never replaces a different file online.
//! - When the user saves a file that is gone online, DriveCraft uploads it
//!   again. The answer "not found" would make macOS delete the local file.
//! - A delete removes only the version that the user had. OneDrive puts it
//!   into its recycle bin.
//! - An error changes nothing on this Mac: macOS keeps the change, and tries
//!   again (`Report::Retry`).

use std::fs;
use std::io::Read;
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;

use super::store::{Item, ROOT};
use super::{Code, Coded, Files, Shared, entry, is_missing, not_found, options, run_job, stat};
use crate::finder::Report;
use crate::rclone::Client;
use crate::settings::is_safe_relative;

/// The new content of a file, in the staging folder. The file goes away with
/// this value.
pub struct Staged {
    folder: PathBuf,
    name: String,
    size: i64,
}

impl Staged {
    /// Reads `size` bytes. Less is an error: the file is not complete.
    pub fn receive(
        folder: PathBuf,
        name: String,
        size: u64,
        mtime: Option<i64>,
        from: impl Read,
    ) -> Result<Staged> {
        let staged = Staged {
            folder,
            name,
            size: size as i64,
        };
        let mut file = fs::File::create(staged.folder.join(&staged.name))?;
        if std::io::copy(&mut from.take(size), &mut file)? != size {
            bail!("the content of the file is not complete");
        }
        // rclone gives the time of the file to the provider.
        if let Some(ms) = mtime.and_then(|ms| u64::try_from(ms).ok()) {
            file.set_modified(UNIX_EPOCH + Duration::from_millis(ms))?;
        }
        Ok(staged)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.folder.join(&self.name));
    }
}

/// The state online after a change.
pub struct Written {
    /// None: the item does not exist online, and cannot be made.
    pub item: Option<Item>,
    /// The content online is different from the content on this Mac.
    pub refetch: bool,
}

/// The change of an item. None: this part did not change.
pub struct Change<'a> {
    pub base: &'a str,
    pub parent: Option<&'a str>,
    pub name: Option<&'a str>,
    pub content: Option<&'a Staged>,
    /// The folder and the name on this Mac, for a file that is gone online.
    pub here: (&'a str, &'a str),
}

fn join(folder: &str, name: &str) -> String {
    match folder {
        "" => name.into(),
        _ => format!("{folder}/{name}"),
    }
}

/// The name of the version that loses a conflict. bisync uses the same form.
fn conflict_name(name: &str, number: usize, is_dir: bool) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !is_dir && !stem.is_empty() => {
            format!("{stem}.conflict{number}.{ext}")
        }
        _ => format!("{name}.conflict{number}"),
    }
}

/// The document formats that OneDrive for work changes after an upload: it
/// writes its own properties into the file.
pub(super) fn is_office(name: &str) -> bool {
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    let formats = [
        "doc", "docx", "docm", "dotx", "xls", "xlsx", "xlsm", "xlsb", "xltx", "ppt", "pptx",
        "pptm", "potx", "ppsx", "vsdx", "one", "pub",
    ];
    formats.iter().any(|f| ext.eq_ignore_ascii_case(f))
}

/// Without a hash, the version is the size and the time: two different
/// contents can have the same one.
fn has_hash(item: &Item) -> bool {
    item.version != format!("{}-{}", item.size, item.mtime)
}

fn same_id(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn check_name(name: &str) -> Result<()> {
    match is_safe_relative(name) && !name.contains('/') {
        true => Ok(()),
        false => Err(anyhow!(Coded(Code::Denied, "the name is not valid"))),
    }
}

/// The file or the folder at `path` online.
pub(super) fn look(
    client: &Client,
    files: &Files,
    parent: &str,
    path: &str,
) -> Result<Option<Item>> {
    let answer = client.call(
        "operations/stat",
        json!({ "fs": files.fs, "remote": path, "opt": options(files) }),
    );
    let answer = match answer {
        Err(e) if is_missing(&e) => return Ok(None),
        other => other?,
    };
    if answer["item"].is_null() {
        return Ok(None);
    }
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    entry(parent, folder, &answer["item"]).map(Some)
}

impl Shared {
    /// The item online now, and its path. When it is not where the database
    /// has it, this looks for changes first: it can have a new name or a new
    /// folder. None: it does not exist any more.
    fn locate(&self, files: &Files, id: &str) -> Result<Option<(Item, String)>> {
        for again in [false, true] {
            let known = {
                let store = files.store();
                store.get(id)?.zip(store.path(id)?)
            };
            let Some((item, path)) = known else {
                return Ok(None);
            };
            let client = self.client();
            let now = match item.is_dir {
                true => look(&client, files, &item.parent, &path)?,
                false => stat(&client, files, &item.parent, &path)?,
            };
            if let Some(now) = now.filter(|n| same_id(&n.id, id) && n.is_dir == item.is_dir) {
                return Ok(Some((now, path)));
            }
            if !again {
                self.forget_paths();
                let changed = match files.onedrive {
                    true => self.update(files)?,
                    false => self.refresh_all(files, std::slice::from_ref(&item.parent))?,
                };
                if changed {
                    self.changed(files);
                }
            }
        }
        Ok(None)
    }

    /// The path of a folder that gets an item.
    fn folder(&self, files: &Files, id: &str) -> Result<String> {
        if id == ROOT {
            return Ok(String::new());
        }
        match self.locate(files, id)? {
            Some((item, path)) if item.is_dir => Ok(path),
            _ => Err(not_found()),
        }
    }

    /// rclone remembers the identifier of each folder path. After a folder
    /// moved or went away, that is wrong.
    pub(super) fn forget_paths(&self) {
        let _ = self.client().call("fscache/clear", json!({}));
    }

    /// A name that no other item in the folder has: `name`, or a conflict
    /// name. `own` is the item that gets the name. Without `own`, a new
    /// folder can take the name of a folder online: it is the same folder,
    /// for example from an earlier try of this change.
    pub(super) fn free_name(
        &self,
        files: &Files,
        parent: &str,
        folder: &str,
        name: &str,
        is_dir: bool,
        own: Option<&str>,
    ) -> Result<String> {
        let client = self.client();
        for number in 0..100 {
            let name = match number {
                0 => name.to_string(),
                n => conflict_name(name, n, is_dir),
            };
            let other = look(&client, files, parent, &join(folder, &name))?;
            let free = other.is_none_or(|o| match own {
                Some(own) => same_id(&o.id, own),
                None => is_dir && o.is_dir,
            });
            if free {
                if number > 0 {
                    self.conflict(files, &name);
                }
                return Ok(name);
            }
        }
        bail!("too many conflicts for \"{name}\"");
    }

    fn conflict(&self, files: &Files, name: &str) {
        (self.report)(Report::Conflict {
            account: files.id.clone(),
            name: name.into(),
        });
    }

    /// The version that the staged file would have online.
    fn version(&self, files: &Files, staged: &Staged) -> Result<String> {
        let answer = self.client().call(
            "operations/stat",
            json!({ "fs": staged.folder, "remote": staged.name, "opt": options(files) }),
        )?;
        Ok(entry("", "", &answer["item"])
            .context("the new content is gone")?
            .version)
    }

    /// Uploads to `path`. The caller made sure that this replaces nothing
    /// that the user did not see. Gives the new item, and true when the
    /// provider changed the content.
    fn upload(
        &self,
        files: &Files,
        staged: &Staged,
        version: &str,
        parent: &str,
        path: &str,
        stream: &mut TcpStream,
    ) -> Result<(Item, bool)> {
        let client = self.client();
        run_job(
            &client,
            "operations/copyfile",
            json!({
                "srcFs": staged.folder,
                "srcRemote": staged.name,
                "dstFs": files.fs,
                "dstRemote": path,
                // rclone deletes the file online when the sizes or the hashes
                // are different. DriveCraft compares them below.
                "_config": { "IgnoreTimes": true, "IgnoreSize": true, "IgnoreChecksum": true },
            }),
            stream,
        )?;
        let item = stat(&client, files, parent, path)?.context("the uploaded file is missing")?;
        // Without a hash, a provider can round the time in the version.
        let same = item.size == staged.size && (!has_hash(&item) || item.version == version);
        if !same && !(files.business && is_office(path)) {
            bail!("the uploaded file is different from the file on this Mac");
        }
        Ok((item, !same))
    }

    /// Uploads the content as a new file: with `name`, or with a conflict
    /// name when a different file has it.
    fn add_file(
        &self,
        files: &Files,
        parent: &str,
        name: &str,
        staged: &Staged,
        stream: &mut TcpStream,
    ) -> Result<(Item, bool)> {
        let folder = self.folder(files, parent)?;
        let version = self.version(files, staged)?;
        for number in 0..100 {
            let name = match number {
                0 => name.to_string(),
                n => conflict_name(name, n, false),
            };
            let path = join(&folder, &name);
            let (item, changed) = match look(&self.client(), files, parent, &path)? {
                // A try before this one uploaded it, without an answer.
                Some(there) if !there.is_dir && there.version == version => (there, false),
                Some(_) => continue,
                None => self.upload(files, staged, &version, parent, &path, stream)?,
            };
            if number > 0 {
                self.conflict(files, &name);
            }
            files.store().record(&item)?;
            return Ok((item, changed));
        }
        bail!("too many conflicts for \"{name}\"");
    }

    pub(super) fn create(
        &self,
        files: &Files,
        parent: &str,
        name: &str,
        is_dir: bool,
        content: Option<&Staged>,
        stream: &mut TcpStream,
    ) -> Result<Written> {
        check_name(name)?;
        if crate::snapshot::is_junk(name) {
            bail!(Coded(Code::Excluded, "a system file stays on this Mac"));
        }
        if let Some(staged) = content.filter(|_| !is_dir) {
            let (item, refetch) = self.add_file(files, parent, name, staged, stream)?;
            return Ok(Written {
                item: Some(item),
                refetch,
            });
        }
        let folder = self.folder(files, parent)?;
        let client = self.client();
        let there = look(&client, files, parent, &join(&folder, name))?;
        let there = there.filter(|t| t.is_dir == is_dir);
        let item = match there {
            Some(there) => there,
            // A file without content is only online, and it is gone there.
            None if !is_dir => {
                return Ok(Written {
                    item: None,
                    refetch: false,
                });
            }
            None => {
                let name = self.free_name(files, parent, &folder, name, true, None)?;
                let path = join(&folder, &name);
                let params = json!({ "fs": files.fs, "remote": path });
                run_job(&client, "operations/mkdir", params, stream)?;
                look(&client, files, parent, &path)?.context("the new folder is missing")?
            }
        };
        files.store().record(&item)?;
        if is_dir {
            // macOS never lists a folder that it made, but only listed folders
            // get the changes from online. The text of the error, without
            // its code: "not found" would delete the folder on this Mac.
            self.refresh(files, std::slice::from_ref(&item.id))
                .map_err(|e| anyhow!("{e:#}"))?;
        }
        Ok(Written {
            refetch: !is_dir,
            item: Some(item),
        })
    }

    pub(super) fn modify(
        &self,
        files: &Files,
        id: &str,
        change: &Change,
        stream: &mut TcpStream,
    ) -> Result<Written> {
        if let Some(name) = change.name {
            check_name(name)?;
            // Not `Excluded`: macOS would then delete the file online.
            if crate::snapshot::is_junk(name) {
                bail!(Coded(Code::Denied, "the name is for a system file"));
            }
        }
        let Some((mut item, path)) = self.locate(files, id)? else {
            // Deleted online. The new content must not get lost.
            let Some(staged) = change.content else {
                return Err(not_found());
            };
            let (parent, name) = change.here;
            let parent = match self.folder(files, parent) {
                Err(e) if super::code(&e) == Code::NotFound => ROOT,
                other => other.map(|_| parent)?,
            };
            let (item, _) = self.add_file(files, parent, name, staged, stream)?;
            return Ok(Written {
                // macOS replaces the old item with this one.
                refetch: !same_id(&item.id, id),
                item: Some(item),
            });
        };
        let mut refetch = false;
        if let Some(staged) = change.content.filter(|_| !item.is_dir) {
            let version = self.version(files, staged)?;
            if item.version == version && (version != change.base || has_hash(&item)) {
                // A try before this one uploaded it, without an answer.
            } else if item.version == change.base {
                let parent = item.parent.clone();
                (item, refetch) = self.upload(files, staged, &version, &parent, &path, stream)?;
            } else {
                // Both sides changed: the version of this Mac gets a new name.
                self.add_file(files, &item.parent, &item.name, staged, stream)?;
                refetch = true;
            }
            // Also when the next step fails: macOS then sends all again.
            self.replace(files, id, &item)?;
        }
        let parent = change.parent.unwrap_or(&item.parent).to_string();
        let name = change.name.unwrap_or(&item.name).to_string();
        if !same_id(&parent, &item.parent) || name != item.name {
            item = self.relocate(files, &item, &path, &parent, &name, stream)?;
            self.replace(files, id, &item)?;
        }
        Ok(Written {
            refetch: refetch || !same_id(&item.id, id),
            item: Some(item),
        })
    }

    /// Records the state of the item `id`. A provider without identifiers
    /// gives an item a new one when it moves.
    fn replace(&self, files: &Files, id: &str, item: &Item) -> Result<()> {
        let mut store = files.store();
        if !same_id(id, &item.id) {
            store.remove(id)?;
        }
        store.record(item)
    }

    /// Moves or renames an item.
    fn relocate(
        &self,
        files: &Files,
        item: &Item,
        path: &str,
        parent: &str,
        name: &str,
        stream: &mut TcpStream,
    ) -> Result<Item> {
        let folder = self.folder(files, parent)?;
        if item.is_dir && (folder == path || folder.starts_with(&format!("{path}/"))) {
            // Someone moved the target folder online: the item stays.
            return Ok(item.clone());
        }
        let name = self.free_name(files, parent, &folder, name, item.is_dir, Some(&item.id))?;
        let target = join(&folder, &name);
        let client = self.client();
        let moved = if item.is_dir {
            // Only the case of the name changes: the two paths are the same
            // folder for OneDrive, so rclone needs a step between them.
            let between = format!("{target}.drivecraft-rename");
            let steps = match path.to_lowercase() == target.to_lowercase() {
                true => vec![(path, between.as_str()), (&between, &target)],
                false => vec![(path, target.as_str())],
            };
            let moved = steps.into_iter().try_for_each(|(from, to)| {
                run_job(
                    &client,
                    "sync/move",
                    json!({
                        "srcFs": format!("{}{from}", files.fs),
                        "dstFs": format!("{}{to}", files.fs),
                        "createEmptySrcDirs": true,
                        "deleteEmptySrcDirs": true,
                    }),
                    stream,
                )
            });
            self.forget_paths();
            moved
        } else {
            run_job(
                &client,
                "operations/movefile",
                json!({
                    "srcFs": files.fs, "srcRemote": path,
                    "dstFs": files.fs, "dstRemote": target,
                }),
                stream,
            )
        };
        moved?;
        look(&client, files, parent, &target)?.context("the moved item is missing")
    }

    pub(super) fn delete(
        &self,
        files: &Files,
        id: &str,
        base: &str,
        recursive: bool,
        stream: &mut TcpStream,
    ) -> Result<()> {
        if id == ROOT {
            bail!(Coded(Code::Rejected, "the top folder stays"));
        }
        let Some((item, path)) = self.locate(files, id)? else {
            return files.store().remove(id);
        };
        let client = self.client();
        let params = json!({ "fs": files.fs, "remote": path });
        if item.is_dir {
            if !recursive {
                let list = client.call("operations/list", params.clone())?;
                if list["list"].as_array().is_none_or(|l| !l.is_empty()) {
                    bail!(Coded(Code::NotEmpty, "the folder is not empty"));
                }
            }
            let method = match recursive {
                true => "operations/purge",
                false => "operations/rmdir",
            };
            run_job(&client, method, params, stream)?;
            self.forget_paths();
        } else {
            if item.version != base {
                files.store().record(&item)?;
                bail!(Coded(Code::Rejected, "the file changed online"));
            }
            run_job(&client, "operations/deletefile", params, stream)?;
        }
        files.store().remove(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conflict_keeps_the_extension() {
        assert_eq!(conflict_name("a.b.docx", 1, false), "a.b.conflict1.docx");
        assert_eq!(conflict_name("notes", 2, false), "notes.conflict2");
        assert_eq!(conflict_name(".env", 1, false), ".env.conflict1");
        assert_eq!(conflict_name("v1.2", 1, true), "v1.2.conflict1");
    }

    #[test]
    fn a_name_is_never_a_path() {
        for name in ["", ".", "..", "a/b", "/a"] {
            assert!(check_name(name).is_err(), "{name}");
        }
        assert!(check_name("Informe 2026.docx").is_ok());
    }
}
