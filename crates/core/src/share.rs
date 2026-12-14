//! The window "Share" of Finder: who can use a link, what they can do, and the
//! people and links that have access now.
//!
//! The window is in `macos/Share`. It has no rules of its own: `info` tells it
//! what the item allows, and `create` makes the permission with Microsoft
//! Graph. A link must never allow more than the window said, so `create`
//! compares the answer of OneDrive with the settings. When they differ, the
//! user gets an error and no link.

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::i18n::{t, tf};
use crate::links::{Online, web_address};

/// The longest message of an invitation (a limit of Graph).
const MESSAGE: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Anyone,
    Organization,
    /// Only the people who have access already. No permission changes.
    Existing,
    /// The people that the user types.
    People,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Edit,
    /// Only comments and suggestions: Word files of a work or school account.
    Review,
    View,
    /// "Cannot download": only files of a work or school account.
    Block,
}

/// The settings of the window.
#[derive(Clone, Debug, Deserialize)]
pub struct Options {
    pub scope: Scope,
    pub role: Role,
    /// Email addresses, with spaces, commas, semicolons, or new lines between them.
    #[serde(default)]
    pub people: String,
    #[serde(default)]
    pub message: String,
    /// "Send": OneDrive sends an email to the people.
    #[serde(default)]
    pub send: bool,
    #[serde(default)]
    pub expires: Option<Timestamp>,
    #[serde(default)]
    pub password: String,
}

/// A link or a person with access to the item.
#[derive(Debug, Default, PartialEq, Serialize)]
struct Access {
    id: String,
    /// None for a person.
    scope: Option<Scope>,
    role: Option<Role>,
    /// The people of a link, or the person.
    people: Vec<String>,
    url: Option<String>,
    expires: Option<Timestamp>,
    password: bool,
    owner: bool,
    /// The permission comes from a folder above, so it cannot go here.
    inherited: bool,
}

struct Item {
    name: String,
    url: String,
    is_dir: bool,
    personal: bool,
}

impl Item {
    fn read(online: &Online) -> Result<Item> {
        let (status, item) = online.get("?$select=name,webUrl,folder,parentReference")?;
        Ok(Item {
            url: web_address(status, &item, &item["webUrl"])?,
            name: item["name"].as_str().unwrap_or_default().into(),
            is_dir: item["folder"].is_object(),
            // The drive can be the one of a different person.
            personal: item["parentReference"]["driveType"] == "personal",
        })
    }

    fn scopes(&self) -> &'static [Scope] {
        match self.personal {
            true => &[Scope::Anyone, Scope::Existing, Scope::People],
            false => &[
                Scope::Anyone,
                Scope::Organization,
                Scope::Existing,
                Scope::People,
            ],
        }
    }

    fn roles(&self) -> Vec<Role> {
        let name = self.name.to_lowercase();
        let word = name.ends_with(".docx") || name.ends_with(".docm");
        let file = !self.personal && !self.is_dir;
        [
            (Role::Edit, true),
            (Role::Review, file && word),
            (Role::View, true),
            (Role::Block, file),
        ]
        .into_iter()
        .filter_map(|(role, has)| has.then_some(role))
        .collect()
    }
}

fn scope_texts(scope: Scope) -> (&'static str, &'static str) {
    match scope {
        Scope::Anyone => (
            t("Anyone with the link"),
            t("No sign-in is necessary. People can give the link to others."),
        ),
        Scope::Organization => (
            t("People in your organization"),
            t("They must sign in with their work or school account."),
        ),
        Scope::Existing => (
            t("Only people with existing access"),
            t("The link changes no permission."),
        ),
        Scope::People => (
            t("People you choose"),
            t("Only the people whose email addresses you type."),
        ),
    }
}

fn role_texts(role: Role) -> (&'static str, &'static str) {
    match role {
        Role::Edit => (t("Can edit"), t("Make any changes")),
        Role::Review => (t("Can review"), t("Can only suggest changes")),
        Role::View => (t("Can view"), t("Cannot make changes")),
        Role::Block => (t("Cannot download"), t("Can view, but not download")),
    }
}

/// What the window shows. An account that cannot read the permissions (an item
/// of a different person) gets no list.
pub(crate) fn info(online: &Online) -> Result<Value> {
    let item = Item::read(online)?;
    let scopes: Vec<_> = item
        .scopes()
        .iter()
        .map(|s| {
            let (title, note) = scope_texts(*s);
            json!({
                "id": s,
                "title": title,
                "note": note,
                "password": *s == Scope::Anyone,
                "expires": matches!(s, Scope::Anyone | Scope::People),
            })
        })
        .collect();
    let roles: Vec<_> = item
        .roles()
        .iter()
        .map(|r| {
            let (title, note) = role_texts(*r);
            json!({ "id": r, "title": title, "note": note })
        })
        .collect();
    let access = access(online).unwrap_or_default();
    Ok(json!({
        "name": item.name,
        "personal": item.personal,
        "scope": match item.personal {
            true => Scope::Anyone,
            // The smallest audience: the user selects a larger one.
            false => Scope::People,
        },
        "scopes": scopes,
        "roles": roles,
        "access": access,
        "texts": texts(),
        "language": crate::i18n::code(),
    }))
}

/// The texts of `macos/Share/ShareView.swift`.
fn texts() -> Value {
    json!({
        "title": t("Share \"{name}\""),
        "people": t("Add email addresses"),
        "message": t("Add a message"),
        "no_message": t("OneDrive sends no message with these settings."),
        "copy": t("Copy link"),
        "send": t("Send"),
        "settings": t("Link settings"),
        "works_for": t("The link works for"),
        "more": t("More settings"),
        "expires": t("Expiration date"),
        "password": t("Password"),
        "apply": t("Apply"),
        "back": t("Back"),
        "close": t("Close"),
        "access": t("Who has access"),
        "nobody": t("Nobody else has access."),
        "owner": t("Owner"),
        "inherited": t("From a folder above"),
        "remove": t("Remove access"),
        "remove_ask": t("Remove this access? The link or the person cannot open the item any more."),
        "cancel": t("Cancel"),
        "copied": t("Link copied"),
        "sent": t("Invitation sent"),
        "reused": t("This link existed before. If the new password does not work, remove the link and make it again."),
        "until": t("until {date}"),
        "with_password": t("with a password"),
        "need_people": t("Type an email address, or select a different audience in the link settings."),
        "anyone_edits": t("Anyone who gets this link can change the content without a sign-in."),
    })
}

/// The request to Graph.
#[derive(Debug, PartialEq)]
enum Plan {
    /// The address of the item.
    Address,
    Link {
        beta: bool,
        body: Value,
    },
    Invite(Value),
}

fn addresses(text: &str) -> Result<Vec<&str>> {
    let people: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .filter(|s| !s.is_empty())
        .collect();
    for p in &people {
        let valid = p.split_once('@').is_some_and(|(name, host)| {
            !name.is_empty() && host.contains('.') && !host.contains('@')
        });
        if !valid {
            bail!(tf("\"{text}\" is not an email address.", &[("text", p)]));
        }
    }
    Ok(people)
}

fn plan(item: &Item, o: &Options, now: Timestamp) -> Result<Plan> {
    if !item.scopes().contains(&o.scope) || !item.roles().contains(&o.role) {
        bail!(t("OneDrive does not allow these settings for this item."));
    }
    let people = addresses(&o.people)?;
    if (o.send || o.scope == Scope::People) && people.is_empty() {
        bail!(t(
            "Type an email address, or select a different audience in the link settings."
        ));
    }
    if o.scope == Scope::Existing {
        if o.send {
            bail!(t("OneDrive cannot send this link. Copy it."));
        }
        return Ok(Plan::Address);
    }
    if !o.password.is_empty() && o.scope != Scope::Anyone
        || o.expires.is_some() && o.scope == Scope::Organization
    {
        bail!(t("OneDrive does not allow these settings for this item."));
    }
    if o.expires.is_some_and(|e| e <= now) {
        bail!(t("The expiration date must be in the future."));
    }
    let message = o.message.trim();
    if message.chars().count() > MESSAGE {
        bail!(t("The message is too long."));
    }
    let recipients: Vec<_> = people.iter().map(|p| json!({ "email": p })).collect();
    let plain = matches!(o.role, Role::Edit | Role::View);
    // For a work or school account, an invitation has no expiration date, and
    // it always needs a sign-in. Then only a link does what the user wants.
    let invite = match item.personal {
        true => o.send || o.scope == Scope::People,
        false => o.send && o.scope == Scope::People && plain && o.expires.is_none(),
    };
    let mut body = if invite {
        let mut body = json!({
            "recipients": recipients,
            "requireSignIn": o.scope == Scope::People,
            "sendInvitation": o.send,
            "roles": [if o.role == Role::Edit { "write" } else { "read" }],
        });
        if o.send && !message.is_empty() {
            body["message"] = json!(message);
        }
        body
    } else {
        // A message that nobody gets must not go away without a word.
        if o.send && !message.is_empty() {
            bail!(t("OneDrive sends no message with these settings."));
        }
        let mut body = json!({
            "type": match o.role {
                Role::Edit => "edit",
                Role::Review => "review",
                Role::View => "view",
                Role::Block => "blocksDownload",
            },
            "scope": match o.scope {
                Scope::Anyone => "anonymous",
                Scope::Organization => "organization",
                Scope::People | Scope::Existing => "users",
            },
        });
        if o.send || o.scope == Scope::People {
            body["recipients"] = json!(recipients);
            body["sendNotification"] = json!(o.send);
        }
        body
    };
    if let Some(expires) = o.expires {
        body["expirationDateTime"] = json!(expires);
    }
    if !o.password.is_empty() {
        body["password"] = json!(o.password);
    }
    if invite {
        return Ok(Plan::Invite(body));
    }
    // v1.0 has no recipients, no "review", no "blocksDownload", and a password
    // only for a personal account.
    let beta = !item.personal && !(plain && o.password.is_empty() && body["recipients"].is_null());
    Ok(Plan::Link { beta, body })
}

/// A permission of Graph.
fn permission(p: &Value) -> Access {
    let link = &p["link"];
    let has = |role: &str| {
        p["roles"]
            .as_array()
            .is_some_and(|roles| roles.iter().any(|r| r == role))
    };
    let role = match link["type"].as_str() {
        // First: never say that a link allows less than it does.
        _ if has("write") || has("owner") => Role::Edit,
        Some("edit") => Role::Edit,
        Some("blocksDownload") => Role::Block,
        _ if link["preventsDownload"] == true => Role::Block,
        Some("review") => Role::Review,
        _ => Role::View,
    };
    let granted = p["grantedToV2"].is_object() || p["grantedTo"].is_object();
    // A personal account also gives an address, without a type or a scope, to
    // the owner and to each person. That is no link for others.
    let direct = has("owner") || granted && !link["type"].is_string() && !link["scope"].is_string();
    let is_link = link["webUrl"].is_string() && p["invitation"].is_null() && !direct;
    let scope = is_link.then(|| {
        match link["scope"].as_str() {
            Some("organization") => Scope::Organization,
            Some("users") => Scope::People,
            Some("existingAccess") => Scope::Existing,
            // Also without a scope: never say that a link is more private
            // than it can be.
            _ => Scope::Anyone,
        }
    });
    let name = |who: &Value| {
        ["user", "siteUser", "group", "siteGroup"]
            .iter()
            .find_map(|kind| {
                let who = &who[kind];
                let text = |key: &str| who[key].as_str().filter(|s| !s.is_empty());
                text("displayName").or(text("email")).map(String::from)
            })
    };
    let several = p["grantedToIdentitiesV2"]
        .as_array()
        .or(p["grantedToIdentities"].as_array());
    let mut people: Vec<String> = several.into_iter().flatten().filter_map(name).collect();
    if people.is_empty() {
        people.extend(name(&p["grantedToV2"]).or_else(|| name(&p["grantedTo"])));
    }
    if people.is_empty() {
        people.extend(p["invitation"]["email"].as_str().map(String::from));
    }
    Access {
        id: p["id"].as_str().unwrap_or_default().into(),
        scope,
        role: Some(role),
        people,
        url: link["webUrl"]
            .as_str()
            .filter(|u| u.starts_with("https://"))
            .map(String::from),
        // OneDrive also writes "no date" as the year 1.
        expires: p["expirationDateTime"]
            .as_str()
            .and_then(|e| e.parse::<Timestamp>().ok())
            .filter(|e| *e > Timestamp::UNIX_EPOCH),
        password: p["hasPassword"] == true,
        owner: has("owner"),
        inherited: p["inheritedFrom"].is_object(),
    }
}

fn access(online: &Online) -> Result<Vec<Access>> {
    let (status, body) = online.get("/permissions")?;
    let list = body["value"]
        .as_array()
        .with_context(|| error(status, &body))?;
    let mut list: Vec<Access> = list
        .iter()
        .map(permission)
        .filter(|a| a.url.is_some() || !a.people.is_empty())
        .collect();
    list.sort_by_key(|a| (a.scope.is_none(), !a.owner));
    Ok(list)
}

/// The settings that OneDrive did not use.
fn differences(o: &Options, got: &Access) -> Vec<&'static str> {
    let day = jiff::SignedDuration::from_hours(24);
    [
        (t("Audience"), got.scope.is_some_and(|s| s != o.scope)),
        (t("Permission"), got.role != Some(o.role)),
        // The organization can set an earlier date.
        (
            t("Expiration date"),
            o.expires
                .is_some_and(|want| got.expires.is_none_or(|e| e.duration_since(want) > day)),
        ),
        (t("Password"), !o.password.is_empty() && !got.password),
    ]
    .into_iter()
    .filter_map(|(name, differs)| differs.then_some(name))
    .collect()
}

fn error(status: u16, body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .map_or_else(|| format!("OneDrive: HTTP {status}"), String::from)
}

/// Makes the link, or sends the invitation. The answer has the real settings of
/// the link, which can be stricter than the ones that the user selected.
pub(crate) fn create(online: &Online, o: &Options) -> Result<Value> {
    let item = Item::read(online)?;
    match plan(&item, o, Timestamp::now())? {
        Plan::Address => Ok(json!({ "link": Access {
            scope: Some(Scope::Existing),
            url: Some(item.url),
            ..Access::default()
        }})),
        Plan::Link { beta, body } => {
            let (status, answer) = online.post(beta, "/createLink", &body)?;
            // OneDrive does not change the password or the date of a link that
            // exists. Its answer is only "Access is denied".
            if status == 403
                && let Some(old) = same_link(online, o)
            {
                let mut settings = differences(o, &old);
                if settings.is_empty() {
                    settings.extend(o.expires.map(|_| t("Expiration date")));
                    settings.extend((!o.password.is_empty()).then(|| t("Password")));
                }
                if !settings.is_empty() {
                    bail!(other_settings(&settings.join(", ")));
                }
            }
            if status == 403 && o.scope == Scope::Anyone && !item.personal {
                bail!(
                    "{} ({})",
                    t("Your organization does not allow this link. Select a different audience."),
                    error(status, &answer)
                );
            }
            web_address(status, &answer, &answer["link"]["webUrl"])?;
            let got = permission(&answer);
            let differences = differences(o, &got).join(", ");
            if differences.is_empty() {
                // Graph does not say if the old link got the new password.
                let reused = status == 200 && !o.password.is_empty();
                return Ok(json!({ "link": got, "reused": reused }));
            }
            // 200: the link existed before, and other people can use it.
            if status == 201 && remove_id(online, &got.id).is_ok() {
                bail!(tf(
                    "OneDrive did not use these settings: {settings}. DriveCraft removed the new link.",
                    &[("settings", &differences)],
                ));
            }
            bail!(other_settings(&differences))
        }
        Plan::Invite(body) => {
            let (status, answer) = online.post(false, "/invite", &body)?;
            let Some(list) = answer["value"].as_array().filter(|_| status < 300) else {
                bail!(error(status, &answer));
            };
            // Some people can have access while others do not.
            if let Some(failed) = list.iter().find(|p| p["error"].is_object()) {
                bail!(
                    "{} ({})",
                    t(
                        "OneDrive could not share the item with all these people. Look at \"Who has access\"."
                    ),
                    error(status, failed)
                );
            }
            let given: Vec<Access> = list.iter().map(permission).collect();
            let mut differences: Vec<_> = given
                .iter()
                .flat_map(|got| {
                    differences(
                        &Options {
                            scope: got.scope.unwrap_or(o.scope),
                            ..o.clone()
                        },
                        got,
                    )
                })
                .collect();
            differences.sort_unstable();
            differences.dedup();
            // The people can have had access before, so nothing goes here.
            if !differences.is_empty() {
                bail!(tf(
                    "The people have access, but OneDrive did not use these settings: {settings}. Look at \"Who has access\".",
                    &[("settings", &differences.join(", "))],
                ));
            }
            let mut given = given.into_iter();
            let first = given.next().unwrap_or_default();
            // Each person has an address of their own: it must not go to others.
            let url = first.url.clone().filter(|_| given.next().is_none());
            Ok(json!({ "link": Access {
                scope: Some(o.scope),
                url: Some(url.unwrap_or(item.url)),
                ..first
            }}))
        }
    }
}

/// A link with the same audience and permission that exists already.
fn same_link(online: &Online, o: &Options) -> Option<Access> {
    let mut list = access(online).ok()?.into_iter();
    list.find(|a| a.scope == Some(o.scope) && a.role == Some(o.role) && !a.inherited)
}

fn other_settings(settings: &str) -> String {
    tf(
        "This item has a link with other settings ({settings}). Remove that link in \"Who has access\", then try again.",
        &[("settings", settings)],
    )
}

/// Takes the access away. Only for an entry that `access` shows.
pub(crate) fn remove(online: &Online, id: &str) -> Result<Value> {
    let list = access(online)?;
    let found = list.iter().find(|a| a.id == id);
    if !found.is_some_and(|a| !a.owner && !a.inherited && !a.id.is_empty()) {
        bail!(t("You cannot remove this access here."));
    }
    remove_id(online, id)?;
    Ok(json!({}))
}

fn remove_id(online: &Online, id: &str) -> Result<()> {
    if id.is_empty() {
        bail!("the permission has no identifier");
    }
    let id: String = id
        .bytes()
        .map(|b| match b.is_ascii_alphanumeric() || b"-_".contains(&b) {
            true => char::from(b).to_string(),
            false => format!("%{b:02X}"),
        })
        .collect();
    let (status, body) = online.delete(&format!("/permissions/{id}"))?;
    if !(200..300).contains(&status) {
        bail!(error(status, &body));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
