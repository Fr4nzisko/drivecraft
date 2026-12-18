//! On-demand files in Finder (macOS): DriveCraft shows all files of an
//! account, and macOS downloads a file when the user opens it.
//!
//! macOS starts the Finder extension of DriveCraft (`macos/FinderExtension`)
//! in a sandbox. The extension has no sync logic: it sends each question of
//! macOS to this module, through a TCP port on 127.0.0.1. The port and a random
//! token are in a private file in the shared folder: the sandbox lets the
//! extension read this folder, but not connect to a Unix socket in it. One connection is one request: one JSON line in, then one
//! JSON line out (`fetch` sends lines with the progress before it).
//! After the answer of a `fetch`, the content of the file follows ("bytes" is
//! its size): the sandbox can refuse a file of the shared folder.
//!
//! The changes of the user go to the cloud through `write`: its rules protect
//! the files. bisync never sees these files.
//! macOS holds the downloaded files and frees their space.

mod browse;
mod delta;
mod idle;
mod nav;
mod recent;
mod shared;
mod shortcuts;
mod store;
mod write;

use base64::Engine as _;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::browse::CloudItem;
use crate::finder::{Mode, Report};
use crate::rclone::Client;
use crate::settings::{Account, Settings};
use delta::{Delta, Graph};
use nav::{NAV, is_nav};
pub(crate) use shared::online_id;
use shared::{SHARED, is_shared};
use store::{Item, Listing, ROOT, Store};
use write::{Change, Staged, Written};

/// The file with the port and the token, in the shared folder.
const ENDPOINT: &str = "endpoint";
/// The downloads that the extension did not take yet, in the shared folder.
const STAGING: &str = "staging";
const POLL_INTERVAL: Duration = Duration::from_secs(60);
/// The copy of a file that is only online goes away this time after the
/// download, when no program uses it.
const ONLINE_TIME: Duration = Duration::from_secs(10 * 60);
/// The items in one answer.
const PAGE: usize = 500;
/// The longest time that a stopped rclone job can need to end.
const JOB_STOP_TIME: Duration = Duration::from_secs(30);
/// The longest time that a change waits for the downloads (`Priority`).
const WRITE_WAIT: Duration = Duration::from_secs(2 * 60);

/// Downloads go before changes. All requests of rclone share one limit
/// (`RCLONE_TPSLIMIT`), so a download that a program waits for went behind
/// thousands of uploads, and macOS cancelled it (December 2026). A change
/// waits while a download runs, but not longer than `WRITE_WAIT`, so the
/// changes never stop.
#[derive(Default)]
struct Priority {
    fetches: Mutex<usize>,
    done: Condvar,
}

impl Priority {
    /// Records a download until the guard drops.
    fn fetch(&self) -> Fetching<'_> {
        *self.fetches.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        Fetching(self)
    }

    /// Waits until no download runs, at most `limit`.
    fn wait(&self, limit: Duration) {
        let fetches = self.fetches.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = self.done.wait_timeout_while(fetches, limit, |n| *n > 0);
    }
}

struct Fetching<'a>(&'a Priority);

/// One change of an item at a time. When macOS cancels a change and sends it
/// again, the first try can still run: both found no folder, and the second
/// folder got a conflict name (December 2026). The next try waits, and then
/// finds what the first one did.
#[derive(Default)]
struct Busy {
    items: Mutex<HashSet<String>>,
    free: Condvar,
}

impl Busy {
    fn hold(&self, key: String) -> Holding<'_> {
        let mut items = self.items.lock().unwrap_or_else(PoisonError::into_inner);
        while items.contains(&key) {
            items = self
                .free
                .wait(items)
                .unwrap_or_else(PoisonError::into_inner);
        }
        items.insert(key.clone());
        Holding(self, key)
    }
}

struct Holding<'a>(&'a Busy, String);

impl Drop for Holding<'_> {
    fn drop(&mut self) {
        let mut items = self.0.items.lock().unwrap_or_else(PoisonError::into_inner);
        items.remove(&self.1);
        self.0.free.notify_all();
    }
}

impl Drop for Fetching<'_> {
    fn drop(&mut self) {
        let mut fetches = self
            .0
            .fetches
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *fetches -= 1;
        if *fetches == 0 {
            self.0.done.notify_all();
        }
    }
}
/// The first and the longest time before macOS tries a failed change again.
const RETRY_TIMES: [Duration; 2] = [Duration::from_secs(60), Duration::from_secs(30 * 60)];

/// The database of an account. It holds file names, so it is in the private
/// data folder, not in the shared folder.
fn store_file(account: &str) -> PathBuf {
    Settings::data_dir().join(format!("finder-{account}.sqlite"))
}

/// The reason of a failed request, for the extension.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Code {
    NotFound,
    SignIn,
    /// The sync anchor is not valid: macOS must ask for all items again.
    Expired,
    /// The change is not possible: macOS does not try it again.
    Denied,
    /// The account is full.
    Full,
    /// The file stays only on this Mac.
    Excluded,
    /// The item must not be deleted: macOS puts it back.
    Rejected,
    NotEmpty,
    /// All other errors. macOS tries again later.
    Unreachable,
}

impl Code {
    fn as_str(self) -> &'static str {
        match self {
            Code::NotFound => "not_found",
            Code::SignIn => "sign_in",
            Code::Expired => "expired",
            Code::Denied => "denied",
            Code::Full => "full",
            Code::Excluded => "excluded",
            Code::Rejected => "rejected",
            Code::NotEmpty => "not_empty",
            Code::Unreachable => "unreachable",
        }
    }
}

/// An error with a code. An error without one is `Unreachable`, or `SignIn`
/// when its text shows an ended sign-in.
#[derive(Debug)]
struct Coded(Code, &'static str);

impl std::fmt::Display for Coded {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(self.1)
    }
}

impl std::error::Error for Coded {}

fn not_found() -> anyhow::Error {
    anyhow!(Coded(Code::NotFound, "the item does not exist"))
}

fn code(e: &anyhow::Error) -> Code {
    if let Some(c) = e.downcast_ref::<Coded>() {
        return c.0;
    }
    let text = format!("{e:#}");
    let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
    if crate::signin::expired(&text) {
        Code::SignIn
    } else if has(&["quotaLimitReached", "insufficientStorage"]) {
        Code::Full
    } else if has(&["accessDenied", "nameContainsInvalidCharacters"]) {
        Code::Denied
    } else {
        Code::Unreachable
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Item {
        account: String,
        id: String,
    },
    /// The items of a folder after the identifier `after` ("" at the start).
    List {
        account: String,
        id: String,
        after: String,
    },
    Anchor {
        account: String,
    },
    Changes {
        account: String,
        anchor: String,
        /// The folder that Finder shows.
        #[serde(default)]
        folder: Option<String>,
    },
    /// Takes an item out of the recycle bin online.
    Restore {
        account: String,
        id: String,
    },
    /// Downloads a file. When the connection closes, the download stops.
    Fetch {
        account: String,
        id: String,
    },
    /// Sets the mode of an item and of everything in it.
    Mode {
        account: String,
        id: String,
        mode: Mode,
    },
    /// Removes the local copy of an item.
    Free {
        account: String,
        id: String,
    },
    /// "Share Link", "View Online", or "Get Local Path". The app does it.
    Link {
        account: String,
        id: String,
        action: crate::links::Action,
    },
    /// A new file or folder. The content of a file (`size` bytes) follows the
    /// request. A file without a size has no content on this Mac.
    Create {
        account: String,
        parent: String,
        name: String,
        is_dir: bool,
    },
    /// A change of an item. `parent` and `name` are only there when they
    /// changed; new content follows as in `Create`. `base` is the version
    /// that the user changed.
    Modify {
        account: String,
        id: String,
        base: String,
        parent: Option<String>,
        name: Option<String>,
        here_parent: String,
        here_name: String,
    },
    Delete {
        account: String,
        id: String,
        base: String,
        recursive: bool,
    },
    /// Opens the folder selection in DriveCraft.
    Open {
        account: String,
    },
    /// Opens the page of a section in DriveCraft.
    Section {
        account: String,
        id: String,
    },
    /// Pictures for the files that Finder shows, without a download of them.
    Thumbnails {
        account: String,
        ids: Vec<String>,
        large: bool,
    },
}

/// A question of the window "Share" (`share`). It gives an item of the Finder
/// location, or a path in the local folder of an account.
#[derive(Deserialize)]
struct ShareRequest {
    op: ShareOp,
    #[serde(default)]
    account: String,
    #[serde(default)]
    id: String,
    path: Option<PathBuf>,
    options: Option<crate::share::Options>,
    /// The access to remove.
    #[serde(default)]
    permission: String,
}

#[derive(Clone, Copy, Deserialize)]
enum ShareOp {
    #[serde(rename = "share_info")]
    Info,
    #[serde(rename = "share_create")]
    Create,
    #[serde(rename = "share_remove")]
    Remove,
}

impl Request {
    fn account(&self) -> &str {
        match self {
            Request::Item { account, .. }
            | Request::List { account, .. }
            | Request::Anchor { account }
            | Request::Changes { account, .. }
            | Request::Restore { account, .. }
            | Request::Fetch { account, .. }
            | Request::Mode { account, .. }
            | Request::Free { account, .. }
            | Request::Link { account, .. }
            | Request::Create { account, .. }
            | Request::Modify { account, .. }
            | Request::Delete { account, .. }
            | Request::Section { account, .. }
            | Request::Thumbnails { account, .. }
            | Request::Open { account } => account,
        }
    }

    /// The answer to a change of an item that a different person shares. This
    /// protects the files of other people: macOS allows the change on this
    /// Mac, because it allows no tag (color) on a read-only item.
    fn refused(&self) -> Option<Code> {
        match self {
            // The sections are links: nothing in them can change.
            Request::Create { parent, name, .. } if is_nav(parent) => {
                let code = match crate::snapshot::is_junk(name) {
                    true => Code::Excluded,
                    false => Code::Denied,
                };
                Some(code)
            }
            Request::Modify { id, parent, .. }
                if is_nav(id) || parent.as_deref().is_some_and(is_nav) =>
            {
                Some(Code::Denied)
            }
            Request::Delete { id, .. } if is_nav(id) => Some(Code::Rejected),
            // Finder and Office write such files into each folder.
            Request::Create { parent, name, .. }
                if is_shared(parent)
                    && (crate::snapshot::is_junk(name) || name.starts_with("~$")) =>
            {
                Some(Code::Excluded)
            }
            Request::Create { parent, .. } if is_shared(parent) => Some(Code::Denied),
            Request::Modify { id, parent, .. }
                if is_shared(id) || parent.as_deref().is_some_and(is_shared) =>
            {
                Some(Code::Denied)
            }
            // macOS puts the item back.
            Request::Delete { id, .. } if is_shared(id) => Some(Code::Rejected),
            _ => None,
        }
    }

    /// The item that a change changes, for `Busy`. Names online do not
    /// differ in case only.
    fn target(&self) -> Option<String> {
        let target = match self {
            Request::Create {
                account,
                parent,
                name,
                ..
            } => format!("{account}\n{parent}\n{name}"),
            Request::Modify { account, id, .. } | Request::Delete { account, id, .. } => {
                format!("{account}\n{id}")
            }
            _ => return None,
        };
        Some(target.to_lowercase())
    }

    fn writes(&self) -> bool {
        matches!(
            self,
            Request::Create { .. } | Request::Modify { .. } | Request::Delete { .. }
        )
    }
}

struct Files {
    id: String,
    fs: String,
    onedrive: bool,
    /// OneDrive for work.
    business: bool,
    store: Mutex<Store>,
    /// After a failed change: the time of the next try, and the wait before it.
    retry: Mutex<Option<(Instant, Duration)>>,
    /// The last list of the items that other people share.
    shared: Mutex<Option<Instant>>,
    /// The last look at the shortcuts of OneDrive for work.
    shortcuts: Mutex<shortcuts::Found>,
    /// A look for unused files runs (`idle`).
    idle_runs: AtomicBool,
    /// The time of the next look at all documents (`recent`).
    docs_wait: Mutex<Option<Instant>>,
    /// Files changed since the last look at the sections (`nav`).
    nav_changed: AtomicBool,
    /// The sections that Finder showed since the last look.
    nav_seen: Mutex<HashSet<&'static str>>,
}

impl Files {
    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A change worked, or it failed and needs another try later.
    fn note_write(&self, failed: bool) {
        let mut retry = self.retry.lock().unwrap_or_else(PoisonError::into_inner);
        *retry = match *retry {
            _ if !failed => None,
            // This try did not start yet.
            Some((at, wait)) if at > Instant::now() => Some((at, wait)),
            Some((_, wait)) => {
                let wait = (wait * 2).min(RETRY_TIMES[1]);
                Some((Instant::now() + wait, wait))
            }
            None => Some((Instant::now() + RETRY_TIMES[0], RETRY_TIMES[0])),
        };
    }
}

struct Shared {
    /// The running rclone. It changes when rclone starts again.
    client: RwLock<Client>,
    accounts: RwLock<HashMap<String, Arc<Files>>>,
    /// All accounts, also those that do not show in Finder (`share`).
    all: RwLock<Vec<Account>>,
    staging: PathBuf,
    /// Each request must have it: every program can connect to the port.
    token: String,
    next_file: AtomicU64,
    stop: AtomicBool,
    /// The next look for changes must not wait.
    look_now: AtomicBool,
    /// The files that are only online and that a program opened: the account,
    /// the item, and the time to remove the copy.
    opened: Mutex<Vec<(String, String, Instant)>>,
    /// The location of each account on this Mac.
    roots: Mutex<HashMap<String, PathBuf>>,
    /// The days without a use before a local copy goes. 0: never.
    idle_days: AtomicU32,
    report: Box<dyn Fn(Report) + Send + Sync>,
    priority: Priority,
    busy: Busy,
}

/// The server of the Finder extension. It stops when it drops.
pub struct OnDemand {
    shared: Arc<Shared>,
    port: u16,
    endpoint: PathBuf,
}

impl OnDemand {
    /// `group` is the folder that the app shares with the extension.
    pub(crate) fn start(
        group: &Path,
        client: Client,
        report: impl Fn(Report) + Send + Sync + 'static,
    ) -> Result<OnDemand> {
        crate::settings::create_private_dir(group)?;
        let staging = group.join(STAGING);
        // Downloads that no extension took before the last exit.
        match fs::remove_dir_all(&staging) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        crate::settings::create_private_dir(&staging)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let token = crate::rclone::random_token();
        let endpoint = group.join(ENDPOINT);
        // The folder is private (mode 700).
        crate::rclone::write_private(&endpoint, format!("{port} {token}").as_bytes())?;
        let shared = Arc::new(Shared {
            client: RwLock::new(client),
            accounts: RwLock::default(),
            all: RwLock::default(),
            staging,
            token,
            next_file: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            look_now: AtomicBool::new(false),
            opened: Mutex::default(),
            roots: Mutex::default(),
            idle_days: AtomicU32::new(idle::UNKNOWN),
            report: Box::new(report),
            priority: Priority::default(),
            busy: Busy::default(),
        });
        let server = shared.clone();
        thread::Builder::new()
            .name("drivecraft-finder".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if server.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let shared = server.clone();
                    thread::spawn(move || shared.serve(stream));
                }
            })?;
        let poller = shared.clone();
        thread::Builder::new()
            .name("drivecraft-finder-poll".into())
            .spawn(move || poller.poll())?;
        Ok(OnDemand {
            shared,
            port,
            endpoint,
        })
    }

    /// Uses a new rclone process.
    pub(crate) fn set_client(&self, client: Client) {
        *self
            .shared
            .client
            .write()
            .unwrap_or_else(PoisonError::into_inner) = client;
    }

    /// Serves the accounts that show in Finder, and forgets the others.
    pub fn set_accounts(&self, accounts: &[Account]) -> Result<()> {
        let before = std::mem::replace(
            &mut *self
                .shared
                .all
                .write()
                .unwrap_or_else(PoisonError::into_inner),
            accounts.to_vec(),
        );
        let mut map = self
            .shared
            .accounts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        map.retain(|id, _| accounts.iter().any(|a| a.in_finder && &a.id == id));
        for a in accounts.iter().filter(|a| a.in_finder) {
            if !map.contains_key(&a.id) {
                let files = Files {
                    id: a.id.clone(),
                    fs: a.remote_fs(),
                    onedrive: a.provider == "onedrive",
                    business: a.provider == "onedrive" && a.drive_type != "personal",
                    store: Mutex::new(Store::open(&store_file(&a.id))?),
                    retry: Mutex::default(),
                    shared: Mutex::default(),
                    shortcuts: Mutex::default(),
                    idle_runs: AtomicBool::new(false),
                    docs_wait: Mutex::default(),
                    nav_changed: AtomicBool::new(true),
                    nav_seen: Mutex::default(),
                };
                self.shared.changed(&files);
                map.insert(a.id.clone(), Arc::new(files));
                self.shared.look_now.store(true, Ordering::Relaxed);
            }
        }
        // The user hid a recent file: "Recent" in Finder does not wait.
        for a in accounts {
            let old = before.iter().find(|b| b.id == a.id);
            if let Some(files) = map.get(&a.id)
                && old.is_some_and(|b| b.hidden_recent != a.hidden_recent)
            {
                nav::make_recent_again(files)?;
                self.shared.look_now.store(true, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// The location of an account on this Mac, from macOS.
    pub(crate) fn set_root(&self, account: &str, root: PathBuf) {
        let mut roots = self
            .shared
            .roots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        roots.insert(account.into(), root);
    }

    /// Frees the copies that nobody used for this number of days (0: never).
    pub(crate) fn set_idle_days(&self, days: u32) {
        let before = self.shared.idle_days.swap(days, Ordering::Relaxed);
        // The user changed the rule: the next look does not wait for a day.
        // The first call after the start is no change.
        if before != days && before != idle::UNKNOWN && days > 0 {
            let accounts = self.shared.accounts.read();
            for files in accounts.unwrap_or_else(PoisonError::into_inner).values() {
                idle::look_again(files);
            }
            self.shared.look_now.store(true, Ordering::Relaxed);
        }
    }

    /// For the threads that read a page of the app.
    pub(crate) fn browser(&self) -> Browser {
        Browser(self.shared.clone())
    }

    pub fn set_mode(&self, account: &str, id: &str, mode: Mode) -> Result<()> {
        let files = self.shared.files(account).ok_or_else(not_found)?;
        self.shared.set_mode(&files, id, mode)
    }

    /// Removes the local copies in a folder ("" for the top folder). `root`
    /// is the location of the account on this Mac. An item inside that must
    /// stay on this Mac (`Mode::Keep`) keeps its copy.
    pub fn free_path(&self, account: &str, root: &Path, path: &str) -> Result<()> {
        let files = self.shared.files(account).ok_or_else(not_found)?;
        let id = files.store().find(path)?.ok_or_else(not_found)?;
        if id != ROOT && files.store().mode(&id)? == Mode::Keep {
            self.shared.set_mode(&files, &id, Mode::Demand)?;
        }
        for id in free_items(&files.store(), root, &id)? {
            self.shared.free(account, &id, false);
        }
        Ok(())
    }
}

/// The pages of the app with the files online (`browse`).
pub(crate) struct Browser(Arc<Shared>);

impl Browser {
    pub fn read(&self, account: &str, view: &crate::browse::View) -> Result<Vec<CloudItem>> {
        let root = {
            let roots = self.0.roots.lock().unwrap_or_else(PoisonError::into_inner);
            roots.get(account).cloned()
        };
        self.0.browse(account, view, root.as_deref())
    }

    pub fn restore(&self, account: &str, id: &str) -> Result<()> {
        self.0.restore(account, id)
    }

    pub fn thumbnails(
        &self,
        account: &str,
        ids: &[String],
        found: &mut dyn FnMut(&str, Option<Vec<u8>>),
    ) -> Result<()> {
        self.0.thumbnails(account, ids, "medium", found)
    }
}

/// OneDrive makes pictures of these files. No request for the others.
fn has_picture(name: &str) -> bool {
    use crate::browse::Kind::*;
    matches!(
        crate::browse::Kind::of(name),
        Word | Excel | PowerPoint | Pdf | Image | Video
    )
}

/// The items that go to free a folder: the folder itself, or, when something
/// in it must stay on this Mac, the items around that. macOS cannot remove
/// the copy of the top folder.
fn free_items(store: &Store, root: &Path, id: &str) -> Result<Vec<String>> {
    let keeps = store.keeps()?;
    let mut free = Vec::new();
    let mut open = vec![id.to_string()];
    while let Some(id) = open.pop() {
        if id != ROOT && !keeps.contains(&id) {
            free.push(id);
            continue;
        }
        if store.own_mode(&id)? == Some(Mode::Keep) {
            continue;
        }
        for child in store.children(&id, "", i64::MAX as usize)? {
            // Links use no space.
            if is_nav(&child.id) {
                free.extend(Shared::local_photos(store, root)?);
                continue;
            }
            let path = store.path(&child.id)?;
            if path.is_some_and(|p| crate::storage::is_here(&root.join(p))) {
                open.push(child.id);
            }
        }
    }
    Ok(free)
}

impl Drop for OnDemand {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        // Wakes the thread that waits for a connection.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        let _ = fs::remove_file(&self.endpoint);
    }
}

fn failure(e: anyhow::Error) -> Value {
    json!({ "ok": false, "code": code(&e).as_str(), "message": format!("{e:#}") })
}

/// Deletes the database of an account that does not show in Finder any more.
pub fn forget(account: &str) {
    let _ = fs::remove_file(store_file(account));
}

impl Shared {
    fn client(&self) -> Client {
        self.client
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn files(&self, account: &str) -> Option<Arc<Files>> {
        self.accounts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(account)
            .cloned()
    }

    /// Tells Finder and the UI about a change.
    fn changed(&self, files: &Files) {
        let places = files.store().places().unwrap_or_default();
        (self.report)(Report::Changed {
            account: files.id.clone(),
            places,
        });
    }

    fn free(&self, account: &str, id: &str, quiet: bool) {
        (self.report)(Report::Free {
            account: account.into(),
            id: id.into(),
            quiet,
        });
    }

    fn set_mode(&self, files: &Files, id: &str, mode: Mode) -> Result<()> {
        files.store().get(id)?.ok_or_else(not_found)?;
        // Other people decide what is in it: it can have any size.
        if id == SHARED || is_nav(id) {
            bail!(Coded(Code::Denied, "this folder has no mode"));
        }
        files.store().set_mode(id, mode)?;
        self.changed(files);
        if mode == Mode::Online {
            self.free(&files.id, id, false);
        }
        Ok(())
    }

    /// An item as the extension gets it: with its own mode ("" without one),
    /// and the mode that applies.
    fn view(files: &Files, item: &Item) -> Result<Value> {
        let store = files.store();
        let mut view = serde_json::to_value(item)?;
        view["own"] = json!(store.own_mode(&item.id)?.map_or("", Mode::as_str));
        // "none" hides the modes in the context menu.
        // "link" and "bin" select the actions for the sections.
        view["mode"] = match item.id.as_str() {
            id if nav::is_deleted(id) && !files.business => json!("bin"),
            id if nav::is_photo(id) => json!("photo"),
            id if nav::target(item).is_some() && id.contains('|') => json!("link"),
            id if id == SHARED || is_nav(id) => json!("none"),
            id => json!(store.mode(id)?.as_str()),
        };
        view["read_only"] = json!(is_shared(&item.id));
        // Finder selects the text of its alert with it (build.sh).
        if is_shared(&item.id) && item.id != SHARED {
            view["access"] = json!(store.access(&item.id)?.as_str());
        }
        view["nav"] = json!(is_nav(&item.id));
        view["target"] = json!(nav::target(item));
        Ok(view)
    }

    fn written(files: &Files, written: &Written) -> Result<Value> {
        let item = written.item.as_ref();
        let item = item.map(|i| Self::view(files, i)).transpose()?;
        Ok(json!({ "item": item, "refetch": written.refetch }))
    }

    fn views(files: &Files, items: &[Item]) -> Result<Vec<Value>> {
        items.iter().map(|i| Self::view(files, i)).collect()
    }

    fn serve(&self, mut stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut line = String::new();
        let mut reader = BufReader::new(&stream);
        let read = (&mut reader).take(64 * 1024).read_line(&mut line);
        if read.is_err() || line.is_empty() {
            return;
        }
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        if request["token"].as_str() != Some(self.token.as_str()) {
            return;
        }
        if request["op"]
            .as_str()
            .is_some_and(|op| op.starts_with("share_"))
        {
            drop(reader);
            let mut answer = serde_json::from_value::<ShareRequest>(request)
                .map_err(anyhow::Error::from)
                .and_then(|request| self.share(&request))
                .unwrap_or_else(failure);
            if answer["ok"].is_null() {
                answer["ok"] = json!(true);
            }
            let _ = writeln!(stream, "{answer}");
            return;
        }
        // The reader can have the start of the content in its buffer.
        let staged = request["size"].as_u64().map(|size| {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
            let name = self.next_file.fetch_add(1, Ordering::Relaxed).to_string();
            let mtime = request["mtime"].as_i64();
            Staged::receive(self.staging.clone(), name, size, mtime, &mut reader)
        });
        drop(reader);
        let mut wrote = None;
        let answer = serde_json::from_value::<Request>(request)
            .map_err(anyhow::Error::from)
            .and_then(|request| {
                let answer = staged
                    .transpose()
                    .and_then(|staged| self.answer(&request, staged.as_ref(), &mut stream));
                if request.writes() {
                    wrote = self.files(request.account());
                    if let Some(files) = &wrote {
                        let failed = answer.as_ref().is_err_and(|e| {
                            matches!(code(e), Code::Unreachable | Code::SignIn | Code::Full)
                        });
                        files.note_write(failed);
                    }
                }
                answer
            });
        let mut content = None;
        let answer = answer.and_then(|mut answer| {
            if let Some(name) = answer["file"].as_str() {
                let (file, size) = self.open_staged(name)?;
                content = Some(file);
                answer = json!({ "ok": true, "item": answer["item"], "bytes": size });
            }
            Ok(answer)
        });
        let answer = answer.unwrap_or_else(failure);
        let mut local_size = wrote.is_some();
        if writeln!(stream, "{answer}").is_ok()
            && let Some(mut content) = content
        {
            // The extension compares the size: a closed connection is an error.
            let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
            let _ = std::io::copy(&mut content, &mut stream);
            local_size = true;
        }
        drop(stream);
        if local_size {
            (self.report)(Report::LocalSize);
        }
        if let Some(files) = wrote {
            files.nav_changed.store(true, Ordering::Relaxed);
            self.changed(&files);
        }
    }

    /// The item must be one that Finder knows. `local`: it can also be only on
    /// this Mac.
    fn check_online(files: &Files, id: &str, local: bool) -> Result<()> {
        let only_here = !local && (id == SHARED || (is_nav(id) && !id.contains('|')));
        if only_here || nav::is_deleted(id) {
            bail!(Coded(Code::Denied, "this folder is only on this Mac"));
        }
        // The top folder has no entry.
        if id != ROOT {
            files.store().get(id)?.ok_or_else(not_found)?;
        }
        Ok(())
    }

    /// Answers the window "Share".
    fn share(&self, request: &ShareRequest) -> Result<Value> {
        let all = || self.all.read().unwrap_or_else(PoisonError::into_inner);
        let (account, path, id) = match &request.path {
            Some(path) => {
                let (account, path) = crate::finder_menu::item(&all(), path)
                    .context(crate::i18n::t("DriveCraft does not sync this item."))?;
                (account, path, None)
            }
            None => {
                let files = self.files(&request.account).ok_or_else(not_found)?;
                Self::check_online(&files, &request.id, false)?;
                let id = nav::real_id(&request.id);
                (files.id.clone(), String::new(), Some(id))
            }
        };
        let account = all().iter().find(|a| a.id == account).cloned();
        let account = account.ok_or_else(not_found)?;
        let online = crate::links::Online::open(&self.client(), &account, &path, id, true)?;
        match request.op {
            ShareOp::Info => crate::share::info(&online),
            ShareOp::Create => {
                let options = request.options.as_ref().context("no settings")?;
                crate::share::create(&online, options)
            }
            ShareOp::Remove => crate::share::remove(&online, &request.permission),
        }
    }

    /// Opens a downloaded file and gives its size. The file has no name after
    /// that, so it cannot stay in the staging folder.
    fn open_staged(&self, name: &str) -> Result<(fs::File, u64)> {
        let path = self.staging.join(name);
        let file = fs::File::open(&path);
        let _ = fs::remove_file(&path);
        let file = file?;
        let size = file.metadata()?.len();
        Ok((file, size))
    }

    fn answer(
        &self,
        request: &Request,
        staged: Option<&Staged>,
        stream: &mut TcpStream,
    ) -> Result<Value> {
        let files = self.files(request.account()).ok_or_else(not_found)?;
        if let Some(code) = request.refused() {
            let name = match request {
                Request::Create { name, .. } => Some(name),
                Request::Modify { here_name, .. } => Some(here_name),
                _ => None,
            };
            let nav = matches!(request, Request::Create { parent, .. } if is_nav(parent))
                || matches!(request, Request::Modify { id, parent, .. }
                if is_nav(id) || parent.as_deref().is_some_and(is_nav));
            if let Some(name) = name.filter(|_| code == Code::Denied && !nav) {
                let item = match request {
                    Request::Modify { id, .. } => id,
                    Request::Create { parent, .. } => parent,
                    _ => SHARED,
                };
                let access = files.store().access(item);
                (self.report)(Report::NotYours {
                    account: files.id.clone(),
                    name: name.clone(),
                    access: access.unwrap_or(crate::finder::Access::Unknown),
                });
            }
            bail!(Coded(code, "the item belongs to a different person"));
        }
        let _holding = request.target().map(|target| self.busy.hold(target));
        if request.writes() {
            self.priority.wait(WRITE_WAIT);
        }
        let mut answer = match request {
            Request::Item { id, .. } => {
                let item = files.store().get(id)?.ok_or_else(not_found)?;
                json!({ "item": Self::view(&files, &item)? })
            }
            Request::List { id, after, .. } => {
                // `poll` keeps a folder up to date after its first listing.
                if !files.store().is_listed(id)? {
                    let folder = std::slice::from_ref(id);
                    if is_nav(id) {
                        self.refresh_nav(&files, id)?;
                    } else if is_shared(id) {
                        self.refresh_shared(&files, folder)?;
                    } else {
                        self.refresh(&files, folder)?;
                    }
                } else {
                    self.see_nav(&files, id);
                }
                let items = files.store().children(id, after, PAGE)?;
                json!({ "more": items.len() == PAGE, "items": Self::views(&files, &items)? })
            }
            Request::Anchor { .. } => json!({ "anchor": files.store().anchor()? }),
            Request::Changes { anchor, folder, .. } => {
                if let Some(folder) = folder {
                    self.see_nav(&files, folder);
                }
                let (changes, anchor, more) = files
                    .store()
                    .changes(anchor, PAGE)?
                    .ok_or_else(|| anyhow!(Coded(Code::Expired, "the anchor is not valid")))?;
                let (deleted, items): (Vec<_>, Vec<_>) =
                    changes.into_iter().partition(|i| i.deleted);
                let deleted: Vec<_> = deleted.into_iter().map(|i| i.id).collect();
                let items = Self::views(&files, &items)?;
                json!({ "items": items, "deleted": deleted, "anchor": anchor, "more": more })
            }
            Request::Restore { id, .. } => {
                self.restore_nav(&files, id)?;
                self.changed(&files);
                json!({})
            }
            Request::Fetch { id, .. } => {
                let _fetching = self.priority.fetch();
                self.fetch(&files, id, stream)?
            }
            Request::Mode { id, mode, .. } => {
                self.set_mode(&files, id, *mode)?;
                json!({})
            }
            Request::Free { id, .. } => {
                files.store().get(id)?.ok_or_else(not_found)?;
                // macOS never removes a file that it must keep.
                if is_nav(id) && !nav::is_photo(id) {
                    bail!(Coded(Code::Denied, "a link has no local copy"));
                }
                let keep = files.store().mode(id)? == Mode::Keep;
                if keep {
                    self.set_mode(&files, id, Mode::Demand)?;
                }
                self.free(&files.id, id, false);
                json!({})
            }
            Request::Link { id, action, .. } => {
                Self::check_online(&files, id, *action == crate::links::Action::Path)?;
                (self.report)(Report::Link {
                    account: files.id.clone(),
                    id: match action {
                        // Finder can know only the link, not the item.
                        crate::links::Action::Path => id.clone(),
                        _ => nav::real_id(id).to_string(),
                    },
                    action: *action,
                });
                json!({})
            }
            Request::Create {
                parent,
                name,
                is_dir,
                ..
            } => {
                let written = self.create(&files, parent, name, *is_dir, staged, stream)?;
                Self::written(&files, &written)?
            }
            Request::Modify {
                id,
                base,
                parent,
                name,
                here_parent,
                here_name,
                ..
            } => {
                let change = Change {
                    base,
                    parent: parent.as_deref(),
                    name: name.as_deref(),
                    content: staged,
                    here: (here_parent, here_name),
                };
                let written = self.modify(&files, id, &change, stream)?;
                Self::written(&files, &written)?
            }
            Request::Delete {
                id,
                base,
                recursive,
                ..
            } => {
                self.delete(&files, id, base, *recursive, stream)?;
                json!({})
            }
            Request::Open { .. } => {
                (self.report)(Report::Open(files.id.clone()));
                json!({})
            }
            Request::Section { id, .. } => {
                (self.report)(Report::Section {
                    account: files.id.clone(),
                    section: nav::page(id).ok_or_else(not_found)?,
                });
                json!({})
            }
            Request::Thumbnails { ids, large, .. } => self.pictures(&files, ids, *large)?,
        };
        answer["ok"] = json!(true);
        Ok(answer)
    }

    /// The pictures of files for Finder. A file without one is not in the
    /// answer: Finder then shows the icon of its type.
    fn pictures(&self, files: &Files, ids: &[String], large: bool) -> Result<Value> {
        let mut pictures = serde_json::Map::new();
        let ids: Vec<String> = {
            let store = files.store();
            let mut found = Vec::new();
            // macOS asks for about 20 files at once.
            for id in ids.iter().take(100).filter(|_| files.onedrive) {
                let item = store.get(nav::real_id(id))?;
                if item.is_some_and(|i| !i.is_dir && !nav::is_deleted(id) && has_picture(&i.name)) {
                    found.push(id.clone());
                }
            }
            found
        };
        if ids.is_empty() {
            return Ok(json!({ "pictures": pictures }));
        }
        let real: Vec<String> = ids.iter().map(|id| nav::real_id(id).into()).collect();
        let size = if large { "large" } else { "medium" };
        self.thumbnails(&files.id, &real, size, &mut |id, data| {
            let Some(data) = data else { return };
            let data = base64::engine::general_purpose::STANDARD.encode(data);
            for asked in ids.iter().filter(|asked| nav::real_id(asked) == id) {
                pictures.insert(asked.clone(), json!(data));
            }
        })?;
        Ok(json!({ "pictures": pictures }))
    }

    /// Lists folders online and records the result. Returns true when
    /// something changed. An error of one request records nothing at all.
    fn refresh(&self, files: &Files, folders: &[String]) -> Result<bool> {
        let client = self.client();
        let mut listings = Vec::new();
        for folder in folders {
            let (path, started) = {
                let mut store = files.store();
                let Some(path) = store.path(folder)? else {
                    if folders.len() == 1 {
                        return Err(not_found());
                    }
                    continue; // The folder above it is in the list too.
                };
                (path, store.begin_listing()?)
            };
            let answer = client.call(
                "operations/list",
                json!({ "fs": files.fs, "remote": path, "opt": options(files) }),
            );
            let answer = match answer {
                // Deleted or moved online. The listing of the folder above
                // it records that.
                Err(e) if is_missing(&e) && folders.len() > 1 => continue,
                Err(e) if is_missing(&e) => return Err(not_found()),
                other => other?,
            };
            let entries = answer["list"]
                .as_array()
                .context("the answer of rclone has no list")?;
            let mut items = entries
                .iter()
                .map(|e| {
                    let mut item = entry(folder, &path, e)?;
                    // Other providers give no size, or the size of the
                    // folder without its files.
                    if item.is_dir && !files.onedrive {
                        item.size = -1;
                    }
                    Ok(item)
                })
                .collect::<Result<Vec<_>>>()?;
            // Graph and rclone do not list them.
            shortcuts::place(&mut items, self.shortcuts_in(files, folder)?);
            if folder == ROOT && files.onedrive {
                let born = nav::born(&files.store())?;
                items.push(shared::folder(items.iter().map(|i| i.name.as_str()), born));
                items.push(nav::folder(items.iter().map(|i| i.name.as_str()), born));
            }
            listings.push(Listing {
                folder: folder.clone(),
                started,
                items,
            });
        }
        files.store().apply(&listings)
    }

    /// Downloads a file into the staging folder. The version before and
    /// after the download must be the same: else the content could belong to
    /// a different version than the one that Finder gets.
    fn fetch(&self, files: &Files, id: &str, stream: &mut TcpStream) -> Result<Value> {
        let (item, path) = {
            let store = files.store();
            let item = store.get(id)?.ok_or_else(not_found)?;
            (item, store.path(id)?.ok_or_else(not_found)?)
        };
        if item.is_dir {
            bail!("a folder has no content");
        }
        if nav::is_photo(id) {
            let mut answer = self.fetch(files, nav::real_id(id), stream)?;
            let real = answer["item"].take();
            let photo = Item {
                size: real["size"].as_i64().unwrap_or(item.size),
                mtime: real["mtime"].as_i64().unwrap_or(item.mtime),
                version: real["version"].as_str().unwrap_or_default().into(),
                ..item
            };
            files.store().put(&photo)?;
            answer["item"] = Self::view(files, &photo)?;
            return Ok(answer);
        }
        if is_nav(id) {
            bail!(Coded(Code::Denied, "the item is deleted online"));
        }
        if is_shared(id) {
            let (name, now) = self.fetch_shared(files, &item, stream)?;
            return self.downloaded(files, &name, &now);
        }
        let client = self.client();
        let before = stat(&client, files, &item.parent, &path)?;
        let Some(before) = before.filter(|b| b.id.eq_ignore_ascii_case(id)) else {
            // Moved, deleted, or replaced since the last listing.
            if self.refresh(files, std::slice::from_ref(&item.parent))? {
                self.changed(files);
            }
            return Err(not_found());
        };
        let name = self.next_file.fetch_add(1, Ordering::Relaxed).to_string();
        let file = self.staging.join(&name);
        let result = download(&client, files, &path, &self.staging, &name, stream).and_then(|()| {
            let after = stat(&client, files, &item.parent, &path)?;
            if after.as_ref() != Some(&before) {
                bail!("the file changed online during the download");
            }
            if fs::metadata(&file)?.len() as i64 != before.size && before.size >= 0 {
                bail!("the downloaded file has a different size");
            }
            Ok(())
        });
        if let Err(e) = result {
            let _ = fs::remove_file(&file);
            return Err(e);
        }
        self.downloaded(files, &name, &before)
    }

    /// The answer for a file that is complete in the staging folder.
    fn downloaded(&self, files: &Files, name: &str, item: &Item) -> Result<Value> {
        if files.store().put(item)? {
            self.changed(files);
        }
        if files.store().mode(&item.id)? == Mode::Online {
            self.opened
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((
                    files.id.clone(),
                    item.id.clone(),
                    Instant::now() + ONLINE_TIME,
                ));
        }
        Ok(json!({ "file": name, "item": Self::view(files, item)? }))
    }

    /// Looks for changes online until the server stops.
    fn poll(self: &Arc<Self>) {
        let mut last = Instant::now();
        while !self.stop.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(500));
            self.free_opened();
            if last.elapsed() < POLL_INTERVAL && !self.look_now.swap(false, Ordering::Relaxed) {
                continue;
            }
            let accounts: Vec<_> = self
                .accounts
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
                .cloned()
                .collect();
            for files in accounts {
                // An error (no connection, an ended sign-in) changes nothing.
                // The next try starts from the same point.
                let updated = self.update(&files);
                let online = updated.is_ok();
                if updated.unwrap_or(false) {
                    files.nav_changed.store(true, Ordering::Relaxed);
                    self.changed(&files);
                }
                if online && self.update_shared(&files).unwrap_or(false) {
                    files.nav_changed.store(true, Ordering::Relaxed);
                    self.changed(&files);
                }
                if online && self.update_shortcuts(&files).unwrap_or(false) {
                    files.nav_changed.store(true, Ordering::Relaxed);
                    self.changed(&files);
                }
                if online && self.update_nav(&files).unwrap_or(false) {
                    self.changed(&files);
                }
                if online {
                    self.free_idle(&files);
                    self.read_docs(&files);
                }
                let retry = files.retry.lock().unwrap_or_else(PoisonError::into_inner);
                if online && retry.is_some_and(|(at, _)| at <= Instant::now()) {
                    drop(retry);
                    (self.report)(Report::Retry(files.id.clone()));
                }
            }
            last = Instant::now();
        }
    }

    /// Removes the copies of the files that are only online, some time after
    /// their use.
    fn free_opened(&self) {
        let now = Instant::now();
        let due: Vec<_> = self
            .opened
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extract_if(.., |(_, _, time)| *time <= now)
            .collect();
        for (account, id, _) in due {
            let online = self
                .files(&account)
                .is_some_and(|f| f.store().mode(&id).is_ok_and(|m| m == Mode::Online));
            if online {
                self.free(&account, &id, true);
            }
        }
    }

    /// Microsoft Graph for an account, and the drive of the account.
    fn graph(&self, files: &Files) -> Result<(Graph, String)> {
        let client = self.client();
        let remote = client.call("config/get", json!({ "name": files.id }))?;
        let drive = remote["drive_id"]
            .as_str()
            .context("the account has no drive")?;
        let token = crate::links::access_token(&client, &files.id, &files.fs, &remote)?;
        Ok((Graph::new(token), drive.into()))
    }

    /// Reads the changes online. Returns true when something changed.
    fn update(&self, files: &Files) -> Result<bool> {
        // The settings page shows the top-level folders, also before Finder
        // asks for them.
        if !files.store().is_listed(ROOT)? {
            return self.refresh(files, &[ROOT.to_string()]);
        }
        if !files.onedrive {
            let listed = files.store().listed()?;
            return self.refresh_all(files, &listed);
        }
        let (graph, drive) = self.graph(files)?;
        let drive = drive.as_str();
        let link = files.store().meta("delta")?;
        let delta = match &link {
            Some(link) => graph.changes(link)?,
            None => Delta::Expired,
        };
        let mut resized = false;
        let (folders, next) = match delta {
            Delta::Changes { changes, next } => {
                let root = graph.root(drive)?;
                resized = folder_sizes(&mut files.store(), &changes)?;
                recent::record(files, &root, &changes)?;
                if changes.iter().any(|c| c.is_dir || c.name.is_none()) {
                    self.forget_paths();
                }
                (changed_folders(&files.store(), &root, &changes)?, next)
            }
            Delta::Expired => {
                // The new link first, then the listings: so a change between
                // them shows in both, and none is lost.
                let next = graph.latest(drive)?;
                recent::start_again(&mut files.store())?;
                let mut listed = files.store().listed()?;
                // `update_shared` lists them.
                listed.retain(|id| !is_shared(id) && !is_nav(id));
                (listed, next)
            }
        };
        let listed = self.refresh_all(files, &folders);
        if resized && listed.is_err() {
            // The next try does not find these sizes as a change again.
            self.changed(files);
        }
        let changed = listed? || resized;
        // Only now: after an error above, the next try gets the same changes.
        files.store().set_meta("delta", &next)?;
        Ok(changed)
    }

    fn refresh_all(&self, files: &Files, folders: &[String]) -> Result<bool> {
        match folders {
            [] => Ok(false),
            [one] => match self.refresh(files, std::slice::from_ref(one)) {
                Err(e) if code(&e) == Code::NotFound => Ok(false),
                other => other,
            },
            many => self.refresh(files, many),
        }
    }
}

/// Records the new sizes of the folders that Finder knows. Returns true when
/// one changed.
fn folder_sizes(store: &mut Store, changes: &[delta::Change]) -> Result<bool> {
    let mut changed = false;
    for c in changes.iter().filter(|c| c.is_dir && c.name.is_some()) {
        if let Some(size) = c.size {
            changed |= store.set_folder_size(&c.id, size)?;
        }
    }
    Ok(changed)
}

/// The folders that Finder knows and that hold a changed item, now or before
/// the change.
fn changed_folders(store: &Store, root: &str, changes: &[delta::Change]) -> Result<Vec<String>> {
    let mut folders = BTreeSet::new();
    for c in changes {
        let parent = match c.parent.eq_ignore_ascii_case(root) {
            true => ROOT,
            false => c.parent.as_str(),
        };
        let known = store.get(&c.id)?;
        // OneDrive also reports each folder above a changed file.
        let same = known.as_ref().is_some_and(|k| {
            c.is_dir && k.parent.eq_ignore_ascii_case(parent) && Some(&k.name) == c.name.as_ref()
        });
        if same {
            continue;
        }
        for folder in known.iter().map(|k| k.parent.as_str()).chain([parent]) {
            if store.is_listed(folder)? {
                folders.insert(folder.to_ascii_lowercase());
            }
        }
    }
    Ok(folders.into_iter().collect())
}

fn options(files: &Files) -> Value {
    match files.onedrive {
        // The listing of OneDrive has the hashes: no more requests.
        true => json!({ "noMimeType": true, "showHash": true, "hashTypes": ["quickxor"] }),
        false => json!({ "noMimeType": true }),
    }
}

/// rclone gives a missing folder as an error, and a missing file as null.
fn is_missing(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    text.contains("directory not found") || text.contains("object not found")
}

fn stat(client: &Client, files: &Files, parent: &str, path: &str) -> Result<Option<Item>> {
    let mut opt = options(files);
    opt["filesOnly"] = json!(true);
    let answer = client.call(
        "operations/stat",
        json!({ "fs": files.fs, "remote": path, "opt": opt }),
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

/// An entry of `operations/list` or `operations/stat`. `path` is the folder.
fn entry(parent: &str, path: &str, e: &Value) -> Result<Item> {
    let name = e["Name"].as_str().context("an entry has no name")?;
    let is_dir = e["IsDir"].as_bool().unwrap_or(false);
    let size = e["Size"].as_i64().unwrap_or(-1);
    let mtime = e["ModTime"]
        .as_str()
        .and_then(|t| t.parse::<jiff::Timestamp>().ok())
        .map_or(0, |t| t.as_millisecond());
    let id = match e["ID"].as_str().filter(|id| !id.is_empty()) {
        Some(id) => id.to_string(),
        // Without identifiers, a rename online is a delete and a new file.
        None if path.is_empty() => format!("path:{name}"),
        None => format!("path:{path}/{name}"),
    };
    let hash = e["Hashes"]["quickxor"].as_str().filter(|h| !h.is_empty());
    Ok(Item {
        id,
        parent: parent.to_string(),
        name: name.to_string(),
        is_dir,
        size,
        mtime,
        version: match hash {
            _ if is_dir => String::new(),
            Some(hash) => hash.to_string(),
            None => format!("{size}-{mtime}"),
        },
        rev: 0,
        deleted: false,
    })
}

/// Downloads `path` to `name` in `staging`, and sends the progress. It stops
/// when the extension closes the connection (the user cancelled).
fn download(
    client: &Client,
    files: &Files,
    path: &str,
    staging: &Path,
    name: &str,
    stream: &mut TcpStream,
) -> Result<()> {
    run_job(
        client,
        "operations/copyfile",
        json!({
            "srcFs": files.fs,
            "srcRemote": path,
            "dstFs": staging,
            "dstRemote": name,
        }),
        stream,
    )
}

/// Runs an rclone job to its end, and sends its progress. It stops when the
/// extension closes the connection.
fn run_job(client: &Client, method: &str, mut params: Value, stream: &mut TcpStream) -> Result<()> {
    params["_async"] = json!(true);
    let started = client.call(method, params)?;
    let job = started["jobid"].as_i64().context("rclone gave no job")?;
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    let result = loop {
        // This also waits between two questions.
        let closed = match stream.read(&mut [0u8; 1]) {
            Ok(n) => n == 0,
            Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        };
        if closed {
            break Err(anyhow!("macOS cancelled the request"));
        }
        let status = match client.call("job/status", json!({ "jobid": job })) {
            Ok(status) => status,
            Err(e) => break Err(e),
        };
        if status["finished"].as_bool().unwrap_or(false) {
            if status["success"].as_bool().unwrap_or(false) {
                return Ok(());
            }
            let error = status["error"].as_str().unwrap_or("unknown error");
            return Err(anyhow!("{error}"));
        }
        let stats = client.call("core/stats", json!({ "group": format!("job/{job}") }));
        if let Ok(bytes) = stats.map(|s| s["bytes"].as_u64().unwrap_or(0))
            && writeln!(stream, "{}", json!({ "progress": bytes })).is_err()
        {
            break Err(anyhow!("macOS cancelled the request"));
        }
    };
    let _ = client.call("job/stop", json!({ "jobid": job }));
    // A stopped upload ends its session online. The next try must not find
    // the file of this one.
    let end = Instant::now() + JOB_STOP_TIME;
    while Instant::now() < end {
        match client.call("job/status", json!({ "jobid": job })) {
            Ok(status) if !status["finished"].as_bool().unwrap_or(false) => {
                thread::sleep(Duration::from_millis(200));
            }
            _ => break,
        }
    }
    result
}

#[cfg(test)]
mod tests;
