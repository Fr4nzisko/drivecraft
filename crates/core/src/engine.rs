//! The engine runs on its own thread. It owns rclone and the settings.
//! The UI sends `Command`s and receives `Event`s. The UI never calls rclone.
//!
//! Each account syncs on its own, but only one sync runs at a time: the
//! accounts take turns.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::browse::{CloudItem, View};
use crate::free::{self, Plan};
use crate::history::{History, HistoryEntry};
use crate::i18n::{later, t, tf, tn, tnf};
use crate::links::{Action, Link, Target};
use crate::listings::{move_old_listings, remove_listings, session_name};
use crate::nextcloud::Login;
use crate::providers::{Provider, SignIn, provider_label, provider_of_remote};
use crate::rclone::{
    Client, Rclone, command as rclone_command, config_section, default_config_file, find_binary,
    make_private, write_private,
};
use crate::settings::{
    Account, HiddenFile, Perf, Removed, Settings, check_local_dir, filters_match_last_resync,
    filters_md5, is_safe_relative, link_on_path, new_account_dir, nfc,
};
use crate::signin::{ConfigStep, Drive, SignInStep, config_step, expired};
use crate::snapshot::{ChangeKind, FileChange, Snapshot, added, diff, mark_conflicts};
use crate::traffic::{Meter, Traffic};

/// The content of one online folder, sorted by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirList {
    pub folders: Vec<String>,
    pub files: Vec<RemoteFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteFile {
    pub name: String,
    /// None when the provider does not report the size.
    pub size: Option<u64>,
}

#[derive(Debug)]
pub enum Command {
    /// Signs in to a new account of `provider` (for example "onedrive").
    /// rclone (or, for `SignIn::LoginFlow`, the UI) opens the login page in
    /// the browser. `value` is the value of `Provider::field`, if the
    /// provider has one. For a provider with `SignIn::Password`, use
    /// `SignInWithPassword`.
    AddAccount {
        provider: String,
        value: Option<String>,
    },
    /// Signs out: removes the account and its rclone remote. With
    /// `trash_folder`, a last sync runs first; only after it succeeds does
    /// the local folder go to the Trash. Otherwise the folder stays.
    RemoveAccount {
        account: String,
        trash_folder: bool,
        /// The folders that the sign-out window showed as "only on this
        /// computer" (`Account::folders_only_here`). With `trash_folder`,
        /// another such folder just before the Trash move stops the
        /// sign-out: the user did not see that its files go too.
        only_here: Vec<String>,
    },
    UpdatePrefs(Prefs),
    /// Renames an account, or gives it a different local folder.
    UpdateAccount {
        account: String,
        name: String,
        local_dir: PathBuf,
    },
    /// Lists the subfolders of a folder of an account. "" is the root.
    ListDir {
        account: String,
        path: String,
    },
    /// Reads a page with the files online (`browse`). The answer is
    /// `Event::View`. It downloads no file.
    ReadView {
        account: String,
        view: View,
    },
    /// Small pictures of files, for the Photos page. The answers are
    /// `Event::Thumbnail`.
    ReadThumbnails {
        account: String,
        ids: Vec<String>,
    },
    /// Takes an item out of the recycle bin. The answer is `Event::Restored`.
    Restore {
        account: String,
        id: String,
    },
    /// Hides a file from "Recent" in DriveCraft and in Finder, or shows it
    /// again. It changes nothing online and no file on this computer.
    HideRecent {
        account: String,
        file: HiddenFile,
        hide: bool,
    },
    SetKeep {
        account: String,
        path: String,
        keep: bool,
    },
    /// The same for one file in the root of the account.
    SetKeepFile {
        account: String,
        name: String,
        keep: bool,
    },
    /// Switches off the synced folders at and in these local paths, and
    /// syncs: the files stay online, and the local copies go (`finder_menu`).
    FreeUpSpace(Vec<PathBuf>),
    /// Switches on the folders at these local paths, with all the folders
    /// inside them, and syncs (`finder_menu`).
    AlwaysKeep(Vec<PathBuf>),
    /// "Share Link" or "View Online" for a file or a folder. The answer is
    /// `Event::Link`.
    Link {
        target: Target,
        action: Action,
    },
    /// Keeps a new top-level local folder only on this computer.
    /// See `Event::NewLocalFolders`.
    KeepLocalOnly {
        account: String,
        name: String,
    },
    /// Starts the server of the Finder extension (`ondemand`). The folder is
    /// the one that the app shares with the extension.
    /// Only macOS has it.
    StartFinder(PathBuf),
    /// Shows all files of an account in Finder, or stops that
    /// (`Account::in_finder`).
    ShowInFinder {
        account: String,
        show: bool,
    },
    /// The location of the files on demand of an account. Its local folder
    /// becomes a link to it, if it has no files (`cloud_link`). The answer is
    /// `Event::FolderLink`.
    #[cfg(target_os = "macos")]
    LinkFolder {
        account: String,
        location: PathBuf,
    },
    /// Switches the sync of the local folder on or off (`Account::local_sync`).
    SetLocalSync {
        account: String,
        on: bool,
    },
    /// Sets where the content of a file or folder in Finder is.
    SetFinderMode {
        account: String,
        id: String,
        mode: crate::finder::Mode,
    },
    /// Removes the local copies of a folder in Finder ("" for all). The files
    /// stay online. A folder that this Mac always keeps is then on demand; a
    /// folder inside with "always keep" of its own keeps its files.
    FreeInFinder {
        account: String,
        path: String,
    },
    /// Opens the analysis of the disk (`disk.rs`), or repeats it. Only the
    /// user starts it. The answers are `Event::Disk`, `Event::LocalUse`,
    /// `Event::DiskProgress`, and `Event::DiskReport`.
    AnalyzeDisk,
    /// Stops the analysis that runs. The last result stays.
    StopAnalysis,
    /// Stops all work of the analysis and frees its memory. The other
    /// commands of the analysis then do nothing.
    CloseAnalysis,
    /// Lists a folder of the disk, with the sizes of the last analysis. The
    /// answer is `Event::FolderList`.
    ListFolder(PathBuf),
    /// Reads the size of the disk and the space of the accounts on this
    /// computer, without a download. It does not need the analysis. The
    /// answers are `Event::Disk` and `Event::LocalUse`.
    ReadLocalUse,
    /// Syncs all accounts now. Each account has a sync of its own.
    SyncNow,
    /// Syncs one account now, also while other accounts sync (issue #31).
    SyncAccount(String),
    /// Stops the syncs that run, and starts no other sync until `Resume`,
    /// `SyncNow`, `SyncAccount`, or the next start of DriveCraft.
    Pause,
    /// Syncs again after `Pause`. The syncs that the pause stopped go on.
    Resume,
    /// Stops the syncs that run. The accounts sync again after the normal
    /// interval.
    StopSync,
    /// Changes the speed limits, in bytes per second (0: no limit). They
    /// also apply to the syncs that run, which share them.
    SetLimits {
        upload: u64,
        download: u64,
    },
    /// Reads the used and total storage of all accounts.
    RefreshAbout,
    /// Makes the next sync of an account a full resync. Use this after a
    /// sync error.
    ForceResync(String),
    /// The user confirmed the folder selection of a new account. Its first
    /// sync can start. See `Account::awaiting_selection`.
    ConfirmSelection(String),
    /// Signs in to an account again: after the provider ended the sign-in
    /// (`Account::needs_sign_in`), or when the user wants to. A browser
    /// provider opens the browser. A password provider needs
    /// `SignInWithPassword` instead.
    SignInAgain(String),
    /// Signs in with a password (`SignIn::Password`). `account` is None for
    /// a new account, else the account that signs in again. For an account
    /// that signs in again, an empty `user` keeps its user name. `code` is
    /// the optional code of `SignIn::Password::code`, or empty.
    SignInWithPassword {
        provider: String,
        account: Option<String>,
        user: String,
        password: String,
        code: String,
    },
    /// Signs in to an SFTP server with a password one time, and adds a key
    /// of this computer to the server (`SignIn::SshKey`). `account` is None
    /// for a new account, else the account that signs in again: then only
    /// `password` is used. `server` is the value of `Provider::field`, or
    /// empty.
    SignInWithKey {
        provider: String,
        account: Option<String>,
        server: String,
        user: String,
        password: String,
        /// The folder on the server that the account syncs (`sftp::folder`).
        /// Only for a new account.
        folder: String,
    },
    /// Signs in to S3 storage with an access key (`SignIn::Keys`).
    /// `account` is None for a new account, else the account that signs in
    /// again: then only the keys change, and DriveCraft ignores `endpoint`,
    /// `region`, and `bucket` (the account keeps its server and bucket).
    /// `bucket` can have a folder: "bucket/folder".
    SignInWithKeys {
        provider: String,
        account: Option<String>,
        endpoint: String,
        region: String,
        bucket: String,
        key_id: String,
        secret: String,
    },
    /// Signs in with an API key (`SignIn::ApiKey`, pixeldrain). `account`
    /// is None for a new account, else the account that signs in again.
    SignInWithApiKey {
        provider: String,
        account: Option<String>,
        key: String,
    },
    /// Signs in in the browser with an OAuth app of the user
    /// (`SignIn::OwnClient`, Google Drive). `account` is None for a new
    /// account, else the account that signs in again: then two empty values
    /// keep the app of the account.
    SignInWithClient {
        provider: String,
        account: Option<String>,
        client_id: String,
        client_secret: String,
    },
    /// The answer to `SignInStep::Question`, for example the code.
    SignInAnswer(String),
    /// The drive that the user selected in `SignInStep::Choose`: its `id`.
    SignInChoice(String),
    /// Stops a sign-in that waits for an answer, or a Login Flow sign-in.
    CancelSignIn,
    Shutdown,
    #[doc(hidden)]
    BrowserSignInResult(Result<(), String>),
    /// The answer of rclone to `ListDir`. `rclone` is the number of that
    /// rclone (`Engine::rclone_number`).
    #[doc(hidden)]
    DirListed {
        account: String,
        path: String,
        rclone: u32,
        result: Result<DirList, String>,
    },
    /// The answer of rclone about the storage of an account.
    #[doc(hidden)]
    AboutRead {
        account: String,
        result: Result<Value, String>,
    },
    /// The folders that a check of `Engine::free_folders` did not release.
    /// `number` is the number of the check.
    #[doc(hidden)]
    FoldersChecked {
        account: String,
        number: u64,
        result: Result<BTreeSet<String>, String>,
    },
    /// The login page of a Login Flow sign-in.
    #[doc(hidden)]
    LoginFlowOpen(String),
    /// The login and the user ID of a Login Flow sign-in.
    #[doc(hidden)]
    LoginFlowResult(Result<(Login, String), String>),
}

/// The app-wide settings that the user edits in Settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
    pub sync_interval_minutes: u64,
    pub download_blocked_files: bool,
    pub start_at_login: bool,
    pub check_updates: bool,
    pub free_unused: bool,
    pub free_unused_days: u32,
    pub perf: Perf,
}

impl Prefs {
    pub fn from_settings(s: &Settings) -> Prefs {
        Prefs {
            sync_interval_minutes: s.sync_interval_minutes,
            download_blocked_files: s.download_blocked_files,
            start_at_login: s.start_at_login,
            check_updates: s.check_updates,
            free_unused: s.free_unused,
            free_unused_days: s.free_unused_days,
            perf: s.perf.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Started {
        rclone_version: String,
        rclone_path: PathBuf,
    },
    /// rclone cannot start. The engine stops.
    Fatal(String),
    Settings(Settings),
    /// The step of the sign-in. `SignInStep::Idle` when it ends.
    SignIn(SignInStep),
    Dir {
        account: String,
        path: String,
        result: Result<DirList, String>,
    },
    View {
        account: String,
        view: View,
        result: Result<Vec<CloudItem>, String>,
    },
    /// `data` is a JPEG or PNG file. None: the file has no picture.
    Thumbnail {
        account: String,
        id: String,
        data: Option<Vec<u8>>,
    },
    Restored {
        account: String,
        id: String,
        result: Result<(), String>,
    },
    SyncProgress {
        account: String,
        text: String,
        fraction: Option<f32>,
        /// The files that are transferring now.
        current: Vec<Transfer>,
        /// The last files that rclone compared, the newest first.
        reading: Vec<String>,
        /// The number of files that wait for their transfer.
        waiting: u64,
        /// True after `Command::Pause` or `Command::StopSync`, until rclone
        /// stops the sync.
        stopping: bool,
    },
    /// The folders of a sync that starts, with their files on this computer.
    SyncFolders {
        account: String,
        folders: Vec<FolderSize>,
    },
    /// The user stopped the sync of an account. The next sync continues.
    SyncStopped {
        account: String,
    },
    /// `Command::Pause` or `Command::Resume`.
    Paused(bool),
    /// The accounts whose sync starts next, or after the pause.
    Queue(Vec<String>),
    /// The speeds and the volume of all syncs, while one runs and at its end.
    Traffic(Traffic),
    /// The last synced files, the newest first. Sent when the list changes.
    History(Vec<HistoryEntry>),
    /// The local folder of an account with files on demand shows them, or it
    /// still has files of its own (`cloud_link::State`).
    FolderLink {
        account: String,
        state: crate::cloud_link::State,
    },
    /// The storage of an account, in bytes. None when the provider does
    /// not report it.
    About {
        account: String,
        used: Option<u64>,
        total: Option<u64>,
    },
    /// The number of files that the analysis of the disk read. None when it
    /// stopped without a result.
    DiskProgress(Option<u64>),
    DiskReport(Arc<crate::disk::Report>),
    FolderList {
        path: PathBuf,
        result: Result<Vec<crate::disk::Entry>, String>,
    },
    /// The disk with the home folder.
    Disk(crate::storage::Disk),
    /// The space that the accounts use on this computer.
    LocalUse(Vec<crate::storage::AccountUse>),
    /// Files that a sync changed, sorted by path.
    FilesChanged {
        account: String,
        changes: Vec<FileChange>,
    },
    /// The top-level folders that the user made on this computer and that
    /// do not sync yet. The UI asks if each one syncs (`SetKeep`) or stays
    /// only on this computer (`KeepLocalOnly`).
    NewLocalFolders {
        account: String,
        names: Vec<String>,
    },
    SyncFinished {
        account: String,
        ok: bool,
        message: String,
    },
    /// A message. `account` is None for a message about the app.
    Log {
        account: Option<String>,
        text: String,
    },
    Error {
        account: Option<String>,
        text: String,
    },
    /// The answer of `Command::Link`. `name` is the name of the item, or ""
    /// when it is not known.
    Link {
        name: String,
        action: Action,
        result: Result<Link, String>,
    },
    /// The server of the Finder extension accepts requests.
    FinderReady,
    Finder(crate::finder::Report),
    /// A newer release of DriveCraft exists (`update::check`).
    UpdateAvailable(crate::update::Update),
}

pub type Notify = Arc<dyn Fn() + Send + Sync>;

pub struct EngineHandle {
    pub tx: Sender<Command>,
    pub rx: Receiver<Event>,
    thread: Option<thread::JoinHandle<()>>,
}

impl EngineHandle {
    /// A handle with no engine behind it, for UI previews and tests.
    /// Commands go nowhere. `events` sends events to the UI.
    pub fn detached() -> (EngineHandle, Sender<Event>) {
        let (engine, events, _) = Self::detached_with_commands();
        (engine, events)
    }

    /// `detached`, and the commands that the UI sends.
    pub fn detached_with_commands() -> (EngineHandle, Sender<Event>, Receiver<Command>) {
        let (tx, commands) = channel();
        let (events, rx) = channel();
        (
            EngineHandle {
                tx,
                rx,
                thread: None,
            },
            events,
            commands,
        )
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }

    /// Stops the engine. This stops a running sync and rclone.
    pub fn shutdown(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Starts the engine thread. `notify` is called after each event,
/// so that the UI can repaint. `build_rclone` is the rclone binary that
/// the build downloaded. See `rclone::find_binary`.
pub fn spawn(notify: Notify, build_rclone: Option<PathBuf>) -> EngineHandle {
    let (cmd_tx, cmd_rx) = channel();
    let (ev_tx, ev_rx) = channel();
    let self_tx = cmd_tx.clone();
    let thread = thread::Builder::new()
        .name("drivecraft-engine".into())
        .spawn(move || {
            let emit = Emitter { tx: ev_tx, notify };
            match Engine::start(emit.clone(), self_tx, build_rclone) {
                Ok(mut engine) => engine.run(cmd_rx),
                Err(e) => emit.send(Event::Fatal(format!("{e:#}"))),
            }
        })
        .expect("cannot start the engine thread");
    EngineHandle {
        tx: cmd_tx,
        rx: ev_rx,
        thread: Some(thread),
    }
}

#[derive(Clone)]
struct Emitter {
    tx: Sender<Event>,
    notify: Notify,
}

impl Emitter {
    fn send(&self, ev: Event) {
        let _ = self.tx.send(ev);
        (self.notify)();
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// A normal sync before pending switch changes are applied, so that no
    /// local change is lost when a folder no longer syncs.
    Pre,
    Main {
        resync: bool,
    },
}

/// The state of an account between syncs.
struct Runtime {
    /// The local files after the last successful sync.
    last_files: Option<Snapshot>,
    last_sync: Option<Instant>,
    /// False after a failed sync. Then pending changes wait for the interval.
    last_ok: bool,
    /// The new local folders that the UI shows. See `check_local_folders`.
    new_folders: Option<Vec<String>>,
    /// True after DriveCraft released a stale bisync lock, until a sync
    /// succeeds. It releases a lock only once in a row.
    lock_released: bool,
    /// True after a failed `job/status` request, until a sync succeeds or
    /// rclone starts again: the job can still run without a lock file that
    /// DriveCraft sees, so no fast switch-off (`drop_unpins`) runs.
    job_lost: bool,
    /// True after `Command::SyncAccount`, until its sync starts. `tick`
    /// starts such an account before the other accounts that are due.
    requested: bool,
    /// The last time that the user switched off a folder. The next sync
    /// waits for `SELECTION_TIME`, because more changes can come.
    selected: Option<Instant>,
    /// True while a stop for a new selection waits for its next sync.
    reselects: bool,
    /// The folders that need the full sync before they go: a file in them
    /// changed here and online (`free`). Until a sync succeeds.
    not_free: BTreeSet<String>,
    /// True when a sync stopped without backups of its file lists, until a
    /// sync succeeds. Then the lists prove nothing (`free`).
    lists_unsure: bool,
}

impl Runtime {
    fn new(account: &str) -> Runtime {
        Runtime {
            last_files: Snapshot::load(&Settings::snapshot_file(account)),
            last_sync: None,
            last_ok: true,
            new_folders: None,
            lock_released: false,
            job_lost: false,
            requested: false,
            selected: None,
            reselects: false,
            not_free: BTreeSet::new(),
            lists_unsure: false,
        }
    }
}

/// The user can switch off many folders, one after the other. DriveCraft
/// waits for this time after the last one.
const SELECTION_TIME: Duration = Duration::from_secs(3);

/// A check of the folders that the user switched off (`free`). It runs
/// instead of a sync of the account.
struct Freeing {
    account: String,
    number: u64,
    rc: Rclone,
    plan: Arc<Plan>,
    /// The state of `Engine::free_folders` at the start.
    keep_lists: bool,
}

/// The accounts that are due, in the order of their starts: an account that
/// the user wants to sync now (`Command::SyncAccount`) starts first.
/// `signs_in_again` is true for an account that signs in again: it does not
/// sync.
fn due<'a>(
    accounts: &'a [Account],
    runtimes: &HashMap<String, Runtime>,
    interval: Duration,
    signs_in_again: impl Fn(&str) -> bool,
) -> Vec<&'a Account> {
    let ready = |a: &&Account| {
        runtimes.contains_key(&a.id)
            && a.local_sync
            && !a.awaiting_selection
            && !a.needs_sign_in
            && !signs_in_again(&a.id)
    };
    let (mut due, others): (Vec<_>, Vec<_>) = accounts
        .iter()
        .filter(ready)
        .partition(|a| runtimes[&a.id].requested);
    due.extend(others.into_iter().filter(|a| {
        let r = &runtimes[&a.id];
        r.last_sync.is_none_or(|t| t.elapsed() >= interval) || (a.has_pending() && r.last_ok)
    }));
    due
}

/// Why the user stopped a sync.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Stop {
    /// `Command::Pause`: the sync goes on after `Command::Resume`.
    Pause,
    /// `Command::StopSync`: the next sync comes after the interval.
    End,
    /// The user switched off a folder: the sync starts again without it.
    Reselect,
}

/// The time that rclone gets to end a job after `job/stop`. When OneDrive
/// refuses requests ("Retry-After"), rclone sleeps and does not see the stop
/// (v1.76.0, `time.Sleep` in its pacer), sometimes for many minutes. Then a
/// new rclone takes its place.
const STOP_LIMIT: Duration = Duration::from_secs(8);
/// After this time without progress, the UI says that DriveCraft waits.
const WAIT_NOTICE: Duration = Duration::from_secs(20);

/// The time between the starts of two syncs. Each rclone can write a new
/// token to the configuration file just after its start. rclone reads the
/// file again before a write, but it does not lock it.
const START_GAP: Duration = Duration::from_secs(2);

/// A sync does not start while `Engine::rc` waits for an answer about the
/// same account, but not longer than this. Both can renew the token of the
/// account, and some providers (Box) accept a refresh token only once. After
/// the answer, the new token is in the configuration file, and the rclone of
/// the sync uses it.
const ANSWER_TIME: Duration = Duration::from_secs(10);

/// A sync that runs. It has one or two rclone jobs: an optional
/// `Phase::Pre`, then `Phase::Main`.
struct RunningSync {
    account: String,
    /// The rclone of this sync only, so that no account waits for another
    /// one: the request limit (`rclone_env`) is for one process. Two bisync
    /// jobs in one rclone are not safe: bisync captures the log of the whole
    /// process (v1.76.0, `bilib.CaptureOutput`), so the errors of one
    /// account would be in the output of the other one.
    rc: Rclone,
    meter: Meter,
    job: i64,
    phase: Phase,
    /// The local files when the running job started.
    files_before: Option<Snapshot>,
    /// True when this sync already reported the local changes (uploads).
    uploads_reported: bool,
    /// The number of files that this sync changed.
    changed_count: usize,
    /// Live reports (`report_transfers`): the transfers seen, the paths
    /// reported (NFC), and the files with an error reported.
    live_seen: HashSet<String>,
    live_paths: HashSet<String>,
    live_errors: HashSet<String>,
    /// The last files that rclone compared (`compared`).
    reading: Vec<String>,
    /// The files that this sync found blocked for the first time.
    newly_blocked: usize,
    /// The original paths (NFC) of the conflict copies of this sync.
    conflicts: HashSet<String>,
    /// True when the provider stopped a transfer at the transfer limit of
    /// the account (`transfer_limit_hint`).
    transfer_limit: bool,
    /// True when the running job is a resync.
    resync: bool,
    /// The start of the running job.
    started: SystemTime,
    /// The user stopped this sync. rclone needs a moment to end the job.
    stopping: Option<Stop>,
    /// The time of that stop.
    stop_asked: Instant,
    /// `listings::back_up` kept the lists of the last good sync.
    backed_up: bool,
    /// The last counters of rclone, and the time of their last change.
    counters: [u64; 5],
    counters_changed: Instant,
}

impl RunningSync {
    fn new(account: &str, rc: Rclone) -> RunningSync {
        let mut meter = Meter::default();
        meter.start(Instant::now());
        RunningSync {
            account: account.to_string(),
            rc,
            meter,
            job: 0,
            phase: Phase::Main { resync: false },
            files_before: None,
            uploads_reported: false,
            changed_count: 0,
            live_seen: HashSet::new(),
            live_paths: HashSet::new(),
            live_errors: HashSet::new(),
            reading: Vec::new(),
            newly_blocked: 0,
            conflicts: HashSet::new(),
            transfer_limit: false,
            resync: false,
            started: SystemTime::now(),
            stopping: None,
            stop_asked: Instant::now(),
            backed_up: false,
            counters: [0; 5],
            counters_changed: Instant::now(),
        }
    }
}

struct Engine {
    /// The rclone for the sign-ins, the folder lists, and Finder. Each sync
    /// has its own (`RunningSync::rc`).
    rc: Rclone,
    /// Counts the starts of `rc`. A folder list that the stop of an old
    /// rclone broke runs again.
    rclone_number: u32,
    binary: PathBuf,
    settings: Settings,
    emit: Emitter,
    self_tx: Sender<Command>,
    /// The syncs that run, at most one for each account.
    syncs: Vec<RunningSync>,
    /// The checks that run. An account has a sync or a check, not both.
    freeing: Vec<Freeing>,
    checks: u64,
    last_start: Option<Instant>,
    /// When `rc` got its last request on another thread, for each account
    /// that has no answer yet. See `ANSWER_TIME`.
    asked: HashMap<String, Instant>,
    runtimes: HashMap<String, Runtime>,
    /// True when `rc` must restart with new options (`rclone_env`). A sync
    /// reads the options at its start.
    restart_rclone: bool,
    last_folder_check: Instant,
    /// The account that signs out after its last sync, and moves its folder
    /// to the Trash. See `Command::RemoveAccount`.
    removing: Option<String>,
    /// The `only_here` folders of the sign-out of `removing`. Only that
    /// sign-out sets them, so a command for another account cannot change
    /// them.
    removing_seen: Vec<String>,
    /// The sign-in that runs. Only one runs at a time.
    signing_in: Option<SignInRun>,
    /// The drive options that a sign-in again could not write back
    /// (`keep_drive`), for each account. The next sign-in again restores
    /// them, not the drive that `config reconnect` selected.
    lost_drives: HashMap<String, Vec<(&'static str, String)>>,
    /// When rclone stopped by itself, in the last `RCLONE_EXIT_WINDOW`.
    rclone_exits: Vec<Instant>,
    /// True when this install checks for updates (`update::wanted`).
    update_wanted: bool,
    last_update_check: Option<Instant>,
    /// True after `Command::Pause`. It is not in the settings: a new start
    /// of DriveCraft syncs again, so nobody forgets a pause for weeks.
    paused: bool,
    /// The accounts of the last `Event::Queue`.
    queue: Vec<String>,
    /// The volumes of the syncs that ended. See `traffic`.
    ended: Traffic,
    history: History,
    /// The analysis of the disk. None while the user does not use it.
    analysis: Option<Analysis>,
    #[cfg(target_os = "macos")]
    finder: Option<crate::ondemand::OnDemand>,
    /// The folder with the files on demand of each account, from macOS.
    locations: HashMap<String, PathBuf>,
}

/// The time between two update checks.
const UPDATE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// rclone can stop by itself, for example when security software ends the
/// process. DriveCraft starts it again, but not more than
/// `MAX_RCLONE_EXITS` times in `RCLONE_EXIT_WINDOW`.
const MAX_RCLONE_EXITS: usize = 3;
const RCLONE_EXIT_WINDOW: Duration = Duration::from_secs(10 * 60);

/// The rclone options that select the drive of a remote (OneDrive, kDrive).
const KEPT_OPTIONS: &[&str] = &["drive_id", "drive_type"];

/// The rclone options of the OAuth app of the user (`SignIn::OwnClient`).
const CLIENT_OPTIONS: [&str; 2] = ["client_id", "client_secret"];

/// A drive in `SignInStep::Choose`, with the rclone options that select it:
/// `drive_id` (kDrive), and also `drive_type` (OneDrive).
struct DriveChoice {
    drive: Drive,
    options: Vec<(&'static str, String)>,
}

/// A sign-in that runs.
struct SignInRun {
    /// The rclone remote. For a new account, it exists only after the
    /// sign-in.
    id: String,
    provider: String,
    /// True for an account that signs in again.
    again: bool,
    /// The rclone options that the sign-in removes at its end: the
    /// password and the code (`SignIn::Password`). Empty for a sign-in in
    /// the browser.
    forget: Vec<&'static str>,
    /// True when rclone must start again before it uses the new session.
    restart: bool,
    /// The config state that waits for the answer of the user.
    state: Option<String>,
    /// Stops the thread of a sign-in in the browser (`SignIn::Browser`,
    /// `SignIn::OwnClient`, and `SignIn::LoginFlow`). None for a password
    /// sign-in.
    stop: Option<Arc<AtomicBool>>,
    /// The WebDAV address of a Nextcloud account that signs in again. A
    /// sign-in as a different user must not change it: bisync would see
    /// different files and delete the local copies.
    webdav_url: Option<String>,
    /// The drive options of an account that signs in again in the browser,
    /// with their values before the sign-in. `config reconnect` answers
    /// the drive question again with the first drive of the list (OneDrive
    /// for work or school can have more). A different drive makes bisync
    /// see different files and delete the local copies.
    kept: Vec<(&'static str, String)>,
    /// The drives in `SignInStep::Choose`, while the sign-in waits for the
    /// choice of the user. Else empty.
    drives: Vec<DriveChoice>,
    /// The folder of the remote that a new account syncs
    /// (`Account::remote_path`): the bucket of S3, or the folder on an SFTP
    /// server. Else empty.
    remote_path: String,
    /// The keys of an S3 or pixeldrain account that signs in again, before
    /// the sign-in. If the new keys do not work, the old keys come back.
    old_keys: Vec<(&'static str, String)>,
    /// The user of a pixeldrain key (`Account::remote_user`). Else empty.
    remote_user: String,
}

impl SignInRun {
    fn account(&self) -> Option<String> {
        self.again.then(|| self.id.clone())
    }
}

impl Engine {
    fn start(
        emit: Emitter,
        self_tx: Sender<Command>,
        build_rclone: Option<PathBuf>,
    ) -> Result<Engine> {
        let settings = Settings::load()?;
        crate::settings::create_private_dir(&Settings::dir())?;
        let binary = find_binary(&settings.rclone_path, build_rclone.as_deref())?;
        let config = Settings::rclone_config_file();
        let copied = copy_old_accounts(&binary, &settings, &config);
        let private = make_private(&config);
        crate::settings::create_private_dir(&Settings::data_dir())?;
        let move_listings = !Settings::bisync_dir().exists();
        stop_old_syncs();
        let rc = Rclone::start(
            &binary,
            &config,
            &Settings::rclone_cache_dir(),
            &Settings::log_file(),
            &Settings::session_file(),
            &rclone_env(&settings, None),
        )?;
        let version = rc.version()?;
        emit.send(Event::Started {
            rclone_version: version,
            rclone_path: binary.clone(),
        });
        if let Err(e) = private {
            emit.send(Event::Log {
                account: None,
                text: tf(
                    "Cannot limit the access to the rclone file {file}: {error}",
                    &[
                        ("file", &config.display().to_string()),
                        ("error", &format!("{e:#}")),
                    ],
                ),
            });
        }
        // After the start: it stops an rclone that a crash left running, and
        // that rclone could still write to the old folder.
        if move_listings {
            let moved = move_listings_from_rclone_cache(&settings)?;
            if moved > 0 {
                emit.send(Event::Log {
                    account: None,
                    text: tnf(
                        moved,
                        "DriveCraft moved the file lists of the sync ({n} file) into its own \
                         folder {folder}.",
                        "DriveCraft moved the file lists of the sync ({n} files) into its own \
                         folder {folder}.",
                        &[("folder", &Settings::bisync_dir().display().to_string())],
                    ),
                });
            }
        }
        if !copied.is_empty() {
            emit.send(Event::Log {
                account: None,
                text: tf(
                    "DriveCraft now has its own rclone configuration file. \
                     It copied these accounts into it: {accounts}.",
                    &[("accounts", &copied.join(", "))],
                ),
            });
        }
        let runtimes = settings
            .accounts
            .iter()
            .map(|a| (a.id.clone(), Runtime::new(&a.id)))
            .collect();
        let engine = Engine {
            rc,
            binary,
            settings,
            emit,
            self_tx,
            rclone_number: 0,
            syncs: Vec::new(),
            freeing: Vec::new(),
            checks: 0,
            last_start: None,
            asked: HashMap::new(),
            runtimes,
            restart_rclone: false,
            last_folder_check: Instant::now(),
            removing: None,
            removing_seen: Vec::new(),
            signing_in: None,
            lost_drives: HashMap::new(),
            rclone_exits: Vec::new(),
            update_wanted: crate::update::wanted(),
            last_update_check: None,
            paused: false,
            queue: Vec::new(),
            ended: Traffic::default(),
            history: History::load(&Settings::history_file()),
            analysis: None,
            #[cfg(target_os = "macos")]
            finder: None,
            locations: HashMap::new(),
        };
        engine.share_limits();
        Ok(engine)
    }

    fn run(&mut self, rx: Receiver<Command>) {
        self.emit.send(Event::Settings(self.settings.clone()));
        self.send_history();
        let _ = std::fs::remove_file(Settings::disk_report_file());
        if let Some(remotes) = self.list_remotes() {
            // An account whose remote is not in the rclone file of DriveCraft
            // cannot sync. The user signs in again; the folder stays.
            let missing: Vec<Account> = self
                .settings
                .accounts
                .iter()
                .filter(|a| !remotes.contains(&a.id))
                .cloned()
                .collect();
            for a in missing {
                self.error(
                    None,
                    tf(
                        "The account \"{name}\" is not set up in DriveCraft. Sign in again. \
                         Its folder {folder} stays on this computer.",
                        &[
                            ("name", &a.name),
                            ("folder", &a.local_dir.display().to_string()),
                        ],
                    ),
                );
                self.settings.accounts.retain(|x| x.id != a.id);
                self.runtimes.remove(&a.id);
            }
            self.save();
        }
        self.forget_stale_passwords();
        self.refresh_about_all();
        self.check_all_local_folders();
        loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.tick();
        }
        let _ = self.history.save(&Settings::history_file());
        self.freeing.clear(); // This stops their rclone.
        let syncs = std::mem::take(&mut self.syncs);
        let engine = &self;
        // All at the same time: each rclone needs a moment to stop.
        thread::scope(|scope| {
            for mut sync in syncs {
                // The same rules as for `stop_syncs`: the next start continues.
                let backed_up = sync.backed_up || engine.back_up_lists(&sync);
                let lists = engine.lists(&sync.account);
                scope.spawn(move || {
                    let _ = sync.rc.call("job/stop", json!({ "jobid": sync.job }));
                    sync.rc.stop();
                    if backed_up && let Some(session) = lists {
                        crate::listings::discard(&Settings::bisync_dir(), &session);
                    }
                });
            }
        });
        // Dropping `self.rc` stops rclone.
    }

    fn handle(&mut self, cmd: Command) {
        if let Command::DirListed { account, .. } | Command::AboutRead { account, .. } = &cmd {
            self.asked.remove(account);
        }
        match cmd {
            Command::AddAccount { provider, value } => self.connect_account(provider, value),
            Command::SignInAgain(id) => self.sign_in_again(&id, None),
            Command::SignInWithPassword {
                provider,
                account,
                user,
                password,
                code,
            } => self.sign_in_with_password(provider, account, user, password, code),
            Command::SignInWithKey {
                provider,
                account,
                server,
                user,
                password,
                folder,
            } => self.sign_in_with_key(provider, account, [server, folder], user, password),
            Command::SignInWithKeys {
                provider,
                account,
                endpoint,
                region,
                bucket,
                key_id,
                secret,
            } => self.sign_in_with_keys(
                provider,
                account,
                [endpoint, region, bucket],
                key_id,
                secret,
            ),
            Command::SignInWithApiKey {
                provider,
                account,
                key,
            } => self.sign_in_with_api_key(provider, account, key),
            Command::SignInWithClient {
                provider,
                account,
                client_id,
                client_secret,
            } => self.sign_in_with_client(provider, account, [client_id, client_secret]),
            Command::SignInAnswer(answer) => self.answer_sign_in(answer),
            Command::SignInChoice(drive) => self.choose_drive(drive),
            Command::CancelSignIn => self.cancel_sign_in(),
            Command::BrowserSignInResult(Ok(())) => self.sign_in_complete(),
            Command::BrowserSignInResult(Err(e)) => {
                if self.token_survived() {
                    self.sign_in_complete();
                } else {
                    self.sign_in_failed(e);
                }
            }
            Command::LoginFlowOpen(url) => self.login_flow_open(url),
            Command::LoginFlowResult(Ok((login, user_id))) => self.login_flow_done(login, user_id),
            Command::LoginFlowResult(Err(e)) => self.sign_in_failed(e),
            Command::RemoveAccount {
                account,
                trash_folder,
                only_here,
            } => self.report(|s| s.sign_out(&account, trash_folder, only_here)),
            Command::UpdatePrefs(p) => self.update_prefs(p),
            Command::UpdateAccount {
                account,
                name,
                local_dir,
            } => self.report(|s| s.update_account(&account, name, local_dir)),
            Command::ListDir { account, path } => self.start_list_dir(account, path),
            Command::ReadView { account, view } => self.read_view(account, view),
            Command::ReadThumbnails { account, ids } => self.read_thumbnails(account, ids),
            Command::Restore { account, id } => self.restore(account, id),
            Command::HideRecent {
                account,
                file,
                hide,
            } => {
                if let Some(a) = self.settings.account_mut(&account) {
                    a.hide_recent(file, hide);
                    self.save();
                }
            }
            Command::DirListed {
                account,
                rclone,
                path,
                ..
            } if rclone != self.rclone_number => self.start_list_dir(account, path),
            Command::AboutRead { account, result } => self.about_read(&account, result),
            Command::FoldersChecked {
                account,
                number,
                result,
            } => self.folders_checked(&account, number, result),
            Command::DirListed {
                account,
                path,
                result,
                ..
            } => {
                if let Err(e) = &result {
                    self.check_sign_in(&account, e);
                }
                self.emit.send(Event::Dir {
                    account,
                    path,
                    result,
                });
            }
            Command::SetKeep {
                account,
                path,
                keep,
            } => {
                if let Some(a) = self.settings.account_mut(&account) {
                    a.set_keep(&path, keep);
                    self.selection_changed(&account);
                }
            }
            Command::SetKeepFile {
                account,
                name,
                keep,
            } => {
                if let Some(a) = self.settings.account_mut(&account) {
                    a.set_keep_file(&name, keep);
                    self.selection_changed(&account);
                }
            }
            Command::FreeUpSpace(paths) => self.keep_from_finder(&paths, false),
            Command::AlwaysKeep(paths) => self.keep_from_finder(&paths, true),
            Command::Link { target, action } => self.find_link(target, action),
            Command::KeepLocalOnly { account, name } => {
                if is_safe_relative(&name)
                    && !name.contains('/')
                    && let Some(a) = self.settings.account_mut(&account)
                {
                    a.local_only.insert(name);
                    self.save();
                    self.check_local_folders(&account);
                }
            }
            Command::Pause => self.pause(),
            Command::Resume => self.resume(),
            Command::StopSync => {
                for r in self.runtimes.values_mut() {
                    r.requested = false;
                    r.last_sync = Some(Instant::now());
                    // A folder selection that waits does not start a sync.
                    r.last_ok = false;
                }
                self.stop_syncs(Stop::End);
            }
            Command::SetLimits { upload, download } => {
                self.settings.upload_limit = upload;
                self.settings.download_limit = download;
                self.save();
                self.report(|s| s.apply_limits());
            }
            #[cfg(target_os = "macos")]
            Command::StartFinder(group) => self.report(|s| s.start_finder(&group)),
            #[cfg(target_os = "macos")]
            Command::ShowInFinder { account, show } => {
                if !show {
                    self.folder_unlinked(&account);
                }
                if let Some(a) = self.settings.account_mut(&account) {
                    a.in_finder = show;
                    self.save();
                    if !show {
                        crate::ondemand::forget(&account);
                    }
                }
            }
            #[cfg(target_os = "macos")]
            Command::LinkFolder { account, location } => {
                self.locations.insert(account.clone(), location.clone());
                if let Some(finder) = &self.finder {
                    finder.set_root(&account, location.clone());
                }
                self.report(|s| s.link_folder(&account, &location));
            }
            Command::SetLocalSync { account, on } => {
                if on && !self.folder_unlinked(&account) {
                    return;
                }
                if let Some(a) = self.settings.account_mut(&account) {
                    a.local_sync = on;
                    self.save();
                    if on {
                        self.mark_due(&account);
                    } else if self.removing.as_deref() != Some(&account)
                        && let Some(i) = self.syncs.iter().position(|s| s.account == account)
                    {
                        self.stop_sync(i, Stop::End);
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            Command::StartFinder(_)
            | Command::ShowInFinder { .. }
            | Command::FreeInFinder { .. }
            | Command::SetFinderMode { .. } => {}
            #[cfg(target_os = "macos")]
            Command::FreeInFinder { account, path } => {
                self.report(|s| match (&s.finder, s.locations.get(&account)) {
                    (Some(finder), Some(root)) => finder
                        .free_path(&account, root, &path)
                        .with_context(|| t("cannot free the space")),
                    _ => Ok(()),
                })
            }
            Command::AnalyzeDisk => self.analyze_disk(),
            Command::StopAnalysis => {
                if let Some(analysis) = &self.analysis
                    && analysis.stop()
                {
                    self.emit.send(Event::DiskProgress(None));
                }
            }
            Command::CloseAnalysis => self.close_analysis(),
            Command::ListFolder(path) => self.list_folder(path),
            Command::ReadLocalUse => {
                self.read_disk();
                self.read_local_use();
            }
            #[cfg(target_os = "macos")]
            Command::SetFinderMode { account, id, mode } => self.report(|s| match &s.finder {
                Some(finder) => finder
                    .set_mode(&account, &id, mode)
                    .with_context(|| t("cannot show your files in Finder")),
                None => Ok(()),
            }),
            Command::SyncNow => {
                self.resume();
                for r in self.runtimes.values_mut() {
                    r.last_sync = None;
                }
            }
            Command::SyncAccount(id) => {
                self.resume();
                if let Some(r) = self.runtimes.get_mut(&id) {
                    r.last_sync = None;
                    r.requested = true;
                }
            }
            Command::RefreshAbout => self.refresh_about_all(),
            Command::ForceResync(id) => {
                if let Some(a) = self.settings.account_mut(&id) {
                    a.needs_resync = true;
                    self.save();
                    self.mark_due(&id);
                }
            }
            // **Start sync** of OneDrive shows all files, without a download.
            // Only an account that has that already, and whose user switched
            // on **Sync the local folder**, downloads the selected folders.
            Command::ConfirmSelection(id) if self.starts_on_demand(&id) => {
                self.start_on_demand(&id);
                self.save();
            }
            Command::ConfirmSelection(id) => {
                if !self.folder_unlinked(&id) {
                    return;
                }
                if let Some(a) = self.settings.account_mut(&id) {
                    a.awaiting_selection = false;
                    // **Start sync** asks for the sync of the local folder.
                    a.local_sync = true;
                    self.save();
                    self.mark_due(&id);
                }
            }
            Command::Shutdown => {}
        }
    }

    // ----- accounts -----

    /// The remotes in the rclone file of DriveCraft, or None if rclone fails.
    fn list_remotes(&mut self) -> Option<Vec<String>> {
        match self.rc.call("config/listremotes", json!({})) {
            Ok(v) => {
                let remotes: Vec<String> = v["remotes"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|r| r.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                Some(remotes)
            }
            Err(e) => {
                self.error(None, format!("{e:#}"));
                None
            }
        }
    }

    fn connect_account(&mut self, provider: String, value: Option<String>) {
        let Some(p) = crate::providers::provider(&provider).filter(|p| p.available) else {
            self.error(
                None,
                tf(
                    "DriveCraft does not support \"{provider}\".",
                    &[("provider", &provider)],
                ),
            );
            return;
        };
        if !matches!(p.sign_in, SignIn::Browser | SignIn::LoginFlow) {
            self.error(
                None,
                tf(
                    "Cannot connect the account: {provider} needs a password.",
                    &[("provider", p.label)],
                ),
            );
            return;
        }
        if self.sign_in_runs() {
            return;
        }
        let mut accepted = None;
        let mut options: Vec<(String, String)> = p
            .options
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if let Some(field) = &p.field {
            // The value goes to the rclone command line, so only a value
            // that passes the check of the field.
            let Some(v) = value.as_deref().and_then(|v| field.accept(v)) else {
                self.error(
                    None,
                    tf(
                        "Cannot connect the account. This value is not valid: {field}.",
                        &[("field", t(field.label))],
                    ),
                );
                return;
            };
            accepted = Some(v.clone());
            options.push((field.key.to_string(), v));
        }
        let id = self.unused_remote(&provider);
        let run = SignInRun {
            id,
            provider,
            again: false,
            forget: Vec::new(),
            restart: false,
            state: None,
            stop: None,
            webdav_url: None,
            kept: Vec::new(),
            drives: Vec::new(),
            remote_path: String::new(),
            old_keys: Vec::new(),
            remote_user: String::new(),
        };
        if matches!(p.sign_in, SignIn::LoginFlow) {
            // The value of the field is the server address.
            match accepted.as_deref().and_then(crate::nextcloud::server) {
                Some(server) => self.login_flow(run, server),
                None => self.error(
                    None,
                    t("Cannot connect the account. The server address is not valid.").into(),
                ),
            }
            return;
        }
        self.browser_sign_in(run, Some(options));
    }

    /// A remote name that no remote and no account has. It never shows in
    /// the UI: "onedrive", "onedrive-2", …
    fn unused_remote(&mut self, provider: &str) -> String {
        let remotes = self.list_remotes().unwrap_or_default();
        (1..)
            .map(|n| match n {
                1 => provider.to_string(),
                n => format!("{provider}-{n}"),
            })
            .find(|id| !remotes.contains(id) && self.settings.account(id).is_none())
            .expect("an unused remote name exists")
    }

    /// True, with an error message, while a different sign-in runs.
    fn sign_in_runs(&mut self) -> bool {
        if self.signing_in.is_some() {
            self.error(None, t("Finish the sign-in that runs now first.").into());
        }
        self.signing_in.is_some()
    }

    /// Starts rclone for a sign-in in the browser: `config create` with
    /// `options` for a new account, else `config reconnect`. The sign-in
    /// can take minutes, so it runs on its own thread.
    fn browser_sign_in(&mut self, mut run: SignInRun, options: Option<Vec<(String, String)>>) {
        let stop = Arc::new(AtomicBool::new(false));
        run.stop = Some(stop.clone());
        self.emit.send(Event::SignIn(SignInStep::Browser {
            account: run.account(),
            url: None,
        }));
        let backend = crate::providers::provider(&run.provider).map_or("", |p| p.backend);
        self.log(
            run.account().as_deref(),
            tf(
                "Sign in to {provider} in the browser window that opens.",
                &[("provider", provider_label(&run.provider))],
            ),
        );
        let mut args: Vec<String> = match options {
            // `--no-output`: else rclone writes the new remote, with its
            // token, to stdout, where `config_errors` reads errors.
            Some(options) => ["config", "create", "--no-output", &run.id, backend]
                .map(String::from)
                .into_iter()
                .chain(options.into_iter().flat_map(|(k, v)| [k, v]))
                .collect(),
            // Without a terminal, rclone takes the default answers, as for
            // `config create`. The other values of the remote stay.
            None => vec![
                "--auto-confirm".into(),
                "config".into(),
                "reconnect".into(),
                format!("{}:", run.id),
            ],
        };
        // The log file shows where a sign-in stops, for example at a proxy
        // server. Not DEBUG: users attach the log to public issues, and the
        // debug lines of a sign-in can contain the token.
        let mut all: Vec<String> = vec![
            "--config".into(),
            Settings::rclone_config_file().display().to_string(),
            "--cache-dir".into(),
            Settings::rclone_cache_dir().display().to_string(),
            "--log-file".into(),
            Settings::log_file().display().to_string(),
            "--log-level=INFO".into(),
        ];
        all.append(&mut args);
        let binary = self.binary.clone();
        let tx = self.self_tx.clone();
        self.signing_in = Some(run);
        thread::spawn(move || {
            let result = rclone_command(&binary)
                .args(&all)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| e.to_string())
                .and_then(|child| {
                    wait_for_sign_in(child, SIGN_IN_TIMEOUT, &stop, &Settings::log_file())
                });
            let _ = tx.send(Command::BrowserSignInResult(result));
        });
    }

    /// Signs in to an account again in the browser. `client` is a new
    /// client ID and secret for `SignIn::OwnClient`, else the remote keeps
    /// its own.
    fn sign_in_again(&mut self, id: &str, client: Option<[String; 2]>) {
        let Some(account) = self.settings.account(id).cloned() else {
            return;
        };
        let Some(p) = crate::providers::provider(&account.provider) else {
            return;
        };
        if !matches!(
            p.sign_in,
            SignIn::Browser | SignIn::LoginFlow | SignIn::OwnClient { .. }
        ) {
            self.error(
                Some(id),
                tf(
                    "Type your password to sign in to {provider} again.",
                    &[("provider", p.label)],
                ),
            );
            return;
        }
        if self.sign_in_runs() {
            return;
        }
        let mut run = SignInRun {
            id: id.to_string(),
            provider: account.provider.clone(),
            again: true,
            forget: Vec::new(),
            restart: false,
            state: None,
            stop: None,
            webdav_url: None,
            kept: Vec::new(),
            drives: Vec::new(),
            remote_path: String::new(),
            old_keys: Vec::new(),
            remote_user: String::new(),
        };
        if matches!(p.sign_in, SignIn::LoginFlow) {
            // The same server and the same user as before.
            let url = self
                .rc
                .call("config/get", json!({ "name": id }))
                .ok()
                .and_then(|v| v["url"].as_str().map(String::from));
            let Some(server) = url.as_deref().and_then(crate::nextcloud::server_of) else {
                self.error(
                    Some(id),
                    t(
                        "Cannot sign in again: the rclone file has no valid server address \
                       for this account.",
                    )
                    .into(),
                );
                return;
            };
            run.webdav_url = url;
            return self.login_flow(run, server);
        }
        // Without the drive of the account, the reconnect could select
        // another drive (`SignInRun::kept`).
        run.kept = match self.lost_drives.get(id) {
            Some(kept) => kept.clone(),
            None => match self.rc.call("config/get", json!({ "name": id })) {
                Ok(remote) => KEPT_OPTIONS
                    .iter()
                    .filter_map(|&k| remote[k].as_str().map(|v| (k, v.to_string())))
                    .collect(),
                Err(e) => {
                    self.error(
                        Some(id),
                        tf(
                            "Cannot sign in again: {error}",
                            &[("error", &format!("{e:#}"))],
                        ),
                    );
                    return;
                }
            },
        };
        if let Some(client) = client {
            // The old app and its token come back if the sign-in fails
            // (`restore_keys`): a token works only with the app that got it.
            match self.rc.call("config/get", json!({ "name": id })) {
                Ok(remote) => {
                    run.old_keys = CLIENT_OPTIONS
                        .iter()
                        .map(|&k| (k, remote[k].as_str().unwrap_or_default().to_string()))
                        .collect();
                    if let Some(token) = remote["token"].as_str() {
                        run.old_keys.push(("token", token.to_string()));
                    }
                }
                Err(e) => {
                    self.error(
                        Some(id),
                        tf(
                            "Cannot sign in again: {error}",
                            &[("error", &format!("{e:#}"))],
                        ),
                    );
                    return;
                }
            }
            let new: Vec<_> = CLIENT_OPTIONS.iter().copied().zip(client).collect();
            if let Err(e) = self.set_options(id, &new) {
                self.error(
                    Some(id),
                    tf(
                        "Cannot sign in again: {error}",
                        &[("error", &format!("{e:#}"))],
                    ),
                );
                // The update can fail after it wrote a part of the values.
                self.restore_keys(&run);
                return;
            }
        }
        self.browser_sign_in(run, None);
    }

    /// Signs in with an OAuth app of the user (`SignIn::OwnClient`). A new
    /// account gets its rclone remote with the client ID and secret first,
    /// through the local API of rclone. That stops at the question of the
    /// browser sign-in, so `config reconnect` then signs in, as for a
    /// sign-in again.
    fn sign_in_with_client(
        &mut self,
        provider: String,
        account: Option<String>,
        [client_id, client_secret]: [String; 2],
    ) {
        let Some(p) = crate::providers::provider(&provider)
            .filter(|p| matches!(p.sign_in, SignIn::OwnClient { .. }))
        else {
            self.error(
                account.as_deref(),
                tf(
                    "DriveCraft does not support \"{provider}\".",
                    &[("provider", &provider)],
                ),
            );
            return;
        };
        let (client_id, client_secret) = (client_id.trim(), client_secret.trim());
        let keep = client_id.is_empty() && client_secret.is_empty();
        if let Some(id) = &account
            && keep
        {
            return self.sign_in_again(id, None);
        }
        if !crate::google::client_id(client_id) || !crate::google::client_secret(client_secret) {
            let text = t("The client ID or the client secret is not valid.");
            match &account {
                Some(id) => self.error(
                    Some(id),
                    tf("Cannot sign in again: {error}", &[("error", text)]),
                ),
                None => self.error(
                    None,
                    tf("Cannot connect the account: {error}", &[("error", text)]),
                ),
            }
            return;
        }
        let client = [client_id.to_string(), client_secret.to_string()];
        if let Some(id) = &account {
            // Only an account of this provider gets a new app.
            if self.settings.account(id).map(|a| a.provider.as_str()) != Some(p.id) {
                return;
            }
            return self.sign_in_again(id, Some(client));
        }
        if !p.available || self.sign_in_runs() {
            return;
        }
        let id = self.unused_remote(p.id);
        let mut parameters: serde_json::Map<String, Value> = p
            .options
            .iter()
            .map(|(k, v)| (k.to_string(), Value::from(*v)))
            .collect();
        for (k, v) in CLIENT_OPTIONS.iter().zip(client) {
            parameters.insert(k.to_string(), Value::from(v));
        }
        // Without a terminal, rclone stops at the first question ("Use web
        // browser to automatically authenticate?"), after it saved the
        // remote. DriveCraft does not answer it here: rclone would wait for
        // the browser in the rc server.
        let created = self.rc.call(
            "config/create",
            json!({
                "name": id,
                "type": p.backend,
                "parameters": parameters,
                "opt": { "nonInteractive": true },
            }),
        );
        let error = match &created {
            Ok(out) => out["Error"]
                .as_str()
                .filter(|e| !e.is_empty())
                .map(String::from),
            Err(e) => Some(format!("{e:#}")),
        };
        if let Some(e) = error {
            let _ = self.rc.call("config/delete", json!({ "name": id }));
            self.error(
                None,
                tf("Cannot connect the account: {error}", &[("error", &e)]),
            );
            return;
        }
        let run = SignInRun {
            id,
            provider,
            again: false,
            forget: Vec::new(),
            restart: false,
            state: None,
            stop: None,
            webdav_url: None,
            kept: Vec::new(),
            drives: Vec::new(),
            remote_path: String::new(),
            old_keys: Vec::new(),
            remote_user: String::new(),
        };
        self.browser_sign_in(run, None);
    }

    /// Starts a Login Flow sign-in (`SignIn::LoginFlow`). It can take
    /// minutes, so it runs on its own thread. `Command::LoginFlowOpen`
    /// gives the login page to the UI; `Command::LoginFlowResult` ends it.
    fn login_flow(&mut self, mut run: SignInRun, server: String) {
        let stop = Arc::new(AtomicBool::new(false));
        run.stop = Some(stop.clone());
        self.emit.send(Event::SignIn(SignInStep::Browser {
            account: run.account(),
            url: None,
        }));
        self.log(
            run.account().as_deref(),
            tf(
                "Sign in to {provider} in the browser window that opens.",
                &[("provider", provider_label(&run.provider))],
            ),
        );
        self.signing_in = Some(run);
        let tx = self.self_tx.clone();
        thread::spawn(move || {
            let result = (|| -> Result<(Login, String)> {
                let flow = crate::nextcloud::start(&server)?;
                let _ = tx.send(Command::LoginFlowOpen(flow.login.clone()));
                let login = crate::nextcloud::wait(&flow, SIGN_IN_TIMEOUT, &stop)?;
                let user_id = crate::nextcloud::user_id(&login)?;
                Ok((login, user_id))
            })()
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Command::LoginFlowResult(result));
        });
    }

    fn login_flow_open(&mut self, url: String) {
        let Some(run) = self.signing_in.as_ref().filter(|r| r.stop.is_some()) else {
            return;
        };
        self.emit.send(Event::SignIn(SignInStep::Browser {
            account: run.account(),
            url: Some(url),
        }));
    }

    /// The user approved DriveCraft: the app password goes to rclone,
    /// through its API (never on a command line), in its obscured form.
    fn login_flow_done(&mut self, login: Login, user_id: String) {
        let Some(run) = self.signing_in.as_ref() else {
            return;
        };
        let Some(p) = crate::providers::provider(&run.provider) else {
            return;
        };
        let url = crate::nextcloud::webdav_url(&login.server, &user_id);
        if run.webdav_url.as_ref().is_some_and(|old| *old != url) {
            return self.sign_in_failed(
                "this is a different Nextcloud account. Sign in with the account that you \
                 used before."
                    .into(),
            );
        }
        let mut parameters = serde_json::Map::new();
        for (k, v) in p.options {
            parameters.insert(k.to_string(), json!(v));
        }
        parameters.insert("url".into(), json!(url));
        parameters.insert("user".into(), json!(login.user));
        parameters.insert("pass".into(), json!(login.app_password));
        let (id, again) = (run.id.clone(), run.again);
        self.emit.send(Event::SignIn(SignInStep::Working {
            account: run.account(),
        }));
        let opt = json!({ "nonInteractive": true, "obscure": true });
        let out = if again {
            self.rc.call(
                "config/update",
                json!({ "name": id, "parameters": parameters, "opt": opt }),
            )
        } else {
            self.rc.call(
                "config/create",
                json!({ "name": id, "type": p.backend, "parameters": parameters, "opt": opt }),
            )
        };
        self.config_answer(out);
    }

    /// Signs in with a password through the rclone config API. The answer
    /// of rclone can ask for a code (`answer_sign_in`).
    fn sign_in_with_password(
        &mut self,
        provider: String,
        account: Option<String>,
        user: String,
        password: String,
        code: String,
    ) {
        let Some(p) =
            crate::providers::provider(&provider).filter(|p| p.available || account.is_some())
        else {
            self.error(
                None,
                tf(
                    "DriveCraft does not support \"{provider}\".",
                    &[("provider", &provider)],
                ),
            );
            return;
        };
        let SignIn::Password {
            user_key,
            password_key,
            user_label,
            code: code_option,
            session_keys,
            ..
        } = p.sign_in
        else {
            self.error(
                None,
                tf(
                    "{provider} does not use a password.",
                    &[("provider", p.label)],
                ),
            );
            return;
        };
        if account
            .as_deref()
            .is_some_and(|id| self.settings.account(id).is_none())
        {
            return;
        }
        // A sync that runs uses the old sign-in. Its error would stop the
        // account again after a new sign-in that works.
        if account.as_deref().is_some_and(|id| self.syncs(id)) {
            self.error(
                account.as_deref(),
                t("Wait until the sync is complete, then sign in again.").into(),
            );
            return;
        }
        let user = user.trim();
        if (account.is_none() && user.is_empty()) || password.is_empty() {
            self.error(
                account.as_deref(),
                tf(
                    "Type the password, and this value: {field}.",
                    &[("field", t(user_label))],
                ),
            );
            return;
        }
        let restart = !session_keys.is_empty() && account.is_some();
        if self.sign_in_runs() {
            return;
        }
        let mut parameters = serde_json::Map::new();
        for (k, v) in p.options {
            parameters.insert(k.to_string(), json!(v));
        }
        if !user.is_empty() {
            parameters.insert(user_key.into(), json!(user));
        }
        parameters.insert(password_key.into(), json!(password));
        let mut forget = vec![password_key];
        if let Some((key, _)) = code_option {
            forget.push(key);
            let code = code.trim();
            if !code.is_empty() {
                parameters.insert(key.into(), json!(code));
            }
        }
        let again = account.is_some();
        let id = match account {
            Some(id) => id,
            None => self.unused_remote(&provider),
        };
        let run = SignInRun {
            id: id.clone(),
            provider: provider.clone(),
            again,
            forget,
            restart,
            state: None,
            stop: None,
            webdav_url: None,
            kept: Vec::new(),
            drives: Vec::new(),
            remote_path: String::new(),
            old_keys: Vec::new(),
            remote_user: String::new(),
        };
        if again && !session_keys.is_empty() {
            // Without the old session, rclone signs in with the password.
            if let Err(e) = self
                .rc
                .call("config/unset", json!({ "name": id, "keys": session_keys }))
            {
                self.error(
                    Some(&id),
                    tf(
                        "Cannot remove the old session: {error}",
                        &[("error", &format!("{e:#}"))],
                    ),
                );
            }
        }
        self.emit.send(Event::SignIn(SignInStep::Working {
            account: run.account(),
        }));
        self.signing_in = Some(run);
        // `obscure`: rclone stores the password only in its obscured form.
        let opt = json!({ "nonInteractive": true, "obscure": true });
        let out = if again {
            self.rc.call(
                "config/update",
                json!({ "name": id, "parameters": parameters, "opt": opt }),
            )
        } else {
            self.rc.call(
                "config/create",
                json!({ "name": id, "type": p.backend, "parameters": parameters, "opt": opt }),
            )
        };
        self.config_answer(out);
    }

    /// True for an SFTP account on a Hetzner Storage Box.
    fn on_storage_box(&self, id: &str) -> bool {
        self.rc
            .call("config/get", json!({ "name": id }))
            .is_ok_and(|v| v["host"].as_str().is_some_and(crate::sftp::is_storage_box))
    }

    /// Signs in to an SFTP server (`SignIn::SshKey`): rclone connects with
    /// the password and keeps the host key, DriveCraft adds the key of this
    /// computer to the server, and rclone continues with the key only.
    fn sign_in_with_key(
        &mut self,
        provider: String,
        account: Option<String>,
        [server, folder]: [String; 2],
        user: String,
        password: String,
    ) {
        let Some(p) =
            crate::providers::provider(&provider).filter(|p| p.available || account.is_some())
        else {
            self.error(
                None,
                tf(
                    "DriveCraft does not support \"{provider}\".",
                    &[("provider", &provider)],
                ),
            );
            return;
        };
        let SignIn::SshKey { user_label, .. } = p.sign_in else {
            self.error(
                None,
                tf(
                    "{provider} does not use a password.",
                    &[("provider", p.label)],
                ),
            );
            return;
        };
        if account
            .as_deref()
            .is_some_and(|id| self.settings.account(id).is_none())
        {
            return;
        }
        // A sync that runs uses the old sign-in. Its error would stop the
        // account again after a new sign-in that works.
        if account.as_deref().is_some_and(|id| self.syncs(id)) {
            self.error(
                account.as_deref(),
                t("Wait until the sync is complete, then sign in again.").into(),
            );
            return;
        }
        let user = user.trim();
        if (account.is_none() && user.is_empty()) || password.is_empty() {
            self.error(
                account.as_deref(),
                tf(
                    "Type the password, and this value: {field}.",
                    &[("field", t(user_label))],
                ),
            );
            return;
        }
        let mut parameters = serde_json::Map::new();
        let mut remote_path = String::new();
        if account.is_none() {
            // Only one folder syncs, never the whole home folder.
            let Some(folder) = crate::sftp::folder(&folder) else {
                self.error(
                    None,
                    t("Cannot connect the account. The folder on the server is not valid.").into(),
                );
                return;
            };
            remote_path = folder;
            // An account that signs in again keeps its server.
            let address = p.field.as_ref().and_then(|f| f.accept(&server));
            let Some((host, port)) = address.as_deref().and_then(crate::sftp::server) else {
                self.error(
                    None,
                    t("Cannot connect the account. The server address is not valid.").into(),
                );
                return;
            };
            // A Hetzner Storage Box: port 23 reads keys in the OpenSSH format
            // (port 22 needs RFC 4716). No `md5sum` after each upload: Hetzner
            // reports checksum errors at its limit of 10 connections, and
            // bisync needs only sizes and modification times.
            let storage_box = crate::sftp::is_storage_box(&host);
            let port = match port {
                None | Some(22) if storage_box => Some(23),
                port => port,
            };
            if storage_box {
                parameters.insert("disable_hashcheck".into(), json!("true"));
            }
            for (k, v) in p.options {
                parameters.insert(k.to_string(), json!(v));
            }
            parameters.insert("host".into(), json!(host));
            if let Some(port) = port {
                parameters.insert("port".into(), json!(port.to_string()));
            }
            parameters.insert("user".into(), json!(user));
            // rclone keeps the host key of the first connection in
            // `host_keys`, and refuses a different key later.
            parameters.insert("pin_host_key".into(), json!("true"));
        }
        parameters.insert("pass".into(), json!(password));
        if self.sign_in_runs() {
            return;
        }
        let again = account.is_some();
        let id = match account {
            Some(id) => id,
            None => self.unused_remote(&provider),
        };
        if !again {
            // A key file of an old account with the same remote name.
            let _ = fs::remove_file(crate::sftp::key_file(&Settings::dir(), &id));
        }
        let run = SignInRun {
            id: id.clone(),
            provider,
            again,
            forget: vec!["pass"],
            restart: false,
            state: None,
            stop: None,
            webdav_url: None,
            kept: Vec::new(),
            drives: Vec::new(),
            remote_path: remote_path.clone(),
            old_keys: Vec::new(),
            remote_user: String::new(),
        };
        self.emit.send(Event::SignIn(SignInStep::Working {
            account: run.account(),
        }));
        self.signing_in = Some(run);
        if again {
            // rclone reads the key file before it tries the password: a
            // missing or broken key file would stop each try. Until the key
            // works again, rclone signs in with the password only.
            let _ = self
                .rc
                .call("config/unset", json!({ "name": id, "keys": ["key_file"] }));
        }
        // `obscure`: rclone stores the password only in its obscured form,
        // until `add_device_key` removes it.
        let opt = json!({ "nonInteractive": true, "obscure": true });
        let out = if again {
            self.rc.call(
                "config/update",
                json!({ "name": id, "parameters": parameters, "opt": opt }),
            )
        } else {
            self.rc.call(
                "config/create",
                json!({ "name": id, "type": p.backend, "parameters": parameters, "opt": opt }),
            )
        };
        let made = match out.and_then(|_| self.add_device_key(&id, again)) {
            Err(e) => Err(e),
            Ok(_) if again => Ok(()),
            // A new account: its folder must exist before the first sync.
            Ok(added) => {
                let made = crate::sftp::make_folder(&self.rc, &id, &remote_path);
                // The account does not come: its key must not stay on the
                // server.
                if made.is_err()
                    && let Some(public) = added
                {
                    self.remove_new_key(&id, &public);
                }
                made
            }
        };
        match made {
            Ok(()) => {
                // `add_device_key` removed the password already.
                if let Some(run) = self.signing_in.as_mut() {
                    run.forget.clear();
                }
                self.sign_in_complete();
            }
            Err(e) => {
                let key_file = crate::sftp::key_file(&Settings::dir(), &id);
                if again && key_file.exists() {
                    // The key of the account before this sign-in.
                    let _ = self.set_options(&id, &[("key_file", key_file.display().to_string())]);
                }
                self.sign_in_failed(crate::sftp::sign_in_error(&format!("{e:#}")));
            }
        }
    }

    /// Removes the key that a failed sign-in of a new account added to the
    /// server. The key of this computer still works for that.
    fn remove_new_key(&mut self, id: &str, public: &str) {
        let host = self
            .rc
            .call("config/get", json!({ "name": id }))
            .ok()
            .and_then(|v| v["host"].as_str().map(String::from))
            .unwrap_or_default();
        let result = crate::sftp::TempDir::new(&Settings::dir(), id)
            .and_then(|tmp| crate::sftp::uninstall_key(&self.rc, id, public, tmp.path()));
        if let Err(e) = result {
            self.error(
                None,
                tf(
                    "Cannot remove the key of this computer from .ssh/authorized_keys on the \
                     server of \"{name}\": {error}",
                    &[
                        ("name", &host),
                        ("error", &crate::sftp::sign_in_error(&format!("{e:#}"))),
                    ],
                ),
            );
        }
    }

    /// Connects with the password, adds the key of this computer to
    /// `.ssh/authorized_keys` on the server, removes the password, and
    /// connects with the key. Gives the public key when this sign-in added
    /// it to the server.
    fn add_device_key(&mut self, id: &str, again: bool) -> Result<Option<String>> {
        // A cached remote of an account that signs in again has no password.
        let _ = self.rc.call("fscache/clear", json!({}));
        crate::sftp::check_connection(&self.rc, id)?;
        let remote = self.rc.call("config/get", json!({ "name": id }))?;
        let host = remote["host"].as_str().unwrap_or_default().to_string();
        if !again {
            let keys = remote["host_keys"].as_str().unwrap_or_default();
            let Some(fingerprint) = crate::sftp::fingerprint(keys) else {
                bail!(t("rclone did not keep the key of the server"));
            };
            self.rc.call(
                "config/unset",
                json!({ "name": id, "keys": ["pin_host_key"] }),
            )?;
            self.log(
                None,
                tf(
                    "The key of the server {server} is {fingerprint}. DriveCraft refuses a \
                     different key later.",
                    &[("server", &host), ("fingerprint", &fingerprint)],
                ),
            );
        }
        let tmp = crate::sftp::TempDir::new(&Settings::dir(), id)?;
        // Before the first upload (`authorized_keys`). A Storage Box has no
        // hash check already. An account that signs in again keeps its
        // settings.
        if !again
            && remote["disable_hashcheck"].as_str() != Some("true")
            && crate::sftp::hash_check_fails(&self.rc, id, tmp.path())?
        {
            self.set_options(id, &[("disable_hashcheck", "true".to_string())])?;
            let _ = self.rc.call("fscache/clear", json!({}));
            self.log(
                None,
                tf(
                    "The server {server} does not give the correct hashes of its files. \
                     DriveCraft compares only sizes and modification times.",
                    &[("server", &host)],
                ),
            );
        }
        let key_file = crate::sftp::key_file(&Settings::dir(), id);
        let public = crate::sftp::device_key(&key_file)?;
        let added = crate::sftp::install_key(&self.rc, id, &public, tmp.path())?;
        if added {
            self.log(
                again.then_some(id),
                tf(
                    "DriveCraft added a key for this computer to .ssh/authorized_keys on {server}.",
                    &[("server", &host)],
                ),
            );
        }
        // From now on, rclone signs in with the key only.
        let key_only = self
            .set_options(id, &[("key_file", key_file.display().to_string())])
            .and_then(|()| {
                self.rc
                    .call("config/unset", json!({ "name": id, "keys": ["pass"] }))
            })
            .and_then(|_| {
                let _ = self.rc.call("fscache/clear", json!({}));
                crate::sftp::check_connection(&self.rc, id)
            });
        if let Err(e) = key_only {
            // A new account does not come, and the sign-in deletes the key
            // file: remove the key from the server with the password (rclone
            // keeps it obscured, and takes the obscured value back).
            if added && !again {
                let _ = self
                    .rc
                    .call("config/unset", json!({ "name": id, "keys": ["key_file"] }));
                if let Some(pass) = remote["pass"].as_str() {
                    let _ = self.set_options(id, &[("pass", pass.to_string())]);
                }
                self.remove_new_key(id, &public);
            }
            return Err(if crate::sftp::refused(&format!("{e:#}")) {
                anyhow!(t(
                    "the server did not accept the key of this computer. Make sure that the \
                     server allows SSH keys."
                ))
            } else {
                e
            });
        }
        Ok(added.then_some(public))
    }

    /// Signs in to S3 storage with an access key (`SignIn::Keys`). The keys
    /// go to rclone through its API, never on a command line. A new account
    /// gets the server, the region, and the bucket; an account that signs in
    /// again gets only new keys. `sign_in_complete` then checks the bucket.
    fn sign_in_with_keys(
        &mut self,
        provider: String,
        account: Option<String>,
        [endpoint, region, bucket]: [String; 3],
        key_id: String,
        secret: String,
    ) {
        let Some(p) =
            crate::providers::provider(&provider).filter(|p| p.available || account.is_some())
        else {
            self.error(
                None,
                tf(
                    "DriveCraft does not support \"{provider}\".",
                    &[("provider", &provider)],
                ),
            );
            return;
        };
        if !matches!(p.sign_in, SignIn::Keys) {
            self.error(
                None,
                tf(
                    "{provider} does not use an access key.",
                    &[("provider", p.label)],
                ),
            );
            return;
        }
        if !self.may_sign_in_with_keys(account.as_deref()) {
            return;
        }
        let key_id = key_id.trim();
        if !crate::s3::key_id(key_id) || secret.trim().is_empty() {
            self.error(
                account.as_deref(),
                t("Type the access key ID and the secret access key.").into(),
            );
            return;
        }
        let mut parameters = serde_json::Map::new();
        let mut remote_path = String::new();
        if account.is_none() {
            let place = crate::s3::endpoint(&endpoint).zip(crate::s3::region(&region));
            let Some(((endpoint, region), bucket)) = place.zip(crate::s3::bucket_path(&bucket))
            else {
                self.error(
                    None,
                    t(
                        "Cannot connect the account. Check the server address, the region, \
                       and the bucket.",
                    )
                    .into(),
                );
                return;
            };
            let region = if region.is_empty() {
                crate::s3::region_of(&endpoint).unwrap_or_default()
            } else {
                region
            };
            for (k, v) in p.options {
                parameters.insert(k.to_string(), json!(v));
            }
            parameters.insert("provider".into(), json!(crate::s3::vendor(&endpoint)));
            parameters.insert("endpoint".into(), json!(endpoint));
            if !region.is_empty() {
                parameters.insert("region".into(), json!(region));
            }
            remote_path = bucket;
        }
        parameters.insert("access_key_id".into(), json!(key_id));
        parameters.insert("secret_access_key".into(), json!(secret.trim()));
        self.start_key_sign_in(
            p,
            account,
            parameters,
            [remote_path, String::new()],
            &["access_key_id", "secret_access_key"],
        );
    }

    /// Signs in with an API key (`SignIn::ApiKey`, pixeldrain). The key goes
    /// to rclone through its API, never on a command line.
    /// `sign_in_complete` then lists the root with it.
    fn sign_in_with_api_key(&mut self, provider: String, account: Option<String>, key: String) {
        let Some(p) =
            crate::providers::provider(&provider).filter(|p| p.available || account.is_some())
        else {
            self.error(
                None,
                tf(
                    "DriveCraft does not support \"{provider}\".",
                    &[("provider", &provider)],
                ),
            );
            return;
        };
        let SignIn::ApiKey { key: option, .. } = p.sign_in else {
            self.error(
                None,
                tf(
                    "{provider} does not use an API key.",
                    &[("provider", p.label)],
                ),
            );
            return;
        };
        if !self.may_sign_in_with_keys(account.as_deref()) {
            return;
        }
        let key = key.trim();
        if !crate::pixeldrain::api_key(key) {
            self.error(account.as_deref(), t("Type the API key.").into());
            return;
        }
        if self.sign_in_runs() {
            return;
        }
        // Ask pixeldrain first: a key that does not work never goes to the
        // rclone file, and a sign-in again must give the same user.
        self.emit.send(Event::SignIn(SignInStep::Working {
            account: account.clone(),
        }));
        let user = crate::pixeldrain::user(key);
        self.emit.send(Event::SignIn(SignInStep::Idle));
        let user = match user {
            Ok(user) => user,
            Err(e) => {
                let e = format!("{e:#}");
                let text = match account {
                    Some(_) => tf("Cannot sign in again: {error}", &[("error", &e)]),
                    None => tf("Cannot connect the account: {error}", &[("error", &e)]),
                };
                self.error(account.as_deref(), text);
                return;
            }
        };
        let old_user = account
            .as_deref()
            .and_then(|id| self.settings.account(id))
            .map(|a| a.remote_user.clone())
            .unwrap_or_default();
        if !old_user.is_empty() && old_user != user {
            self.error(
                account.as_deref(),
                tf(
                    "This API key is of the pixeldrain user \"{user}\", not of \"{old}\". \
                     Sign in again with a key of \"{old}\". To sync the files of \"{user}\", \
                     add a new account.",
                    &[("user", &user), ("old", &old_user)],
                ),
            );
            return;
        }
        let mut parameters = serde_json::Map::new();
        if account.is_none() {
            for (k, v) in p.options {
                parameters.insert(k.to_string(), json!(v));
            }
        }
        parameters.insert(option.into(), json!(key));
        self.start_key_sign_in(p, account, parameters, [String::new(), user], &[option]);
    }

    /// False when a sign-in with keys cannot start for `account` (None for a
    /// new account): the account does not exist, or it syncs now.
    fn may_sign_in_with_keys(&mut self, account: Option<&str>) -> bool {
        if account.is_some_and(|id| self.settings.account(id).is_none()) {
            return false;
        }
        // A sync that runs uses the old sign-in. Its error would stop the
        // account again after a new sign-in that works.
        if account.is_some_and(|id| self.syncs(id)) {
            self.error(
                account,
                t("Wait until the sync is complete, then sign in again.").into(),
            );
            return false;
        }
        true
    }

    /// Sends the keys of a sign-in with keys (`SignIn::Keys`, `SignIn::ApiKey`)
    /// to rclone, with the `Account::remote_path` and the
    /// `Account::remote_user` of a new account. `key_names` are the rclone
    /// options of the keys: an account that signs in again gets the old
    /// values back if the new keys do not work (`restore_keys`).
    fn start_key_sign_in(
        &mut self,
        p: &Provider,
        account: Option<String>,
        parameters: serde_json::Map<String, Value>,
        [remote_path, remote_user]: [String; 2],
        key_names: &[&'static str],
    ) {
        if self.sign_in_runs() {
            return;
        }
        let again = account.is_some();
        let id = match account {
            Some(id) => id,
            None => self.unused_remote(p.id),
        };
        // The keys before a sign-in again: they come back if the new keys
        // cannot read the remote (`restore_keys`).
        let mut old_keys = Vec::new();
        if again {
            match self.rc.call("config/get", json!({ "name": id })) {
                Ok(remote) => {
                    old_keys = key_names
                        .iter()
                        .filter_map(|&k| remote[k].as_str().map(|v| (k, v.to_string())))
                        .collect();
                }
                Err(e) => {
                    self.error(
                        Some(&id),
                        tf(
                            "Cannot sign in again: {error}",
                            &[("error", &format!("{e:#}"))],
                        ),
                    );
                    return;
                }
            }
        }
        let run = SignInRun {
            id: id.clone(),
            provider: p.id.to_string(),
            again,
            forget: Vec::new(),
            restart: false,
            state: None,
            stop: None,
            webdav_url: None,
            kept: Vec::new(),
            drives: Vec::new(),
            remote_path,
            old_keys,
            remote_user,
        };
        self.emit.send(Event::SignIn(SignInStep::Working {
            account: run.account(),
        }));
        self.signing_in = Some(run);
        let opt = json!({ "nonInteractive": true });
        let out = if again {
            self.rc.call(
                "config/update",
                json!({ "name": id, "parameters": parameters, "opt": opt }),
            )
        } else {
            self.rc.call(
                "config/create",
                json!({ "name": id, "type": p.backend, "parameters": parameters, "opt": opt }),
            )
        };
        self.config_answer(out);
    }

    /// Lists the remote of a sign-in with keys, so that a wrong key stops the
    /// sign-in with a clear reason. S3: the bucket (or the folder in it), so
    /// that a wrong region or a missing bucket stops it too. A folder that
    /// does not exist yet is accepted: S3 has no real folders, and the first
    /// upload makes it. pixeldrain: the root of the filesystem.
    fn check_keys(&mut self, run: &SignInRun) -> Result<(), String> {
        let remote_path = if run.again {
            self.settings
                .account(&run.id)
                .map(|a| a.remote_path.clone())
                .unwrap_or_default()
        } else {
            run.remote_path.clone()
        };
        // One try only, with short time limits: a wrong server address must
        // not keep the engine waiting for minutes.
        let result = self.rc.call(
            "operations/list",
            json!({
                "fs": crate::settings::remote_fs(&run.id, &remote_path),
                "remote": "",
                "opt": { "dirsOnly": true },
                "_config": { "LowLevelRetries": 1, "ConnectTimeout": "15s", "Timeout": "30s" },
            }),
        );
        // The cached remote keeps these limits: the syncs need the normal ones.
        let _ = self.rc.call("fscache/clear", json!({}));
        let explain = match crate::providers::provider(&run.provider).map(|p| &p.sign_in) {
            Some(SignIn::ApiKey { .. }) => crate::pixeldrain::explain,
            _ => crate::s3::explain,
        };
        result.map(|_| ()).map_err(|e| {
            let e = format!("{e:#}");
            match explain(&e) {
                Some(reason) => t(reason).to_string(),
                None => e,
            }
        })
    }

    /// Writes back the keys of an account that signed in again with keys
    /// that do not work (`SignInRun::old_keys`).
    fn restore_keys(&mut self, run: &SignInRun) {
        if run.old_keys.is_empty() {
            return;
        }
        if let Err(e) = self.set_options(&run.id, &run.old_keys) {
            self.error(
                Some(&run.id),
                tf(
                    "Cannot restore the old keys: {error}",
                    &[("error", &format!("{e:#}"))],
                ),
            );
        }
    }

    /// Sends the answer of the user to the question of rclone.
    fn answer_sign_in(&mut self, answer: String) {
        let Some(run) = self.signing_in.as_mut() else {
            return;
        };
        let Some(state) = run.state.take() else {
            return;
        };
        let account = run.account();
        self.emit
            .send(Event::SignIn(SignInStep::Working { account }));
        let out = self.config_continue(&state, answer.trim());
        self.config_answer(out);
    }

    fn config_continue(&mut self, state: &str, result: &str) -> Result<Value> {
        let id = self
            .signing_in
            .as_ref()
            .map(|r| r.id.clone())
            .unwrap_or_default();
        self.rc.call(
            "config/update",
            json!({
                "name": id,
                "parameters": {},
                "opt": { "nonInteractive": true, "continue": true, "state": state, "result": result },
            }),
        )
    }

    /// Follows the answers of rclone until it asks the user, or until the
    /// configuration is complete.
    fn config_answer(&mut self, mut out: Result<Value>) {
        // A limit, so that an unexpected loop of rclone cannot hang.
        for _ in 0..10 {
            let step = match &out {
                Ok(v) => config_step(v),
                Err(e) => return self.sign_in_failed(format!("{e:#}")),
            };
            match step {
                ConfigStep::Done => return self.sign_in_complete(),
                ConfigStep::Next { state, result } => out = self.config_continue(&state, &result),
                ConfigStep::Ask {
                    state,
                    name,
                    help,
                    error,
                } => {
                    let Some(run) = self.signing_in.as_mut() else {
                        return;
                    };
                    run.state = Some(state);
                    let account = run.account();
                    self.emit.send(Event::SignIn(SignInStep::Question {
                        account,
                        name,
                        help,
                        error,
                    }));
                    return;
                }
            }
        }
        self.sign_in_failed(t("rclone did not finish the sign-in.").into());
    }

    fn cancel_sign_in(&mut self) {
        // The thread of a sign-in in the browser stops (and stops rclone),
        // and its result ends the sign-in.
        if let Some(stop) = self.signing_in.as_ref().and_then(|r| r.stop.as_ref()) {
            stop.store(true, Ordering::Relaxed);
            return;
        }
        if self
            .signing_in
            .as_ref()
            .is_some_and(|r| r.state.is_some() || !r.drives.is_empty())
        {
            self.sign_in_failed(t("You stopped the sign-in.").into());
        }
    }

    fn sign_in_failed(&mut self, e: String) {
        let Some(run) = self.signing_in.take() else {
            return;
        };
        self.emit.send(Event::SignIn(SignInStep::Idle));
        if run.again {
            self.restore_keys(&run);
            self.forget_password(&run);
            self.error(
                Some(&run.id),
                tf("Cannot sign in again: {error}", &[("error", &e)]),
            );
        } else {
            // No remote without an account: the next sign-in starts clean.
            let _ = self.rc.call("config/delete", json!({ "name": run.id }));
            let _ = fs::remove_file(crate::sftp::key_file(&Settings::dir(), &run.id));
            self.error(
                None,
                tf("Cannot connect the account: {error}", &[("error", &e)]),
            );
        }
    }

    /// True when a new OneDrive sign-in stopped at a config error after the
    /// user approved it, and the remote already has its token. Without a
    /// terminal, rclone takes the first drive of `/me/drives`. When that drive
    /// fails ("Failed to query root for drive"), rclone stops. The token is
    /// saved (each value goes to `rclone.conf` at once), but `drive_id` and
    /// `drive_type` are not (the source of rclone v1.76.0). Then
    /// `find_drives` gives the drives, and the remote must get one of them
    /// (`has_drive`).
    fn token_survived(&mut self) -> bool {
        let Some(run) = self.signing_in.as_ref() else {
            return false;
        };
        let stopped = run.stop.as_ref().is_some_and(|s| s.load(Ordering::Relaxed));
        if !may_find_drive_after_error(&run.provider, run.again, stopped) {
            return false;
        }
        // The error is already in the rclone log (`config_error`).
        self.rc
            .call("config/get", json!({ "name": run.id }))
            .ok()
            .is_some_and(|v| v["token"].as_str().is_some_and(|t| !t.is_empty()))
    }

    /// The provider accepted the sign-in.
    fn sign_in_complete(&mut self) {
        let Some(run) = self.signing_in.take() else {
            return;
        };
        // S3: the keys must read the bucket. DriveCraft never makes one.
        // pixeldrain: the API key must read the filesystem.
        if crate::providers::provider(&run.provider)
            .is_some_and(|p| matches!(p.sign_in, SignIn::Keys | SignIn::ApiKey { .. }))
            && let Err(e) = self.check_keys(&run)
        {
            self.signing_in = Some(run);
            return self.sign_in_failed(e);
        }
        // A new kDrive or OneDrive account needs its drive first. A sign-in
        // again keeps the drive of the account (`SignInRun::kept`).
        if !run.again && matches!(run.provider.as_str(), "kdrive" | "onedrive") {
            return self.find_drives(run);
        }
        self.sign_in_accepted(run);
    }

    /// Asks the provider for the drives of a new account (`kdrive.rs`,
    /// `onedrive.rs`). One drive: the account uses it. More: the user
    /// selects one.
    fn find_drives(&mut self, mut run: SignInRun) {
        self.emit.send(Event::SignIn(SignInStep::Working {
            account: run.account(),
        }));
        let remote = self
            .rc
            .call("config/get", json!({ "name": run.id }))
            .unwrap_or(Value::Null);
        let token = remote["token"].as_str().map(String::from);
        let onedrive = run.provider == "onedrive";
        let drives: Result<Vec<DriveChoice>> = match (token, onedrive) {
            (Some(token), true) => crate::onedrive::drives(&token).map(|drives| {
                drives
                    .into_iter()
                    .map(|d| DriveChoice {
                        options: vec![("drive_id", d.id.clone()), ("drive_type", d.drive_type)],
                        drive: Drive {
                            id: d.id,
                            name: d.name,
                        },
                    })
                    .collect()
            }),
            (Some(token), false) => crate::kdrive::drives(&token).map(|drives| {
                drives
                    .into_iter()
                    .map(|d| DriveChoice {
                        options: vec![("drive_id", d.id.clone())],
                        drive: d,
                    })
                    .collect()
            }),
            (None, true) => Err(anyhow!(t("the OneDrive token is not valid"))),
            (None, false) => Err(anyhow!(t("the kDrive token is not valid"))),
        };
        // The thread of the browser sign-in ended: Cancel must not wait for
        // it (`cancel_sign_in`).
        run.stop = None;
        match drives {
            // rclone selected a drive already: the first one of the list.
            // After a config error (`token_survived`), the remote can have
            // no drive, and the account cannot sync: the sign-in fails.
            Err(e) if onedrive && has_drive(&remote) => {
                self.log(
                    None,
                    tf(
                        "Cannot read the drives of your OneDrive: {error}. DriveCraft uses \
                       the first drive of the account.",
                        &[("error", &format!("{e:#}"))],
                    ),
                );
                self.sign_in_accepted(run);
            }
            Err(e) => {
                self.signing_in = Some(run);
                self.sign_in_failed(format!("{e:#}"));
            }
            Ok(drives) if drives.is_empty() => {
                self.signing_in = Some(run);
                self.sign_in_failed(t("this Infomaniak account has no kDrive").into());
            }
            Ok(mut drives) if drives.len() == 1 => {
                let options = drives.remove(0).options;
                self.set_drive(run, &options);
            }
            Ok(drives) => {
                let account = run.account();
                let provider = run.provider.clone();
                let list = drives.iter().map(|c| c.drive.clone()).collect();
                run.drives = drives;
                self.signing_in = Some(run);
                self.emit.send(Event::SignIn(SignInStep::Choose {
                    account,
                    provider,
                    drives: list,
                }));
            }
        }
    }

    /// The user selected a drive in `SignInStep::Choose`.
    fn choose_drive(&mut self, drive: String) {
        let Some(run) = self.signing_in.take() else {
            return;
        };
        let Some(options) = run
            .drives
            .iter()
            .find(|c| c.drive.id == drive)
            .map(|c| c.options.clone())
        else {
            self.signing_in = Some(run);
            return;
        };
        self.emit.send(Event::SignIn(SignInStep::Working {
            account: run.account(),
        }));
        self.set_drive(run, &options);
    }

    /// Writes the drive to the remote, then the sign-in continues.
    fn set_drive(&mut self, mut run: SignInRun, options: &[(&'static str, String)]) {
        run.drives.clear();
        if let Err(e) = self.set_options(&run.id, options) {
            self.signing_in = Some(run);
            return self.sign_in_failed(format!("{e:#}"));
        }
        self.sign_in_accepted(run);
    }

    /// The sign-in is complete: a new account is added, or the account
    /// that signed in again continues to sync.
    fn sign_in_accepted(&mut self, run: SignInRun) {
        if run.provider == "iclouddrive" {
            self.log(
                run.account().as_deref(),
                t(
                    "If your iPhone asks for access to your iCloud data on the web, select \
                   \"Allow\" one time. Then wait: Apple can take a minute.",
                )
                .into(),
            );
        }
        // The spinner stays until the first folder list works: with
        // Advanced Data Protection, it waits for the iPhone.
        self.emit.send(Event::SignIn(SignInStep::Working {
            account: run.account(),
        }));
        self.sign_in_finish(run);
        self.emit.send(Event::SignIn(SignInStep::Idle));
    }

    /// Writes options to the remote. Non-interactive: rclone saves the
    /// values, then returns its next question about the token (OneDrive:
    /// "Already have a token - refresh?", kDrive: "Token already
    /// configured - replace it?"). DriveCraft ignores the question, so the
    /// token stays (tested with v1.76.0).
    fn set_options(&self, id: &str, options: &[(&str, String)]) -> Result<()> {
        let parameters: serde_json::Map<String, Value> = options
            .iter()
            .map(|(k, v)| (k.to_string(), Value::from(v.as_str())))
            .collect();
        self.rc.call(
            "config/update",
            json!({ "name": id, "parameters": parameters, "opt": { "nonInteractive": true } }),
        )?;
        let _ = self.rc.call("fscache/clear", json!({}));
        Ok(())
    }

    fn sign_in_finish(&mut self, run: SignInRun) {
        if !run.again {
            if let Err(e) = self.add_account(
                run.id.clone(),
                run.provider.clone(),
                run.remote_path.clone(),
            ) {
                let _ = self.rc.call("config/delete", json!({ "name": run.id }));
                self.error(
                    None,
                    tf(
                        "Cannot connect the account: {error}",
                        &[("error", &format!("{e:#}"))],
                    ),
                );
                return;
            }
            if !run.remote_user.is_empty()
                && let Some(a) = self.settings.account_mut(&run.id)
            {
                a.remote_user = run.remote_user.clone();
                self.save();
            }
            self.forget_password(&run);
            return;
        }
        // A cached remote can still have the old session. rclone keeps the
        // session of some providers in memory, so it starts again.
        if run.restart {
            self.restart_rclone();
        }
        if let Err(e) = self.keep_drive(&run) {
            // The remote can use another drive now: no sync until a sign-in
            // again restores the drive.
            self.lost_drives.insert(run.id.clone(), run.kept.clone());
            if let Some(a) = self.settings.account_mut(&run.id) {
                a.needs_sign_in = true;
                self.save();
            }
            self.forget_password(&run);
            self.error(
                Some(&run.id),
                tf(
                    "Cannot sign in again: {error}",
                    &[("error", &format!("{e:#}"))],
                ),
            );
            return;
        }
        let _ = self.rc.call("fscache/clear", json!({}));
        if let Err(e) = self.list_dir(&run.id, "") {
            self.restore_keys(&run);
            self.forget_password(&run);
            self.error(
                Some(&run.id),
                tf(
                    "Cannot sign in again: {error}",
                    &[("error", &format!("{e:#}"))],
                ),
            );
            return;
        }
        self.forget_password(&run);
        let Some(a) = self.settings.account_mut(&run.id) else {
            return;
        };
        a.needs_sign_in = false;
        if !run.remote_user.is_empty() {
            a.remote_user = run.remote_user.clone();
        }
        let name = a.name.clone();
        self.save();
        self.log(
            Some(&run.id),
            tf(
                "You signed in to \"{name}\" again. The sync continues.",
                &[("name", &name)],
            ),
        );
        self.mark_due(&run.id);
        self.refresh_about(&run.id);
    }

    /// Writes back the drive options that `config reconnect` changed
    /// (`SignInRun::kept`).
    fn keep_drive(&mut self, run: &SignInRun) -> Result<()> {
        if run.kept.is_empty() {
            return Ok(());
        }
        let remote = self.rc.call("config/get", json!({ "name": run.id }))?;
        let changed: Vec<(&str, String)> = run
            .kept
            .iter()
            .filter(|(k, v)| remote[*k].as_str() != Some(v.as_str()))
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        if !changed.is_empty() {
            self.set_options(&run.id, &changed)?;
        }
        self.lost_drives.remove(&run.id);
        Ok(())
    }

    /// Removes the password from the rclone file. rclone continues with
    /// the session of the provider (see `SignIn::Password`).
    fn forget_password(&mut self, run: &SignInRun) {
        if run.forget.is_empty() {
            return;
        }
        if let Err(e) = self.rc.call(
            "config/unset",
            json!({ "name": run.id, "keys": run.forget }),
        ) {
            self.error(
                None,
                tf(
                    "Cannot remove the password from the rclone file: {error}",
                    &[("error", &format!("{e:#}"))],
                ),
            );
        }
    }

    /// A sign-in that did not end (DriveCraft quit or crashed during it) can
    /// leave a password in the rclone file. At each start, DriveCraft
    /// removes it, and removes the remote of a new account that never
    /// connected. So the promise "DriveCraft does not save your password"
    /// holds also after a crash.
    fn forget_stale_passwords(&mut self) {
        let Ok(dump) = self.rc.call("config/dump", json!({})) else {
            return;
        };
        let Some(remotes) = dump.as_object() else {
            return;
        };
        for (name, values) in remotes {
            let Some(p) = values["type"]
                .as_str()
                .and_then(|t| provider_of_remote(t, values["vendor"].as_str()))
            else {
                continue;
            };
            // The S3 or pixeldrain keys, or the Google app, of a new account
            // that never connected.
            if matches!(
                p.sign_in,
                SignIn::Keys | SignIn::ApiKey { .. } | SignIn::OwnClient { .. }
            ) {
                if self.settings.account(name).is_none()
                    && let Err(e) = self.rc.call("config/delete", json!({ "name": name }))
                {
                    self.error(
                        None,
                        tf(
                            "Cannot remove the rclone remote: {error}",
                            &[("error", &format!("{e:#}"))],
                        ),
                    );
                }
                continue;
            }
            let candidates = match p.sign_in {
                SignIn::Password {
                    password_key, code, ..
                } => vec![Some(password_key), code.map(|(key, _)| key)],
                SignIn::SshKey { .. } => vec![Some("pass"), Some("pin_host_key")],
                _ => continue,
            };
            let keys: Vec<&str> = candidates
                .into_iter()
                .flatten()
                .filter(|k| values.get(*k).is_some())
                .collect();
            if keys.is_empty() {
                continue;
            }
            let result = if self.settings.account(name).is_some() {
                self.rc
                    .call("config/unset", json!({ "name": name, "keys": keys }))
            } else {
                self.rc.call("config/delete", json!({ "name": name }))
            };
            if let Err(e) = result {
                self.error(
                    None,
                    tf(
                        "Cannot remove the password from the rclone file: {error}",
                        &[("error", &format!("{e:#}"))],
                    ),
                );
            }
        }
    }

    /// Marks an account that needs a new sign-in, when `error` says that
    /// the provider ended the sign-in. Its syncs stop until then.
    fn check_sign_in(&mut self, id: &str, error: &str) {
        if !expired(error) {
            return;
        }
        let Some(a) = self.settings.account_mut(id) else {
            return;
        };
        if a.needs_sign_in {
            return;
        }
        a.needs_sign_in = true;
        let (name, provider) = (a.name.clone(), a.provider.clone());
        self.save();
        let sign_in = crate::providers::provider(&provider).map(|p| &p.sign_in);
        let text = match sign_in {
            Some(SignIn::Keys) => tf(
                "The access key of \"{name}\" does not work. Sign in again with a new key to \
                 continue the sync.",
                &[("name", &name)],
            ),
            Some(SignIn::SshKey { .. }) => tf(
                "The server of \"{name}\" does not accept the key of this computer. Sign in \
                 again to continue the sync.",
                &[("name", &name)],
            ),
            Some(SignIn::ApiKey { .. }) => tf(
                "The API key of \"{name}\" does not work. Sign in again with a new key to \
                 continue the sync.",
                &[("name", &name)],
            ),
            _ => tf(
                "{provider} ended the sign-in of \"{name}\". Sign in again to continue the sync.",
                &[("provider", provider_label(&provider)), ("name", &name)],
            ),
        };
        self.error(Some(id), text);
    }

    /// Adds an account for the rclone remote `id`. Like the official
    /// client, a new account starts with all top-level folders on, but it
    /// does not sync before the user confirms the selection.
    fn add_account(&mut self, id: String, provider: String, remote_path: String) -> Result<()> {
        if self.settings.account(&id).is_some() {
            return Ok(());
        }
        let label = provider_label(&provider).to_string();
        let name = (1..)
            .map(|n| match n {
                1 => label.clone(),
                n => format!("{label} {n}"),
            })
            .find(|name| !self.settings.accounts.iter().any(|a| &a.name == name))
            .expect("an unused account name exists");
        let taken = self.settings.other_account_dirs(&id);
        let local_dir = new_account_dir(&home(), &name, &taken);
        check_local_dir(&local_dir, &home(), &taken)?;
        let mut account = Account {
            id: id.clone(),
            name: name.clone(),
            provider,
            remote_path,
            local_dir,
            needs_resync: true,
            awaiting_selection: true,
            ..Account::default()
        };
        // The OneDrive drive type (personal/business) decides whether rclone
        // may use a Microsoft Graph upload session for multi-thread uploads.
        // It lives in the rclone remote (`drive_type`), not in the account,
        // so read it here and keep it on the account for the settings UI.
        if account.provider == "onedrive"
            && let Ok(remote) = self.rc.call("config/get", json!({ "name": id }))
            && let Some(dt) = remote["drive_type"].as_str()
        {
            account.drive_type = dt.to_string();
        }
        // An earlier account with the same remote can have left a file list.
        let _ = fs::remove_file(Settings::snapshot_file(&id));
        let old_env = rclone_env(&self.settings, None).len();
        self.settings.accounts.push(account.clone());
        // The first OneDrive account changes the options of rclone.
        if rclone_env(&self.settings, None).len() != old_env {
            self.restart_rclone = true;
        }
        self.runtimes.insert(id.clone(), Runtime::new(&id));
        let mut top = self.list_dir(&id, "");
        if top
            .as_ref()
            .is_err_and(|e| format!("{e:#}").contains("requestPCS"))
        {
            // iCloud with Advanced Data Protection: the iPhone approved the
            // access, but Apple did not give the cookies yet. A second try
            // gets them without a new question on the iPhone.
            top = self.list_dir(&id, "");
        }
        match top {
            // Files on demand: no folder is selected for a download, so the
            // account needs no check of its folders.
            Ok(_) if self.starts_on_demand(&id) => account.start_on_demand(),
            Ok(top) => {
                let unreadable = match account.provider.as_str() {
                    "onedrive" => self.unlistable_folders(&id, &top),
                    _ => Vec::new(),
                };
                account.pending_pin.extend(top);
                let provider = provider_label(&account.provider).to_string();
                for folder in unreadable {
                    account.mark_unreadable(&folder);
                    self.log(
                        Some(&id),
                        tf(
                            "{provider} does not let DriveCraft read \"{folder}\" (for example, \
                           the Personal Vault). DriveCraft does not sync this folder.",
                            &[("provider", &provider), ("folder", &folder)],
                        ),
                    );
                }
            }
            Err(e) => self.error(
                Some(&id),
                tf(
                    "Cannot list the folders of \"{name}\": {error}",
                    &[("name", &name), ("error", &format!("{e:#}"))],
                ),
            ),
        }
        if let Some(a) = self.settings.account_mut(&id) {
            *a = account;
        }
        self.log(
            Some(&id),
            tf("The account \"{name}\" is connected.", &[("name", &name)]),
        );
        self.save();
        self.refresh_about(&id);
        self.check_local_folders(&id);
        Ok(())
    }

    /// The top-level `folders` of a new OneDrive account that OneDrive does
    /// not let rclone list: the Personal Vault (issue #26). Its name depends
    /// on the language of the account, and Graph has no property that marks
    /// it (rclone issue #8736), so DriveCraft lists each folder once. Only
    /// the error of the vault (`VAULT_ERROR`) counts. Any other error keeps
    /// the folder: then the first sync finds the vault (`unreadable_folder`).
    fn unlistable_folders(&self, id: &str, folders: &[String]) -> Vec<String> {
        let Some(fs) = self.settings.account(id).map(Account::remote_fs) else {
            return Vec::new();
        };
        // The sign-in waits for this, so it has a total time limit. The
        // folders after the limit stay selected: the first sync finds the
        // vault then.
        let deadline = Instant::now() + UNLISTABLE_CHECK_TIME;
        folders
            .iter()
            .filter(|folder| {
                self.list_error_before(&fs, folder, deadline)
                    .is_some_and(|e| e.contains(VAULT_ERROR))
            })
            .cloned()
            .collect()
    }

    /// The error of a listing of `folder` in `fs`, or None when the listing
    /// works or does not end before `deadline`. The listing runs as an rc
    /// job, so that DriveCraft can stop it at the deadline: a single call
    /// waits up to the time limit of the rc client.
    fn list_error_before(&self, fs: &str, folder: &str, deadline: Instant) -> Option<String> {
        if Instant::now() >= deadline {
            return None;
        }
        let started = self.rc.call(
            "operations/list",
            json!({
                "fs": fs,
                "remote": folder,
                "opt": { "dirsOnly": true },
                "_async": true,
            }),
        );
        let job = match started {
            Ok(v) => v["jobid"].as_i64()?,
            Err(e) => return Some(format!("{e:#}")),
        };
        loop {
            let Ok(status) = self.rc.call("job/status", json!({ "jobid": job })) else {
                let _ = self.rc.call("job/stop", json!({ "jobid": job }));
                return None;
            };
            if status["finished"].as_bool().unwrap_or(false) {
                return status["error"]
                    .as_str()
                    .filter(|e| !e.is_empty())
                    .map(String::from);
            }
            if Instant::now() >= deadline {
                let _ = self.rc.call("job/stop", json!({ "jobid": job }));
                return None;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Signs out of an account at once, or after a last sync when the
    /// folder goes to the Trash.
    /// `only_here`: the folders that the sign-out window listed as only on
    /// this computer (`Command::RemoveAccount`).
    fn sign_out(&mut self, id: &str, trash_folder: bool, only_here: Vec<String>) -> Result<()> {
        let Some(account) = self.settings.account(id).cloned() else {
            return Ok(());
        };
        // The link goes, not the files behind it. There is no local copy
        // that the last sync must protect.
        if self.unlink_folder(id)? || !trash_folder {
            return self.remove_account(id, false, &[]);
        }
        if account.needs_sign_in && !account.awaiting_selection {
            bail!(tf(
                "Sign in to \"{name}\" again first: the last sync before the sign-out needs it. \
                 Or keep the folder on this computer when you sign out.",
                &[("name", &account.name)]
            ));
        }
        if account.awaiting_selection {
            // Never synced: files in the folder are not online.
            let empty = fs::read_dir(&account.local_dir).map_or(true, |mut d| d.next().is_none());
            if !empty {
                bail!(tf(
                    "\"{name}\" never synced, so the files in {folder} are not online. \
                     DriveCraft keeps the folder. Keep the folder on this computer when you sign out.",
                    &[
                        ("name", &account.name),
                        ("folder", &account.local_dir.display().to_string())
                    ]
                ));
            }
            return self.remove_account(id, true, &only_here);
        }
        self.removing = Some(id.to_string());
        self.removing_seen = only_here;
        self.log(
            Some(id),
            tf(
                "DriveCraft syncs \"{name}\" one last time. Then it signs out and moves the \
                 folder to the Trash.",
                &[("name", &account.name)],
            ),
        );
        self.mark_due(id);
        Ok(())
    }

    /// Removes an account. Its folder stays, or goes to the Trash.
    /// `seen`: with `trash_folder`, the folders that the sign-out window
    /// listed as only on this computer.
    fn remove_account(&mut self, id: &str, trash_folder: bool, seen: &[String]) -> Result<()> {
        if self.syncs(id) {
            bail!(t(
                "Wait until the sync of this account is complete, then sign out."
            ));
        }
        let Some(account) = self.settings.account(id).cloned() else {
            return Ok(());
        };
        let trashed = trash_folder && account.local_dir.exists();
        if trashed {
            // The same checks as before each sync: never the home folder,
            // the disk root, or a folder of a different app or account.
            check_local_dir(
                &account.local_dir,
                &home(),
                &self.settings.other_account_dirs(id),
            )?;
            // The folders that are only on this computer go to the Trash
            // too. The sign-out window listed them, but the last sync can
            // take time, and a folder can come or stop syncing meanwhile.
            // A folder that DriveCraft cannot read stops the Trash move:
            // DriveCraft does not know what it holds.
            let seen: HashSet<String> = seen.iter().map(|f| nfc(f)).collect();
            let unseen: Vec<String> = account
                .folders_only_here()
                .with_context(|| {
                    tf(
                        "cannot read {file}",
                        &[("file", &account.local_dir.display().to_string())],
                    )
                })?
                .into_iter()
                .filter(|f| !seen.contains(&nfc(f)))
                .collect();
            if !unseen.is_empty() {
                bail!(tf(
                    "DriveCraft did not sign out of \"{name}\". These folders are only on this \
                     computer, and the sign-out window did not show them: {folders}. Sign out \
                     again to see them.",
                    &[("name", &account.name), ("folders", &unseen.join(", "))]
                ));
            }
            move_to_trash(&account.local_dir).with_context(|| {
                tf(
                    "Cannot move {folder} to the Trash. DriveCraft did not sign out",
                    &[("folder", &account.local_dir.display().to_string())],
                )
            })?;
        }
        self.remove_device_key(&account);
        self.settings.accounts.retain(|a| a.id != id);
        self.runtimes.remove(id);
        self.history.forget(id);
        let _ = self.history.save(&Settings::history_file());
        self.send_history();
        #[cfg(target_os = "macos")]
        crate::ondemand::forget(id);
        let filters = Settings::filters_file(id);
        let mut md5 = filters.clone().into_os_string();
        md5.push(".md5");
        for file in [filters, PathBuf::from(md5), Settings::snapshot_file(id)] {
            let _ = fs::remove_file(file);
        }
        remove_listings(
            &Settings::bisync_dir(),
            &session_name(&account.local_dir, &account.remote_fs()),
        );
        if let Err(e) = self.rc.call("config/delete", json!({ "name": id })) {
            self.error(
                None,
                tf(
                    "Cannot remove the rclone remote: {error}",
                    &[("error", &format!("{e:#}"))],
                ),
            );
        }
        self.save();
        let folder = account.local_dir.display().to_string();
        let args = [("name", account.name.as_str()), ("folder", &folder)];
        let text = if trashed {
            tf(
                "You signed out of \"{name}\". Its folder {folder} is in the Trash.",
                &args,
            )
        } else {
            tf(
                "You signed out of \"{name}\". Its folder {folder} stays on this computer.",
                &args,
            )
        };
        self.log(None, text);
        Ok(())
    }

    /// After a failed sync of an SFTP account: bisync reports only "bisync
    /// aborted" when the server refuses the key on a new connection (the
    /// rclone log has the reason). A folder list connects again and gives
    /// the reason to `check_sign_in`.
    fn check_sftp_sign_in(&mut self, id: &str, message: &str) {
        let sftp = self
            .settings
            .account(id)
            .and_then(|a| crate::providers::provider(&a.provider))
            .is_some_and(|p| p.backend == "sftp");
        if !sftp || expired(message) {
            return;
        }
        let _ = self.rc.call("fscache/clear", json!({}));
        if let Err(e) = self.list_dir(id, "") {
            let e = format!("{e:#}");
            if crate::sftp::host_key_changed(&e) {
                self.error(
                    Some(id),
                    tf(
                        "The sync stopped: {reason}",
                        &[("reason", &crate::sftp::sign_in_error(&e))],
                    ),
                );
            }
            self.check_sign_in(id, &e);
        }
    }

    /// Removes the key of this computer from an SFTP server (only its own
    /// lines in `.ssh/authorized_keys`), and the private key file.
    fn remove_device_key(&mut self, account: &Account) {
        let key_file = crate::sftp::key_file(&Settings::dir(), &account.id);
        if !key_file.exists() {
            return;
        }
        // Also after a refused key: the administrator can have restored it.
        // If the server refuses it, the error tells the user.
        if let Some(public) = crate::sftp::existing_public_key(&key_file) {
            let result = crate::sftp::TempDir::new(&Settings::dir(), &account.id).and_then(|tmp| {
                crate::sftp::uninstall_key(&self.rc, &account.id, &public, tmp.path())
            });
            match result {
                Ok(true) => self.log(
                    None,
                    tf(
                        "DriveCraft removed the key of this computer from the server of \"{name}\".",
                        &[("name", &account.name)],
                    ),
                ),
                Ok(false) => {}
                Err(e) => self.error(
                    None,
                    tf(
                        "Cannot remove the key of this computer from .ssh/authorized_keys on the \
                         server of \"{name}\": {error}",
                        &[
                            ("name", &account.name),
                            ("error", &crate::sftp::sign_in_error(&format!("{e:#}"))),
                        ],
                    ),
                ),
            }
        }
        // A key file that stays could still sign in, if its line comes back
        // on the server.
        if let Err(e) = fs::remove_file(&key_file) {
            self.error(
                None,
                tf(
                    "Cannot remove {folder}: {error}",
                    &[
                        ("folder", &key_file.display().to_string()),
                        ("error", &e.to_string()),
                    ],
                ),
            );
        }
    }

    fn update_prefs(&mut self, p: Prefs) {
        self.settings.sync_interval_minutes = p.sync_interval_minutes.max(1);
        self.settings.start_at_login = p.start_at_login;
        if p.check_updates && !self.settings.check_updates {
            self.last_update_check = None;
        }
        self.settings.check_updates = p.check_updates;
        if self.settings.download_blocked_files != p.download_blocked_files {
            // The filter rules change too, so the next syncs are resyncs.
            // Turned on, they download the blocked files.
            self.settings.download_blocked_files = p.download_blocked_files;
            self.restart_rclone = true;
        }
        if self.settings.perf.onedrive_chunk_size != p.perf.onedrive_chunk_size {
            self.restart_rclone = true;
        }
        self.settings.perf = p.perf;
        self.settings.free_unused = p.free_unused;
        // Less than a week would free files that the user works with.
        self.settings.free_unused_days = p.free_unused_days.max(7);
        self.save();
    }

    /// The local folder of an account without a local sync becomes a link to
    /// its files on demand.
    #[cfg(target_os = "macos")]
    fn link_folder(&mut self, id: &str, location: &Path) -> Result<()> {
        let Some(a) = self.settings.account(id) else {
            return Ok(());
        };
        // A sync that stops can still write into the folder.
        if !a.in_finder || a.local_sync || self.removing.as_deref() == Some(id) || self.syncs(id) {
            return Ok(());
        }
        if !crate::cloud_link::is_link(&a.local_dir, &home()) {
            check_local_dir(&a.local_dir, &home(), &self.settings.other_account_dirs(id))?;
        }
        let state =
            crate::cloud_link::link(&a.local_dir, location, &home()).with_context(|| {
                tf(
                    "cannot create {folder}",
                    &[("folder", &a.local_dir.display().to_string())],
                )
            })?;
        self.emit.send(Event::FolderLink {
            account: id.to_string(),
            state,
        });
        Ok(())
    }

    /// Removes the link of `link_folder`. The folder is then missing, and the
    /// next sync must not take that as a delete of all files. So that sync is
    /// a resync, and the settings say so before the link goes.
    fn unlink_folder(&mut self, id: &str) -> Result<bool> {
        let Some(a) = self.settings.account_mut(id) else {
            return Ok(false);
        };
        if !crate::cloud_link::is_link(&a.local_dir, &home()) {
            return Ok(false);
        }
        a.needs_resync = true;
        let dir = a.local_dir.clone();
        self.settings.save()?;
        Ok(crate::cloud_link::unlink(&dir, &home())?)
    }

    /// `unlink_folder` for a command: false after an error.
    fn folder_unlinked(&mut self, id: &str) -> bool {
        match self.unlink_folder(id) {
            Ok(_) => true,
            Err(e) => {
                self.error(Some(id), format!("{e:#}"));
                false
            }
        }
    }

    fn update_account(&mut self, id: &str, name: String, local_dir: PathBuf) -> Result<()> {
        let others = self.settings.other_account_dirs(id);
        let syncing = self.syncs(id);
        let Some(account) = self.settings.account(id).cloned() else {
            return Ok(());
        };
        let name = name.trim().to_string();
        // Finder cannot show two locations with the same name.
        let taken = |a: &Account| a.id != id && a.name.to_lowercase() == name.to_lowercase();
        if name != account.name && self.settings.accounts.iter().any(taken) {
            bail!(tf(
                "A different account has the name \"{name}\".",
                &[("name", &name)]
            ));
        }
        if !name.is_empty()
            && name != account.name
            && let Some(a) = self.settings.account_mut(id)
        {
            a.name = name;
            if account.local_dir == local_dir {
                // The name also counts when the folder cannot follow it.
                self.report(|s| s.move_folder_to_name(id));
                self.save();
                return Ok(());
            }
        }
        if account.local_dir != local_dir {
            if syncing {
                bail!(t(
                    "Wait until the sync is complete, then change the folder."
                ));
            }
            check_local_dir(&local_dir, &home(), &others)?;
            self.unlink_folder(id)?;
            // The old folder stays as it is. The next sync fills the new folder.
            if let Some(a) = self.settings.account_mut(id) {
                a.local_dir = local_dir.clone();
                a.local_only.clear();
                a.needs_resync = true;
            }
            self.forget_files(id);
            // The file lists of the old folder are of no use now.
            remove_listings(
                &Settings::bisync_dir(),
                &session_name(&account.local_dir, &account.remote_fs()),
            );
            self.check_local_folders(id);
            self.log(
                Some(id),
                tf(
                    "The folder of this account is now {folder}.",
                    &[("folder", &local_dir.display().to_string())],
                ),
            );
        }
        self.save();
        Ok(())
    }

    /// The folder of an account without a local sync gets the name of the
    /// account (`renamed_dir`). Its location in Finder gets the name from the
    /// app, and `link_folder` then points the link to it.
    fn move_folder_to_name(&mut self, id: &str) -> Result<()> {
        if self.syncs(id) || self.removing.as_deref() == Some(id) {
            return Ok(());
        }
        let Some(new) = crate::settings::renamed_dir(&self.settings, id, &home()) else {
            return Ok(());
        };
        check_local_dir(&new, &home(), &self.settings.other_account_dirs(id))?;
        let Some(a) = self.settings.account_mut(id) else {
            return Ok(());
        };
        let (old, fs) = (a.local_dir.clone(), a.remote_fs());
        // A later sync of the new folder must not take missing files as
        // deleted. The settings say so before the folder moves.
        a.needs_resync = true;
        a.local_dir = new.clone();
        self.settings.save()?;
        // This moves a link itself, not the files behind it.
        if fs::symlink_metadata(&old).is_ok()
            && let Err(e) = fs::rename(&old, &new)
        {
            if let Some(a) = self.settings.account_mut(id) {
                a.local_dir = old;
            }
            return Err(e).with_context(|| {
                tf(
                    "cannot create {folder}",
                    &[("folder", &new.display().to_string())],
                )
            });
        }
        remove_listings(&Settings::bisync_dir(), &session_name(&old, &fs));
        Ok(())
    }

    /// True for a OneDrive account that has no files on demand yet, on a
    /// computer that can show them in Finder.
    fn starts_on_demand(&self, id: &str) -> bool {
        #[cfg(target_os = "macos")]
        let possible = self.finder.is_some();
        #[cfg(not(target_os = "macos"))]
        let possible = false;
        possible
            && self
                .settings
                .account(id)
                .is_some_and(|a| a.provider == "onedrive" && !a.in_finder)
    }

    fn start_on_demand(&mut self, id: &str) {
        if let Some(a) = self.settings.account_mut(id) {
            a.start_on_demand();
        }
        self.report(|s| s.move_folder_to_name(id));
    }

    /// Asks GitHub for a new version, once a day, on a thread of its own.
    /// A failed check stays quiet: it tries again the next day.
    fn check_update(&mut self) {
        if !self.update_wanted
            || !self.settings.check_updates
            || self
                .last_update_check
                .is_some_and(|t| t.elapsed() < UPDATE_INTERVAL)
        {
            return;
        }
        self.last_update_check = Some(Instant::now());
        let emit = self.emit.clone();
        thread::spawn(move || {
            if let Ok(Some(update)) = crate::update::check() {
                emit.send(Event::UpdateAvailable(update));
            }
        });
    }

    /// Finds an rclone that stopped by itself, and starts it again, or
    /// reports a fatal error when it stops too often.
    fn check_rclone(&mut self) {
        // After too many stops, the engine reported a fatal error once.
        if self.restart_rclone || self.rclone_exits.len() > MAX_RCLONE_EXITS {
            return;
        }
        if let Some(status) = self.rc.exited() {
            self.restart_rclone = self.rclone_stopped(&status);
        }
    }

    /// Reports an rclone that stopped by itself. Returns true when
    /// DriveCraft starts it again: not after too many stops.
    fn rclone_stopped(&mut self, status: &str) -> bool {
        let log = Settings::log_file();
        self.rclone_exits
            .retain(|t| t.elapsed() < RCLONE_EXIT_WINDOW);
        self.rclone_exits.push(Instant::now());
        if self.rclone_exits.len() > MAX_RCLONE_EXITS {
            self.emit.send(Event::Fatal(tnf(
                self.rclone_exits.len(),
                "rclone stopped {n} time in 10 minutes ({status}). Security software can \
                 stop it. The details are in {file}.",
                "rclone stopped {n} times in 10 minutes ({status}). Security software can \
                 stop it. The details are in {file}.",
                &[("status", status), ("file", &log.display().to_string())],
            )));
            return false;
        }
        self.error(
            None,
            tf(
                "rclone stopped ({status}). DriveCraft starts it again. The details are in {file}.",
                &[("status", status), ("file", &log.display().to_string())],
            ),
        );
        true
    }

    /// bisync refuses to start when an earlier run left its lock file, for
    /// example after a crash or a quit during a sync. Only one DriveCraft
    /// runs, and it runs one sync of an account at a time, so the lock is
    /// stale unless its process still runs. DriveCraft writes an expired time into the lock:
    /// then bisync recovers with its own rules (`recover`). Returns true
    /// when the sync can start again.
    /// `own` is the process of the sync that failed.
    fn release_stale_lock(&mut self, id: &str, own: u32, error: &str) -> bool {
        let Some(lock) = stale_lock_path(error) else {
            return false;
        };
        let Some(runtime) = self.runtimes.get_mut(id) else {
            return false;
        };
        if runtime.lock_released {
            return false;
        }
        let Ok(text) = fs::read_to_string(&lock) else {
            return false;
        };
        let pid = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["PID"].as_str().and_then(|p| p.parse::<u32>().ok()));
        if pid.is_some_and(|pid| pid != own && process_runs(pid)) {
            return false;
        }
        let expired = json!({
            "Session": "",
            "PID": pid.map(|p| p.to_string()).unwrap_or_default(),
            "TimeRenewed": "2000-01-01T00:00:00Z",
            "TimeExpires": "2000-01-01T00:00:00Z",
        });
        if fs::write(&lock, expired.to_string()).is_err() {
            return false;
        }
        runtime.lock_released = true;
        self.log(
            Some(id),
            "An earlier sync stopped before its end and left a lock. DriveCraft releases \
             it and syncs again."
                .into(),
        );
        true
    }

    /// Starts `rc` again with the options of the settings. The syncs that
    /// run have their own rclone.
    fn restart_rclone(&mut self) {
        self.restart_rclone = false;
        self.rc.stop();
        match Rclone::start(
            &self.binary,
            &Settings::rclone_config_file(),
            &Settings::rclone_cache_dir(),
            &Settings::log_file(),
            &Settings::session_file(),
            &rclone_env(&self.settings, None),
        ) {
            Ok(rc) => {
                self.rc = rc;
                self.rclone_number += 1;
                self.share_limits();
                #[cfg(target_os = "macos")]
                if let Some(finder) = &self.finder {
                    finder.set_client(self.rc.client());
                }
                for r in self.runtimes.values_mut() {
                    r.last_sync = None;
                }
            }
            Err(e) => self.emit.send(Event::Fatal(format!("{e:#}"))),
        }
    }

    /// Gives the speed limits to each rclone. They apply at once, also to the
    /// transfers that run. The syncs share the limits in equal parts.
    fn apply_limits(&self) -> Result<()> {
        let (upload, download) = (self.settings.upload_limit, self.settings.download_limit);
        set_limits(&self.rc, upload, download, 1)?;
        for sync in &self.syncs {
            set_limits(&sync.rc, upload, download, self.syncs.len() as u64)?;
        }
        Ok(())
    }

    /// The number of syncs changed, so the share of each one changes.
    fn share_limits(&self) {
        if (self.settings.upload_limit, self.settings.download_limit) != (0, 0)
            && let Err(e) = self.apply_limits()
        {
            self.error(None, format!("{e:#}"));
        }
    }

    fn analyze_disk(&mut self) {
        let analysis = self.analysis.get_or_insert_default().clone();
        let stop = Arc::new(AtomicBool::new(false));
        {
            let mut running = guard(&analysis.running);
            if running.is_some() {
                return;
            }
            *running = Some(stop.clone());
        }
        self.read_disk();
        let accounts = self.settings.accounts.iter();
        let places = crate::disk::Places {
            home: home(),
            accounts: accounts
                .filter(|a| a.provider == "onedrive")
                .flat_map(|a| {
                    let location = self.locations.get(&a.id).cloned();
                    location.into_iter().chain([a.local_dir.clone()])
                })
                .collect(),
        };
        let emit = self.emit.clone();
        thread::spawn(move || {
            // Only the current analysis sends something. A stopped one is no
            // longer in `running`, also when a new one started.
            let send = |event: Event, done: bool| {
                let mut running = guard(&analysis.running);
                if running.as_ref().is_some_and(|r| Arc::ptr_eq(r, &stop)) {
                    emit.send(event);
                    if done {
                        *running = None;
                    }
                }
            };
            send(Event::DiskProgress(Some(0)), false);
            let report = crate::disk::analyse(&places, &stop, |files| {
                send(Event::DiskProgress(Some(files)), false);
            });
            if let Some(mut report) = report {
                report.add_volumes();
                let report = Arc::new(report);
                if !stop.load(Ordering::Relaxed) {
                    *guard(&analysis.report) = Some(report.clone());
                }
                send(Event::DiskReport(report), true);
            } else {
                send(Event::DiskProgress(None), true);
            }
            crate::storage::return_memory();
        });
    }

    fn close_analysis(&mut self) {
        if let Some(analysis) = self.analysis.take() {
            analysis.stop();
            *guard(&analysis.report) = None;
            thread::spawn(crate::storage::return_memory);
        }
    }

    fn list_folder(&self, path: PathBuf) {
        let Some(analysis) = &self.analysis else {
            return;
        };
        let Some(report) = guard(&analysis.report).clone() else {
            return;
        };
        let emit = self.emit.clone();
        thread::spawn(move || {
            let result = report.list(&path).map_err(|e| e.to_string());
            emit.send(Event::FolderList { path, result });
        });
    }

    fn read_disk(&self) {
        let (rc, emit) = (self.rc.client(), self.emit.clone());
        thread::spawn(move || {
            // rclone reads the disk of a local folder on each system.
            let home = home().to_string_lossy().into_owned();
            if let Ok(v) = rc.call("operations/about", json!({ "fs": home }))
                && let (Some(total), Some(free)) = (v["total"].as_u64(), v["free"].as_u64())
            {
                emit.send(Event::Disk(crate::storage::Disk { total, free }));
            }
        });
    }

    /// Always answers, so that the UI can ask again.
    fn read_local_use(&self) {
        let accounts: Vec<(String, Vec<(PathBuf, bool)>)> = self
            .settings
            .accounts
            .iter()
            .map(|a| {
                let mut places = Vec::new();
                if a.in_finder
                    && let Some(location) = self.locations.get(&a.id)
                {
                    places.push((location.clone(), true));
                }
                // The scan skips a link: its files are in the location.
                places.push((a.local_dir.clone(), false));
                (a.id.clone(), places)
            })
            .collect();
        let emit = self.emit.clone();
        thread::spawn(move || {
            crate::storage::low_priority();
            let used = accounts
                .into_iter()
                .map(|(account, places)| crate::storage::AccountUse {
                    account,
                    areas: places
                        .iter()
                        .filter_map(|(root, on_demand)| {
                            crate::storage::scan(root, *on_demand, &AtomicBool::new(false))
                        })
                        .collect(),
                })
                .collect();
            emit.send(Event::LocalUse(used));
        });
    }

    fn refresh_about_all(&mut self) {
        let ids: Vec<String> = self
            .settings
            .accounts
            .iter()
            .map(|a| a.id.clone())
            .collect();
        for id in ids {
            self.refresh_about(&id);
        }
    }

    /// Reads the storage of an account on a thread of its own: a provider
    /// that limits the requests can need minutes.
    fn refresh_about(&mut self, id: &str) {
        let Some(account) = self.settings.account(id) else {
            return;
        };
        let (rc, tx) = (self.rc.client(), self.self_tx.clone());
        let (account, fs) = (id.to_string(), account.remote_fs());
        self.asked.insert(account.clone(), Instant::now());
        thread::spawn(move || {
            let result = rc
                .call("operations/about", json!({ "fs": fs }))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Command::AboutRead { account, result });
        });
    }

    fn about_read(&mut self, id: &str, result: Result<Value, String>) {
        let Some(account) = self.settings.account(id).cloned() else {
            return;
        };
        let e = match result {
            Ok(v) => {
                return self.emit.send(Event::About {
                    account: id.to_string(),
                    used: v["used"].as_u64(),
                    total: v["total"].as_u64(),
                });
            }
            Err(e) => e,
        };
        // rclone cannot read the storage of iCloud: DriveCraft asks Apple
        // with the saved session, on a thread of its own.
        if account.provider == "iclouddrive"
            && e.contains("doesn't support about")
            && let Ok(v) = self.rc.call("config/get", json!({ "name": id }))
            && let Some(cookies) = v["cookies"].as_str().filter(|c| !c.is_empty())
        {
            let cookies = cookies.to_string();
            let emit = self.emit.clone();
            let id = id.to_string();
            thread::spawn(move || {
                let result = crate::icloud::storage(&cookies);
                if let Err(e) = &result {
                    emit.send(Event::Log {
                        account: Some(id.clone()),
                        text: tf(
                            "Cannot read the storage use: {error}",
                            &[("error", &format!("{e:#}"))],
                        ),
                    });
                }
                let (used, total) = result.ok().unzip();
                emit.send(Event::About {
                    account: id,
                    used,
                    total,
                });
            });
            return;
        }
        // Some providers do not report it. The UI says so.
        self.emit.send(Event::About {
            account: id.to_string(),
            used: None,
            total: None,
        });
        // S3 has no storage limit: no error, and no log line after each sync.
        if e.contains("doesn't support about") {
            return;
        }
        self.check_sign_in(id, &e);
        self.log(
            Some(id),
            tf("Cannot read the storage use: {error}", &[("error", &e)]),
        );
    }

    // ----- folders -----

    fn list_dir(&self, id: &str, path: &str) -> Result<Vec<String>> {
        let Some(account) = self.settings.account(id) else {
            bail!(t("This account does not exist any more."));
        };
        list_folders(&self.rc.client(), account, path)
    }

    /// Lists a folder on a thread of its own, so that a slow answer does not
    /// stop the syncs and the other accounts. See `Command::DirListed`.
    fn start_list_dir(&mut self, account: String, path: String) {
        let rc = self.rc.client();
        let (tx, rclone) = (self.self_tx.clone(), self.rclone_number);
        let a = self.settings.account(&account).cloned();
        self.asked.insert(account.clone(), Instant::now());
        thread::spawn(move || {
            let result = match &a {
                Some(a) => list_entries(&rc, a, &path).map_err(|e| format!("{e:#}")),
                None => Err(t("This account does not exist any more.").into()),
            };
            let _ = tx.send(Command::DirListed {
                account,
                path,
                rclone,
                result,
            });
        });
    }

    /// Reads a page on a thread of its own (`browse`).
    fn read_view(&mut self, account: String, view: View) {
        let emit = self.emit.clone();
        let Some(a) = self.settings.account(&account).cloned() else {
            return;
        };
        #[cfg(target_os = "macos")]
        if a.in_finder
            && let Some(finder) = &self.finder
        {
            let browser = finder.browser();
            thread::spawn(move || {
                let result = browser.read(&account, &view);
                emit.send(Event::View {
                    account,
                    view,
                    result: result.map_err(|e| format!("{e:#}")),
                });
            });
            return;
        }
        let rc = self.rc.client();
        let history = self.history.entries().to_vec();
        if matches!(view, View::Folder(_)) {
            // A sync of this account waits for at most `ANSWER_TIME`.
            self.asked.insert(account.clone(), Instant::now());
        }
        thread::spawn(move || {
            let result = crate::browse::read(&rc, &a, &history, &view);
            emit.send(Event::View {
                account,
                view,
                result: result.map_err(|e| format!("{e:#}")),
            });
        });
    }

    #[cfg(target_os = "macos")]
    fn read_thumbnails(&self, account: String, ids: Vec<String>) {
        let Some(browser) = self.finder.as_ref().map(|f| f.browser()) else {
            return;
        };
        let emit = self.emit.clone();
        thread::spawn(move || {
            let mut missing: BTreeSet<String> = ids.iter().cloned().collect();
            // After an error, the page shows the icons of the files.
            let _ = browser.thumbnails(&account, &ids, &mut |id, data| {
                missing.remove(id);
                emit.send(Event::Thumbnail {
                    account: account.clone(),
                    id: id.into(),
                    data,
                });
            });
            for id in missing {
                emit.send(Event::Thumbnail {
                    account: account.clone(),
                    id,
                    data: None,
                });
            }
        });
    }

    #[cfg(target_os = "macos")]
    fn restore(&self, account: String, id: String) {
        let Some(browser) = self.finder.as_ref().map(|f| f.browser()) else {
            return;
        };
        let emit = self.emit.clone();
        thread::spawn(move || {
            let result = browser.restore(&account, &id);
            emit.send(Event::Restored {
                account,
                id,
                result: result.map_err(|e| format!("{e:#}")),
            });
        });
    }

    #[cfg(not(target_os = "macos"))]
    fn read_thumbnails(&self, _account: String, _ids: Vec<String>) {}

    #[cfg(not(target_os = "macos"))]
    fn restore(&self, _account: String, _id: String) {}

    // ----- sync -----

    fn mark_due(&mut self, id: &str) {
        if let Some(r) = self.runtimes.get_mut(id) {
            r.last_sync = None;
        }
    }

    fn tick(&mut self) {
        self.check_rclone();
        self.check_update();
        self.poll_syncs();
        if self.restart_rclone {
            self.restart_rclone();
        }
        if self.last_folder_check.elapsed() >= Duration::from_secs(5) {
            self.check_all_local_folders();
        }
        self.start_syncs();
        self.report_queue();
    }

    fn start_syncs(&mut self) {
        if self.last_start.is_some_and(|t| t.elapsed() < START_GAP) {
            return;
        }
        // An account that signs out syncs first, before the others.
        if let Some(id) = self.removing.clone()
            && !self.syncs(&id)
        {
            // start_sync does nothing for these, so do not wait for ever.
            if self
                .settings
                .account(&id)
                .is_none_or(|a| a.awaiting_selection || a.needs_sign_in)
            {
                self.removing = None;
            } else if !self.signs_in_again(&id) {
                self.start_sync(&id);
                return;
            }
        }
        // After the sign-out: the user asked for that last sync.
        if self.paused {
            return;
        }
        let free = |id: &String| {
            self.asked
                .get(id)
                .is_none_or(|t| t.elapsed() >= ANSWER_TIME)
        };
        let settled = |id: &String| {
            self.runtimes
                .get(id)
                .and_then(|r| r.selected)
                .is_none_or(|t| t.elapsed() >= SELECTION_TIME)
        };
        let next = self.waiting().into_iter();
        if let Some(id) = next.filter(settled).find(free) {
            self.start_sync(&id);
        }
    }

    /// True when a sync of this account runs.
    fn syncs(&self, id: &str) -> bool {
        self.syncs.iter().any(|s| s.account == id) || self.freeing.iter().any(|f| f.account == id)
    }

    fn poll_syncs(&mut self) {
        let ids: Vec<String> = self.syncs.iter().map(|s| s.account.clone()).collect();
        for id in &ids {
            if let Some(i) = self.syncs.iter().position(|s| s.account == *id) {
                let sync = self.syncs.remove(i);
                if let Some(sync) = self.poll_job(sync) {
                    self.syncs.insert(i, sync);
                }
            }
        }
        if !ids.is_empty() {
            self.emit.send(Event::Traffic(self.traffic()));
        }
    }

    /// The sum of all syncs.
    fn traffic(&self) -> Traffic {
        let mut all = self.ended;
        if !self.syncs.is_empty() {
            (all.uploaded, all.downloaded) = (0, 0);
        }
        for sync in &self.syncs {
            let one = sync.meter.traffic();
            all.upload_speed += one.upload_speed;
            all.download_speed += one.download_speed;
            all.uploaded += one.uploaded;
            all.downloaded += one.downloaded;
            all.total_uploaded += one.uploaded;
            all.total_downloaded += one.downloaded;
        }
        all
    }

    /// The ids of the accounts that are due (`due`).
    fn due(&self) -> Vec<String> {
        let interval = Duration::from_secs(self.settings.sync_interval_minutes.max(1) * 60);
        let due = due(&self.settings.accounts, &self.runtimes, interval, |id| {
            self.signs_in_again(id)
        });
        due.into_iter().map(|a| a.id.clone()).collect()
    }

    /// The accounts that are due and do not sync yet.
    fn waiting(&self) -> Vec<String> {
        let mut due = self.due();
        due.retain(|id| !self.syncs(id));
        due
    }

    /// Sends the accounts that wait, when they change.
    fn report_queue(&mut self) {
        let queue = self.waiting();
        if queue != self.queue {
            self.queue.clone_from(&queue);
            self.emit.send(Event::Queue(queue));
        }
    }

    fn pause(&mut self) {
        if !self.paused {
            self.paused = true;
            self.emit.send(Event::Paused(true));
        }
        self.stop_syncs(Stop::Pause);
    }

    fn resume(&mut self) {
        if self.paused {
            self.paused = false;
            self.emit.send(Event::Paused(false));
        }
    }

    /// Keeps the file lists of the last good sync before `job/stop`
    /// (`listings::back_up`). Not for a resync: it makes new lists, and it
    /// starts again.
    fn back_up_lists(&self, sync: &RunningSync) -> bool {
        !sync.resync
            && self.settings.account(&sync.account).is_some_and(|a| {
                crate::listings::back_up(
                    &Settings::bisync_dir(),
                    &session_name(&a.local_dir, &a.remote_fs()),
                    sync.started,
                )
            })
    }

    /// The bisync session of an account.
    fn lists(&self, id: &str) -> Option<String> {
        self.settings
            .account(id)
            .map(|a| session_name(&a.local_dir, &a.remote_fs()))
    }

    /// Puts the lists aside that a stopped bisync wrote (`listings::discard`).
    fn discard_lists(&self, id: &str) {
        if let Some(session) = self.lists(id) {
            crate::listings::discard(&Settings::bisync_dir(), &session);
        }
    }

    /// Asks rclone to stop the syncs that run. `poll_job` sees the end of
    /// each job and calls `sync_stopped`.
    fn stop_syncs(&mut self, stop: Stop) {
        for i in 0..self.syncs.len() {
            self.stop_sync(i, stop);
        }
        // A check changes nothing on this computer, so it can stop at once.
        let mut stopped: Vec<String> = self.freeing.drain(..).map(|f| f.account).collect();
        for (id, r) in &mut self.runtimes {
            if std::mem::take(&mut r.reselects) && !stopped.contains(id) {
                stopped.push(id.clone());
            }
        }
        for account in stopped {
            if let Some(r) = self.runtimes.get_mut(&account) {
                r.last_sync = (stop == Stop::End).then(Instant::now);
                r.last_ok = false;
            }
            self.emit.send(Event::SyncStopped { account });
        }
    }

    /// The user changed a switch of an account.
    fn selection_changed(&mut self, id: &str) {
        // The user changes the selection of a sync that runs: the next one
        // starts after it, not after the interval.
        let syncs = self.syncs(id);
        if let Some(r) = self.runtimes.get_mut(id) {
            r.requested |= syncs;
            r.selected = Some(Instant::now());
        }
        self.save();
        self.stop_for_selection(id);
        self.check_local_folders(id);
    }

    /// A click in the context menu of Finder (`finder_menu`).
    fn keep_from_finder(&mut self, paths: &[PathBuf], keep: bool) {
        for (id, path) in crate::finder_menu::resolve(&self.settings, paths, keep) {
            if let Some(a) = self.settings.account_mut(&id) {
                a.set_keep_all(&path, keep);
            }
            // During a pause, the change waits for `Resume`.
            if let Some(r) = self.runtimes.get_mut(&id) {
                r.last_sync = None;
                r.requested = true;
            }
            self.save();
            self.stop_for_selection(&id);
            self.check_local_folders(&id);
        }
    }

    /// Asks OneDrive for a link on a thread of its own (`links`).
    fn find_link(&self, target: Target, action: Action) {
        let (account, path, id) = match target {
            Target::Local(path) => match crate::finder_menu::item(&self.settings.accounts, &path) {
                Some((account, path)) => (account, path, None),
                None => {
                    return self.emit.send(Event::Link {
                        name: String::new(),
                        action,
                        result: Err(t("DriveCraft does not sync this item.").into()),
                    });
                }
            },
            Target::Item { account, id } => (account, String::new(), Some(id)),
        };
        let Some(account) = self.settings.account(&account).cloned() else {
            return;
        };
        let (rc, emit) = (self.rc.client(), self.emit.clone());
        thread::spawn(move || {
            let result = crate::links::find(&rc, &account, &path, id.as_deref(), action);
            let name = match &result {
                // OneDrive names the top folder "root".
                _ if path.is_empty() && id.is_none() => account.name.clone(),
                Ok(link) => link.name.clone(),
                Err(_) => path.rsplit('/').next().unwrap_or_default().into(),
            };
            emit.send(Event::Link {
                name,
                action,
                result: result.map_err(|e| format!("{e:#}")),
            });
        });
    }

    /// Stops the sync of an account when the user switched off a folder that
    /// it syncs, so that rclone downloads nothing that the user does not want.
    fn stop_for_selection(&mut self, id: &str) {
        let frees = !self.folders_to_free(id).is_empty();
        if frees
            && self.removing.as_deref() != Some(id)
            && let Some(i) = self.syncs.iter().position(|s| s.account == id)
            && self.syncs[i].stopping.is_none()
        {
            self.log(
                Some(id),
                t(
                    "The folder selection changed. DriveCraft stops the downloads that you do \
                   not need.",
                )
                .into(),
            );
            self.stop_sync(i, Stop::Reselect);
        }
    }

    fn stop_sync(&mut self, i: usize, stop: Stop) {
        {
            if let Some(before) = &mut self.syncs[i].stopping {
                *before = stop;
                return;
            }
            let backed_up = self.back_up_lists(&self.syncs[i]);
            let sync = &mut self.syncs[i];
            sync.backed_up = backed_up;
            let account = sync.account.clone();
            if let Err(e) = sync.rc.call("job/stop", json!({ "jobid": sync.job })) {
                // The job ended a moment ago, or rclone stopped: `poll_job` sees it.
                self.error(Some(&account), format!("{e:#}"));
                return;
            }
            sync.stopping = Some(stop);
            sync.stop_asked = Instant::now();
            self.emit.send(Event::SyncProgress {
                account,
                text: t("Stopping the sync…").into(),
                fraction: None,
                current: Vec::new(),
                reading: Vec::new(),
                waiting: 0,
                stopping: true,
            });
        }
    }

    /// rclone stopped the sync that the user paused or stopped. The files
    /// that it copied are complete: rclone removes the parts of the others.
    /// The next sync continues from the file lists of the last good sync
    /// (`listings::back_up`).
    fn sync_stopped(&mut self, sync: RunningSync, stop: Stop) {
        let id = sync.account.clone();
        // A resync that did not end has no valid file lists. Its filter
        // rules look like the ones of a complete resync, so mark it here.
        if sync.resync
            && let Some(a) = self.settings.account_mut(&id)
            && !a.needs_resync
        {
            a.needs_resync = true;
            self.save();
        }
        // Without this, the next sync reports the downloads as uploads.
        if let Some(a) = self.settings.account(&id)
            && let Some(last) = self
                .runtimes
                .get_mut(&id)
                .and_then(|r| r.last_files.as_mut())
            && !sync.live_paths.is_empty()
        {
            last.take_stamps(&take_files(a), |p| sync.live_paths.contains(&nfc(p)));
            // Only for the activity list: the next sync writes it again.
            let _ = last.save(&Settings::snapshot_file(&id));
        }
        if let Some(r) = self.runtimes.get_mut(&id) {
            // After a pause, the account is due at once.
            r.last_sync = (stop == Stop::End).then(Instant::now);
            r.last_ok = false;
            r.lists_unsure |= !sync.backed_up && !sync.resync;
            r.reselects = stop == Stop::Reselect;
        }
        self.end_sync(sync);
        if stop == Stop::Reselect {
            // The UI shows the stop until the next sync starts.
            return;
        }
        self.log(
            Some(&id),
            match stop {
                Stop::Pause => t("The sync is paused. It continues when you resume it."),
                Stop::End | Stop::Reselect => {
                    t("You stopped the sync. The next sync continues it.")
                }
            }
            .into(),
        );
        self.emit.send(Event::SyncStopped {
            account: id.clone(),
        });
        if self.removing.as_deref() == Some(&id) {
            self.removing = None;
            self.removing_seen.clear();
            let name = self
                .settings
                .account(&id)
                .map(|a| a.name.clone())
                .unwrap_or_default();
            self.error(
                Some(&id),
                tf(
                    "DriveCraft did not sign out of \"{name}\", because the last sync \
                     stopped. The account and its folder stay.",
                    &[("name", &name)],
                ),
            );
        }
        self.check_local_folders(&id);
    }

    /// A sync ended. Stops its rclone, keeps its volume, and saves the
    /// history.
    fn end_sync(&mut self, mut sync: RunningSync) {
        sync.rc.stop();
        sync.meter.stop();
        let one = sync.meter.traffic();
        (self.ended.uploaded, self.ended.downloaded) = (one.uploaded, one.downloaded);
        self.ended.total_uploaded += one.uploaded;
        self.ended.total_downloaded += one.downloaded;
        self.emit.send(Event::Traffic(self.traffic()));
        self.share_limits();
        if let Err(e) = self.history.save(&Settings::history_file()) {
            self.error(
                None,
                tf(
                    "Cannot save the file list: {error}",
                    &[("error", &format!("{e:#}"))],
                ),
            );
        }
    }

    fn send_history(&self) {
        self.emit
            .send(Event::History(self.history.entries().to_vec()));
    }

    /// Reports the files that a sync changed, and adds them to the history.
    fn files_changed(&mut self, account: &str, changes: Vec<FileChange>) {
        if changes.is_empty() {
            return;
        }
        let time = now();
        self.history.add(
            changes
                .iter()
                .map(|c| HistoryEntry {
                    account: account.into(),
                    path: c.path.clone(),
                    kind: c.kind,
                    error: None,
                    time,
                })
                .collect(),
        );
        self.send_history();
        self.emit.send(Event::FilesChanged {
            account: account.into(),
            changes,
        });
    }

    /// True while the account signs in again. `config reconnect` can write
    /// another drive until `keep_drive` restores it, so no sync starts.
    fn signs_in_again(&self, id: &str) -> bool {
        self.signing_in
            .as_ref()
            .is_some_and(|r| r.again && r.id == id)
    }

    fn start_sync(&mut self, id: &str) {
        if self.syncs(id) {
            return; // The running sync sees the new settings when it ends.
        }
        let Some(a) = self.settings.account(id) else {
            return;
        };
        if a.awaiting_selection {
            return; // The first sync waits for `Command::ConfirmSelection`.
        }
        // The last sync of a sign-out protects the local files.
        if !a.local_sync && self.removing.as_deref() != Some(id) {
            return;
        }
        if a.needs_sign_in || self.signs_in_again(id) {
            return; // It waits for `Command::SignInAgain`, or for its end.
        }
        // A folder without local files needs no sync before the switch-off,
        // when that sync is a resync: a resync uploads no deletes, so the
        // change loses nothing. That sync can fail at the folder itself, and
        // the change never applied (issue #26).
        let resync_due = a.needs_resync
            || crate::listings::aborted(
                &Settings::bisync_dir(),
                &session_name(&a.local_dir, &a.remote_fs()),
            );
        // A bisync lock means that a job can still run (for example after
        // a failed `job/status`): the switch-off waits for the normal path.
        let session = session_name(&a.local_dir, &a.remote_fs());
        let locked = crate::listings::locked(&Settings::bisync_dir(), &session)
            || self.runtimes.get(id).is_some_and(|r| r.job_lost);
        let empty = a.unpins_to_drop(&home(), &self.settings.other_account_dirs(id));
        if resync_due && !locked && !empty.is_empty() {
            self.drop_unpins(id, &empty);
        }
        if let Some(r) = self.runtimes.get_mut(id) {
            r.requested = false;
            r.reselects = false;
        }
        if !locked && self.removing.as_deref() != Some(id) && self.free_folders(id) {
            return; // `folders_checked` starts the sync.
        }
        let Some(a) = self.settings.account(id) else {
            return;
        };
        // Before a switch change, sync once with the old selection, so that no
        // local change is lost. Without a previous sync (needs_resync) this is
        // only needed when a folder gets removed from this computer.
        let phase = if a.has_pending() && (!a.needs_resync || a.removes_folders()) {
            Phase::Pre
        } else {
            if a.has_pending() {
                self.apply_pending(id, None);
            }
            Phase::Main {
                resync: self.settings.account(id).is_some_and(|a| a.needs_resync),
            }
        };
        self.last_start = Some(Instant::now());
        let provider = self.settings.account(id).map(|a| a.provider.clone());
        let rc = Rclone::start(
            &self.binary,
            &Settings::rclone_config_file(),
            &Settings::rclone_cache_dir(),
            &Settings::log_file(),
            &Settings::sync_session_file(id),
            &rclone_env(&self.settings, provider.as_deref()),
        );
        let failed = match rc {
            Ok(rc) => {
                let mut sync = RunningSync::new(id, rc);
                // Before the job: a new rclone has no speed limit.
                let (upload, download) = (self.settings.upload_limit, self.settings.download_limit);
                let parts = self.syncs.len() as u64 + 1;
                let started = match (upload, download) {
                    (0, 0) => Ok(()),
                    _ => set_limits(&sync.rc, upload, download, parts),
                }
                .and_then(|()| self.start_bisync(&mut sync, phase));
                match started {
                    Ok(()) => {
                        self.syncs.push(sync);
                        self.share_limits();
                        return;
                    }
                    Err(e) => {
                        self.end_sync(sync);
                        e
                    }
                }
            }
            Err(e) => e,
        };
        if let Some(r) = self.runtimes.get_mut(id) {
            r.last_sync = Some(Instant::now());
        }
        self.finish(id, false, format!("{failed:#}"));
    }

    fn start_bisync(&mut self, sync: &mut RunningSync, phase: Phase) -> Result<()> {
        let id = sync.account.clone();
        let a = self
            .settings
            .account(&id)
            .cloned()
            .with_context(|| t("the account does not exist any more"))?;
        let resync = match phase {
            Phase::Pre => a.needs_resync,
            Phase::Main { resync } => resync,
        };
        check_local_dir(
            &a.local_dir,
            &home(),
            &self.settings.other_account_dirs(&id),
        )?;
        if !a.local_dir.is_dir() {
            // After a previous sync, a missing folder was moved, renamed, or
            // deleted. A new empty folder would make bisync delete all files
            // online. A resync never deletes, so it can create the folder.
            if !resync {
                bail!(tf(
                    "The folder {folder} is missing. If you moved or renamed it, select it \
                     again in the settings of this account. DriveCraft does not sync it until then.",
                    &[("folder", &a.local_dir.display().to_string())]
                ));
            }
            fs::create_dir_all(&a.local_dir).with_context(|| {
                tf(
                    "cannot create {folder}",
                    &[("folder", &a.local_dir.display().to_string())],
                )
            })?;
        }
        let rules = a.filter_rules(self.settings.download_blocked_files);
        let filters = Settings::filters_file(&id);
        craft_atomic::atomic_write(&filters, rules.as_bytes())?;
        // Bisync stops when the filter rules differ from the rules of the
        // last resync, for example after a DriveCraft update. Then this sync
        // must be a resync. A resync never deletes. This check comes after
        // the check of the missing folder: only the user may make a resync
        // that creates the folder.
        let mut md5_file = filters.clone().into_os_string();
        md5_file.push(".md5");
        let stored = fs::read_to_string(&md5_file).ok();
        let resync = if !resync && !filters_match_last_resync(&rules, stored.as_deref()) {
            self.log(
                Some(&id),
                t(
                    "The sync rules changed, so this sync compares all files again. \
                   It deletes nothing.",
                )
                .into(),
            );
            true
        } else {
            resync
        };
        // A bisync that stopped with a critical error (for example a revoked
        // key) put its file lists aside. Without them, bisync only says
        // "must run --resync", also after a restart of DriveCraft.
        let resync = if !resync
            && crate::listings::aborted(
                &Settings::bisync_dir(),
                &session_name(&a.local_dir, &a.remote_fs()),
            ) {
            self.log(
                Some(&id),
                t(
                    "DriveCraft compares all files again (full resync), because the earlier \
                   sync stopped before its end.",
                )
                .into(),
            );
            true
        } else {
            resync
        };
        let files_before = take_files(&a);
        let started = SystemTime::now();
        let mut params = json!({
            "path1": a.local_dir,
            "path2": a.remote_fs(),
            "filtersFile": filters,
            // Without it, bisync uses the default cache folder of rclone,
            // also with `--cache-dir` on rcd (tested with v1.76.0).
            "workdir": Settings::bisync_dir(),
            "resync": resync,
            // Only the selected folders: the filter rules apply to them too.
            // rclone removes a folder only when it is empty.
            "createEmptySrcDirs": a.syncs_empty_folders(),
            "_async": true,
            // bisync renews its lock file every minute while it runs. After
            // an interruption (a crash, a quit during a sync), the lock is
            // expired after 2 minutes, and `recover` continues from the last
            // good file lists, without a resync.
            "maxLock": "2m",
            "recover": true,
        });
        // Without modification times on the provider, bisync cannot find the
        // newer version: this computer is the master (`computer_wins`).
        let computer_wins =
            crate::providers::provider(&a.provider).is_some_and(|p| p.computer_wins);
        if resync {
            // Without a mode, a resync prefers path1: an old local copy
            // overwrites a newer file online. Keep the newer version.
            params["resyncMode"] = json!(if computer_wins { "path1" } else { "newer" });
        } else {
            // A file that changed on both sides: the newer version keeps the
            // name, the other one becomes "name.conflict1.ext" on both
            // sides. Nothing is lost, and the copy keeps its extension.
            // Without times, both versions get a conflict name.
            params["conflictResolve"] = json!(if computer_wins { "none" } else { "newer" });
            params["conflictLoser"] = json!("num");
            params["_config"] = json!({ "SuffixKeepExtension": true });
        }
        // Apply the transfer engine tuning (`Settings::perf`) so a large sync
        // uses more of the Microsoft Graph quota instead of rclone's defaults.
        // `_config` may not exist yet: a resync branch never sets it. Create
        // it so the perf flags always land in an object. This block overrides
        // rclone flags for this one job only.
        let perf = self.settings.perf.clone();
        let cfg = params.as_object_mut().expect("params is a JSON object");
        let cfg = cfg
            .entry("_config")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .expect("_config is a JSON object");
        // Keep the default conflict rule when the perf block creates _config.
        cfg.entry("SuffixKeepExtension".to_string())
            .or_insert_with(|| json!(true));
        cfg.insert("Transfers".to_string(), json!(perf.transfers));
        cfg.insert("Checkers".to_string(), json!(perf.checkers));
        cfg.insert("FastList".to_string(), json!(true));
        cfg.insert("Retries".to_string(), json!(perf.retries));
        cfg.insert("LowLevelRetries".to_string(), json!(perf.low_level_retries));
        // The request rate is an option of the whole rclone: `rclone_env`.
        // Download a large file in parts, on more than one connection: see
        // `rclone_env`. rclone uploads to OneDrive in one stream always. The
        // default of rclone is parts only for files from 256 MiB.
        if a.provider == "onedrive" {
            cfg.insert(
                "MultiThreadStreams".to_string(),
                json!(perf.multi_thread_streams),
            );
            cfg.insert("MultiThreadCutoff".to_string(), json!("16Mi"));
            cfg.insert("MultiThreadChunkSize".to_string(), json!("4Mi"));
        }
        // A Storage Box accepts 10 connections: rclone opens one for each
        // checker and each transfer (8 + 4). Hetzner advises fewer. This runs
        // after the perf tuning so the lower checker cap always wins.
        if a.provider == "sftp" && self.on_storage_box(&a.id) {
            cfg.insert("Checkers".to_string(), json!(4));
        }
        // Without a job ID, rclone can have started the job anyway (for
        // example, the answer did not arrive): the same as a lost job.
        let job = match sync.rc.call("sync/bisync", params) {
            Ok(v) => v["jobid"]
                .as_i64()
                .with_context(|| t("rclone did not return a job id")),
            Err(e) => Err(e),
        };
        let job = match job {
            Ok(job) => job,
            Err(e) => {
                if let Some(r) = self.runtimes.get_mut(&id) {
                    r.job_lost = true;
                }
                return Err(e);
            }
        };
        sync.job = job;
        sync.phase = phase;
        sync.resync = resync;
        sync.started = started;
        self.emit.send(Event::SyncFolders {
            account: id.clone(),
            folders: folder_sizes(&a, &files_before),
        });
        sync.files_before = Some(files_before);
        let text = if resync {
            t("Preparing a full sync…")
        } else {
            t("Checking for changes…")
        };
        self.emit.send(Event::SyncProgress {
            account: id,
            text: text.into(),
            fraction: None,
            current: Vec::new(),
            reading: Vec::new(),
            waiting: 0,
            stopping: false,
        });
        Ok(())
    }

    /// Reads the state of a sync. Returns the sync while it runs.
    fn poll_job(&mut self, mut sync: RunningSync) -> Option<RunningSync> {
        let (id, job, phase) = (sync.account.clone(), sync.job, sync.phase);
        let stopping = sync.stopping;
        let status = match sync.rc.call("job/status", json!({ "jobid": job })) {
            Ok(v) => v,
            Err(e) => {
                if let Some(r) = self.runtimes.get_mut(&id) {
                    r.job_lost = true;
                }
                let exited = sync.rc.exited();
                self.end_sync(sync);
                // An rclone that stopped by itself: the sync starts again.
                let again = exited.is_some_and(|status| self.rclone_stopped(&status));
                if let Some(r) = self.runtimes.get_mut(&id) {
                    r.last_sync = (!again).then(Instant::now);
                }
                self.finish(&id, false, format!("{e:#}"));
                return None;
            }
        };
        let finished = status["finished"].as_bool().unwrap_or(false);
        self.report_transfers(&mut sync);
        let remote = self
            .settings
            .account(&id)
            .map(Account::remote_fs)
            .unwrap_or_default();
        if !finished
            && let Some(stop) = stopping
            && sync.stop_asked.elapsed() > STOP_LIMIT
        {
            // rclone sleeps. Without its process, the lock is stale.
            sync.rc.stop();
            if let Some(a) = self.settings.account(&id) {
                let session = session_name(&a.local_dir, &a.remote_fs());
                let _ = fs::remove_file(Settings::bisync_dir().join(format!("{session}.lck")));
            }
            if sync.backed_up {
                self.discard_lists(&id);
            }
            self.sync_stopped(sync, stop);
            return None;
        }
        if !finished {
            if let Ok(st) = sync
                .rc
                .call("core/stats", json!({ "group": format!("job/{job}") }))
            {
                let (up, down) = running_bytes(&st, &remote);
                sync.meter.record(Instant::now(), up, down);
                if stopping.is_some() {
                    return Some(sync); // `stop_syncs` sent the state.
                }
                let (mut text, fraction, current) = progress(&st, &remote);
                let count = |k: &str| st[k].as_u64().unwrap_or(0);
                let counters = ["bytes", "checks", "transfers", "listed", "errors"].map(count);
                if sync.counters != counters {
                    sync.counters = counters;
                    sync.counters_changed = Instant::now();
                } else if sync.counters_changed.elapsed() > WAIT_NOTICE
                    && let Some(p) = self
                        .settings
                        .account(&id)
                        .and_then(|a| crate::providers::provider(&a.provider))
                {
                    text = tf(
                        "Waiting for {provider}. It can limit the requests for some minutes.",
                        &[("provider", p.label)],
                    );
                }
                let waiting = count("totalTransfers")
                    .saturating_sub(count("transfers") + current.len() as u64);
                self.emit.send(Event::SyncProgress {
                    account: id,
                    text,
                    fraction,
                    current,
                    reading: sync.reading.clone(),
                    waiting,
                    stopping: false,
                });
            }
            return Some(sync);
        }
        if let Some(r) = self.runtimes.get_mut(&id) {
            r.last_sync = Some(Instant::now());
        }
        let success = status["success"].as_bool().unwrap_or(false);
        // A complete `Phase::Pre` also stops here: the new selection applies
        // in the next sync, after a new `Phase::Pre`.
        // After a stop, a success is not always a complete sync: rclone can skip
        // the copies (`listings::discard`). Only a sync that wrote its lists
        // before the stop is complete: then there is no backup.
        if let Some(stop) = stopping
            && (!success || sync.resync || sync.backed_up || phase == Phase::Pre)
        {
            if sync.backed_up {
                self.discard_lists(&id);
            }
            self.sync_stopped(sync, stop);
            return None;
        }
        if !success {
            let (transfer_limit, newly_blocked) = (sync.transfer_limit, sync.newly_blocked);
            let pid = sync.rc.pid();
            self.end_sync(sync);
            if newly_blocked > 0 {
                // The filter rules exclude the new blocked files now. Their
                // number is finite, so this cannot repeat for ever.
                self.log(
                    Some(&id),
                    t(
                        "The sync stopped at files that DriveCraft cannot sync. DriveCraft \
                       starts it again and skips these files.",
                    )
                    .into(),
                );
                self.start_sync(&id);
                return None;
            }
            // A folder that the provider does not let rclone read stops each
            // sync, for example the Personal Vault of OneDrive (issue #26).
            // DriveCraft switches it off, and the sync starts again. It does
            // not start again for a folder that is known already
            // (`mark_unreadable` gives false), so this cannot repeat for ever.
            // The user can switch the folder on to try once more.
            // A folder with files on this computer stays: the error can come
            // from a folder that synced before, and its local changes must
            // not stop syncing without a word. The user moves the files.
            if let Some(folder) = unreadable_folder(&status)
                && let Some(a) = self.settings.account(&id)
                && a.provider == "onedrive"
                && !a.unreadable.contains(&nfc(&folder))
                && a.has_local_files(&folder)
            {
                let provider = provider_label(&a.provider).to_string();
                // The account page shows the message of `finish`.
                let message = tf(
                    "{provider} does not let DriveCraft read \"{folder}\", so the sync stops. \
                       The folder on this computer has files. To stop the sync of this folder, \
                       move the files to a different folder.",
                    &[("provider", &provider), ("folder", &folder)],
                );
                self.finish(&id, false, message);
                return None;
            } else if let Some(folder) = unreadable_folder(&status)
                && let Some(a) = self.settings.account_mut(&id)
                && a.provider == "onedrive"
                && a.mark_unreadable(&folder)
            {
                let provider = provider_label(&a.provider).to_string();
                self.save();
                self.log(
                    Some(&id),
                    tf(
                        "{provider} does not let DriveCraft read \"{folder}\" (for example, \
                       the Personal Vault). DriveCraft does not sync this folder.",
                        &[("provider", &provider), ("folder", &folder)],
                    ),
                );
                self.start_sync(&id);
                return None;
            }
            let err = status["error"].as_str().unwrap_or("unknown error");
            if self.release_stale_lock(&id, pid, err) {
                self.start_sync(&id);
                return None;
            }
            // After a released lock, bisync recovers from its backup lists.
            // Without them (an account that synced only once), it asks for
            // a resync.
            let released = self.runtimes.get(&id).is_some_and(|r| r.lock_released);
            if released
                && err.to_lowercase().contains("must run --resync")
                && let Some(a) = self.settings.account_mut(&id)
                && !a.needs_resync
            {
                a.needs_resync = true;
                self.save();
                self.log(
                    Some(&id),
                    t(
                        "DriveCraft compares all files again (full resync), because the earlier \
                       sync stopped before its end.",
                    )
                    .into(),
                );
                self.start_sync(&id);
                return None;
            }
            // The job error is only "bisync aborted". The cause is in the
            // output of bisync, for example a revoked S3 key.
            if let Some(cause) = critical_error(&status) {
                self.check_sign_in(&id, cause);
            }
            let hint =
                (transfer_limit || transfer_limit_hint(err).is_some()).then_some(TRANSFER_LIMIT);
            let message = match hint {
                Some(hint) => tf("The sync stopped: {reason}", &[("reason", t(hint))]),
                None => tf("The sync failed: {error}", &[("error", err)]),
            };
            self.finish(&id, false, message);
            return None;
        }
        if let Some(r) = self.runtimes.get_mut(&id) {
            r.lock_released = false;
        }
        let before = sync.files_before.clone().filter(|_| phase == Phase::Pre);
        self.report_changes(&mut sync);
        match phase {
            Phase::Pre => {
                if let Some(a) = self.settings.account_mut(&id) {
                    a.needs_resync = false;
                }
                self.apply_pending(&id, before.as_ref());
                self.check_local_folders(&id);
                let resync = self.settings.account(&id).is_some_and(|a| a.needs_resync);
                match self.start_bisync(&mut sync, Phase::Main { resync }) {
                    Ok(()) => Some(sync),
                    Err(e) => {
                        self.end_sync(sync);
                        self.finish(&id, false, format!("{e:#}"));
                        None
                    }
                }
            }
            Phase::Main { resync } => {
                if resync {
                    if let Some(a) = self.settings.account_mut(&id) {
                        a.needs_resync = false;
                    }
                    self.save();
                }
                let changed = sync.changed_count;
                self.end_sync(sync);
                let message = match changed {
                    0 => t("The sync is complete. Nothing changed.").to_string(),
                    n => tn(
                        n,
                        "The sync is complete. {n} file changed.",
                        "The sync is complete. {n} files changed.",
                    ),
                };
                self.finish(&id, true, message);
                None
            }
        }
    }

    /// Switches off the `folders` of an account at once, without a sync
    /// before. They have no files on this computer
    /// (`Account::unpins_to_drop`), so the empty local folders go.
    fn drop_unpins(&mut self, id: &str, folders: &[String]) {
        let Some(a) = self.settings.account_mut(id) else {
            return;
        };
        let results = a.drop_unpins(folders);
        let dir = a.local_dir.clone();
        for (folder, result) in results {
            match result {
                Ok(()) => {
                    self.remove_empty_parents(id, &dir, &folder);
                    self.log(
                        Some(id),
                        tf("\"{folder}\" is now only online.", &[("folder", &folder)]),
                    );
                }
                // The folder still waits for the sync with the old selection.
                Err(e) => self.error(
                    Some(id),
                    tf(
                        "Cannot remove {folder}: {error}",
                        &[
                            ("folder", &dir.join(&folder).display().to_string()),
                            ("error", &e.to_string()),
                        ],
                    ),
                ),
            }
        }
        self.save();
    }

    /// The folders and root files that sync now and that the user switched
    /// off, without the
    /// ones that need the full sync (`Runtime::not_free`).
    fn folders_to_free(&self, id: &str) -> Vec<String> {
        let (Some(a), Some(r)) = (self.settings.account(id), self.runtimes.get(id)) else {
            return Vec::new();
        };
        a.switched_off()
            .filter(|p| !r.not_free.contains(*p))
            .cloned()
            .collect()
    }

    /// Removes the local copies of the folders that the user switched off,
    /// without a full sync before (`free`). Returns true when a check of
    /// their files started: `folders_checked` then goes on.
    fn free_folders(&mut self, id: &str) -> bool {
        let folders = self.folders_to_free(id);
        let Some(a) = self.settings.account(id) else {
            return false;
        };
        let usable = a.local_dir.is_dir()
            && check_local_dir(&a.local_dir, &home(), &self.settings.other_account_dirs(id))
                .is_ok();
        let removed = a.clone().apply_some(&folders);
        if folders.is_empty() || !usable {
            return false;
        }
        if removed
            .iter()
            .any(|r| !is_safe_relative(&r.path) || link_on_path(&a.local_dir, &r.path))
        {
            return false;
        }
        let rules = a.filter_rules(self.settings.download_blocked_files);
        let mut md5 = Settings::filters_file(id).into_os_string();
        md5.push(".md5");
        let stored = fs::read_to_string(md5).ok();
        let good = !a.needs_resync
            && self.runtimes.get(id).is_some_and(|r| !r.lists_unsure)
            && filters_match_last_resync(&rules, stored.as_deref());
        let lists = good
            .then(|| {
                let session = session_name(&a.local_dir, &a.remote_fs());
                free::read_lists(&Settings::bisync_dir(), &session)
            })
            .flatten();
        let keep_lists = lists.is_some();
        let plan = Plan::new(a, removed, lists);
        if plan.is_proved() {
            self.remove_folders(id, &plan, &folders, keep_lists);
            return false;
        }
        let provider = a.provider.clone();
        let rc = Rclone::start(
            &self.binary,
            &Settings::rclone_config_file(),
            &Settings::rclone_cache_dir(),
            &Settings::log_file(),
            &Settings::sync_session_file(id),
            &rclone_env(&self.settings, Some(&provider)),
        )
        .and_then(|rc| {
            let (upload, download) = (self.settings.upload_limit, self.settings.download_limit);
            let parts = self.syncs.len() as u64 + 1;
            set_limits(&rc, upload, download, parts).map(|()| rc)
        });
        let rc = match rc {
            Ok(rc) => rc,
            Err(e) => {
                if let Some(r) = self.runtimes.get_mut(id) {
                    r.last_sync = Some(Instant::now());
                }
                self.finish(id, false, format!("{e:#}"));
                return true;
            }
        };
        self.last_start = Some(Instant::now());
        self.checks += 1;
        let (client, plan, number) = (rc.client(), Arc::new(plan), self.checks);
        self.freeing.push(Freeing {
            account: id.into(),
            number,
            rc,
            plan: plan.clone(),
            keep_lists,
        });
        self.emit.send(Event::SyncProgress {
            account: id.into(),
            text: t("Checking the folders that you switched off…").into(),
            fraction: None,
            current: Vec::new(),
            reading: Vec::new(),
            waiting: 0,
            stopping: false,
        });
        let (tx, account) = (self.self_tx.clone(), id.to_string());
        let names = Settings::dir().join(format!("uploads-{id}.txt"));
        thread::spawn(move || {
            let result = plan.check(&client, &names).map_err(|e| format!("{e:#}"));
            let _ = tx.send(Command::FoldersChecked {
                account,
                number,
                result,
            });
        });
        true
    }

    /// The check of `free_folders` ended.
    fn folders_checked(&mut self, id: &str, number: u64, result: Result<BTreeSet<String>, String>) {
        let Some(i) = self.freeing.iter().position(|f| f.number == number) else {
            return; // The user stopped it.
        };
        let mut check = self.freeing.remove(i);
        check.rc.stop();
        let not_free = match result {
            Ok(folders) => folders,
            Err(e) => {
                if let Some(r) = self.runtimes.get_mut(id) {
                    r.last_sync = Some(Instant::now());
                }
                self.finish(id, false, tf("The sync failed: {error}", &[("error", &e)]));
                return;
            }
        };
        for folder in &not_free {
            self.log(
                Some(id),
                tf(
                    "A file in \"{folder}\" changed on this computer and online. DriveCraft \
                     syncs this folder before it removes the copy.",
                    &[("folder", folder)],
                ),
            );
        }
        // Only the folders that the user did not switch on again.
        let mut free = self.folders_to_free(id);
        free.retain(|p| check.plan.removed.iter().any(|r| r.path == *p) && !not_free.contains(p));
        if let Some(r) = self.runtimes.get_mut(id) {
            r.not_free.extend(not_free);
            r.requested = true;
        }
        // A file that changes all the time must not stop the syncs.
        if !self.remove_folders(id, &check.plan, &free, check.keep_lists)
            && let Some(r) = self.runtimes.get_mut(id)
        {
            r.not_free.extend(free);
        }
    }

    /// Applies the switch-off of `folders` and removes their local copies.
    /// `plan` proved that their files are online. With `keep_lists`, the file
    /// lists of bisync only forget the folders: the next sync is a normal one.
    /// Returns false when nothing changed, because the folders are different
    /// now.
    fn remove_folders(
        &mut self,
        id: &str,
        plan: &Plan,
        folders: &[String],
        keep_lists: bool,
    ) -> bool {
        let blocked = self.settings.download_blocked_files;
        let Some(a) = self.settings.account_mut(id) else {
            return false;
        };
        let old = a.clone();
        let removed = a.apply_some(folders);
        // A file changed after the check, or the selection is different now.
        let same = removed.iter().all(|r| plan.removed.contains(r));
        if removed.is_empty() || !same || !plan.is_current(&removed) {
            *a = old;
            return false;
        }
        // `needs_resync` is on the disk before a file goes. After a crash, a
        // resync deletes nothing online.
        if let Err(e) = self.settings.save() {
            if let Some(a) = self.settings.account_mut(id) {
                *a = old;
            }
            self.error(Some(id), format!("{e:#}"));
            return false;
        }
        for r in &removed {
            match plan.remove(r) {
                Ok(()) => {
                    self.remove_empty_parents(id, &plan.local_dir, &r.path);
                    self.log(
                        Some(id),
                        tf("\"{folder}\" is now only online.", &[("folder", &r.path)]),
                    );
                }
                Err(e) => self.error(
                    Some(id),
                    tf(
                        "Cannot remove {folder}: {error}",
                        &[
                            (
                                "folder",
                                &plan.local_dir.join(&r.path).display().to_string(),
                            ),
                            ("error", &e.to_string()),
                        ],
                    ),
                ),
            }
        }
        if keep_lists && let Some(a) = self.settings.account_mut(id) {
            let session = session_name(&a.local_dir, &a.remote_fs());
            let mut md5 = Settings::filters_file(id).into_os_string();
            md5.push(".md5");
            let kept = free::forget(&Settings::bisync_dir(), &session, a).and_then(|()| {
                let sum = filters_md5(&a.filter_rules(blocked));
                craft_atomic::atomic_write(Path::new(&md5), sum.as_bytes())?;
                Ok(())
            });
            // Without the lists, the next sync compares all files again.
            a.needs_resync = kept.is_err();
        }
        self.save();
        self.emit.send(Event::Settings(self.settings.clone()));
        self.check_local_folders(id);
        true
    }

    /// Applies the switch changes of an account. The local copies of
    /// folders that no longer sync are deleted. A successful sync ran
    /// before this, so the files are also online. `before` has the local
    /// files at the start of that sync: a folder with a change since then
    /// waits for the next sync, because the change can be only here.
    fn apply_pending(&mut self, id: &str, before: Option<&Snapshot>) {
        let Some(a) = self.settings.account_mut(id) else {
            return;
        };
        let changed: Vec<String> = match before {
            Some(before) => {
                let changes = diff(
                    before,
                    &take_files(a),
                    ChangeKind::Uploaded,
                    ChangeKind::DeletedHere,
                );
                let changed = |path: &str| {
                    let path = nfc(path);
                    let folder = format!("{path}/");
                    changes.iter().any(|c| {
                        let file = nfc(&c.path);
                        c.kind == ChangeKind::Uploaded
                            && (file == path || file.starts_with(&folder))
                    })
                };
                a.pending_unpin
                    .iter()
                    .chain(&a.pending_files_off)
                    .filter(|p| changed(p))
                    .cloned()
                    .collect()
            }
            None => Vec::new(),
        };
        let waiting = a.take_pending(&changed);
        let removed = a.apply_pending();
        a.put_back(waiting);
        let dir = a.local_dir.clone();
        let removed: Vec<(Removed, Vec<PathBuf>)> = removed
            .into_iter()
            .map(|r| {
                let copies = match r.file {
                    true => a.local_file_forms(&r.path).collect(),
                    false => Vec::new(),
                };
                (r, copies)
            })
            .collect();
        for (Removed { path, stays, file }, copies) in removed {
            if !is_safe_relative(&path) {
                continue;
            }
            let local = dir.join(&path);
            if !copies.is_empty() || (!file && local.exists()) {
                let result = match file {
                    // Two forms can be one file: the second one is gone then.
                    true => copies.iter().try_for_each(|c| match fs::remove_file(c) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        other => other,
                    }),
                    false => remove_except(&dir, &path, &stays),
                };
                match result {
                    Ok(()) => {
                        self.remove_empty_parents(id, &dir, &path);
                        self.log(
                            Some(id),
                            tf("\"{folder}\" is now only online.", &[("folder", &path)]),
                        );
                    }
                    Err(e) => self.error(
                        Some(id),
                        tf(
                            "Cannot remove {folder}: {error}",
                            &[
                                ("folder", &local.display().to_string()),
                                ("error", &e.to_string()),
                            ],
                        ),
                    ),
                }
            }
        }
        self.save();
    }

    /// `remove_empty_parents`, but not in a folder that syncs.
    fn remove_empty_parents(&self, id: &str, dir: &Path, path: &str) {
        let in_synced = path
            .rsplit_once('/')
            .zip(self.settings.account(id))
            .is_some_and(|((parent, _), a)| a.keeps(parent));
        if !in_synced {
            remove_empty_parents(dir, path);
        }
    }

    // ----- file changes -----

    /// Reports the files that the running job copied since the last call,
    /// and the files that it could not copy. rclone names the source and the
    /// destination of each copy, so the direction is known. Deletes come
    /// only from the file lists, in `report_changes`.
    fn report_transfers(&mut self, sync: &mut RunningSync) {
        let id = sync.account.clone();
        let Ok(v) = sync.rc.call(
            "core/transferred",
            json!({ "group": format!("job/{}", sync.job) }),
        ) else {
            return;
        };
        let remote = self
            .settings
            .account(&id)
            .map(Account::remote_fs)
            .unwrap_or_default();
        let live = live_transfers(&v, &remote, &mut sync.live_seen);
        let reading = compared(&v);
        if !reading.is_empty() {
            sync.reading = reading;
        }
        sync.meter.finished(live.uploaded, live.downloaded);
        let mut failed = Vec::new();
        let time = now();
        let mut messages = Vec::new();
        let mut errors = Vec::new();
        let mut settings_changed = false;
        let download_blocked = self.settings.download_blocked_files;
        let Some(account) = self.settings.accounts.iter_mut().find(|a| a.id == id) else {
            return;
        };
        let provider = provider_label(&account.provider).to_string();
        for (name, err, kind) in live.errors {
            // The user stopped the sync: the file is not a problem.
            if sync.stopping.is_some() && err.contains("context canceled") {
                continue;
            }
            failed.push(HistoryEntry {
                account: id.clone(),
                path: name.clone(),
                kind,
                error: Some(err.clone()),
                time,
            });
            if is_blocked_error(&err) {
                // Reported once. Later syncs skip the file (filter rules).
                if account.blocked_files.insert(name.clone()) {
                    sync.newly_blocked += 1;
                    settings_changed = true;
                    messages.push(tf(
                        "{provider} blocks \"{file}\": it marks the file as infected with a \
                         virus. DriveCraft skips this file. To download blocked files, turn on \
                         \"Download blocked files\" in Settings.",
                        &[("provider", &provider), ("file", &name)],
                    ));
                }
            } else if account.provider == "iclouddrive" && is_package_error(&err) {
                // Always skipped, also by later syncs (filter rules).
                if account.skipped_files.insert(name.clone()) {
                    sync.newly_blocked += 1;
                    settings_changed = true;
                    messages.push(tf(
                        "iCloud gives \"{file}\" only as an archive: it is a macOS package, for \
                         example a GarageBand or Logic project. DriveCraft skips it. It stays \
                         in iCloud.",
                        &[("file", &name)],
                    ));
                }
            } else if let Some(hint) = transfer_limit_hint(&err) {
                if !sync.transfer_limit {
                    sync.transfer_limit = true;
                    errors.push(tf(
                        "Cannot copy \"{file}\": {reason}",
                        &[("file", &name), ("reason", t(hint))],
                    ));
                }
            } else if sync.live_errors.insert(name.clone()) {
                errors.push(tf(
                    "Cannot sync \"{file}\": {error}",
                    &[("file", &name), ("error", &err)],
                ));
            }
        }
        // A blocked file that downloads now (the switch is on) is not
        // blocked any more.
        if download_blocked {
            for c in &live.changes {
                settings_changed |= account.blocked_files.remove(&c.path);
            }
        }
        let mut changes: Vec<FileChange> = live
            .changes
            .into_iter()
            .filter(|c| sync.live_paths.insert(nfc(&c.path)))
            .collect();
        mark_conflicts(&mut changes, &mut sync.conflicts);
        sync.changed_count += changes.len();
        for m in messages {
            self.log(Some(&id), m);
        }
        for e in errors {
            self.error(Some(&id), e);
        }
        if settings_changed {
            self.save();
        }
        if !failed.is_empty() {
            self.history.add(failed);
            self.send_history();
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        self.files_changed(&id, changes);
    }

    /// Reports the files that the finished job changed, and keeps the new
    /// list for the next sync.
    fn report_changes(&mut self, sync: &mut RunningSync) {
        let id = sync.account.clone();
        let Some(before) = sync.files_before.take() else {
            return;
        };
        let Some(account) = self.settings.account(&id) else {
            return;
        };
        let after = take_files(account);
        let Some(runtime) = self.runtimes.get_mut(&id) else {
            return;
        };
        let mut changes = Vec::new();
        // The local changes since the last sync. Only the first job of a
        // sync reports all of them. A later job has a new folder selection:
        // it reports only the local files that the new selection added,
        // because they upload. The files of a folder that no longer syncs
        // are not "deleted online".
        if let Some(last) = &runtime.last_files
            && last.matches(&before.remote, &before.local_dir)
        {
            if sync.uploads_reported {
                changes.extend(added(last, &before, ChangeKind::Uploaded));
            } else {
                // A folder that `drop_unpins` switched off before this job
                // is not in `before`. Its files were not deleted online:
                // the folder no longer syncs.
                changes.extend(
                    diff(
                        last,
                        &before,
                        ChangeKind::Uploaded,
                        ChangeKind::DeletedOnline,
                    )
                    .into_iter()
                    .filter(|c| {
                        c.kind != ChangeKind::DeletedOnline || account.is_synced_path(&c.path)
                    }),
                );
            }
        }
        sync.uploads_reported = true;
        changes.extend(diff(
            &before,
            &after,
            ChangeKind::Downloaded,
            ChangeKind::DeletedHere,
        ));
        // The copies that `report_transfers` reported already.
        changes.retain(|c| {
            matches!(c.kind, ChangeKind::DeletedHere | ChangeKind::DeletedOnline)
                || !sync.live_paths.contains(&nfc(&c.path))
        });
        mark_conflicts(&mut changes, &mut sync.conflicts);
        sync.changed_count += changes.len();
        let saved = after.save(&Settings::snapshot_file(&id));
        runtime.last_files = Some(after);
        if let Err(e) = saved {
            self.error(
                Some(&id),
                tf(
                    "Cannot save the file list: {error}",
                    &[("error", &format!("{e:#}"))],
                ),
            );
        }
        self.files_changed(&id, changes);
    }

    /// The account or its folder changed, so the old file list is not valid.
    fn forget_files(&mut self, id: &str) {
        if let Some(r) = self.runtimes.get_mut(id) {
            r.last_files = None;
        }
        let _ = fs::remove_file(Settings::snapshot_file(id));
    }

    // ----- helpers -----

    fn finish(&mut self, id: &str, ok: bool, message: String) {
        if let Some(r) = self.runtimes.get_mut(id) {
            r.last_ok = ok;
            // A successful sync owned the session, so no lost job runs.
            r.job_lost &= !ok;
            r.lists_unsure &= !ok;
            if ok {
                r.not_free.clear();
            }
        }
        if !ok {
            self.check_sign_in(id, &message);
            self.check_sftp_sign_in(id, &message);
        }
        self.emit.send(Event::SyncFinished {
            account: id.to_string(),
            ok,
            message,
        });
        self.emit.send(Event::Settings(self.settings.clone()));
        if self.removing.as_deref() == Some(id) {
            self.removing = None;
            let seen = std::mem::take(&mut self.removing_seen);
            let name = self
                .settings
                .account(id)
                .map(|a| a.name.clone())
                .unwrap_or_default();
            if ok {
                self.report(|s| s.remove_account(id, true, &seen));
                return;
            }
            self.error(
                Some(id),
                tf(
                    "DriveCraft did not sign out of \"{name}\", because the last sync \
                     failed. The account and its folder stay.",
                    &[("name", &name)],
                ),
            );
        }
        if ok {
            self.refresh_about(id);
        }
        self.check_local_folders(id);
    }

    fn check_all_local_folders(&mut self) {
        self.last_folder_check = Instant::now();
        let ids: Vec<String> = self
            .settings
            .accounts
            .iter()
            .map(|a| a.id.clone())
            // A sync makes new folders: `finish` looks at its end.
            .filter(|id| !self.syncs(id))
            .collect();
        for id in ids {
            self.check_local_folders(&id);
        }
    }

    /// Finds the top-level local folders of an account that do not sync,
    /// and sends them to the UI when the list changes. Each new folder gets
    /// one log entry.
    fn check_local_folders(&mut self, id: &str) {
        let Some(a) = self.settings.account_mut(id) else {
            return;
        };
        let pruned = a.prune_local_only();
        let found = a.new_local_folders();
        if pruned {
            self.save();
        }
        let Some(r) = self.runtimes.get_mut(id) else {
            return;
        };
        if r.new_folders.as_ref() == Some(&found) {
            return;
        }
        let shown = r.new_folders.replace(found.clone()).unwrap_or_default();
        for name in found.iter().filter(|n| !shown.contains(n)) {
            self.log(
                Some(id),
                tf(
                    "\"{name}\" is a new folder on this computer. It does not sync until \
                     you select it in Overview.",
                    &[("name", name)],
                ),
            );
        }
        self.emit.send(Event::NewLocalFolders {
            account: id.to_string(),
            names: found,
        });
    }

    fn save(&mut self) {
        if let Err(e) = self.settings.save() {
            self.error(
                None,
                tf(
                    "Cannot save the settings: {error}",
                    &[("error", &format!("{e:#}"))],
                ),
            );
        }
        #[cfg(target_os = "macos")]
        self.report(|s| s.update_finder());
        self.emit.send(Event::Settings(self.settings.clone()));
    }

    #[cfg(target_os = "macos")]
    fn start_finder(&mut self, group: &Path) -> Result<()> {
        let emit = self.emit.clone();
        let finder = crate::ondemand::OnDemand::start(group, self.rc.client(), move |report| {
            emit.send(Event::Finder(report));
        })
        .with_context(|| t("cannot show your files in Finder"))?;
        self.finder = Some(finder);
        // An account of an older version that still waits for its first sync.
        let waiting: Vec<String> = self
            .settings
            .accounts
            .iter()
            .filter(|a| a.awaiting_selection && a.local_sync && self.starts_on_demand(&a.id))
            .map(|a| a.id.clone())
            .collect();
        for id in &waiting {
            self.start_on_demand(id);
        }
        if !waiting.is_empty() {
            self.save();
        }
        self.update_finder()?;
        self.emit.send(Event::FinderReady);
        Ok(())
    }

    /// Gives the accounts to the server of the Finder extension.
    #[cfg(target_os = "macos")]
    fn update_finder(&mut self) -> Result<()> {
        match &self.finder {
            Some(finder) => {
                finder.set_idle_days(match self.settings.free_unused {
                    true => self.settings.free_unused_days,
                    false => 0,
                });
                finder
                    .set_accounts(&self.settings.accounts)
                    .with_context(|| t("cannot show your files in Finder"))
            }
            None => Ok(()),
        }
    }

    fn report(&mut self, f: impl FnOnce(&mut Self) -> Result<()>) {
        if let Err(e) = f(self) {
            self.error(None, format!("{e:#}"));
        }
    }

    fn log(&self, account: Option<&str>, text: String) {
        self.emit.send(Event::Log {
            account: account.map(String::from),
            text,
        });
    }

    fn error(&self, account: Option<&str>, text: String) {
        self.emit.send(Event::Error {
            account: account.map(String::from),
            text,
        });
    }
}

/// The folders in a folder of an account, sorted.
fn list_folders(rc: &Client, account: &Account, path: &str) -> Result<Vec<String>> {
    Ok(list(rc, account, path, json!({ "dirsOnly": true }))?.folders)
}

/// The folders and the files in a folder of an account. Without the times:
/// S3 needs one request for each file to read them.
fn list_entries(rc: &Client, account: &Account, path: &str) -> Result<DirList> {
    let opt = json!({ "noModTime": true, "noMimeType": true });
    list(rc, account, path, opt)
}

fn list(rc: &Client, account: &Account, path: &str, opt: Value) -> Result<DirList> {
    let v = rc.call(
        "operations/list",
        json!({ "fs": account.remote_fs(), "remote": path, "opt": opt }),
    )?;
    // The SSH keys of an SFTP server never sync (`sftp::private_folders`).
    let private = match path {
        "" => crate::providers::provider(&account.provider)
            .map_or(&[][..], |p| crate::sftp::private_folders(p.backend)),
        _ => &[],
    };
    Ok(dir_list(&v, private))
}

/// Reads an answer of `operations/list`, without the folders `private`.
fn dir_list(answer: &Value, private: &[&str]) -> DirList {
    let mut out = DirList::default();
    for e in answer["list"].as_array().into_iter().flatten() {
        let Some(name) = e["Name"].as_str() else {
            continue;
        };
        if e["IsDir"].as_bool() == Some(true) {
            if !private.contains(&name) {
                out.folders.push(name.to_string());
            }
        } else {
            out.files.push(RemoteFile {
                name: name.to_string(),
                // rclone gives -1 for an unknown size.
                size: e["Size"].as_u64(),
            });
        }
    }
    out.folders.sort_by_key(|n| n.to_lowercase());
    out.files.sort_by_key(|f| f.name.to_lowercase());
    out
}

/// Removes the folder `path` of `dir`, but not the folders `stays` in it.
fn remove_except(dir: &Path, path: &str, stays: &[String]) -> std::io::Result<()> {
    let folder = dir.join(path);
    let name = nfc(path);
    let stays_here = |s: &String| nfc(s) == name;
    let stays_inside = |s: &String| nfc(s).starts_with(&format!("{name}/"));
    if stays.iter().any(stays_here) {
        return Ok(());
    }
    if !stays.iter().any(stays_inside) {
        return fs::remove_dir_all(&folder);
    }
    for entry in fs::read_dir(&folder)? {
        let entry = entry?;
        // Links are not followed.
        if !entry.file_type()?.is_dir() {
            fs::remove_file(entry.path())?;
            continue;
        }
        match entry.file_name().to_str() {
            Some(name) => remove_except(dir, &format!("{path}/{name}"), stays)?,
            None => fs::remove_dir_all(entry.path())?,
        }
    }
    // It fails when a folder of `stays` is in it.
    let _ = fs::remove_dir(&folder);
    Ok(())
}

/// Removes the empty folders around a folder that no longer syncs: for
/// "Docs/2026/Work", "Docs/2026" and "Docs". Else DriveCraft asks if "Docs"
/// is a new folder. The next sync is a resync, so nothing goes online.
fn remove_empty_parents(dir: &Path, path: &str) {
    let is_link = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    let parents: Vec<&Path> = Path::new(path)
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    if !is_safe_relative(path) || parents.iter().any(|p| is_link(&dir.join(p))) {
        return;
    }
    for parent in parents {
        let parent = dir.join(parent);
        // Finder leaves this file in each folder that it shows.
        let only_junk = fs::read_dir(&parent).is_ok_and(|entries| {
            entries
                .flatten()
                .all(|e| e.file_name().to_str() == Some(".DS_Store"))
        });
        if only_junk {
            let _ = fs::remove_file(parent.join(".DS_Store"));
        }
        // It fails for a folder that is not empty.
        if fs::remove_dir(&parent).is_err() {
            return;
        }
    }
}

/// Gives an rclone its part of the speed limits (0: no limit).
fn set_limits(rc: &Rclone, upload: u64, download: u64, parts: u64) -> Result<()> {
    let part = |limit: u64| match limit {
        0 => 0,
        limit => (limit / parts).max(1),
    };
    rc.call(
        "core/bwlimit",
        json!({ "rate": limit_rate(part(upload), part(download)) }),
    )
    .with_context(|| t("Cannot change the speed limit"))?;
    Ok(())
}

/// Stops the syncs that an earlier DriveCraft left running (a crash). Each
/// one has an rclone with its own session file.
fn stop_old_syncs() {
    for entry in fs::read_dir(Settings::dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(Settings::SYNC_SESSION) && name.ends_with(".json") {
            crate::rclone::stop_previous(&entry.path());
        }
    }
}

/// Moves a file or folder to the Trash (the Recycle Bin on Windows).
fn move_to_trash(path: &Path) -> Result<()> {
    if cfg!(target_os = "linux") && crate::flatpak::is_sandboxed() {
        return crate::flatpak::trash(path);
    }
    #[allow(unused_mut)]
    let mut ctx = trash::TrashContext::default();
    // The default asks Finder through AppleScript, and macOS then asks the
    // user for a permission. NSFileManager needs no permission.
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        ctx.set_delete_method(DeleteMethod::NsFileManager);
    }
    ctx.delete(path)?;
    Ok(())
}

/// The synced local files of an account.
fn take_files(a: &Account) -> Snapshot {
    Snapshot::take(&a.id, &a.local_dir, |rel| a.is_synced_path(rel))
}

/// Before DriveCraft had its own rclone configuration file, the accounts
/// were in the default rclone file. On the first start with the new file,
/// this copies the accounts into it. The default file does not change.
/// Returns the names of the copied accounts.
fn copy_old_accounts(binary: &Path, settings: &Settings, config: &Path) -> Vec<String> {
    if config.exists() || settings.accounts.is_empty() {
        return Vec::new();
    }
    let Some(text) = default_config_file(binary).and_then(|f| fs::read_to_string(f).ok()) else {
        return Vec::new();
    };
    let mut out = String::new();
    let mut names = Vec::new();
    for a in &settings.accounts {
        if let Some(section) = config_section(&text, &a.id) {
            out.push_str(&section);
            names.push(a.name.clone());
        }
    }
    if names.is_empty() || write_private(config, out.as_bytes()).is_err() {
        return Vec::new();
    }
    names
}

/// The open analysis of the disk. Without one, DriveCraft reads no sizes.
#[derive(Clone, Default)]
struct Analysis {
    report: Arc<Mutex<Option<Arc<crate::disk::Report>>>>,
    /// The switch that stops the analysis that runs.
    running: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

impl Analysis {
    /// False when no analysis runs.
    fn stop(&self) -> bool {
        let running = guard(&self.running).take();
        if let Some(stop) = &running {
            stop.store(true, Ordering::Relaxed);
        }
        running.is_some()
    }
}

fn guard<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// A folder that syncs, at any depth. A folder that is not on this computer
/// yet has no files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderSize {
    pub path: String,
    pub files: u64,
    pub bytes: u64,
}

/// The folders of `files`, and the selected folders of the account.
fn folder_sizes(a: &Account, files: &Snapshot) -> Vec<FolderSize> {
    let mut sizes: std::collections::BTreeMap<&str, (u64, u64)> = Default::default();
    let parents = |path| std::iter::successors(Some(path), |p: &&str| Some(p.rsplit_once('/')?.0));
    for path in &a.pinned {
        for folder in parents(path.as_str()) {
            sizes.entry(folder).or_default();
        }
    }
    for (path, bytes) in files.sizes() {
        for folder in parents(path).skip(1) {
            let size = sizes.entry(folder).or_default();
            size.0 += 1;
            size.1 += bytes;
        }
    }
    sizes
        .into_iter()
        .map(|(path, (files, bytes))| FolderSize {
            path: path.to_string(),
            files,
            bytes,
        })
        .collect()
}

/// The last files that rclone compared, the newest first, from an answer of
/// `core/transferred`. It has them while bisync reads the folders, too.
fn compared(v: &Value) -> Vec<String> {
    let mut files: Vec<(&str, &str)> = v["transferred"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["checked"].as_bool().unwrap_or(false))
        .filter_map(|t| Some((t["completed_at"].as_str()?, t["name"].as_str()?)))
        .collect();
    files.sort_by(|a, b| b.0.cmp(a.0));
    let mut out: Vec<String> = Vec::new();
    for (_, name) in files {
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
        if out.len() == COMPARED_FILES {
            break;
        }
    }
    out
}

/// The number of files in `Event::SyncProgress::reading`.
const COMPARED_FILES: usize = 4;

/// A file that is transferring now.
#[derive(Debug, Clone, PartialEq)]
pub struct Transfer {
    /// `Downloaded` for a download, `Uploaded` for an upload.
    pub kind: ChangeKind,
    pub path: String,
    /// Done, from 0 to 1, when rclone knows it.
    pub fraction: Option<f32>,
}

/// The line of the cause in the output of a bisync job that stopped
/// ("Bisync critical error: …"), if any.
fn critical_error(status: &Value) -> Option<&str> {
    status["output"]["output"]
        .as_str()?
        .lines()
        .find(|l| l.contains("Bisync critical error:"))
}

/// The error of OneDrive when rclone lists the Personal Vault (rclone issue
/// #8736), for example "couldn't list files: invalidRequest:
/// invalidResourceId: ObjectHandle is Invalid".
const VAULT_ERROR: &str = "invalidResourceId: ObjectHandle is Invalid";

/// The total time of the vault check at the sign-in (`unlistable_folders`).
/// A large folder needs many pages, and the sign-in waits.
const UNLISTABLE_CHECK_TIME: Duration = Duration::from_secs(15);

/// The top-level folder that stopped a failed bisync because OneDrive
/// does not let rclone list it: the Personal Vault (rclone issue #8736).
/// Its name depends on the language of the account, so DriveCraft reads it
/// from the output, for example
/// "ERROR : Personal Vault: error reading source directory: couldn't list
/// files: invalidRequest: invalidResourceId: ObjectHandle is Invalid".
/// A folder in a folder gives None: the user decides about its parent.
fn unreadable_folder(status: &Value) -> Option<String> {
    status["output"]["output"]
        .as_str()?
        .lines()
        .find_map(|line| {
            if !line.contains(VAULT_ERROR) {
                return None;
            }
            let (_, rest) = line.split_once("ERROR : ")?;
            let (folder, _) = rest
                .split_once(": error reading source directory:")
                .or_else(|| rest.split_once(": error listing:"))?;
            let ok = is_safe_relative(folder) && !folder.contains('/');
            ok.then(|| folder.to_string())
        })
}

/// True when rclone's name of a remote (`srcFs` of a transfer, without a
/// slash at the end) is `remote_fs` (`Account::remote_fs`, maybe with one).
/// With options of its own, rclone adds their hash to the name, for example
/// "onedrive{7tn_C}:/".
fn same_fs(name: Option<&str>, remote_fs: &str) -> bool {
    let Some(name) = name else {
        return false;
    };
    let plain = name.split_once(':').and_then(|(remote, path)| {
        let (remote, _) = remote.strip_suffix('}')?.split_once('{')?;
        Some(format!("{remote}:{path}"))
    });
    let name = plain.as_deref().unwrap_or(name);
    name.trim_end_matches('/') == remote_fs.trim_end_matches('/')
}

/// `Downloaded` for a transfer from `remote_fs`, else `Uploaded`.
fn direction(transfer: &Value, remote_fs: &str) -> ChangeKind {
    if same_fs(transfer["srcFs"].as_str(), remote_fs) {
        ChangeKind::Downloaded
    } else {
        ChangeKind::Uploaded
    }
}

/// The bytes that one transfer moved: (uploaded, downloaded). A read of a
/// local file that only compares the content uploads nothing.
fn transfer_bytes(transfer: &Value, remote_fs: &str) -> (u64, u64) {
    let bytes = transfer["bytes"].as_u64().unwrap_or(0);
    match direction(transfer, remote_fs) {
        ChangeKind::Downloaded => (0, bytes),
        _ if same_fs(transfer["dstFs"].as_str(), remote_fs) => (bytes, 0),
        _ => (0, 0),
    }
}

/// The bytes of the transfers that run now, from an rclone `core/stats`
/// answer: (uploaded, downloaded).
fn running_bytes(stats: &Value, remote_fs: &str) -> (u64, u64) {
    stats["transferring"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| transfer_bytes(t, remote_fs))
        .fold((0, 0), |sum, b| (sum.0 + b.0, sum.1 + b.1))
}

/// The value of rclone's `core/bwlimit` for the speed limits in bytes per
/// second: "upload:download".
fn limit_rate(upload: u64, download: u64) -> String {
    let rate = |limit: u64| match limit {
        0 => "off".to_string(),
        n => format!("{n}B"),
    };
    format!("{}:{}", rate(upload), rate(download))
}

/// The time now, in seconds since 1970.
fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// The copies and the failed copies in an rclone `core/transferred` answer.
#[derive(Debug, Default, PartialEq)]
struct LiveTransfers {
    changes: Vec<FileChange>,
    /// The path, the rclone error, and the direction of each failed copy.
    errors: Vec<(String, String, ChangeKind)>,
    /// The bytes that these transfers moved over the network.
    uploaded: u64,
    downloaded: u64,
}

/// Reads the transfers that are not in `seen`, and adds them to it. A copy
/// from `remote_fs` (for example "onedrive:") is a download.
fn live_transfers(v: &Value, remote_fs: &str, seen: &mut HashSet<String>) -> LiveTransfers {
    let mut out = LiveTransfers::default();
    for t in v["transferred"].as_array().into_iter().flatten() {
        // `checked` entries compare files; they copy nothing.
        if t["checked"].as_bool().unwrap_or(false) {
            continue;
        }
        let Some(name) = t["name"].as_str() else {
            continue;
        };
        let key = format!("{}|{}|{}", t["group"], name, t["started_at"]);
        if !seen.insert(key) {
            continue;
        }
        let (up, down) = transfer_bytes(t, remote_fs);
        out.uploaded += up;
        out.downloaded += down;
        let kind = direction(t, remote_fs);
        let error = t["error"].as_str().unwrap_or_default();
        if !error.is_empty() {
            out.errors.push((name.to_string(), error.to_string(), kind));
            continue;
        }
        // A read that only compares the content has no destination: bisync
        // reads both versions when a hash is missing (Nextcloud has no hash
        // for a file that a different client uploaded without one). It
        // copies nothing.
        if t["dstFs"].as_str().is_none_or(str::is_empty) {
            continue;
        }
        out.changes.push(FileChange {
            kind,
            path: name.to_string(),
        });
    }
    out
}

/// True when the provider refuses a download because it marks the file as
/// infected (OneDrive `malwareDetected`, Google Drive
/// `cannotDownloadAbusiveFile`).
fn is_blocked_error(error: &str) -> bool {
    error.contains("malwareDetected") || error.contains("cannotDownloadAbusiveFile")
}

/// A clear text for a provider that stopped the transfers because the
/// transfer limit of the account is used up (MEGA: HTTP 509).
fn transfer_limit_hint(error: &str) -> Option<&'static str> {
    error
        .contains("509 Bandwidth Limit Exceeded")
        .then_some(TRANSFER_LIMIT)
}

/// English: the messages translate it (`t`).
const TRANSFER_LIMIT: &str = later(
    "the provider stopped the download, because the transfer limit of \
     your account is used up. A free MEGA account gets more transfer after some hours. \
     DriveCraft tries again at each sync, and continues where it stopped.",
);

/// Moves the bisync files of the accounts from `<system cache folder>/rclone/bisync`
/// into `Settings::bisync_dir`, which it creates, so this runs only once.
fn move_listings_from_rclone_cache(settings: &Settings) -> Result<usize> {
    let new = Settings::bisync_dir();
    fs::create_dir_all(&new)?;
    let Some(cache) = dirs::cache_dir() else {
        return Ok(0);
    };
    let sessions: Vec<String> = settings
        .accounts
        .iter()
        .map(|a| session_name(&a.local_dir, &a.remote_fs()))
        .collect();
    Ok(move_old_listings(
        &cache.join("rclone").join("bisync"),
        &new,
        &sessions,
    ))
}

/// The lock file in a bisync error "prior lock file found: <path>". Only a
/// `.lck` file in a `bisync` folder.
fn stale_lock_path(error: &str) -> Option<PathBuf> {
    let (_, rest) = error.split_once("prior lock file found:")?;
    let path = PathBuf::from(rest.lines().next()?.trim());
    let in_bisync = path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == "bisync");
    (path.is_absolute() && in_bisync && path.extension().is_some_and(|e| e == "lck"))
        .then_some(path)
}

/// True when the process `pid` runs. On Windows, DriveCraft cannot ask
/// without a console window, and a lock of an earlier rclone of DriveCraft
/// is stale anyway (DriveCraft stops its old rclone at each start).
fn process_runs(pid: u32) -> bool {
    if cfg!(unix) {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    } else {
        false
    }
}

/// The error of a macOS package in iCloud Drive: the download (an archive)
/// has a different size than the listed file.
fn is_package_error(error: &str) -> bool {
    error.contains("corrupted on transfer: sizes differ")
}

/// True for a sign-in that can continue to `find_drives` after a config
/// error of rclone when the remote has its token: a new OneDrive account
/// that the user did not cancel (`token_survived`).
fn may_find_drive_after_error(provider: &str, again: bool, stopped: bool) -> bool {
    provider == "onedrive" && !again && !stopped
}

/// True when the rclone remote (the answer of `config/get`) has a drive.
/// rclone writes `drive_id` only after it checks the drive.
fn has_drive(remote: &Value) -> bool {
    remote["drive_id"].as_str().is_some_and(|id| !id.is_empty())
}

/// A sign-in that takes longer stops. Without a limit, a hanging rclone
/// (for example behind a proxy) shows "Finish the sign-in" forever.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// rclone can exit with success after a config error. If rclone still
/// runs this long after an error, DriveCraft stops it.
const CONFIG_ERROR_GRACE: Duration = Duration::from_secs(10);

/// Waits for `rclone config create` or `config reconnect`. Its log goes
/// to `log`, so the error text points there. `stop` (the user cancels)
/// stops rclone. A config error on its stdout (`config_errors`) stops
/// rclone when the same error comes again (the loop of rclone), or when
/// rclone still runs `CONFIG_ERROR_GRACE` after the error.
fn wait_for_sign_in(
    mut child: std::process::Child,
    limit: Duration,
    stop: &AtomicBool,
    log: &Path,
) -> Result<(), String> {
    let errors = child.stdout.take().map(config_errors);
    let start = Instant::now();
    // The first config error, and when it came.
    let mut first: Option<(String, Instant)> = None;
    let error = 'wait: loop {
        if stop.load(Ordering::Relaxed) {
            break t("You stopped the sign-in.").to_string();
        }
        for error in errors.iter().flat_map(|e| e.try_iter()) {
            match &first {
                None => first = Some((error, Instant::now())),
                Some((seen, _)) if short_error(seen) == short_error(&error) => {
                    break 'wait config_error(seen, log);
                }
                Some(_) => {}
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // rclone has ended, so its stdout closes, and the reader
                // sends its last error at once.
                let error = first.map(|(e, _)| e).or_else(|| {
                    errors
                        .as_ref()
                        .and_then(|e| e.recv_timeout(Duration::from_secs(2)).ok())
                });
                if status.success() {
                    if let Some(error) = error {
                        log_config_error(log, "NOTICE", "the sign-in finished after", &error);
                    }
                    return Ok(());
                }
                return Err(match error {
                    Some(error) => config_error(&error, log),
                    None => tf(
                        "rclone could not finish the sign-in. The details are in {file}.",
                        &[("file", &log.display().to_string())],
                    ),
                });
            }
            Ok(None)
                if let Some((error, at)) = &first
                    && at.elapsed() > CONFIG_ERROR_GRACE =>
            {
                break config_error(error, log);
            }
            Ok(None) if start.elapsed() > limit => {
                break tnf(
                    (limit.as_secs() / 60) as usize,
                    "The sign-in did not finish in {n} minute. A proxy server or a firewall can block rclone. The details are in {file}.",
                    "The sign-in did not finish in {n} minutes. A proxy server or a firewall can block rclone. The details are in {file}.",
                    &[("file", &log.display().to_string())],
                );
            }
            Ok(None) => thread::sleep(Duration::from_millis(500)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    Err(error)
}

/// Adds a config error to the log, and gives the text for the UI.
fn config_error(error: &str, log: &Path) -> String {
    log_config_error(log, "ERROR", "the sign-in stopped at", error);
    tf(
        "rclone stopped at this error: \"{error}\". The details are in {file}.",
        &[
            ("error", &short_error(error)),
            ("file", &log.display().to_string()),
        ],
    )
}

/// Sends each block of text that rclone writes to stdout. Without a
/// terminal, rclone writes only config errors there, each with an empty
/// line after it. The reader reads bytes, because an error can be in an
/// encoding that is not UTF-8.
fn config_errors(stdout: impl std::io::Read + Send + 'static) -> Receiver<String> {
    use std::io::BufRead;
    let (tx, rx) = channel();
    thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout);
        let mut block: Vec<String> = Vec::new();
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            let end = !matches!(reader.read_until(b'\n', &mut bytes), Ok(n) if n > 0);
            let line = String::from_utf8_lossy(&bytes);
            let line = line.trim_end();
            if !line.is_empty() {
                block.push(line.to_string());
            }
            if (line.is_empty() || end) && !block.is_empty() {
                if tx.send(block.join("\n")).is_err() {
                    break;
                }
                block.clear();
            }
            if end {
                break;
            }
        }
    });
    rx
}

/// The first line of an rclone config error, short enough for the UI,
/// without the answer of the provider (often a long JSON text).
fn short_error(error: &str) -> String {
    const MAX: usize = 200;
    let line = error.lines().next().unwrap_or_default();
    let line = line
        .split(" returned body:")
        .next()
        .unwrap_or_default()
        .trim();
    match line.char_indices().nth(MAX) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_string(),
    }
}

/// Adds the full error to the log file. rclone writes these errors only to
/// stdout, so its log does not show them. The first line has the time and
/// the level in the format of rclone, so it sorts with the rclone lines.
fn log_config_error(log: &Path, level: &str, what: &str, error: &str) {
    use std::io::Write;
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(log) {
        let time = jiff::ZonedDateTime::now().strftime("%Y/%m/%d %H:%M:%S");
        let _ = writeln!(
            file,
            "{time} {level:<6}: DriveCraft: {what} an rclone config error:\n{error}"
        );
    }
}

/// The rclone options that come from the settings, as environment
/// variables. One switch covers each provider that can block files.
/// The rclone options of the settings: for the sync of an account of this
/// provider, or (None) for the rclone that all accounts use.
fn rclone_env(settings: &Settings, provider: Option<&str>) -> Vec<(&'static str, String)> {
    // An option of the backend: rclone ignores it in the `_config` of a job.
    let mut env = vec![(
        "RCLONE_ONEDRIVE_CHUNK_SIZE",
        settings.perf.onedrive_chunk_size.clone(),
    )];
    // With HTTP/2, all the streams of a download share one connection, and
    // OneDrive sends only 1 to 2 MB/s on each connection. Without it, 8
    // streams gave 9.5 MB/s instead of 1.6 (measured in December 2026).
    // The option is for the whole rclone, so only with a OneDrive account.
    let onedrive = match provider {
        Some(provider) => provider == "onedrive",
        None => settings.accounts.iter().any(|a| a.provider == "onedrive"),
    };
    if onedrive {
        env.push(("RCLONE_DISABLE_HTTP2", "true".into()));
        // Without a limit, a large sync worked for 2 minutes, and then
        // OneDrive refused all requests for 5 to 6 minutes, again and again
        // (11,000 files, December 2026). rclone sleeps in that time and
        // shows nothing. Microsoft gives 3,000 requests in 5 minutes for
        // each user of SharePoint: the burst and 9 requests a second stay
        // below it. rclone ignores this option in the `_config` of a job.
        let perf = &settings.perf;
        let (rate, burst) = if perf.tpslimit > 0.0 {
            (perf.tpslimit, perf.tpslimit_burst)
        } else {
            (9.0, 300)
        };
        env.push(("RCLONE_TPSLIMIT", rate.to_string()));
        env.push(("RCLONE_TPSLIMIT_BURST", burst.to_string()));
    }
    if settings.download_blocked_files {
        env.push(("RCLONE_ONEDRIVE_AV_OVERRIDE", "true".into()));
        env.push(("RCLONE_DRIVE_ACKNOWLEDGE_ABUSE", "true".into()));
    }
    env
}

/// The progress text of a sync: `done` of `files` files, `size` of `total` bytes.
pub fn progress_text(done: u64, files: u64, size: u64, total: u64) -> String {
    tnf(
        files as usize,
        "{done} of {n} file · {size} of {total}",
        "{done} of {n} files · {size} of {total}",
        &[
            ("done", &crate::i18n::integer(done)),
            ("size", &crate::i18n::bytes(size)),
            ("total", &crate::i18n::bytes(total)),
        ],
    )
}

/// The text, the done fraction, and the current transfers of a sync, from
/// an rclone `core/stats` answer.
fn progress(st: &Value, remote_fs: &str) -> (String, Option<f32>, Vec<Transfer>) {
    let n = |k: &str| st[k].as_u64().unwrap_or(0);
    let (done, total) = (n("bytes"), n("totalBytes"));
    let files = n("totalTransfers");
    let text = if files == 0 {
        match n("listed") {
            0 => t("Checking for changes…").to_string(),
            // The check of a large account needs minutes: show that it goes on.
            listed => tnf(
                listed as usize,
                "Checking for changes… {count} item read",
                "Checking for changes… {count} items read",
                &[("count", &crate::i18n::integer(listed))],
            ),
        }
    } else {
        progress_text(n("transfers"), files, done, total)
    };
    let fraction = (total > 0).then(|| (done as f64 / total as f64).clamp(0.0, 1.0) as f32);
    let current = st["transferring"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            Some(Transfer {
                kind: direction(t, remote_fs),
                path: t["name"].as_str()?.to_string(),
                fraction: t["percentage"]
                    .as_f64()
                    .map(|p| (p / 100.0).clamp(0.0, 1.0) as f32),
            })
        })
        .collect();
    (text, fraction, current)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The runtime of an account that synced `ago` before now.
    fn synced(ago: Duration) -> Runtime {
        Runtime {
            last_files: None,
            last_sync: Instant::now().checked_sub(ago),
            last_ok: true,
            new_folders: None,
            lock_released: false,
            job_lost: false,
            requested: false,
            selected: None,
            reselects: false,
            not_free: BTreeSet::new(),
            lists_unsure: false,
        }
    }

    #[test]
    fn a_folder_list_has_the_folders_and_the_files() {
        let answer = json!({ "list": [
            { "Name": "b.docx", "IsDir": false, "Size": 9190 },
            { "Name": "Work", "IsDir": true, "Size": -1 },
            { "Name": ".ssh", "IsDir": true, "Size": -1 },
            { "Name": "A.url", "IsDir": false, "Size": -1 },
            { "Name": "docs", "IsDir": true, "Size": -1 },
        ]});
        let list = dir_list(&answer, &[".ssh"]);
        assert_eq!(list.folders, vec!["docs", "Work"]);
        let files: Vec<_> = list.files.iter().map(|f| (&*f.name, f.size)).collect();
        assert_eq!(files, vec![("A.url", None), ("b.docx", Some(9190))]);
    }

    #[test]
    fn only_onedrive_changes_the_connections() {
        let mut settings = Settings::default();
        let off = |s: &Settings| {
            let env = rclone_env(s, None);
            let has = |k: &str| env.iter().any(|(name, _)| *name == k);
            assert_eq!(has("RCLONE_DISABLE_HTTP2"), has("RCLONE_TPSLIMIT"));
            has("RCLONE_DISABLE_HTTP2")
        };
        for provider in ["dropbox", "onedrive"] {
            assert!(!off(&settings));
            settings.accounts.push(Account {
                provider: provider.into(),
                ..Account::default()
            });
        }
        assert!(off(&settings));
        // The sync of another provider does not wait for that limit.
        assert_eq!(rclone_env(&settings, Some("dropbox")).len(), 1);
        assert_eq!(rclone_env(&settings, Some("onedrive")).len(), 4);
    }

    #[test]
    fn only_empty_folders_around_a_switched_off_folder_go() {
        let dir = std::env::temp_dir().join(format!("dc-parents-{}", std::process::id()));
        fs::create_dir_all(dir.join("Docs/2026/Work")).unwrap();
        fs::create_dir_all(dir.join("Docs/2025")).unwrap();
        fs::remove_dir(dir.join("Docs/2026/Work")).unwrap();
        remove_empty_parents(&dir, "Docs/2026/Work");
        assert!(!dir.join("Docs/2026").exists());
        assert!(dir.join("Docs/2025").exists());
        fs::remove_dir(dir.join("Docs/2025")).unwrap();
        fs::write(dir.join("Docs/.DS_Store"), "").unwrap();
        remove_empty_parents(&dir, "Docs/2025");
        assert!(dir.exists() && !dir.join("Docs").exists());
        remove_empty_parents(&dir, "Top");
        assert!(dir.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_files_of_a_folder_that_did_not_sync_stay() {
        let dir = std::env::temp_dir().join(format!("dc-stays-{}", std::process::id()));
        for d in ["Docs/A/Only here", "Docs/B", "Docs/Work"] {
            fs::create_dir_all(dir.join(d)).unwrap();
            fs::write(dir.join(d).join("f.txt"), "1").unwrap();
        }
        fs::write(dir.join("Docs/g.txt"), "1").unwrap();
        let stays = ["Docs/A/Only here".to_string(), "Docs/Gone".to_string()];
        remove_except(&dir, "Docs", &stays).unwrap();
        assert!(dir.join("Docs/A/Only here/f.txt").exists());
        assert!(!dir.join("Docs/B").exists() && !dir.join("Docs/Work").exists());
        assert!(!dir.join("Docs/g.txt").exists());
        remove_except(&dir, "Docs", &[]).unwrap();
        assert!(!dir.join("Docs").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_last_compared_files_are_live() {
        let file = |name: &str, time: &str, checked: bool| json!({ "name": name, "completed_at": time, "checked": checked });
        let v = json!({ "transferred": [
            file("A/1.txt", "2026-12-12T20:00:01Z", true),
            file("B/2.txt", "2026-12-12T20:00:03Z", true),
            file("B/2.txt", "2026-12-12T20:00:02Z", true),
            file("C/3.txt", "2026-12-12T20:00:04Z", false),
        ]});
        assert_eq!(compared(&v), vec!["B/2.txt", "A/1.txt"]);
    }

    #[test]
    fn an_account_without_local_sync_is_never_due() {
        let mut a = Account {
            id: "a".into(),
            ..Account::default()
        };
        let mut runtime = Runtime::new("a");
        runtime.requested = true;
        let runtimes = HashMap::from([("a".to_string(), runtime)]);
        let is_due = |a: &Account| {
            let accounts = std::slice::from_ref(a);
            !due(accounts, &runtimes, Duration::ZERO, |_| false).is_empty()
        };
        assert!(is_due(&a));
        a.local_sync = false;
        a.set_keep("Docs", true);
        assert!(!is_due(&a));
        // The settings of an older version have no such value.
        assert!(toml::from_str::<Account>("id = \"a\"").unwrap().local_sync);
    }

    /// Issue #31: "Sync now" on one account syncs that account first, and
    /// not the other accounts.
    #[test]
    fn a_sync_of_one_account_starts_before_the_other_accounts() {
        let interval = Duration::from_secs(600);
        let account = |id: &str| Account {
            id: id.into(),
            ..Account::default()
        };
        let accounts = vec![account("a"), account("b"), account("c")];
        let mut runtimes: HashMap<String, Runtime> = ["a", "b", "c"]
            .iter()
            .map(|id| (id.to_string(), synced(Duration::from_secs(60))))
            .collect();
        let next = |runtimes: &HashMap<String, Runtime>, again: &str| {
            due(&accounts, runtimes, interval, |id| id == again)
                .first()
                .map(|a| a.id.clone())
        };
        assert_eq!(next(&runtimes, ""), None);

        // "a" is due at the interval, but the user wants "c" now.
        runtimes.get_mut("a").unwrap().last_sync = None;
        let c = runtimes.get_mut("c").unwrap();
        c.last_sync = None;
        c.requested = true;
        assert_eq!(next(&runtimes, "").as_deref(), Some("c"));

        // An account that signs in again waits; the others go on.
        assert_eq!(next(&runtimes, "c").as_deref(), Some("a"));

        // Only "c" is due: "b" does not sync.
        runtimes.get_mut("a").unwrap().last_sync = Some(Instant::now());
        runtimes.get_mut("c").unwrap().requested = false;
        assert_eq!(next(&runtimes, "").as_deref(), Some("c"));
        runtimes.get_mut("c").unwrap().last_sync = Some(Instant::now());
        assert_eq!(next(&runtimes, ""), None);
    }

    #[test]
    fn only_a_new_onedrive_sign_in_continues_after_a_config_error() {
        assert!(may_find_drive_after_error("onedrive", false, false));
        // The user cancelled.
        assert!(!may_find_drive_after_error("onedrive", false, true));
        // A sign-in again keeps its drive (`SignInRun::kept`).
        assert!(!may_find_drive_after_error("onedrive", true, false));
        // Other providers.
        assert!(!may_find_drive_after_error("dropbox", false, false));
        assert!(!may_find_drive_after_error("kdrive", false, false));
    }

    /// After a config error, the remote has a token but no drive. If
    /// DriveCraft then cannot read the drives, the sign-in must fail: it
    /// must not add an account that cannot sync.
    #[test]
    fn only_a_remote_with_a_drive_keeps_the_drive_of_rclone() {
        assert!(has_drive(
            &json!({ "token": "{}", "drive_id": "b!abc", "drive_type": "business" })
        ));
        assert!(!has_drive(&json!({ "token": "{}" })));
        assert!(!has_drive(&json!({ "token": "{}", "drive_id": "" })));
        assert!(!has_drive(&Value::Null));
    }

    /// A new, empty log file for one test, not the log of the user.
    #[cfg(unix)]
    fn test_log(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("drivecraft-test-{}-{name}.log", std::process::id()));
        let _ = fs::remove_file(&path);
        path
    }

    /// A shell that writes `script` to its stdout, as rclone does.
    #[cfg(unix)]
    fn fake_rclone(script: &str) -> std::process::Child {
        std::process::Command::new("sh")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Cancel stops the rclone of a sign-in in the browser at once, not
    /// after the time limit.
    #[cfg(unix)]
    #[test]
    fn a_stopped_sign_in_ends_its_process() {
        let child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let stop = AtomicBool::new(true);
        let start = Instant::now();
        let log = test_log("stopped");
        let result = wait_for_sign_in(child, SIGN_IN_TIMEOUT, &stop, &log);
        assert_eq!(result, Err("You stopped the sign-in.".into()));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// A config error stops the sign-in at once: rclone repeats the failed
    /// step without end. The output has the shape of rclone 1.76: each try
    /// gets an answer with another request ID from the provider.
    #[cfg(unix)]
    #[test]
    fn a_config_error_ends_the_sign_in() {
        let child = fake_rclone(
            "i=0; while true; do i=$((i+1)); printf 'Failed to query available drives: \
             /me/drives: HTTP error 401 returned body: \"id %s\"\\nEnter the drive ID \
             manually instead\\n\\n' $i; sleep 1; done",
        );
        let log = test_log("loop");
        let start = Instant::now();
        let result = wait_for_sign_in(child, SIGN_IN_TIMEOUT, &AtomicBool::new(false), &log);
        let error = result.unwrap_err();
        assert!(
            error.starts_with(
                "rclone stopped at this error: \"Failed to query available drives: \
                 /me/drives: HTTP error 401\". "
            ),
            "{error}"
        );
        assert!(start.elapsed() < Duration::from_secs(5));

        // The log has the full error, after a line in the format of rclone.
        let text = fs::read_to_string(&log).unwrap();
        let (time, rest) = text.split_at(19);
        assert!(
            time.chars().enumerate().all(|(i, c)| match i {
                4 | 7 => c == '/',
                10 => c == ' ',
                13 | 16 => c == ':',
                _ => c.is_ascii_digit(),
            }),
            "{text}"
        );
        assert!(
            rest.starts_with(
                " ERROR : DriveCraft: the sign-in stopped at an rclone config error:\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("Enter the drive ID manually instead"),
            "{text}"
        );
        let _ = fs::remove_file(&log);
    }

    /// An error that is not UTF-8 (for example a Latin-1 body from a
    /// proxy) does not stop the reader.
    #[cfg(unix)]
    #[test]
    fn a_config_error_that_is_not_utf8_ends_the_sign_in() {
        let child =
            fake_rclone("while true; do printf 'Failed: caf\\351 \\377\\n\\n'; sleep 1; done");
        let log = test_log("latin1");
        let start = Instant::now();
        let result = wait_for_sign_in(child, SIGN_IN_TIMEOUT, &AtomicBool::new(false), &log);
        let error = result.unwrap_err();
        assert!(
            error.starts_with("rclone stopped at this error: \"Failed: caf\u{fffd} \u{fffd}\". "),
            "{error}"
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        let _ = fs::remove_file(&log);
    }

    /// rclone writes an error and then exits with a failure, before the
    /// next check. The UI and the log still get the error, also without
    /// the empty line after it.
    #[cfg(unix)]
    #[test]
    fn a_config_error_before_a_failed_exit_is_shown() {
        let mut child = fake_rclone("printf 'Failed to configure: boom'; exit 1");
        child.wait().unwrap();
        let log = test_log("exit");
        let result = wait_for_sign_in(child, SIGN_IN_TIMEOUT, &AtomicBool::new(false), &log);
        let error = result.unwrap_err();
        assert!(
            error.starts_with("rclone stopped at this error: \"Failed to configure: boom\". "),
            "{error}"
        );
        assert!(fs::read_to_string(&log).unwrap().contains("boom"));
        let _ = fs::remove_file(&log);
    }

    /// An error with no next step ends the rclone setup with success (for
    /// example "No Shared Drives found" of Google Drive). The sign-in
    /// succeeds, and the log keeps the message. rclone writes no empty line
    /// after such an error.
    #[cfg(unix)]
    #[test]
    fn a_config_error_before_a_successful_exit_is_not_fatal() {
        let mut child = fake_rclone("printf 'No Shared Drives found in your account\\n'");
        child.wait().unwrap();
        let log = test_log("notice");
        let result = wait_for_sign_in(child, SIGN_IN_TIMEOUT, &AtomicBool::new(false), &log);
        assert_eq!(result, Ok(()));
        let text = fs::read_to_string(&log).unwrap();
        assert!(
            text.contains(" NOTICE: DriveCraft: the sign-in finished after"),
            "{text}"
        );
        assert!(text.contains("No Shared Drives found"), "{text}");
        let _ = fs::remove_file(&log);
    }

    /// An error that does not come again, while rclone still runs, stops
    /// the sign-in after `CONFIG_ERROR_GRACE`.
    #[cfg(unix)]
    #[test]
    fn a_config_error_that_does_not_come_again_ends_the_sign_in() {
        let child = fake_rclone("printf 'Failed once\\n\\n'; exec sleep 60");
        let log = test_log("grace");
        let start = Instant::now();
        let result = wait_for_sign_in(child, SIGN_IN_TIMEOUT, &AtomicBool::new(false), &log);
        let error = result.unwrap_err();
        assert!(
            error.starts_with("rclone stopped at this error: \"Failed once\". "),
            "{error}"
        );
        assert!(start.elapsed() < Duration::from_secs(20));
        let _ = fs::remove_file(&log);
    }

    #[cfg(unix)]
    #[test]
    fn a_sign_in_without_errors_succeeds() {
        let child = fake_rclone("sleep 1");
        let log = test_log("success");
        assert_eq!(
            wait_for_sign_in(child, SIGN_IN_TIMEOUT, &AtomicBool::new(false), &log),
            Ok(())
        );
        assert!(!log.exists());
    }

    #[test]
    fn a_long_config_error_is_short_in_the_ui() {
        let error = format!("Failed: {}\nmore", "x".repeat(300));
        let short = short_error(&error);
        assert_eq!(short.chars().count(), 201);
        assert!(short.ends_with('…') && !short.contains("more"));
        assert_eq!(short_error("No drives found"), "No drives found");
        assert_eq!(
            short_error(
                "Failed to query available drives: /me/drives: HTTP error 401 (401 \
                 Unauthorized) returned body: \"{\\\"error\\\":{}}\"\nEnter the drive ID"
            ),
            "Failed to query available drives: /me/drives: HTTP error 401 (401 Unauthorized)"
        );
    }

    /// The shape of a real rclone 1.76 answer during a bisync.
    #[test]
    fn a_stale_lock_path_comes_from_the_bisync_error() {
        // An absolute path on each system, with a space in it.
        let lock = std::env::temp_dir()
            .join("bisync")
            .join("Users_me_DriveCraft_iCloud Drive..iclouddrive_.lck");
        let error = format!(
            "prior lock file found: {} \nTip: this indicates",
            lock.display()
        );
        assert_eq!(stale_lock_path(&error), Some(lock));
        assert_eq!(
            stale_lock_path("prior lock file found: /etc/passwd\n"),
            None
        );
        assert_eq!(stale_lock_path("bisync aborted"), None);
        assert!(
            transfer_limit_hint("failed to write chunk: Http Status: 509 Bandwidth Limit Exceeded")
                .is_some()
        );
        assert!(transfer_limit_hint("HTTP error 500").is_none());
        assert!(process_runs(std::process::id()) || cfg!(windows));
    }

    #[test]
    fn live_transfers_reads_direction_errors_and_skips_seen_entries() {
        let v = json!({ "transferred": [
            { "name": "Docs/a.pdf", "error": "", "checked": false, "group": "job/6",
              "started_at": "2026-11-18T23:08:42Z", "srcFs": "onedrive:",
              "dstFs": "/Users/demo/DriveCraft/OneDrive", "what": "transferring" },
            { "name": "notes.md", "error": "", "checked": false, "group": "job/6",
              "started_at": "2026-11-18T23:08:43Z", "srcFs": "/Users/demo/DriveCraft/OneDrive",
              "dstFs": "onedrive:", "what": "transferring" },
            { "name": "bad.exe", "checked": false, "group": "job/6",
              "started_at": "2026-11-18T23:08:44Z", "srcFs": "onedrive:",
              "error": "failed to open source object: {\"code\":\"malwareDetected\"}" },
            { "name": "same.txt", "error": "", "checked": true, "group": "job/6",
              "started_at": "2026-11-18T23:08:45Z" },
            // A comparison that reads the file (no hash): no destination.
            { "name": "Readme.md", "error": "", "checked": false, "group": "job/6",
              "started_at": "2026-11-18T23:08:46Z", "srcFs": "onedrive:",
              "what": "transferring" },
            { "name": "Readme.md", "error": "", "checked": false, "group": "job/6",
              "started_at": "2026-11-18T23:08:46Z", "srcFs": "onedrive:", "dstFs": "",
              "what": "transferring" }
        ]});
        let mut seen = HashSet::new();
        let live = live_transfers(&v, "onedrive:", &mut seen);
        assert_eq!(
            live.changes,
            vec![
                FileChange {
                    kind: ChangeKind::Downloaded,
                    path: "Docs/a.pdf".into()
                },
                FileChange {
                    kind: ChangeKind::Uploaded,
                    path: "notes.md".into()
                },
            ]
        );
        assert_eq!(live.errors.len(), 1);
        assert!(is_blocked_error(&live.errors[0].1));
        assert!(!is_blocked_error("HTTP error 500"));
        assert!(is_package_error(
            "corrupted on transfer: sizes differ src() 906126 vs dst(Local file system at /x) 493140"
        ));
        assert!(!is_package_error("HTTP error 500"));
        // The next poll returns the same entries: nothing is new.
        assert_eq!(
            live_transfers(&v, "onedrive:", &mut seen),
            LiveTransfers::default()
        );
    }

    #[test]
    fn the_bytes_of_the_transfers_have_a_direction() {
        // From rclone v1.76.0. It gives the remote of an upload as `dstFs`.
        let stats = json!({ "transferring": [
            { "name": "a", "bytes": 100, "srcFs": "onedrive:", "dstFs": "/Users/me/OneDrive" },
            { "name": "b", "bytes": 20, "srcFs": "onedrive:", "dstFs": "/Users/me/OneDrive" },
            { "name": "c", "bytes": 7, "srcFs": "/Users/me/OneDrive", "dstFs": "onedrive:" },
            // A comparison reads both versions. Only one uses the network.
            { "name": "d", "bytes": 3, "srcFs": "onedrive:" },
            { "name": "d", "bytes": 3, "srcFs": "/Users/me/OneDrive" },
        ]});
        assert_eq!(running_bytes(&stats, "onedrive:"), (7, 123));
        assert_eq!(running_bytes(&json!({}), "onedrive:"), (0, 0));
        // rclone adds the hash of the options to the name.
        assert!(same_fs(Some("onedrive{7tn_C}:/"), "onedrive:"));
        assert!(same_fs(Some("s3{aB-_1}:bucket/a"), "s3:bucket/a/"));
        assert!(!same_fs(Some("onedrive-2{7tn_C}:/"), "onedrive:"));
        assert!(!same_fs(Some("/Users/me/{a}:/"), "onedrive:"));
        assert!(!same_fs(None, "onedrive:"));
        let done = json!({ "transferred": stats["transferring"] });
        let live = live_transfers(&done, "onedrive:", &mut HashSet::new());
        assert_eq!((live.uploaded, live.downloaded), (7, 123));
    }

    #[test]
    fn a_limit_of_zero_is_off() {
        assert_eq!(limit_rate(0, 0), "off:off");
        assert_eq!(limit_rate(512_000, 0), "512000B:off");
        assert_eq!(limit_rate(0, 1), "off:1B");
    }

    #[test]
    fn a_bucket_remote_matches_without_its_slash() {
        // rclone v1.76.0 names "s3:bucket/folder/" as "s3:bucket/folder".
        assert!(same_fs(
            Some("s3:dc-bucket/DriveCraft"),
            "s3:dc-bucket/DriveCraft/"
        ));
        assert!(same_fs(Some("onedrive:"), "onedrive:"));
        assert!(!same_fs(
            Some("/Users/demo/DriveCraft/S3"),
            "s3:dc-bucket/DriveCraft/"
        ));
        assert!(!same_fs(None, "onedrive:"));
    }

    #[test]
    fn the_cause_of_an_aborted_bisync_is_in_its_output() {
        // The job status of rclone v1.76.0 after the key was disabled.
        let status = json!({
            "error": "bisync aborted",
            "output": { "output": "2026/12/02 10:48:43 INFO  : Bisyncing\n\
                2026/12/02 10:48:43 ERROR : Bisync critical error: operation error S3: \
                ListObjects, https response error StatusCode: 403, api error \
                InvalidAccessKeyId: Your account is disabled\n\
                2026/12/02 10:48:43 ERROR : Bisync aborted. Must run --resync to recover.\n" }
        });
        let cause = critical_error(&status).unwrap();
        assert!(expired(cause), "{cause}");
        assert_eq!(critical_error(&json!({ "error": "bisync aborted" })), None);
    }

    #[test]
    fn the_personal_vault_is_found_in_the_output() {
        // The output of rclone v1.76.0 in issue #26 (the first resync).
        let output = |folder: &str| {
            json!({ "error": "bisync aborted", "output": { "output": format!(
                "2026/12/01 09:12:03 INFO  : Bisyncing\n\
                 2026/12/01 09:12:04 ERROR : {folder}: error reading source directory: \
                 couldn't list files: invalidRequest: invalidResourceId: ObjectHandle is Invalid\n\
                 2026/12/01 09:12:04 ERROR : Bisync critical error: couldn't list files: \
                 invalidRequest: invalidResourceId: ObjectHandle is Invalid\n\
                 2026/12/01 09:12:04 ERROR : Bisync aborted. Must run --resync to recover.\n"
            ) } })
        };
        assert_eq!(
            unreadable_folder(&output("Personal Vault")).as_deref(),
            Some("Personal Vault")
        );
        // The name depends on the language of the account.
        assert_eq!(
            unreadable_folder(&output("Cofre Pessoal")).as_deref(),
            Some("Cofre Pessoal")
        );
        // The form of `rclone lsf` and of a normal sync.
        let listing = json!({ "output": { "output": "ERROR : Personal Vault: error listing: \
            couldn't list files: invalidRequest: invalidResourceId: ObjectHandle is Invalid" } });
        assert_eq!(
            unreadable_folder(&listing).as_deref(),
            Some("Personal Vault")
        );
        // A folder in a folder: the user decides about its parent.
        assert_eq!(unreadable_folder(&output("Docs/Vault")), None);
        // Other errors.
        assert_eq!(
            unreadable_folder(&json!({ "error": "bisync aborted" })),
            None
        );
        let other = json!({ "output": { "output": "ERROR : Docs: error reading source \
            directory: couldn't list files: accessDenied: Access denied" } });
        assert_eq!(unreadable_folder(&other), None);
    }
}
