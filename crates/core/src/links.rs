//! "Share Link" and "View Online" in the context menus of Finder: the web
//! addresses of a file or folder in OneDrive.
//!
//! The addresses come from Microsoft Graph, not from rclone: for a personal
//! account, `operations/publiclink` gives an address that downloads the file,
//! not the page that the user wants to share.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::i18n::{t, tf};
use crate::rclone::Client;
use crate::settings::Account;

const GRAPH: &str = "https://graph.microsoft.com";

/// What the user selected in the menu. The names are in
/// macos/FinderMenu/Menu.swift and macos/FinderExtension/build.sh too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Makes a link that other people can open.
    Share,
    /// "View Online": opens the item on the OneDrive website. Not "online":
    /// that is a mode of the Finder extension (`finder::Mode`).
    View,
    /// Shows the path on this computer.
    Path,
}

/// The file or folder of a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A full local path in the folder of an account.
    Local(PathBuf),
    /// An item of the Finder location (`ondemand`).
    Item { account: String, id: String },
}

/// Who can open a shared link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audience {
    Anyone,
    Organization,
    /// Only the people who have access already.
    Existing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// The name of the file or folder.
    pub name: String,
    pub url: String,
    /// None for the address of "View Online": it changes no permission.
    pub audience: Option<Audience>,
}

/// An item of a drive, for the address of a request.
#[derive(Debug, PartialEq)]
struct Place {
    drive: String,
    /// None for the top folder.
    item: Option<String>,
}

impl Place {
    /// `id` has the form of rclone: "<drive>#<item>", or only the item in the
    /// drive of the account.
    fn new(id: &str, own_drive: &str) -> Result<Place> {
        let (drive, item) = id.split_once('#').unwrap_or((own_drive, id));
        // The parts go into an address.
        let valid = |s: &str| {
            let plain = |b: u8| b.is_ascii_alphanumeric() || b"!-_".contains(&b);
            !s.is_empty() && s.bytes().all(plain)
        };
        if !valid(drive) || !valid(item) {
            bail!("unexpected item identifier");
        }
        Ok(Place {
            drive: drive.into(),
            item: (item != "root").then(|| item.into()),
        })
    }

    fn path(&self) -> String {
        match &self.item {
            Some(item) => format!("/drives/{}/items/{item}", self.drive),
            None => format!("/drives/{}/root", self.drive),
        }
    }
}

/// One item online, for requests to Microsoft Graph.
pub(crate) struct Online {
    agent: ureq::Agent,
    auth: String,
    graph: String,
    place: Place,
}

impl Online {
    /// `path` is the path in the account ("" for the top folder); `id` replaces
    /// it when it is known.
    pub(crate) fn open(
        client: &Client,
        account: &Account,
        path: &str,
        id: Option<&str>,
        share: bool,
    ) -> Result<Online> {
        if account.provider != "onedrive" {
            bail!(t("Only OneDrive accounts have this function."));
        }
        let id = match id {
            Some(id) => online_id(id).to_string(),
            None if path.is_empty() => "root".into(),
            None => item_id(client, account, path)?,
        };
        if share && id == "root" {
            bail!(t("You cannot share the top folder of an account."));
        }
        let remote = client.call("config/get", json!({ "name": account.id }))?;
        let drive = remote["drive_id"]
            .as_str()
            .context("the account has no drive")?;
        let place = Place::new(&id, drive)?;
        let token = access_token(client, &account.id, &account.remote_fs(), &remote)?;
        Ok(Online {
            agent: crate::rclone::http_agent(Duration::from_secs(60)),
            auth: format!("Bearer {token}"),
            graph: GRAPH.into(),
            place,
        })
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn fake(graph: String) -> Online {
        Online {
            agent: crate::rclone::http_agent(Duration::from_secs(5)),
            auth: "Bearer test".into(),
            graph,
            place: Place::new("D#I", "D").unwrap(),
        }
    }

    fn url(&self, beta: bool, rest: &str) -> String {
        let version = if beta { "beta" } else { "v1.0" };
        format!("{}/{version}{}{rest}", self.graph, self.place.path())
    }

    /// `rest` is the part after the address of the item.
    pub(crate) fn get(&self, rest: &str) -> Result<(u16, Value)> {
        let request = self.agent.get(self.url(false, rest));
        Ok(read(request.header("Authorization", &self.auth).call()?))
    }

    pub(crate) fn post(&self, beta: bool, rest: &str, body: &Value) -> Result<(u16, Value)> {
        let request = self.agent.post(self.url(beta, rest));
        let request = request.header("Authorization", &self.auth);
        Ok(read(request.send_json(body)?))
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn delete(&self, rest: &str) -> Result<(u16, Value)> {
        let request = self.agent.delete(self.url(false, rest));
        Ok(read(request.header("Authorization", &self.auth).call()?))
    }
}

fn read(mut answer: ureq::http::Response<ureq::Body>) -> (u16, Value) {
    let status = answer.status().as_u16();
    (status, answer.body_mut().read_json().unwrap_or(Value::Null))
}

#[cfg(target_os = "macos")]
pub(crate) use crate::ondemand::online_id;

/// Only files on demand (macOS) have identifiers of their own.
#[cfg(not(target_os = "macos"))]
pub(crate) fn online_id(id: &str) -> &str {
    id
}

/// Asks OneDrive for the address of an item. `path` is the path in the
/// account ("" for the top folder); `id` replaces it when it is known.
pub(crate) fn find(
    client: &Client,
    account: &Account,
    path: &str,
    id: Option<&str>,
    action: Action,
) -> Result<Link> {
    let online = Online::open(client, account, path, id, action == Action::Share)?;
    let (status, item) = online.get("?$select=name,webUrl")?;
    let link = view_link(status, &item)?;
    if action != Action::Share {
        return Ok(link);
    }
    // No `scope`: OneDrive uses the default of the organization, and
    // "anonymous" for a personal account. The same request again gives the
    // same link.
    let (status, body) = online.post(false, "/createLink", &json!({ "type": "view" }))?;
    shared_link(link.name, status, &body)
}

/// The identifier of the item at `path`. rclone also finds an item in a
/// shared folder, which is in the drive of a different user.
fn item_id(client: &Client, account: &Account, path: &str) -> Result<String> {
    let answer = client.call(
        "operations/stat",
        json!({
            "fs": account.remote_fs(),
            "remote": path,
            "opt": { "noModTime": true, "noMimeType": true },
        }),
    )?;
    match answer["item"]["ID"].as_str().filter(|id| !id.is_empty()) {
        Some(id) => Ok(id.to_string()),
        None => bail!(tf(
            "\"{name}\" is not in OneDrive yet. Sync it first.",
            &[("name", path.rsplit('/').next().unwrap_or(path))],
        )),
    }
}

/// The access token of a OneDrive remote. rclone renews an ended token at its
/// next request, and saves it.
pub(crate) fn access_token(client: &Client, id: &str, fs: &str, remote: &Value) -> Result<String> {
    let parse = |remote: &Value| -> Result<(String, bool)> {
        let token: Value = serde_json::from_str(remote["token"].as_str().context("no token")?)?;
        let access = token["access_token"].as_str().context("no access token")?;
        let valid = token["expiry"]
            .as_str()
            .and_then(|t| t.parse::<jiff::Timestamp>().ok())
            .is_some_and(|t| t > jiff::Timestamp::now());
        Ok((access.to_string(), valid))
    };
    let (access, valid) = parse(remote)?;
    if valid {
        return Ok(access);
    }
    client.call("operations/about", json!({ "fs": fs }))?;
    let remote = client.call("config/get", json!({ "name": id }))?;
    Ok(parse(&remote)?.0)
}

fn view_link(status: u16, item: &Value) -> Result<Link> {
    Ok(Link {
        name: item["name"].as_str().unwrap_or_default().into(),
        url: web_address(status, item, &item["webUrl"])?,
        audience: None,
    })
}

fn shared_link(name: String, status: u16, body: &Value) -> Result<Link> {
    let link = &body["link"];
    Ok(Link {
        name,
        url: web_address(status, body, &link["webUrl"])?,
        audience: Some(match link["scope"].as_str() {
            Some("organization") => Audience::Organization,
            Some("users" | "existingAccess") => Audience::Existing,
            // Also without a scope: never say that a link is more private
            // than it can be.
            _ => Audience::Anyone,
        }),
    })
}

/// The web address `url` in an answer. The app opens it, so it must not be
/// the address of a file or of a program.
pub(crate) fn web_address(status: u16, body: &Value, url: &Value) -> Result<String> {
    match url.as_str() {
        Some(url) if (200..300).contains(&status) && url.starts_with("https://") => Ok(url.into()),
        _ => bail!(
            body["error"]["message"]
                .as_str()
                .map_or_else(|| format!("OneDrive: HTTP {status}"), String::from)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_has_the_drive_and_the_item() {
        let url = |id| Place::new(id, "b!own-_1").unwrap().path();
        assert_eq!(url("D1#D1!23"), "/drives/D1/items/D1!23");
        assert_eq!(url("01AB"), "/drives/b!own-_1/items/01AB");
        assert_eq!(url("root"), "/drives/b!own-_1/root");
        for bad in ["", "#", "D1#", "D1#a/../b", "D1#a?x", "path:a b", "a#b#c"] {
            assert!(Place::new(bad, "own").is_err(), "{bad}");
        }
    }

    #[test]
    fn a_link_says_who_can_open_it() {
        let link = |scope: Value| {
            let body = json!({ "link": { "webUrl": "https://1drv.ms/x", "scope": scope } });
            shared_link("a.txt".into(), 201, &body)
                .unwrap()
                .audience
                .unwrap()
        };
        assert_eq!(link(json!("anonymous")), Audience::Anyone);
        assert_eq!(link(json!("organization")), Audience::Organization);
        assert_eq!(link(json!("users")), Audience::Existing);
        assert_eq!(link(Value::Null), Audience::Anyone);
    }

    #[test]
    fn an_error_gives_its_message() {
        let body = json!({ "error": { "message": "Sharing is disabled." } });
        let e = shared_link("a".into(), 403, &body).unwrap_err();
        assert_eq!(e.to_string(), "Sharing is disabled.");
        let e = view_link(502, &Value::Null).unwrap_err();
        assert_eq!(e.to_string(), "OneDrive: HTTP 502");
    }

    #[test]
    fn only_a_web_address_opens() {
        let ok = view_link(
            200,
            &json!({ "name": "a", "webUrl": "https://x.sharepoint.com/a" }),
        );
        assert_eq!(ok.unwrap().url, "https://x.sharepoint.com/a");
        for url in ["file:///Applications/x.app", "http://x", ""] {
            assert!(view_link(200, &json!({ "name": "a", "webUrl": url })).is_err());
        }
    }
}
