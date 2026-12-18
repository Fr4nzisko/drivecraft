//! The changes of a OneDrive drive, from the delta API of Microsoft Graph.
//!
//! rclone can read the changes too, but its remote control API does not
//! give them. One request tells which folders changed, so DriveCraft does
//! not list every folder that Finder knows.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::browse::millis;

const GRAPH: &str = "https://graph.microsoft.com/v1.0/";
/// The limit of Graph for the requests in one batch.
const BATCH: usize = 20;

/// One changed item. The identifiers have the form of rclone
/// ("<drive>#<item>").
#[derive(Debug, PartialEq)]
pub struct Change {
    pub id: String,
    pub parent: String,
    /// None for a deleted item.
    pub name: Option<String>,
    pub is_dir: bool,
    /// The size of a file, or of all the files in a folder.
    pub size: Option<i64>,
    /// The time of the last change, in milliseconds.
    pub mtime: Option<i64>,
}

pub enum Delta {
    Changes {
        changes: Vec<Change>,
        next: String,
    },
    /// The link is too old: all folders can have changes.
    Expired,
}

pub struct Graph {
    agent: ureq::Agent,
    token: String,
}

impl Graph {
    /// `token` is the access token of the rclone remote.
    pub fn new(token: String) -> Graph {
        Graph {
            agent: crate::rclone::http_agent(Duration::from_secs(60)),
            token,
        }
    }

    fn get(&self, url: &str) -> Result<(u16, Value)> {
        // The token goes only to Microsoft Graph.
        if !url.starts_with(GRAPH) {
            bail!("unexpected address in the answer of OneDrive");
        }
        let mut resp = self
            .agent
            .get(url)
            .header("Authorization", &format!("Bearer {}", self.token))
            .call()?;
        let status = resp.status().as_u16();
        // A page can be larger than the default limit of ureq.
        let body = resp
            .body_mut()
            .with_config()
            .limit(64 * 1024 * 1024)
            .read_json()
            .unwrap_or(Value::Null);
        Ok((status, body))
    }

    /// All entries of a list, at most `most`. `url` is a full address, or the
    /// part after the address of Graph. None: the account does not have this
    /// list.
    pub fn pages(&self, url: &str, most: usize) -> Result<Option<Vec<Value>>> {
        let mut url = match url.starts_with("https://") {
            true => url.to_string(),
            false => format!("{GRAPH}{url}"),
        };
        let mut entries = Vec::new();
        loop {
            let (status, mut body) = self.get(&url)?;
            if matches!(status, 403 | 404 | 410 | 501) {
                return Ok(None);
            }
            let Value::Array(page) = body["value"].take() else {
                bail!(error(status, &body));
            };
            entries.extend(page);
            match body["@odata.nextLink"].as_str() {
                Some(next) if entries.len() < most => url = next.to_string(),
                _ => return Ok(Some(entries)),
            }
        }
    }

    /// One item, with the address of its content.
    pub fn item(&self, address: &str) -> Result<(u16, Value)> {
        self.get(&format!("{GRAPH}{address}"))
    }

    /// The answers to many requests, in the same order. An address is the
    /// part after the address of Graph.
    pub fn batch(&self, urls: &[String]) -> Result<Vec<(u16, Value)>> {
        let mut answers = Vec::new();
        for urls in urls.chunks(BATCH) {
            let requests: Vec<_> = urls
                .iter()
                .enumerate()
                .map(|(n, url)| json!({ "id": n.to_string(), "method": "GET", "url": format!("/{url}") }))
                .collect();
            let mut resp = self
                .agent
                .post(format!("{GRAPH}$batch"))
                .header("Authorization", &format!("Bearer {}", self.token))
                .send_json(json!({ "requests": requests }))?;
            let status = resp.status().as_u16();
            let body = resp
                .body_mut()
                .with_config()
                .limit(64 * 1024 * 1024)
                .read_json()
                .unwrap_or(Value::Null);
            if status != 200 {
                bail!(error(status, &body));
            }
            answers.extend(in_order(body, urls.len())?);
        }
        Ok(answers)
    }

    /// Takes a deleted item out of the recycle bin. Only OneDrive Personal has
    /// this function.
    pub fn restore(&self, item: &str) -> Result<()> {
        let mut resp = self
            .agent
            .post(format!("{GRAPH}me/drive/items/{item}/restore"))
            .header("Authorization", &format!("Bearer {}", self.token))
            .send_json(json!({}))?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(());
        }
        let body = resp.body_mut().read_json().unwrap_or(Value::Null);
        bail!(error(status, &body))
    }

    /// A small picture. Its address comes from Graph, but the token does not
    /// go there. None when it is no picture.
    pub fn picture(&self, url: &str) -> Option<Vec<u8>> {
        if !url.starts_with("https://") {
            return None;
        }
        let mut resp = self.agent.get(url).call().ok()?;
        if resp.status().as_u16() != 200 {
            return None;
        }
        let body = resp.body_mut().with_config().limit(4 * 1024 * 1024);
        body.read_to_vec().ok()
    }

    /// The link for the changes from now on.
    pub fn latest(&self, drive: &str) -> Result<String> {
        let url = format!("{GRAPH}drives/{drive}/root/delta?token=latest");
        let (status, body) = self.get(&url)?;
        match body["@odata.deltaLink"].as_str() {
            Some(link) if status == 200 => Ok(link.to_string()),
            _ => bail!(error(status, &body)),
        }
    }

    /// The identifier of the top folder.
    pub fn root(&self, drive: &str) -> Result<String> {
        let url = format!("{GRAPH}drives/{drive}/root?$select=id,parentReference");
        let (status, body) = self.get(&url)?;
        match item_id(&body) {
            Some(id) if status == 200 => Ok(id),
            _ => bail!(error(status, &body)),
        }
    }

    /// One part of all items in the drive. `link` is the address of the part,
    /// or "" for the first one. It gives the changes, the next address, and
    /// true after the last part: the address is then for the changes since
    /// then. None: the address is too old.
    pub fn part(&self, drive: &str, link: &str) -> Result<Option<(Vec<Change>, String, bool)>> {
        let first = format!(
            "{GRAPH}drives/{drive}/root/delta?$top=1000&$select=id,name,size,parentReference,\
             file,folder,package,deleted,root,remoteItem,fileSystemInfo"
        );
        let (status, body) = self.get(if link.is_empty() { &first } else { link })?;
        if status == 410 && !link.is_empty() {
            return Ok(None);
        }
        if status != 200 {
            bail!(error(status, &body));
        }
        let changes = body["value"].as_array().into_iter().flatten();
        let changes = changes.filter_map(change).collect();
        let next = body["@odata.nextLink"].as_str();
        let last = body["@odata.deltaLink"].as_str();
        let link = next
            .or(last)
            .context("the answer of OneDrive has no link")?;
        Ok(Some((changes, link.into(), next.is_none())))
    }

    pub fn changes(&self, link: &str) -> Result<Delta> {
        let mut changes = Vec::new();
        let mut url = link.to_string();
        loop {
            let (status, body) = self.get(&url)?;
            if status == 410 {
                return Ok(Delta::Expired);
            }
            if status != 200 {
                bail!(error(status, &body));
            }
            changes.extend(
                body["value"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(change),
            );
            if let Some(next) = body["@odata.nextLink"].as_str() {
                url = next.to_string();
            } else if let Some(next) = body["@odata.deltaLink"].as_str() {
                return Ok(Delta::Changes {
                    changes,
                    next: next.to_string(),
                });
            } else {
                bail!("the answer of OneDrive has no link");
            }
        }
    }
}

/// Graph answers the requests of a batch in any order.
fn in_order(mut body: Value, count: usize) -> Result<Vec<(u16, Value)>> {
    let mut answers = vec![None; count];
    for r in body["responses"].as_array_mut().into_iter().flatten() {
        let number = r["id"].as_str().and_then(|n| n.parse::<usize>().ok());
        let status = r["status"].as_u64().unwrap_or(0) as u16;
        if let Some(answer) = number.and_then(|n| answers.get_mut(n)) {
            *answer = Some((status, r["body"].take()));
        }
    }
    let answers: Option<Vec<_>> = answers.into_iter().collect();
    answers.context("OneDrive did not answer all requests")
}

pub(super) fn error(status: u16, body: &Value) -> String {
    let message = body["error"]["message"].as_str().unwrap_or("no message");
    format!("OneDrive: HTTP {status}: {message}")
}

/// The identifier of an item, as rclone makes it (`Item.GetID`).
pub(super) fn item_id(item: &Value) -> Option<String> {
    let remote = &item["remoteItem"];
    let item = if remote["id"].is_string() {
        remote
    } else {
        item
    };
    full_id(item["id"].as_str()?, &item["parentReference"]["driveId"])
}

pub(super) fn full_id(id: &str, drive: &Value) -> Option<String> {
    if id.contains('#') {
        return Some(id.to_string());
    }
    Some(format!("{}#{id}", drive.as_str()?))
}

/// None for the top folder: it has no parent.
fn change(item: &Value) -> Option<Change> {
    if item["root"].is_object() {
        return None;
    }
    let parent = &item["parentReference"];
    let deleted = item["deleted"].is_object();
    Some(Change {
        id: item_id(item)?,
        parent: parent["id"]
            .as_str()
            .and_then(|id| full_id(id, &parent["driveId"]))
            .unwrap_or_default(),
        name: (!deleted).then(|| item["name"].as_str().unwrap_or_default().to_string()),
        is_dir: item["folder"].is_object() || item["remoteItem"]["folder"].is_object(),
        size: item["size"].as_i64(),
        mtime: millis(&item["fileSystemInfo"]["lastModifiedDateTime"]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_identifiers_have_the_form_of_rclone() {
        let file = json!({
            "id": "F1", "name": "a.txt", "file": {}, "size": 7,
            "fileSystemInfo": { "lastModifiedDateTime": "1970-01-01T00:00:01Z" },
            "parentReference": { "driveId": "d", "id": "P" }
        });
        assert_eq!(
            change(&file).unwrap(),
            Change {
                id: "d#F1".into(),
                parent: "d#P".into(),
                name: Some("a.txt".into()),
                is_dir: false,
                size: Some(7),
                mtime: Some(1000),
            }
        );
        // A folder of a different user has the identifier of that drive.
        let shared = json!({
            "id": "L", "name": "Shared",
            "parentReference": { "driveId": "d", "id": "P" },
            "remoteItem": { "id": "R", "folder": {}, "parentReference": { "driveId": "other" } }
        });
        let c = change(&shared).unwrap();
        assert_eq!(
            (c.id.as_str(), c.parent.as_str(), c.is_dir),
            ("other#R", "d#P", true)
        );
    }

    #[test]
    fn the_answers_of_a_batch_have_the_order_of_the_requests() {
        let body = json!({ "responses": [
            { "id": "1", "status": 404, "body": {} },
            { "id": "0", "status": 200, "body": { "name": "a" } },
        ]});
        let answers = in_order(body.clone(), 2).unwrap();
        assert_eq!(answers[0], (200, json!({ "name": "a" })));
        assert_eq!(answers[1].0, 404);
        assert!(in_order(body, 3).is_err());
    }

    #[test]
    fn deleted_items_have_no_name_and_the_top_folder_is_skipped() {
        let deleted = json!({
            "id": "F1", "deleted": {}, "parentReference": { "driveId": "d", "id": "P" }
        });
        assert_eq!(change(&deleted).unwrap().name, None);
        let root = json!({ "id": "R", "root": {}, "parentReference": { "driveId": "d" } });
        assert_eq!(change(&root), None);
    }

    #[test]
    fn the_token_goes_only_to_graph() {
        let graph = Graph::new("secret".into());
        let e = graph.changes("https://graph.microsoft.com.example/x");
        assert!(e.is_err_and(|e| e.to_string().contains("unexpected address")));
    }
}
