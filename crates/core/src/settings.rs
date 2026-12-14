//! User settings and the selective sync rules.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use cap_std::ambient_authority;
use cap_std::fs::Dir;

use crate::browse::CloudItem;
use crate::i18n::{t, tf};
use serde::{Deserialize, Serialize};

/// The age of a temporary file of `craft_atomic` that a crash left in the
/// settings folder. No write takes so long.
const STALE_TEMP_FILE: std::time::Duration = std::time::Duration::from_secs(3600);

/// The app-wide settings, and the accounts.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// An rclone binary to use instead of the bundled one, for tests only.
    /// Empty means the bundled binary.
    pub rclone_path: String,
    pub sync_interval_minutes: u64,
    /// Download files that the provider blocks as infected with a virus
    /// (OneDrive `av_override`, Google Drive `acknowledge_abuse`).
    pub download_blocked_files: bool,
    /// Starts DriveCraft when the user signs in to the computer. The app
    /// registers itself only while at least one account exists. Settings
    /// from an older version get the default, true.
    pub start_at_login: bool,
    /// Asks GitHub once a day for a new version, when no package manager
    /// updates DriveCraft (`update::wanted`). On by default.
    pub check_updates: bool,
    /// The speed limits of all syncs together, in bytes per second. 0 is no
    /// limit.
    pub upload_limit: u64,
    pub download_limit: u64,
    /// Frees the local copies of the files on demand that nobody used for
    /// `free_unused_days` (`ondemand::idle`). Off by default: the user
    /// decides about the files that must work without a connection.
    pub free_unused: bool,
    pub free_unused_days: u32,
    /// The transfer engine tuning, applied to every account. These map to
    /// rclone flags and let DriveCraft use more of the Microsoft Graph
    /// quota for large uploads without adding another binary.
    pub perf: Perf,
    /// The accounts, in the order of the sidebar.
    pub accounts: Vec<Account>,
}

/// Tuning for the rclone transfer engine. Each field is an rclone flag
/// value, applied to every bisync job. The defaults are rclone's own
/// defaults; see the rclone docs for the meaning of each flag.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Perf {
    /// `--transfers`: files moved in parallel. Does not apply to the
    /// parts of a single large file (`multi_thread_streams`).
    pub transfers: u32,
    /// `--checkers`: files compared in parallel while listing.
    pub checkers: u32,
    /// `--tpslimit`: requests per second while a OneDrive account exists. 0
    /// is the rate that DriveCraft selects (`rclone_env`). 3/s makes small
    /// files 30 times slower.
    pub tpslimit: f64,
    /// `--tpslimit-burst`: requests allowed before `tpslimit` applies.
    pub tpslimit_burst: u32,
    /// `--retries`: retries of a whole transfer before rclone gives up.
    pub retries: u32,
    /// `--low-level-retries`: retries of a single read/write/HTTP call.
    pub low_level_retries: u32,
    /// `--multi-thread-streams`: the parallel connections of the download of
    /// one large file. Only for OneDrive accounts.
    pub multi_thread_streams: u32,
    /// `--onedrive-chunk-size`: the chunk size of a Microsoft Graph upload
    /// session, a multiple of 320 KiB (`rclone_env`). Larger chunks are
    /// faster, but each transfer keeps one chunk in memory.
    pub onedrive_chunk_size: String,
}

impl Perf {
    /// The defaults of the first version of these settings. A file that has
    /// them gets the new defaults: nobody chose these values.
    fn first_defaults() -> Self {
        Perf {
            transfers: 4,
            tpslimit: 3.0,
            tpslimit_burst: 3,
            multi_thread_streams: 4,
            onedrive_chunk_size: "10Mi".to_string(),
            ..Perf::default()
        }
    }
}

impl Default for Perf {
    /// Measured with a personal OneDrive (December 2026): 60 files of 200 KB
    /// took 29.6 s with 4 transfers, 17.5 s with 8, and 13.7 s with 16. An
    /// 80 MB upload took 19.9 s with chunks of 10 MiB and 13.1 s with 40 MiB;
    /// 80 MiB gave almost nothing more. A 100 MB download took 79 s with one
    /// stream, 10 to 11 s with 8, and 21 s with 16 (one try). These tests were
    /// too short to reach the request limit of OneDrive (`rclone_env`).
    fn default() -> Self {
        Perf {
            transfers: 8,
            checkers: 8,
            tpslimit: 0.0,
            tpslimit_burst: 1,
            retries: 3,
            low_level_retries: 10,
            multi_thread_streams: 8,
            onedrive_chunk_size: "40Mi".to_string(),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            rclone_path: String::new(),
            sync_interval_minutes: 10,
            download_blocked_files: false,
            start_at_login: true,
            check_updates: true,
            upload_limit: 0,
            download_limit: 0,
            free_unused: false,
            free_unused_days: 60,
            perf: Perf::default(),
            accounts: Vec::new(),
        }
    }
}

/// One cloud account with its own local folder and folder selection.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Account {
    /// The rclone remote, without the colon. It never changes, and it names
    /// the files of the account in the settings folder.
    pub id: String,
    /// The name that the user sees, for example "Personal".
    pub name: String,
    /// The rclone backend, for example "onedrive".
    pub provider: String,
    /// The folder of the remote that syncs: for S3, the bucket and an
    /// optional folder in it ("bucket/folder"). Empty for the root of the
    /// remote. It never changes, also not at a sign-in again: a different
    /// path makes bisync see different files and delete the local copies.
    pub remote_path: String,
    /// The local folder. It holds real copies of the synced folders and of
    /// the files in the root of the account.
    pub local_dir: PathBuf,
    /// The folders that sync to this computer, as paths from the root.
    pub pinned: BTreeSet<String>,
    /// The folders inside a `pinned` folder that do not sync. The nearest
    /// entry of `pinned` and `excluded` decides about a path (`keeps`).
    pub excluded: BTreeSet<String>,
    /// Changes that the next sync applies.
    pub pending_pin: BTreeSet<String>,
    pub pending_unpin: BTreeSet<String>,
    /// The files in the root that do not sync. All the others do, also new
    /// ones. The names are as the provider gives them; they compare in the
    /// NFC form (`has_name`).
    pub files_off: BTreeSet<String>,
    /// Changes of `files_off` that the next sync applies.
    pub pending_files_on: BTreeSet<String>,
    pub pending_files_off: BTreeSet<String>,
    /// Top-level local folders that the user keeps only on this computer.
    /// They do not sync, and DriveCraft does not ask about them again.
    pub local_only: BTreeSet<String>,
    /// True when the next bisync must use --resync.
    pub needs_resync: bool,
    /// True after a sign-in, until the user confirms the folder selection.
    /// DriveCraft does not sync before that, so it downloads only the
    /// folders that the user wants.
    pub awaiting_selection: bool,
    /// The files that the provider blocked. While the app-wide switch
    /// `download_blocked_files` is off, the filter rules exclude them, so a
    /// sync does not stop at them again.
    pub blocked_files: BTreeSet<String>,
    /// The files that cannot sync at all, and that the filter rules always
    /// exclude: macOS packages in iCloud Drive (for example GarageBand or
    /// Logic projects). iCloud lists a package as one file, but gives only
    /// an archive of another size, so each sync would stop at it.
    pub skipped_files: BTreeSet<String>,
    /// The top-level folders that the provider does not let rclone read,
    /// for example the Personal Vault of OneDrive (issue #26). Each sync
    /// stopped at them. DriveCraft switched them off; the folder list shows
    /// them as off, and the user can switch them on again to try once more
    /// (`set_keep`). Their name depends on the language of the account, so
    /// DriveCraft finds them from an error (`unreadable_folder`). The names
    /// are in the NFC form.
    pub unreadable: BTreeSet<String>,
    /// True when the provider ended the sign-in, for example after a
    /// password change or after 30 days for iCloud. DriveCraft does not
    /// sync the account until the user signs in again.
    pub needs_sign_in: bool,
    /// The user name at the provider, for a provider where a sign-in again
    /// with a key of a different user is possible (pixeldrain). A sign-in
    /// again must give the same user: a different user has different files,
    /// and bisync would delete the local copies or upload them to the wrong
    /// account. Empty for the other providers.
    pub remote_user: String,
    /// The OneDrive drive type ("personal" or "business"), detected at
    /// sign-in. DriveCraft turns the multi-thread upload on only for a
    /// business/SharePoint drive, because rclone uses one upload session
    /// per file there. Empty for the other providers or accounts created
    /// before DriveCraft saved this field.
    pub drive_type: String,
    /// Shows all files of the account in Finder, and downloads a
    /// file when the user opens it (`ondemand`). Only on macOS. It does not
    /// change the sync of `local_dir`.
    pub in_finder: bool,
    /// False: DriveCraft never syncs `local_dir` (only the last sync of a
    /// sign-out does). The user then works only with the on-demand files.
    /// The files in `local_dir` stay as they are.
    pub local_sync: bool,
    /// The files that the user hid from "Recent" (`hide_recent`). This is
    /// only for the lists of DriveCraft: it changes no file, and no sync.
    pub hidden_recent: Vec<HiddenFile>,
}

/// A file that does not show in "Recent".
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HiddenFile {
    /// The identifier online. Empty when the provider gives none.
    pub id: String,
    pub name: String,
    /// Empty for a file of a different drive.
    pub path: String,
}

impl HiddenFile {
    pub fn of(item: &CloudItem) -> HiddenFile {
        HiddenFile {
            id: item.id.clone(),
            name: item.name.clone(),
            path: item.path.clone(),
        }
    }

    /// The identifier finds a file after a move. The path finds it after an
    /// app saved it as a new file, which gets a new identifier. One of them is
    /// sufficient: a hidden file must not come back by itself.
    pub fn is(&self, id: &str, path: &str) -> bool {
        let key = |id| crate::links::online_id(id).to_ascii_lowercase();
        (!id.is_empty() && key(id) == key(&self.id))
            || (!path.is_empty() && nfc(path) == nfc(&self.path))
    }
}

impl Default for Account {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        Account {
            id: String::new(),
            name: String::new(),
            provider: "onedrive".into(),
            remote_path: String::new(),
            local_dir: accounts_root(&home).join("OneDrive"),
            pinned: BTreeSet::new(),
            excluded: BTreeSet::new(),
            pending_pin: BTreeSet::new(),
            pending_unpin: BTreeSet::new(),
            files_off: BTreeSet::new(),
            pending_files_on: BTreeSet::new(),
            pending_files_off: BTreeSet::new(),
            local_only: BTreeSet::new(),
            needs_resync: true,
            awaiting_selection: false,
            blocked_files: BTreeSet::new(),
            skipped_files: BTreeSet::new(),
            unreadable: BTreeSet::new(),
            needs_sign_in: false,
            remote_user: String::new(),
            drive_type: String::new(),
            in_finder: false,
            local_sync: true,
            hidden_recent: Vec::new(),
        }
    }
}

/// The settings before more accounts: the one account was at the top level.
#[derive(Deserialize, Default)]
#[serde(default)]
struct OneAccountSettings {
    remote: Option<String>,
    local_dir: Option<PathBuf>,
    pinned: BTreeSet<String>,
    pending_pin: BTreeSet<String>,
    pending_unpin: BTreeSet<String>,
    local_only: BTreeSet<String>,
    needs_resync: Option<bool>,
    awaiting_selection: bool,
    blocked_files: BTreeSet<String>,
}

/// The parent folder of the account folders: `~/DriveCraft`. No other
/// client uses this name, so the default folders never collide with
/// them. Each account gets its own folder in it, for example
/// `~/DriveCraft/OneDrive`. The parent folder itself does not sync.
pub fn accounts_root(home: &Path) -> PathBuf {
    home.join("DriveCraft")
}

/// The folder for a new account: `~/DriveCraft/<name>`. If that folder is
/// in use (on disk or by an account), the name gets a number: "Work 2".
pub fn new_account_dir(home: &Path, name: &str, taken: &[PathBuf]) -> PathBuf {
    let root = accounts_root(home);
    (1..)
        .map(|n| match n {
            1 => root.join(name),
            n => root.join(format!("{name} {n}")),
        })
        .find(|dir| !taken.contains(dir) && fs::symlink_metadata(dir).is_err())
        .expect("an unused folder name exists")
}

/// The folder that follows a new name of the account `id`, or None when its
/// folder stays. Only a folder in `~/DriveCraft` whose files do not sync
/// follows the name: with files on demand it is only a link, and before the
/// first sync it has no history. The user selected any other folder, and a
/// move of a folder that syncs could look like a delete of all its files.
pub fn renamed_dir(settings: &Settings, id: &str, home: &Path) -> Option<PathBuf> {
    let account = settings.account(id)?;
    let syncs = account.local_sync && !account.awaiting_selection;
    if syncs || account.local_dir.parent() != Some(&accounts_root(home)) {
        return None;
    }
    // A name can have characters that a folder name cannot have.
    let name: String = account
        .name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    let name = name.trim().trim_matches('.').trim();
    if name.is_empty() || account.local_dir.file_name().is_some_and(|n| n == name) {
        return None;
    }
    Some(new_account_dir(
        home,
        name,
        &settings.other_account_dirs(id),
    ))
}

/// Refuses local folders that must not hold a synced copy. `other_accounts`
/// are the folders of the other DriveCraft accounts.
pub fn check_local_dir(dir: &Path, home: &Path, other_accounts: &[PathBuf]) -> Result<()> {
    check_local_dir_with(
        dir,
        home,
        &crate::other_clients::folders(home),
        other_accounts,
    )
}

/// `check_local_dir` with the folders of other clients as a parameter.
fn check_local_dir_with(
    dir: &Path,
    home: &Path,
    other_clients: &[PathBuf],
    other_accounts: &[PathBuf],
) -> Result<()> {
    if !dir.is_absolute() {
        bail!(t("Select a full folder path."));
    }
    let real = resolve(dir);
    let real_home = resolve(home);
    if real.parent().is_none() || real == real_home {
        bail!(tf(
            "Select a folder inside your home folder, not {folder}.",
            &[("folder", &dir.display().to_string())]
        ));
    }
    if real == resolve(&accounts_root(home)) {
        bail!(tf(
            "{folder} holds one folder for each account. Select a folder inside it, for example {example}.",
            &[
                ("folder", &dir.display().to_string()),
                (
                    "example",
                    &accounts_root(home).join("OneDrive").display().to_string()
                ),
            ]
        ));
    }
    if real.starts_with(real_home.join("Library/CloudStorage")) {
        bail!(tf(
            "{folder} belongs to a different cloud app (macOS CloudStorage). Select a different folder.",
            &[("folder", &dir.display().to_string())]
        ));
    }
    if real.starts_with(resolve(&Settings::dir()))
        || real.starts_with(resolve(&Settings::data_dir()))
    {
        bail!(t("Select a folder outside the DriveCraft settings folder."));
    }
    for other in other_clients {
        let other_real = resolve(other);
        if real.starts_with(&other_real) || other_real.starts_with(&real) {
            bail!(tf(
                "A different cloud app syncs {folder}. Two apps must not sync the same folder. \
                 Select a different folder, or sign out of the other app first.",
                &[("folder", &other.display().to_string())]
            ));
        }
    }
    for other in other_accounts {
        let other_real = resolve(other);
        if real.starts_with(&other_real) || other_real.starts_with(&real) {
            bail!(tf(
                "A different account syncs {folder}. Each account needs a folder of its own, \
                 and one folder must not be inside the other.",
                &[("folder", &other.display().to_string())]
            ));
        }
    }
    Ok(())
}

/// The real path, with symbolic links resolved, also if the end of the
/// path does not exist yet.
fn resolve(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while fs::symlink_metadata(&existing).is_err() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => break,
        }
    }
    let mut real = fs::canonicalize(&existing).unwrap_or(existing);
    for name in rest.into_iter().rev() {
        real.push(name);
    }
    real.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect()
}

/// How the UI shows the sync switch of one folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeepState {
    NotKept,
    Kept,
    /// A parent folder syncs, so this folder syncs too.
    Inherited,
    /// The user changed the switch. The next sync applies the change.
    Pending {
        keep: bool,
    },
}

impl KeepState {
    pub fn is_on(self) -> bool {
        matches!(
            self,
            KeepState::Kept | KeepState::Inherited | KeepState::Pending { keep: true }
        )
    }
}

/// The rclone remote of an account (`Account::remote_fs`).
pub fn remote_fs(id: &str, remote_path: &str) -> String {
    match remote_path {
        "" => format!("{id}:"),
        path => format!("{id}:{path}/"),
    }
}

/// Creates `dir` (the settings folder) that only the current user can open.
/// It also corrects an existing folder from an older version. The folder
/// holds the rclone file, the log, and the lists of the synced files.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(dir)?.permissions().mode() & 0o777 != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

impl Settings {
    pub fn dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("drivecraft")
    }

    /// The local data folder of DriveCraft. On Windows it is in
    /// `%LOCALAPPDATA%`, not in `%APPDATA%` with the settings: a roaming
    /// profile copies `%APPDATA%` to other computers, and the data holds
    /// large file lists with local paths. On macOS it is `Settings::dir`.
    pub fn data_dir() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("drivecraft")
    }

    /// The cache folder of DriveCraft's rclone (`--cache-dir`), so that no
    /// rclone cache of DriveCraft is outside its own folders.
    pub fn rclone_cache_dir() -> PathBuf {
        Self::data_dir().join("rclone")
    }

    /// The folder of the bisync files: the file lists of each account
    /// (`listings.rs`). Each bisync call gives it as `workdir`.
    pub fn bisync_dir() -> PathBuf {
        Self::rclone_cache_dir().join("bisync")
    }

    fn file() -> PathBuf {
        Self::dir().join("settings.toml")
    }

    /// The filter rules of one account.
    pub fn filters_file(account: &str) -> PathBuf {
        Self::dir().join(format!("filters-{account}.txt"))
    }

    pub fn session_file() -> PathBuf {
        Self::dir().join("rclone-session.json")
    }

    /// The start of the name of each `sync_session_file`.
    pub(crate) const SYNC_SESSION: &str = "rclone-session-";

    /// The session file of the rclone that syncs one account.
    pub(crate) fn sync_session_file(account: &str) -> PathBuf {
        Self::dir().join(format!("{}{account}.json", Self::SYNC_SESSION))
    }

    /// The list of the synced local files of one account after its last sync.
    pub fn snapshot_file(account: &str) -> PathBuf {
        Self::dir().join(format!("snapshot-{account}.json"))
    }

    /// The last synced files (`history.rs`).
    pub fn history_file() -> PathBuf {
        Self::data_dir().join("history.json")
    }

    /// An earlier build kept the last analysis of the disk here. The engine
    /// removes the file at the start: the analysis is only in memory now.
    pub fn disk_report_file() -> PathBuf {
        Self::data_dir().join("disk-report.json")
    }

    /// The rclone configuration file of DriveCraft. It holds the accounts.
    /// DriveCraft does not use the default file of the user's own rclone.
    pub fn rclone_config_file() -> PathBuf {
        Self::dir().join("rclone.conf")
    }

    pub fn log_file() -> PathBuf {
        Self::dir().join("rclone.log")
    }

    /// Loads the settings. Settings from before more accounts become one
    /// account, and the files of that account get their new names.
    pub fn load() -> Result<Settings> {
        let path = Self::file();
        if !path.exists() {
            return Ok(Settings::default());
        }
        // A crash during a write leaves the temporary file of craft_atomic.
        // The age limit keeps the file of a write that runs now.
        let _ = craft_atomic::sweep_temp_files(&Self::dir(), STALE_TEMP_FILE);
        let text = fs::read_to_string(&path)?;
        let (settings, migrated) = Self::parse(&text).with_context(|| {
            tf(
                "cannot read {file}",
                &[("file", &path.display().to_string())],
            )
        })?;
        if let Some(id) = migrated {
            rename_one_account_files(&Self::dir(), &id);
            settings.save()?;
        }
        Ok(settings)
    }

    /// Parses settings.toml. Returns the id of the account that it made from
    /// settings with one account at the top level, if any.
    fn parse(text: &str) -> Result<(Settings, Option<String>)> {
        let mut settings: Settings = toml::from_str(text)?;
        if settings.perf == Perf::first_defaults() {
            settings.perf = Perf::default();
        }
        if !settings.accounts.is_empty() {
            return Ok((settings, None));
        }
        let old: OneAccountSettings = toml::from_str(text)?;
        let Some(id) = old.remote else {
            return Ok((settings, None));
        };
        let mut account = Account {
            id: id.clone(),
            name: "OneDrive".into(),
            provider: "onedrive".into(),
            pinned: old.pinned,
            pending_pin: old.pending_pin,
            pending_unpin: old.pending_unpin,
            local_only: old.local_only,
            needs_resync: old.needs_resync.unwrap_or(true),
            awaiting_selection: old.awaiting_selection,
            blocked_files: old.blocked_files,
            ..Account::default()
        };
        if let Some(dir) = old.local_dir {
            account.local_dir = dir;
        }
        settings.accounts.push(account);
        Ok((settings, Some(id)))
    }

    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    pub fn account_mut(&mut self, id: &str) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|a| a.id == id)
    }

    /// The local folders of all accounts except `id`.
    pub fn other_account_dirs(&self, id: &str) -> Vec<PathBuf> {
        self.accounts
            .iter()
            .filter(|a| a.id != id)
            .map(|a| a.local_dir.clone())
            .collect()
    }

    /// Writes settings.toml with `craft_atomic`: a crash or a power loss
    /// leaves the old file or the new one, never an empty file (an empty file
    /// loses all the accounts).
    pub fn save(&self) -> Result<()> {
        create_private_dir(&Self::dir())?;
        craft_atomic::WriteOptions::default()
            .with_new_file_permissions(craft_atomic::NewFilePermissions::Private)
            .atomic_write(&Self::file(), toml::to_string_pretty(self)?.as_bytes())?;
        Ok(())
    }
}

/// A folder, or a file in the root, that no longer syncs
/// (`Account::apply_pending`).
#[derive(Clone, Debug, PartialEq)]
pub struct Removed {
    pub path: String,
    /// The folders inside `path` whose local files stay: they did not sync
    /// before, or they sync from now on.
    pub stays: Vec<String>,
    /// True for a file in the root.
    pub file: bool,
}

/// The waiting changes that `Account::take_pending` took out.
#[derive(Default)]
pub struct Waiting {
    pin: BTreeSet<String>,
    unpin: BTreeSet<String>,
    files_on: BTreeSet<String>,
    files_off: BTreeSet<String>,
}

/// True when `names` has `name`, in any Unicode form.
fn has_name(names: &BTreeSet<String>, name: &str) -> bool {
    !names.is_empty() && {
        let name = nfc(name);
        names.iter().any(|n| nfc(n) == name)
    }
}

/// Removes `name` from `names`, in any Unicode form. Returns true when it
/// was there.
fn remove_name(names: &mut BTreeSet<String>, name: &str) -> bool {
    let (before, name) = (names.len(), nfc(name));
    names.retain(|n| nfc(n) != name);
    names.len() != before
}

impl Account {
    pub fn is_hidden_recent(&self, item: &CloudItem) -> bool {
        self.hidden_recent
            .iter()
            .any(|h| h.is(&item.id, &item.path))
    }

    /// Hides a file from "Recent", or shows it again. The file stays as it is.
    pub fn hide_recent(&mut self, file: HiddenFile, hide: bool) {
        self.hidden_recent.retain(|h| !h.is(&file.id, &file.path));
        if hide {
            self.hidden_recent.push(file);
        }
    }

    /// The rclone path of the account root, for example "onedrive:".
    /// The remote for rclone, for example "onedrive:" or
    /// "s3:bucket/folder/" (`remote_path`). A path ends with a slash: then
    /// rclone does not first check if the path is a file. With S3, that
    /// check turns the error of a revoked key into "is a file not a
    /// directory", and DriveCraft cannot ask for a new sign-in.
    pub fn remote_fs(&self) -> String {
        remote_fs(&self.id, &self.remote_path)
    }

    /// True when `path` syncs with the selection of the last sync.
    pub fn keeps(&self, path: &str) -> bool {
        nearest(path, self.entries())
    }

    fn entries(&self) -> impl Iterator<Item = (&String, bool)> {
        let on = self.pinned.iter().map(|p| (p, true));
        on.chain(self.excluded.iter().map(|p| (p, false)))
    }

    /// True when `path` syncs after the next sync applied the changes.
    fn will_keep(&self, path: &str) -> bool {
        nearest(path, self.next_entries())
    }

    /// The entries with the changes that wait.
    pub(crate) fn next_entries(&self) -> impl Iterator<Item = (&String, bool)> {
        let changed = |p: &String| self.pending_pin.contains(p) || self.pending_unpin.contains(p);
        self.entries()
            .filter(move |(p, _)| !changed(p))
            .chain(self.pending_pin.iter().map(|p| (p, true)))
            .chain(self.pending_unpin.iter().map(|p| (p, false)))
    }

    pub fn keep_state(&self, path: &str) -> KeepState {
        let parent_kept = path
            .rsplit_once('/')
            .is_some_and(|(parent, _)| self.will_keep(parent));
        if self.pending_unpin.contains(path) {
            KeepState::Pending { keep: false }
        } else if self.pending_pin.contains(path) {
            KeepState::Pending { keep: true }
        } else if !self.will_keep(path) {
            KeepState::NotKept
        } else if parent_kept {
            KeepState::Inherited
        } else {
            KeepState::Kept
        }
    }

    /// How the UI shows an online file. A file in the root has a switch
    /// (`set_keep_file`); a file in a folder follows its folder. It gives the
    /// same answer as `filter_rules`.
    pub fn file_state(&self, path: &str, download_blocked_files: bool) -> KeepState {
        if !self.file_can_sync(path, download_blocked_files) {
            return KeepState::NotKept;
        }
        let Some((parent, _)) = path.rsplit_once('/') else {
            return if has_name(&self.pending_files_off, path) {
                KeepState::Pending { keep: false }
            } else if has_name(&self.pending_files_on, path) {
                KeepState::Pending { keep: true }
            } else if has_name(&self.files_off, path) {
                KeepState::NotKept
            } else if self.awaiting_selection {
                KeepState::Pending { keep: true }
            } else {
                KeepState::Kept
            };
        };
        match (self.keeps(parent), self.will_keep(parent)) {
            (true, true) => KeepState::Inherited,
            (false, false) => KeepState::NotKept,
            (_, keep) => KeepState::Pending { keep },
        }
    }

    /// False for a file that the filter rules always exclude: a system file,
    /// a file that cannot sync, or a blocked file.
    pub fn file_can_sync(&self, path: &str, download_blocked_files: bool) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        !crate::snapshot::is_junk(name)
            && !has_name(&self.skipped_files, path)
            && (download_blocked_files || !has_name(&self.blocked_files, path))
    }

    /// Records a switch change of a file in the root. The next sync applies
    /// it. Before the first sync, no local copy exists, so the change applies
    /// at once.
    pub fn set_keep_file(&mut self, name: &str, keep: bool) {
        if !is_safe_relative(name) || name.contains('/') {
            return;
        }
        let was_on = remove_name(&mut self.pending_files_on, name);
        let was_off = remove_name(&mut self.pending_files_off, name);
        if self.awaiting_selection {
            remove_name(&mut self.files_off, name);
            if !keep {
                self.files_off.insert(name.to_string());
            }
            return;
        }
        let synced = !has_name(&self.files_off, name);
        match keep {
            true if !was_off && !synced => self.pending_files_on.insert(name.to_string()),
            false if !was_on && synced => self.pending_files_off.insert(name.to_string()),
            _ => false,
        };
    }

    /// The folders and the files that sync now and that the user switched
    /// off.
    pub fn switched_off(&self) -> impl Iterator<Item = &String> {
        let folders = self.pending_unpin.iter().filter(|p| self.keeps(p));
        let files = self.pending_files_off.iter();
        folders.chain(files.filter(|f| !has_name(&self.files_off, f)))
    }

    /// Records a switch change. The next sync applies it.
    pub fn set_keep(&mut self, path: &str, keep: bool) {
        // The switch of a folder is also for the folders inside it.
        self.pending_pin.retain(|p| !is_strictly_under(p, path));
        self.pending_unpin.retain(|p| !is_strictly_under(p, path));
        if keep {
            // The user tries again a folder that DriveCraft switched off. If
            // it still gives the error, DriveCraft switches it off again.
            self.unreadable.remove(&nfc(path));
            self.local_only.remove(path);
            if !self.pending_unpin.remove(path) && !self.will_keep(path) {
                self.pending_pin.insert(path.to_string());
            }
        } else if !self.pending_pin.remove(path) && self.will_keep(path) {
            self.pending_unpin.insert(path.to_string());
        }
    }

    /// `set_keep` for a folder and for all folders inside it: also those
    /// that have a different switch. `set_keep` alone does nothing when `path`
    /// has the state `keep` already, or when only folders inside it sync.
    pub fn set_keep_all(&mut self, path: &str, keep: bool) {
        self.set_keep(path, keep);
        let mut other: Vec<String> = self
            .next_entries()
            .filter(|(p, on)| *on != keep && is_strictly_under(p, path))
            .map(|(p, _)| p.clone())
            .collect();
        // The outer folders first: their change includes the inner ones.
        other.sort();
        for p in other {
            self.set_keep(&p, keep);
        }
    }

    /// True when a waiting change removes a folder or a file that syncs now. Then a
    /// sync with the old selection must run first: it protects the files.
    pub fn removes_folders(&self) -> bool {
        self.switched_off().next().is_some()
    }

    pub fn has_pending(&self) -> bool {
        !self.pending_pin.is_empty()
            || !self.pending_unpin.is_empty()
            || !self.pending_files_on.is_empty()
            || !self.pending_files_off.is_empty()
    }

    /// True when a sync also makes and removes the folders without files, so
    /// that a selected folder shows on this computer with all its subfolders.
    /// S3 has no real folders: bisync would remove a new empty folder again.
    pub fn syncs_empty_folders(&self) -> bool {
        crate::providers::provider(&self.provider).is_some_and(|p| p.backend != "s3")
    }

    /// Moves the pending changes into `pinned`, `excluded`, and `files_off`.
    /// Returns the folders and the files that synced until now and no longer sync, so that the caller
    /// can remove their local copies.
    pub fn apply_pending(&mut self) -> Vec<Removed> {
        let off = std::mem::take(&mut self.pending_unpin);
        let on = std::mem::take(&mut self.pending_pin);
        let old_excluded = self.excluded.clone();
        // A folder that did not sync can have files that are only on this
        // computer, so its local files stay.
        let removed: Vec<String> = off.iter().filter(|p| self.keeps(p)).cloned().collect();
        for p in off.iter().chain(&on) {
            self.pinned.retain(|q| q != p && !is_strictly_under(q, p));
            self.excluded.retain(|q| q != p && !is_strictly_under(q, p));
        }
        self.pinned.extend(on);
        self.excluded.extend(off);
        self.remove_useless_entries();
        self.needs_resync = true;
        for name in std::mem::take(&mut self.pending_files_on) {
            remove_name(&mut self.files_off, &name);
        }
        let mut files = Vec::new();
        for path in std::mem::take(&mut self.pending_files_off) {
            if !has_name(&self.files_off, &path) {
                self.files_off.insert(path.clone());
                files.push(Removed {
                    path,
                    stays: Vec::new(),
                    file: true,
                });
            }
        }
        removed
            .into_iter()
            .map(|path| Removed {
                stays: old_excluded
                    .iter()
                    .chain(&self.pinned)
                    .filter(|p| is_strictly_under(p, &path))
                    .cloned()
                    .collect(),
                path,
                file: false,
            })
            .chain(files)
            .collect()
    }

    /// `apply_pending` only for the switch-off of `folders` (and of files in
    /// the root), with the changes
    /// inside them. The other changes still wait.
    pub fn apply_some(&mut self, folders: &[String]) -> Vec<Removed> {
        let now = |p: &String| {
            folders
                .iter()
                .any(|f| p == f || is_strictly_under(&nfc(p), &nfc(f)))
        };
        let split = |set: &mut BTreeSet<String>| {
            let (stay, wait) = std::mem::take(set).into_iter().partition(now);
            *set = stay;
            wait
        };
        let mut on: BTreeSet<String> = split(&mut self.pending_pin);
        let mut off: BTreeSet<String> = split(&mut self.pending_unpin);
        let mut files_off: BTreeSet<String> = split(&mut self.pending_files_off);
        let mut files_on = std::mem::take(&mut self.pending_files_on);
        let removed = match self.pending_unpin.is_empty() && self.pending_files_off.is_empty() {
            true => Vec::new(),
            false => self.apply_pending(),
        };
        self.pending_pin.append(&mut on);
        self.pending_unpin.append(&mut off);
        self.pending_files_on.append(&mut files_on);
        self.pending_files_off.append(&mut files_off);
        removed
    }

    /// True when bisync lists this folder with the selection now: a synced
    /// folder, or a folder around one.
    pub fn lists_folder(&self, path: &str) -> bool {
        let path = nfc(path);
        self.is_synced_path(&format!("{path}/x"))
            || self
                .pinned
                .iter()
                .any(|p| is_strictly_under(&nfc(p), &path))
    }

    /// Takes the waiting changes of the `folders`, and of the folders inside
    /// them, out of this change, and of files in the root. The caller puts
    /// them back (`put_back`) after `apply_pending`, for the next sync.
    pub fn take_pending(&mut self, folders: &[String]) -> Waiting {
        let inside = |p: &String| folders.iter().any(|f| p == f || is_strictly_under(p, f));
        let split = |set: &mut BTreeSet<String>| {
            let (out, stay) = std::mem::take(set).into_iter().partition(inside);
            *set = stay;
            out
        };
        Waiting {
            pin: split(&mut self.pending_pin),
            unpin: split(&mut self.pending_unpin),
            files_on: split(&mut self.pending_files_on),
            files_off: split(&mut self.pending_files_off),
        }
    }

    pub fn put_back(&mut self, mut waiting: Waiting) {
        self.pending_pin.append(&mut waiting.pin);
        self.pending_unpin.append(&mut waiting.unpin);
        self.pending_files_on.append(&mut waiting.files_on);
        self.pending_files_off.append(&mut waiting.files_off);
    }

    /// An entry that does not change the state of its parent folder is not
    /// necessary: a folder inside a synced folder syncs too.
    fn remove_useless_entries(&mut self) {
        let mut entries: Vec<(String, bool)> =
            self.entries().map(|(p, on)| (p.clone(), on)).collect();
        entries.sort_by_key(|(p, _)| p.matches('/').count());
        let mut used: Vec<(String, bool)> = Vec::new();
        for (path, on) in entries {
            if nearest(&path, used.iter().map(|(p, on)| (p, *on))) != on {
                used.push((path, on));
            }
        }
        let side = |keep: bool| {
            let side = used.iter().filter(move |(_, on)| *on == keep);
            side.map(|(p, _)| p.clone()).collect()
        };
        (self.pinned, self.excluded) = (side(true), side(false));
    }

    /// Records a top-level folder that the provider does not let rclone
    /// read, and switches it off. Nothing is deleted. The caller marks only
    /// a folder without local files (`has_local_files`). The folder list
    /// still shows it, and `set_keep` can switch it on again. The next sync
    /// is a resync, because the filter rules change. Returns false when the
    /// folder was known already (in any Unicode form).
    pub fn mark_unreadable(&mut self, folder: &str) -> bool {
        if !self.unreadable.insert(nfc(folder)) {
            return false;
        }
        // The name in the error and the name in the selection can be in
        // different Unicode forms. The filter rules match both forms. A
        // selected folder inside it (`Docs/Work` of `Docs`) goes too: else
        // its rule stays, and the next sync stops at the folder again.
        let name = nfc(folder);
        let inside = |path: &String| {
            let path = nfc(path);
            path == name || is_strictly_under(&path, &name)
        };
        self.pinned.retain(|p| !inside(p));
        self.excluded.retain(|p| !inside(p));
        self.pending_pin.retain(|p| !inside(p));
        self.pending_unpin.retain(|p| !inside(p));
        self.needs_resync = true;
        true
    }

    /// The local copies of a file in the root, in the NFC and the NFD form of
    /// its name. Links and folders are not copies.
    pub fn local_file_forms(&self, name: &str) -> impl Iterator<Item = PathBuf> {
        let mut forms = vec![nfc(name), nfd(name)];
        forms.dedup();
        let safe = is_safe_relative(name) && !name.contains('/');
        let paths: Vec<PathBuf> = forms.iter().map(|f| self.local_dir.join(f)).collect();
        paths.into_iter().filter(move |p| {
            safe && fs::symlink_metadata(p).is_ok_and(|meta| meta.file_type().is_file())
        })
    }

    /// True when the top-level or nested `folder` holds a file on this
    /// computer (`holds_files`), in the NFC or the NFD form of its name.
    /// An unsafe path counts as one with files.
    pub fn has_local_files(&self, folder: &str) -> bool {
        !is_safe_relative(folder)
            || [nfc(folder), nfd(folder)].iter().any(|form| {
                link_on_path(&self.local_dir, form) || holds_files(&self.local_dir.join(form))
            })
    }

    /// Removes the local copy of `folder`, in the NFC and the NFD form of
    /// its name, when it holds no files: only system files and empty
    /// folders go (`remove_without_files`). A missing copy is no error.
    ///
    /// Each operation goes through the handle of a folder that DriveCraft
    /// opened, from the local folder down, and no link is followed (`cap-std`
    /// keeps each operation in its folder). So the removal stays in the local
    /// folder, also when another process changes a path during the removal.
    pub fn remove_copy_without_files(&self, folder: &str) -> std::io::Result<()> {
        use std::io::ErrorKind;
        if !is_safe_relative(folder) {
            return Ok(());
        }
        let root = match Dir::open_ambient_dir(&self.local_dir, ambient_authority()) {
            Ok(root) => root,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        'forms: for form in [nfc(folder), nfd(folder)] {
            let parts: Vec<&str> = form.split('/').collect();
            let Some((last, parents)) = parts.split_last() else {
                continue;
            };
            // A link in a parent folder (`Docs` of `Docs/Old`) gives an
            // error. `has_local_files` refuses such a path before, so this
            // is only a second guard.
            let mut parent = root.try_clone()?;
            for part in parents {
                let next = open_dir_nofollow(&parent, part.as_ref());
                parent = match next {
                    Ok(next) => next,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue 'forms,
                    Err(e) => return Err(e),
                };
            }
            // Only a missing copy is no error. A file or a link in the place
            // of the folder, or a path that DriveCraft cannot read, stays,
            // and the folder waits for the sync with the old selection.
            match parent.symlink_metadata(last) {
                Ok(meta) if meta.is_dir() => remove_without_files(&parent, last.as_ref())?,
                Ok(_) => return Err(ErrorKind::AlreadyExists.into()),
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The folders that wait to be switched off and have no files on this
    /// computer (no local copy, or only empty folders and system files).
    /// They need no sync with the old selection before the change: it
    /// protects only local files. That sync can fail at the folder itself,
    /// and then the change never applied (issue #26).
    pub fn unpins_without_files(&self) -> Vec<String> {
        self.pending_unpin
            .iter()
            .filter(|p| self.keeps(p) && !self.has_local_files(p))
            .cloned()
            .collect()
    }

    /// `unpins_without_files`, but only when the local folder exists and
    /// `check_local_dir` accepts it (`home`, `other_accounts`). Switching
    /// them off makes the next sync a resync, and a resync creates a
    /// missing folder: the missing-folder check must stop that sync.
    pub fn unpins_to_drop(&self, home: &Path, other_accounts: &[PathBuf]) -> Vec<String> {
        if !self.local_dir.is_dir()
            || check_local_dir(&self.local_dir, home, other_accounts).is_err()
        {
            return Vec::new();
        }
        self.unpins_without_files()
    }

    /// Switches off the `folders` at once, without a sync before. Only for
    /// the folders of `unpins_to_drop`. It checks again that each folder has
    /// no local files, because a file can have come since the first check,
    /// and removes the local copy first (`remove_copy_without_files`). Only
    /// a folder whose copy is gone leaves the selection. A folder with files
    /// or a failed removal stays in `pending_unpin`: the sync with the old
    /// selection runs for it. Returns the result of each removal.
    pub fn drop_unpins(&mut self, folders: &[String]) -> Vec<(String, std::io::Result<()>)> {
        let mut results = Vec::new();
        for folder in folders {
            if !self.pending_unpin.contains(folder) || self.has_local_files(folder) {
                continue;
            }
            let removed = self.remove_copy_without_files(folder);
            if removed.is_ok() {
                self.pending_unpin.remove(folder);
                self.pinned.retain(|q| !is_strictly_under(q, folder));
                self.excluded.retain(|q| !is_strictly_under(q, folder));
                self.pinned.remove(folder);
                self.excluded.insert(folder.clone());
                self.remove_useless_entries();
                self.needs_resync = true;
            }
            results.push((folder.clone(), removed));
        }
        results
    }

    /// The top-level folders whose files are only on this computer: the
    /// `local_only` folders that exist, and `new_local_folders`. The
    /// sign-out window lists them, because they go to the Trash too.
    /// Unlike `new_local_folders`, a folder or an entry that DriveCraft
    /// cannot read gives an error, so that the caller does not take it as
    /// "no folders".
    /// Hidden folders and folders with a system-file name count too, when
    /// they hold files (`hidden_folders_with_files`).
    pub fn folders_only_here(&self) -> std::io::Result<Vec<String>> {
        let (new, hidden) = self.local_folders(true)?;
        let mut out: Vec<String> = self
            .local_only
            .iter()
            .filter(|name| self.local_dir.join(name).is_dir())
            .cloned()
            .chain(new)
            .chain(hidden)
            // Files that the user put in a folder that does not sync.
            .chain(
                self.excluded
                    .iter()
                    .filter(|p| self.has_local_files(p))
                    .cloned(),
            )
            // A local file with the name of a file that does not sync.
            .chain(
                self.files_off
                    .iter()
                    .filter(|f| self.local_file_forms(f).next().is_some())
                    .cloned(),
            )
            .collect();
        out.sort_by_key(|n| n.to_lowercase());
        out.dedup();
        Ok(out)
    }

    /// The top-level folders in the local folder that do not sync and are
    /// not in `local_only`. The user made them on this computer, so the UI
    /// asks if they sync. Hidden folders and system files are not included.
    pub fn new_local_folders(&self) -> Vec<String> {
        self.local_folders(false)
            .map(|(new, _)| new)
            .unwrap_or_default()
    }

    /// Shows all files in Finder and downloads only what the user opens. The
    /// local folder does not sync. Before the first sync, no folder stays
    /// selected: a later **Sync the local folder** then downloads only what
    /// the user switches on.
    pub fn start_on_demand(&mut self) {
        self.in_finder = true;
        self.local_sync = false;
        if self.awaiting_selection {
            self.pending_pin.clear();
        }
    }

    /// The top-level folders that do not sync, have a hidden name (".…") or
    /// a system-file name, and hold files. The new-folder prompt does not
    /// ask about them, but their files go to the Trash at a sign-out with
    /// the Trash, so the sign-out window lists them.
    pub fn hidden_folders_with_files(&self) -> Vec<String> {
        self.local_folders(false)
            .map(|(_, hidden)| hidden)
            .unwrap_or_default()
    }

    /// `new_local_folders`, and `hidden_folders_with_files`. With `strict`,
    /// a folder, an entry, or a name that DriveCraft cannot read gives an
    /// error; else it is skipped.
    fn local_folders(&self, strict: bool) -> std::io::Result<(Vec<String>, Vec<String>)> {
        // The link shows the files online: none of them is only here.
        if crate::cloud_link::is_link(&self.local_dir, &dirs::home_dir().unwrap_or_default()) {
            return Ok(Default::default());
        }
        let entries = fs::read_dir(&self.local_dir)?;
        // macOS can store a name in NFD and OneDrive in NFC, so compare in NFC.
        let known: BTreeSet<String> = self
            .pinned
            .iter()
            .chain(&self.pending_pin)
            .chain(&self.pending_unpin)
            .map(|p| p.split('/').next().unwrap_or(p))
            .chain(self.local_only.iter().map(String::as_str))
            // A switched-off unreadable folder with files on this computer
            // shows: its files are not online.
            .chain(
                self.unreadable
                    .iter()
                    .filter(|name| !self.has_local_files(name))
                    .map(String::as_str),
            )
            .map(nfc)
            .collect();
        let mut out = Vec::new();
        let mut hidden = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if strict => return Err(e),
                Err(_) => continue,
            };
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                Err(_) if strict => return Err(std::io::ErrorKind::InvalidData.into()),
                Err(_) => continue,
            };
            // Links are not followed.
            let is_dir = match entry.file_type() {
                Ok(kind) => kind.is_dir(),
                Err(e) if strict => return Err(e),
                Err(_) => continue,
            };
            if !is_dir || known.contains(&nfc(&name)) {
                continue;
            }
            if !name.starts_with('.') && !crate::snapshot::is_junk(&name) {
                out.push(name);
            } else if holds_files(&entry.path()) {
                hidden.push(name);
            }
        }
        out.sort_by_key(|n| n.to_lowercase());
        hidden.sort_by_key(|n| n.to_lowercase());
        Ok((out, hidden))
    }

    /// Removes the `local_only` entries whose local folder no longer exists.
    /// Returns true when an entry was removed.
    pub fn prune_local_only(&mut self) -> bool {
        let before = self.local_only.len();
        let dir = self.local_dir.clone();
        self.local_only.retain(|name| dir.join(name).is_dir());
        self.local_only.len() != before
    }

    /// True for a local file path (relative, "/" separators) that syncs:
    /// a file in the root, or a file in a synced folder.
    pub fn is_synced_path(&self, rel: &str) -> bool {
        if !rel.contains('/') {
            return !has_name(&self.files_off, rel);
        }
        let rel = nfc(rel);
        let forms: Vec<(String, bool)> = self.entries().map(|(p, on)| (nfc(p), on)).collect();
        nearest(&rel, forms.iter().map(|(p, on)| (p, *on)))
    }

    /// The rclone filter rules: no system files, no files that cannot sync,
    /// no blocked files (unless `download_blocked_files`), then the files in
    /// the root and the synced folders.
    pub fn filter_rules(&self, download_blocked_files: bool) -> String {
        let mut out = String::from("# Generated by DriveCraft. Do not edit.\n");
        // The file lists of older versions have no folders. A change of the
        // rules makes the next sync a resync, which never deletes.
        if self.syncs_empty_folders() {
            out.push_str("# Empty folders sync too.\n");
        }
        for junk in crate::snapshot::JUNK {
            out.push_str(&format!("- {junk}\n"));
        }
        let backend = crate::providers::provider(&self.provider).map_or("", |p| p.backend);
        for folder in crate::sftp::private_folders(backend) {
            out.push_str(&format!("- /{folder}/**\n"));
        }
        let blocked = self
            .blocked_files
            .iter()
            .filter(|_| !download_blocked_files);
        let off = self.files_off.iter();
        for path in self.skipped_files.iter().chain(blocked).chain(off) {
            let mut forms = vec![nfc(path), nfd(path)];
            forms.dedup();
            for form in forms {
                out.push_str(&format!("- /{}\n", escape_glob(&form)));
            }
        }
        out.push_str("+ /*\n");
        // A name can be NFC on one side and NFD on the other, so a name
        // that has two forms gets a rule for each form.
        // The first rule that matches wins, so the rules of the inner folders
        // come first.
        let mut entries: Vec<(&String, bool)> = self.entries().collect();
        if !self.excluded.is_empty() {
            entries.sort_by_key(|(p, _)| std::cmp::Reverse(p.matches('/').count()));
        }
        for (p, on) in entries {
            let sign = if on { '+' } else { '-' };
            let mut forms = vec![nfc(p), nfd(p)];
            forms.dedup();
            for form in forms {
                out.push_str(&format!("{sign} /{}/**\n", escape_glob(&form)));
            }
        }
        out.push_str("- **\n");
        out
    }
}

/// True when `rules` are the filter rules of the last resync. At each
/// resync, bisync stores the MD5 of the filter file in `<filter file>.md5`.
/// Later, bisync stops if the file has a different MD5, until the next
/// resync. `stored_md5` is the content of that file, if it exists.
pub fn filters_match_last_resync(rules: &str, stored_md5: Option<&str>) -> bool {
    stored_md5.is_some_and(|stored| stored.trim().eq_ignore_ascii_case(&filters_md5(rules)))
}

/// The MD5 of the filter rules, as bisync stores it.
pub fn filters_md5(rules: &str) -> String {
    use md5::{Digest, Md5};
    Md5::digest(rules.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Gives the files of a settings folder from before more accounts the names
/// of account `id`. The MD5 of the filter rules moves with them, so the next
/// sync needs no resync. A file that has its new name already stays.
fn rename_one_account_files(dir: &Path, id: &str) {
    for (old, new) in [
        ("filters.txt".to_string(), format!("filters-{id}.txt")),
        (
            "filters.txt.md5".to_string(),
            format!("filters-{id}.txt.md5"),
        ),
        ("snapshot.json".to_string(), format!("snapshot-{id}.json")),
    ] {
        let (old, new) = (dir.join(old), dir.join(new));
        if old.exists() && !new.exists() {
            let _ = fs::rename(old, new);
        }
    }
}

pub fn nfc(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    s.nfc().collect()
}

fn nfd(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    s.nfd().collect()
}

/// True when `path` holds a file that a sync can upload: any entry that is
/// not a folder or a system file (`snapshot::JUNK`), in any subfolder. A
/// link counts as a file, and is not followed. A path or a folder that
/// DriveCraft cannot read counts as one with files, so that nothing is
/// deleted that DriveCraft did not see. A missing path holds no files.
pub(crate) fn holds_files(path: &Path) -> bool {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) => return e.kind() != std::io::ErrorKind::NotFound,
    };
    if !meta.is_dir() {
        return true;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return true;
    };
    entries.into_iter().any(|entry| {
        let Ok(entry) = entry else {
            return true;
        };
        let junk = entry
            .file_name()
            .to_str()
            .is_some_and(crate::snapshot::is_junk);
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir {
            holds_files(&entry.path())
        } else {
            !junk
        }
    })
}

/// Removes the folder `name` in `parent` when it holds no files: it
/// deletes the system files (`snapshot::JUNK`) and then each empty folder,
/// from the bottom up. It deletes no other file: a folder that is not empty
/// gives an error, also when a file comes during the removal. A link is not
/// followed, and each operation goes through a folder handle.
fn remove_without_files(parent: &Dir, name: &std::ffi::OsStr) -> std::io::Result<()> {
    {
        let dir = open_dir_nofollow(parent, name.as_ref())?;
        for entry in dir.entries()? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let child = entry.file_name();
            if kind.is_dir() {
                remove_without_files(&dir, &child)?;
            } else if !kind.is_symlink() && child.to_str().is_some_and(crate::snapshot::is_junk) {
                writable(&dir, &child)?;
                dir.remove_file(&child)?;
            }
        }
    } // The handle of the folder closes before its removal (Windows).
    // `remove_dir` fails when the folder is not empty.
    writable(parent, name)?;
    parent.remove_dir(name)
}

/// Opens the folder `name` in `dir`. A link gives an error: it is not
/// followed, also not to a folder in `dir`.
fn open_dir_nofollow(dir: &Dir, name: &Path) -> std::io::Result<Dir> {
    let file = dir.try_clone()?.into_std_file();
    cap_primitives::fs::open_dir_nofollow(&file, name).map(Dir::from_std_file)
}

/// On Windows, clears the read-only attribute of `name` in `dir`, so that
/// a delete works. A folder with a custom icon has it, and `desktop.ini`
/// often has it too. `remove_dir_all` does the same. Other systems need
/// nothing.
#[cfg(windows)]
fn writable(dir: &Dir, name: &std::ffi::OsStr) -> std::io::Result<()> {
    let mut permissions = dir.symlink_metadata(name)?.permissions();
    if permissions.readonly() {
        permissions.set_readonly(false);
        dir.set_permissions(name, permissions)?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn writable(_dir: &Dir, _name: &std::ffi::OsStr) -> std::io::Result<()> {
    Ok(())
}

/// True when a part of `relative` in `base` is a link, from the first part
/// to the last one. A missing part ends the check: nothing is below it.
pub(crate) fn link_on_path(base: &Path, relative: &str) -> bool {
    let mut path = base.to_path_buf();
    for part in Path::new(relative).components() {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// The state of the nearest entry: `path` itself, or a folder around it.
/// Without an entry, false.
pub(crate) fn nearest<'a>(path: &str, entries: impl Iterator<Item = (&'a String, bool)>) -> bool {
    entries
        .filter(|(p, _)| *p == path || is_strictly_under(path, p))
        .max_by_key(|(p, _)| p.len())
        .is_some_and(|(_, on)| on)
}

pub(crate) fn is_strictly_under(path: &str, ancestor: &str) -> bool {
    path.len() > ancestor.len() + 1
        && path.starts_with(ancestor)
        && path.as_bytes()[ancestor.len()] == b'/'
}

fn escape_glob(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// True when the path is a safe relative path inside the local folder of
/// the account. On Windows, `\` is a separator too, and a drive (`C:`) or a
/// root makes `local_dir.join(path)` leave the folder, so each part must be
/// a plain name. A provider can give such a name (S3, SFTP): `\` and `:`
/// are valid there. On macOS and Linux, `\` and `:` are plain characters.
pub fn is_safe_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(pinned: &[&str]) -> Account {
        Account {
            id: "onedrive".into(),
            pinned: pinned.iter().map(|s| s.to_string()).collect(),
            ..Account::default()
        }
    }

    #[test]
    fn a_hidden_recent_file_stays_hidden_after_a_move_or_a_save() {
        let item = |id: &str, path: &str| CloudItem {
            id: id.into(),
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
            ..CloudItem::default()
        };
        let mut a = Account::default();
        a.hide_recent(
            HiddenFile::of(&item("d#A", "Docs/Informaci\u{f3}n.docx")),
            true,
        );
        a.hide_recent(HiddenFile::of(&item("x#B", "")), true);
        for (id, path, hidden) in [
            ("D#a", "Other/New.docx", true),
            ("d#C", "Docs/Informacio\u{301}n.docx", true),
            ("", "Docs/Informaci\u{f3}n.docx", true),
            ("x#b", "", true),
            ("d#C", "Docs/Other.docx", false),
            ("x#C", "", false),
            ("", "", false),
        ] {
            assert_eq!(a.is_hidden_recent(&item(id, path)), hidden, "{id} {path}");
        }
        let all = Settings {
            accounts: vec![a.clone(), Account::default()],
            ..Settings::default()
        };
        let text = toml::to_string(&all).unwrap();
        let again: Settings = toml::from_str(&text).unwrap();
        assert_eq!(again.accounts[0].hidden_recent, a.hidden_recent);
        a.hide_recent(HiddenFile::of(&item("d#A", "Other/New.docx")), false);
        assert_eq!(a.hidden_recent.len(), 1);
    }

    #[test]
    fn only_the_first_performance_defaults_change() {
        let perf = |transfers: u32| {
            let settings = Settings {
                perf: Perf {
                    transfers,
                    ..Perf::first_defaults()
                },
                ..Settings::default()
            };
            let text = toml::to_string(&settings).unwrap();
            Settings::parse(&text).unwrap().0.perf
        };
        assert_eq!(perf(4), Perf::default());
        // The user chose another value.
        assert_eq!(perf(6).transfers, 6);
        assert_eq!(perf(6).onedrive_chunk_size, "10Mi");
    }

    #[test]
    fn the_remote_has_the_path_of_the_account() {
        assert_eq!(settings(&[]).remote_fs(), "onedrive:");
        let s3 = Account {
            id: "s3".into(),
            remote_path: "bucket/Mein Ordner".into(),
            ..Account::default()
        };
        assert_eq!(s3.remote_fs(), "s3:bucket/Mein Ordner/");
        // Settings without the value (all accounts before S3) keep the root.
        let old: Account = toml::from_str("id = \"onedrive\"").unwrap();
        assert_eq!(old.remote_fs(), "onedrive:");
    }

    #[test]
    fn keep_state_of_child_of_kept_folder_is_inherited() {
        let s = settings(&["Docs"]);
        assert_eq!(s.keep_state("Docs"), KeepState::Kept);
        assert_eq!(s.keep_state("Docs/Work"), KeepState::Inherited);
        assert_eq!(s.keep_state("Docs2"), KeepState::NotKept);
    }

    #[test]
    fn a_file_follows_its_folder_and_a_root_file_syncs() {
        let mut s = settings(&["Docs"]);
        assert_eq!(s.file_state("a.txt", false), KeepState::Kept);
        assert_eq!(s.file_state("Docs/a.txt", false), KeepState::Inherited);
        assert_eq!(s.file_state("Music/a.mp3", false), KeepState::NotKept);
        s.set_keep("Music", true);
        s.set_keep("Docs", false);
        let pending = |keep| KeepState::Pending { keep };
        assert_eq!(s.file_state("Music/a.mp3", false), pending(true));
        assert_eq!(s.file_state("Docs/Sub/a.txt", false), pending(false));
        // Files that the filter rules exclude stay only online.
        assert_eq!(s.file_state(".DS_Store", false), KeepState::NotKept);
        s.blocked_files = ["caf\u{e9}.zip".to_string()].into();
        let nfd = "cafe\u{301}.zip";
        assert_eq!(s.file_state(nfd, false), KeepState::NotKept);
        assert_eq!(s.file_state(nfd, true), KeepState::Kept);
        s.awaiting_selection = true;
        assert_eq!(s.file_state("a.txt", false), pending(true));
    }

    #[test]
    fn a_root_file_can_stay_online() {
        let (composed, decomposed) = ("caf\u{e9}.txt", "cafe\u{301}.txt");
        let mut s = settings(&["Docs"]);
        s.needs_resync = false;
        s.set_keep_file(composed, false);
        assert_eq!(
            s.file_state(composed, false),
            KeepState::Pending { keep: false }
        );
        assert!(s.has_pending() && s.removes_folders());
        // Until the next sync, the old selection is valid.
        assert!(s.is_synced_path(decomposed));
        // An undo leaves nothing, also in the other Unicode form.
        s.set_keep_file(decomposed, true);
        assert!(!s.has_pending());

        s.set_keep_file(composed, false);
        s.set_keep("Docs", false);
        let removed = s.apply_some(&[composed.to_string()]);
        assert_eq!(removed.len(), 1);
        assert!(removed[0].file && removed[0].path == composed);
        assert!(s.needs_resync && s.pending_unpin.contains("Docs"));
        assert_eq!(s.file_state(composed, false), KeepState::NotKept);
        assert!(!s.is_synced_path(decomposed) && s.is_synced_path("other.txt"));
        // The rules are for both forms, and come before the root files.
        let rules = s.filter_rules(false);
        let root = rules.find("+ /*\n").unwrap();
        for name in [composed, decomposed] {
            assert!(rules.find(&format!("- /{name}\n")).unwrap() < root);
        }

        s.set_keep_file(decomposed, true);
        s.set_keep("Docs", true);
        assert!(!s.removes_folders());
        assert!(s.apply_pending().is_empty());
        assert!(s.files_off.is_empty() && s.is_synced_path(composed));

        // Only a plain name in the root, and at once before the first sync.
        s.set_keep_file("Docs/a.txt", false);
        s.set_keep_file("..", false);
        assert!(!s.has_pending());
        s.awaiting_selection = true;
        s.set_keep_file("a.txt", false);
        assert!(!s.has_pending() && s.files_off.contains("a.txt"));
        s.set_keep_file("a.txt", true);
        assert!(s.files_off.is_empty());
    }

    #[test]
    fn set_keep_and_undo_leaves_no_pending_change() {
        let mut s = settings(&["Docs"]);
        s.set_keep("Photos", true);
        s.set_keep("Photos", false);
        s.set_keep("Docs", false);
        s.set_keep("Docs", true);
        assert!(!s.has_pending());
    }

    #[test]
    fn a_folder_inside_a_synced_folder_can_stay_online() {
        let mut s = settings(&["Docs"]);
        s.set_keep("Docs/Old", false);
        assert_eq!(s.keep_state("Docs/Old"), KeepState::Pending { keep: false });
        assert!(s.removes_folders());
        // Until the next sync, the old selection is valid.
        assert!(s.is_synced_path("Docs/Old/a.txt"));
        let removed = s.apply_pending();
        assert_eq!(removed[0].path, "Docs/Old");
        assert_eq!(s.keep_state("Docs"), KeepState::Kept);
        assert_eq!(s.keep_state("Docs/New"), KeepState::Inherited);
        assert_eq!(s.keep_state("Docs/Old"), KeepState::NotKept);
        assert_eq!(s.keep_state("Docs/Old/Sub"), KeepState::NotKept);
        assert!(s.is_synced_path("Docs/a.txt") && !s.is_synced_path("Docs/Old/a.txt"));
        assert!(s.is_synced_path("Docs/Older/a.txt"));

        // A folder inside it can sync again: the inner rule comes first.
        s.set_keep("Docs/Old/Best", true);
        assert!(s.apply_pending().is_empty());
        assert!(s.is_synced_path("Docs/Old/Best/a.txt"));
        let rules = s.filter_rules(false);
        assert!(rules.ends_with("+ /Docs/Old/Best/**\n- /Docs/Old/**\n+ /Docs/**\n- **\n"));

        // The files of a folder that did not sync stay on this computer.
        s.set_keep("Docs", false);
        let removed = s.apply_pending();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].stays, vec!["Docs/Old"]);
        assert!(s.pinned.is_empty() && s.excluded.is_empty());

        // On again, with one folder off at once: nothing synced, so no local
        // copy goes.
        s.set_keep("Docs", true);
        s.set_keep("Docs/Old", false);
        assert!(!s.removes_folders());
        assert!(s.unpins_without_files().is_empty());
        assert!(s.apply_pending().is_empty());
        assert_eq!(s.keep_state("Docs/Old"), KeepState::NotKept);
        // The folder around it goes on: all folders inside sync.
        s.set_keep("Docs/Old", true);
        assert_eq!(s.keep_state("Docs/Old"), KeepState::Pending { keep: true });
        s.apply_pending();
        assert_eq!(s.keep_state("Docs/Old"), KeepState::Inherited);
        assert!(s.excluded.is_empty());

        // Off around a folder that stays on.
        s.set_keep("Docs", false);
        s.set_keep("Docs/Work", true);
        let removed = s.apply_pending();
        assert_eq!(removed[0].stays, vec!["Docs/Work"]);
        assert_eq!(s.pinned.iter().collect::<Vec<_>>(), vec!["Docs/Work"]);
        assert!(s.excluded.is_empty());
    }

    #[test]
    fn an_unreadable_folder_leaves_the_selection() {
        // Issue #26: a new OneDrive account selects all top-level folders,
        // also the Personal Vault.
        let mut s = settings(&["Docs", "Personal Vault"]);
        s.needs_resync = false;
        s.set_keep("Personal Vault", false);
        assert!(s.mark_unreadable("Personal Vault"));
        assert!(!s.mark_unreadable("Personal Vault"));
        assert!(!s.has_pending());
        assert_eq!(s.pinned.iter().collect::<Vec<_>>(), vec!["Docs"]);
        assert!(s.needs_resync);
        // The user can switch it on again to try once more. If it still
        // gives the error, DriveCraft switches it off again.
        s.set_keep("Personal Vault", true);
        assert!(s.unreadable.is_empty());
        assert!(s.pending_pin.contains("Personal Vault"));
        assert!(s.mark_unreadable("Personal Vault"));
        assert!(!s.has_pending());
        let mut new = settings(&[]);
        new.pending_pin.insert("Persönlicher Tresor".into());
        new.mark_unreadable("Persönlicher Tresor");
        assert!(!new.has_pending());
        // The error can give the name in another Unicode form.
        let mut nfd_pinned = settings(&["Perso\u{308}nlicher Tresor"]);
        assert!(nfd_pinned.mark_unreadable("Pers\u{f6}nlicher Tresor"));
        assert!(nfd_pinned.pinned.is_empty());
        // A selected folder inside it goes too, but not a folder with a
        // similar name.
        let mut nested = settings(&["Docs/Work", "Docs2", "Photos"]);
        nested.pending_pin.insert("Docs/New".into());
        assert!(nested.mark_unreadable("Docs"));
        assert_eq!(
            nested.pinned.iter().collect::<Vec<_>>(),
            vec!["Docs2", "Photos"]
        );
        assert!(nested.pending_pin.is_empty());
        // The name is stored in NFC, so the other form is known too.
        assert!(!nfd_pinned.mark_unreadable("Perso\u{308}nlicher Tresor"));
        nfd_pinned.set_keep("Perso\u{308}nlicher Tresor", true);
        assert!(nfd_pinned.unreadable.is_empty());
    }

    #[test]
    fn no_fast_switch_off_without_a_usable_local_folder() {
        let base = std::env::temp_dir().join(format!("dc-unpin-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        let dir = home.join("DriveCraft/OneDrive");
        let mut s = Account {
            local_dir: dir.clone(),
            ..settings(&["Empty", "Docs"])
        };
        s.set_keep("Empty", false);
        // A moved or deleted folder: a resync would create it again.
        assert!(s.unpins_to_drop(&home, &[]).is_empty());
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(s.unpins_to_drop(&home, &[]), vec!["Empty".to_string()]);
        // A folder that `check_local_dir` refuses.
        assert!(
            s.unpins_to_drop(&home, std::slice::from_ref(&dir))
                .is_empty()
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn remove_copy_without_files_deletes_only_system_files() {
        let dir = std::env::temp_dir().join(format!("dc-remove-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Empty/Sub")).unwrap();
        fs::write(dir.join("Empty/Sub/.DS_Store"), "x").unwrap();
        fs::create_dir_all(dir.join("Full/Sub")).unwrap();
        fs::write(dir.join("Full/Sub/report.pdf"), "x").unwrap();
        fs::write(dir.join("Full/Thumbs.db"), "x").unwrap();
        // macOS can store a name in NFD; the selection has NFC.
        fs::create_dir_all(dir.join("Cafe\u{301}/Sub")).unwrap();
        let s = Account {
            local_dir: dir.clone(),
            ..settings(&[])
        };
        s.remove_copy_without_files("Empty").unwrap();
        assert!(!dir.join("Empty").exists());
        s.remove_copy_without_files("Caf\u{e9}").unwrap();
        assert!(!dir.join("Cafe\u{301}").exists());
        s.remove_copy_without_files("Missing").unwrap();
        // A file that came after the check stays: the removal fails.
        assert!(s.remove_copy_without_files("Full").is_err());
        // A file in the place of the folder is not a removed copy.
        fs::write(dir.join("Plain"), "x").unwrap();
        assert!(s.remove_copy_without_files("Plain").is_err());
        assert!(dir.join("Plain").exists());
        assert!(dir.join("Full/Sub/report.pdf").exists());
        #[cfg(unix)]
        {
            // A link is not followed, also when it is a parent folder.
            fs::create_dir_all(dir.join("Target/Old")).unwrap();
            fs::write(dir.join("Target/.DS_Store"), "x").unwrap();
            fs::write(dir.join("Target/Old/.DS_Store"), "x").unwrap();
            std::os::unix::fs::symlink(dir.join("Target"), dir.join("Link")).unwrap();
            assert!(s.has_local_files("Link"));
            assert!(s.remove_copy_without_files("Link").is_err());
            assert!(dir.join("Target/.DS_Store").exists());
            assert!(s.has_local_files("Link/Old"));
            assert!(s.remove_copy_without_files("Link/Old").is_err());
            assert!(dir.join("Target/Old/.DS_Store").exists());
        }
        #[cfg(windows)]
        {
            // A folder with a custom icon: the folder and desktop.ini are
            // read-only.
            fs::create_dir_all(dir.join("Icon")).unwrap();
            fs::write(dir.join("Icon/desktop.ini"), "x").unwrap();
            for path in [dir.join("Icon/desktop.ini"), dir.join("Icon")] {
                let mut permissions = fs::metadata(&path).unwrap().permissions();
                permissions.set_readonly(true);
                fs::set_permissions(&path, permissions).unwrap();
            }
            s.remove_copy_without_files("Icon").unwrap();
            assert!(!dir.join("Icon").exists());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_without_local_files_needs_no_sync_before_the_switch_off() {
        let dir = std::env::temp_dir().join(format!("dc-unpin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Empty/Sub")).unwrap();
        fs::write(dir.join("Empty/Sub/.DS_Store"), "x").unwrap();
        fs::create_dir_all(dir.join("Full/Sub")).unwrap();
        fs::write(dir.join("Full/Sub/report.pdf"), "x").unwrap();
        // macOS can store a name in NFD: the files are in that form.
        fs::create_dir_all(dir.join("Cafe\u{301}")).unwrap();
        fs::write(dir.join("Cafe\u{301}/menu.txt"), "x").unwrap();
        let mut s = Account {
            local_dir: dir.clone(),
            ..settings(&["Empty", "Full", "Missing", "Caf\u{e9}", "Docs"])
        };
        for folder in ["Empty", "Full", "Missing", "Caf\u{e9}"] {
            s.set_keep(folder, false);
        }
        s.needs_resync = false;
        let empty = s.unpins_without_files();
        assert_eq!(empty, vec!["Empty".to_string(), "Missing".to_string()]);
        // A file came in "Empty/Sub" after the first check: the folder
        // waits for the sync with the old selection, and the file stays.
        fs::write(dir.join("Empty/Sub/new.txt"), "x").unwrap();
        assert!(
            s.drop_unpins(&empty)
                .iter()
                .all(|(f, r)| f == "Missing" && r.is_ok())
        );
        assert!(s.pending_unpin.contains("Empty"));
        assert!(dir.join("Empty/Sub/new.txt").exists());
        fs::remove_file(dir.join("Empty/Sub/new.txt")).unwrap();
        let results = s.drop_unpins(&empty);
        assert_eq!(results.len(), 1);
        assert!(!dir.join("Empty").exists());
        assert_eq!(
            s.pending_unpin.iter().collect::<Vec<_>>(),
            vec!["Caf\u{e9}", "Full"]
        );
        assert_eq!(
            s.pinned.iter().collect::<Vec<_>>(),
            vec!["Caf\u{e9}", "Docs", "Full"]
        );
        assert!(s.needs_resync);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_pending_removes_nested_entries_and_returns_removed() {
        let mut s = settings(&["Docs/Work", "Music"]);
        s.set_keep("Docs", true);
        s.set_keep("Music", false);
        let removed = s.apply_pending();
        let paths: Vec<&str> = removed.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["Music"]);
        assert_eq!(s.pinned.iter().collect::<Vec<_>>(), vec!["Docs"]);
        assert!(s.needs_resync);
    }

    #[test]
    fn filter_rules_escape_glob_characters() {
        let s = settings(&["A [1]", "B*"]);
        assert_eq!(
            s.filter_rules(false),
            "# Generated by DriveCraft. Do not edit.\n\
             # Empty folders sync too.\n\
             - .DS_Store\n- ._*\n- Thumbs.db\n- desktop.ini\n- ~$*\n- .~lock.*\n\
             + /*\n+ /A \\[1\\]/**\n+ /B\\*/**\n- **\n"
        );
    }

    #[test]
    fn check_local_dir_refuses_dangerous_folders() {
        let home = std::env::temp_dir().join("drivecraft-test-home");
        fs::create_dir_all(home.join("Library/CloudStorage/OneDrive-Personal")).unwrap();
        let link = home.join("OneDrive");
        let _ = fs::remove_file(&link);
        #[cfg(unix)]
        std::os::unix::fs::symlink(home.join("Library/CloudStorage/OneDrive-Personal"), &link)
            .unwrap();

        let check = |d: &Path| check_local_dir(d, &home, &[]);
        assert!(check(&home.join("Synced")).is_ok());
        assert!(check(&home.join("DriveCraft/OneDrive")).is_ok());
        assert!(
            check(&home.join("DriveCraft")).is_err(),
            "the parent folder of the account folders"
        );
        assert!(check(&home.join("new/deeper/folder")).is_ok());
        assert!(check(&home).is_err());
        assert!(
            check(&Settings::data_dir().join("rclone/bisync")).is_err(),
            "the data folder of DriveCraft"
        );
        assert!(check(Path::new("/")).is_err());
        assert!(check(Path::new("relative")).is_err());
        assert!(check(&home.join("Library/CloudStorage/X")).is_err());
        let accounts = [home.join("DriveCraft/Work")];
        let with_account = |d: &Path| check_local_dir(d, &home, &accounts);
        assert!(
            with_account(&home.join("DriveCraft/Work")).is_err(),
            "same folder"
        );
        assert!(
            with_account(&home.join("DriveCraft/Work/Sub")).is_err(),
            "inside"
        );
        assert!(with_account(&home.join("DriveCraft/Personal")).is_ok());
        let others = [home.join("OneDrive")];
        let with = |d: &Path| check_local_dir_with(d, &home, &others, &[]);
        assert!(
            with(&home.join("OneDrive")).is_err(),
            "the folder of a different app"
        );
        assert!(
            with(&home.join("OneDrive/Sub")).is_err(),
            "inside that folder"
        );
        assert!(with(&home.join("Data")).is_ok());
        #[cfg(unix)]
        assert!(
            check(&link.join("sub")).is_err(),
            "a link into CloudStorage"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn synced_paths_are_root_files_and_files_in_synced_folders() {
        let s = settings(&["Docs"]);
        assert!(s.is_synced_path("root.txt"));
        assert!(s.is_synced_path("Docs/a.txt"));
        assert!(s.is_synced_path("Docs/Sub/b.txt"));
        assert!(!s.is_synced_path("Docs2/a.txt"));
        assert!(!s.is_synced_path("Music/song.mp3"));
    }

    #[test]
    fn new_local_folders_are_top_level_folders_that_do_not_sync() {
        let dir = std::env::temp_dir().join("drivecraft-new-local-folders");
        let _ = fs::remove_dir_all(&dir);
        for d in [
            "Docs",
            "Photos/2026",
            "Mine",
            "Fresh",
            "Caf\u{65}\u{301}",
            ".hidden",
            "Kept here",
            "Leaving",
            "Coming",
        ] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::write(dir.join("file.txt"), "1").unwrap();
        let mut s = settings(&["Docs", "Photos/2026", "Leaving", "Caf\u{e9}"]);
        s.local_dir = dir.clone();
        s.local_only = ["Kept here".to_string(), "Gone".to_string()].into();
        s.set_keep("Leaving", false);
        s.set_keep("Coming", true);
        assert_eq!(s.new_local_folders(), vec!["Fresh", "Mine"]);
        // A switched-off unreadable folder shows only when it has files:
        // they are not online.
        s.unreadable.insert("Fresh".into());
        assert_eq!(s.new_local_folders(), vec!["Mine"]);
        fs::write(dir.join("Fresh/notes.txt"), "1").unwrap();
        assert_eq!(s.new_local_folders(), vec!["Fresh", "Mine"]);
        s.unreadable.clear();
        // The sign-out window lists these folders: they go to the Trash
        // too. "Gone" is local only, but it does not exist.
        assert_eq!(
            s.folders_only_here().unwrap(),
            vec!["Fresh", "Kept here", "Mine"]
        );
        // A hidden folder counts only when it holds files. The prompt does
        // not ask about it.
        assert!(s.hidden_folders_with_files().is_empty());
        fs::write(dir.join(".hidden/notes.txt"), "1").unwrap();
        assert_eq!(s.hidden_folders_with_files(), vec![".hidden"]);
        assert_eq!(
            s.folders_only_here().unwrap(),
            vec![".hidden", "Fresh", "Kept here", "Mine"]
        );
        assert_eq!(s.new_local_folders(), vec!["Fresh", "Mine"]);
        #[cfg(target_os = "linux")]
        {
            // A name that is not UTF-8: the strict scan cannot list it.
            use std::os::unix::ffi::OsStrExt;
            let name = std::ffi::OsStr::from_bytes(b"bad\xff");
            fs::create_dir(dir.join(name)).unwrap();
            assert!(s.folders_only_here().is_err());
            assert_eq!(s.new_local_folders(), vec!["Fresh", "Mine"]);
            fs::remove_dir(dir.join(name)).unwrap();
        }
        // A folder that DriveCraft cannot read is an error, not "no folders".
        let missing = Account {
            local_dir: dir.join("no such folder"),
            ..settings(&[])
        };
        assert!(missing.folders_only_here().is_err());
        assert!(missing.new_local_folders().is_empty());

        assert!(s.prune_local_only());
        assert_eq!(s.local_only.iter().collect::<Vec<_>>(), vec!["Kept here"]);
        s.set_keep("Kept here", true);
        assert!(
            s.local_only.is_empty(),
            "a folder that syncs is not local only"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_match_in_nfc_and_nfd() {
        let s = settings(&["Caf\u{e9}"]);
        assert!(s.is_synced_path("Caf\u{65}\u{301}/menu.pdf"));
        let rules = s.filter_rules(false);
        assert!(rules.contains("+ /Caf\u{e9}/**\n"));
        assert!(rules.contains("+ /Caf\u{65}\u{301}/**\n"));
    }

    #[test]
    fn skipped_files_are_always_excluded() {
        let mut s = settings(&["Music"]);
        let before = s.filter_rules(false);
        s.skipped_files = ["Music/Il mio brano.band".to_string()].into();
        for switch in [false, true] {
            let rules = s.filter_rules(switch);
            let exclude = "- /Music/Il mio brano.band\n";
            assert!(rules.contains(exclude), "{rules}");
            assert!(rules.find(exclude) < rules.find("+ /*"));
        }
        s.skipped_files.clear();
        assert_eq!(
            s.filter_rules(false),
            before,
            "no change without skipped files"
        );
    }

    #[test]
    fn blocked_files_are_excluded_until_the_switch_is_on() {
        let mut s = settings(&[]);
        s.blocked_files = ["Mail/backup [1].tar.gz".to_string()].into();
        let rules = s.filter_rules(false);
        let exclude = "- /Mail/backup \\[1\\].tar.gz\n";
        assert!(rules.contains(exclude), "{rules}");
        assert!(
            rules.find(exclude) < rules.find("+ /*"),
            "the exclusion comes first"
        );
        assert!(!s.filter_rules(true).contains("backup"));
    }

    #[test]
    fn filters_match_the_md5_that_bisync_stores() {
        let rules = "+ /*\n- **\n";
        // The MD5 that rclone 1.76 stored for this file in a test resync.
        let stored = "229bc1c4fbb1f42fdf8fefdb146df559";
        assert!(filters_match_last_resync(rules, Some(stored)));
        assert!(filters_match_last_resync(
            rules,
            Some("229BC1C4FBB1F42FDF8FEFDB146DF559\n")
        ));
        assert!(!filters_match_last_resync(
            "+ /*\n+ /Docs/**\n- **\n",
            Some(stored)
        ));
        assert!(
            !filters_match_last_resync(rules, None),
            "no resync with a filter file yet"
        );
    }

    #[test]
    fn start_at_login_is_on_unless_the_file_turns_it_off() {
        let (old, _) = Settings::parse("sync_interval_minutes = 10\n").unwrap();
        assert!(old.start_at_login, "settings of an older version");
        let (off, _) = Settings::parse("start_at_login = false\n").unwrap();
        assert!(!off.start_at_login);
    }

    #[test]
    fn settings_with_one_account_become_an_account_list() {
        let old = "rclone_path = \"\"\nremote = \"onedrive\"\n\
                   local_dir = \"/Users/demo/DriveCraft/OneDrive\"\n\
                   sync_interval_minutes = 15\npinned = [\"Docs\"]\n\
                   needs_resync = false\ndownload_blocked_files = true\n\
                   blocked_files = [\"Mail/x.tar.gz\"]\n";
        let (s, migrated) = Settings::parse(old).unwrap();
        assert_eq!(migrated.as_deref(), Some("onedrive"));
        assert_eq!(s.sync_interval_minutes, 15);
        assert!(s.download_blocked_files);
        assert_eq!(s.accounts.len(), 1);
        let a = &s.accounts[0];
        assert_eq!((a.id.as_str(), a.name.as_str()), ("onedrive", "OneDrive"));
        assert_eq!(
            a.local_dir,
            PathBuf::from("/Users/demo/DriveCraft/OneDrive")
        );
        assert_eq!(a.pinned.iter().collect::<Vec<_>>(), vec!["Docs"]);
        assert!(!a.needs_resync, "no new full sync");
        assert!(a.blocked_files.contains("Mail/x.tar.gz"));

        // The new format loads as it is.
        let text = toml::to_string_pretty(&s).unwrap();
        let (again, migrated) = Settings::parse(&text).unwrap();
        assert_eq!((again, migrated), (s, None));
        // No account at all: nothing to migrate.
        assert_eq!(Settings::parse("").unwrap(), (Settings::default(), None));
    }

    #[cfg(unix)]
    #[test]
    fn settings_dir_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join("drivecraft-private-dir");
        let _ = fs::remove_dir_all(&dir);
        let mode = |d: &Path| fs::metadata(d).unwrap().permissions().mode() & 0o777;
        create_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        // A folder from an older version becomes private.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        create_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn one_account_files_get_account_names() {
        let dir = std::env::temp_dir().join("drivecraft-migrate-files");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for f in ["filters.txt", "filters.txt.md5", "snapshot.json"] {
            fs::write(dir.join(f), f).unwrap();
        }
        rename_one_account_files(&dir, "onedrive");
        for (f, content) in [
            ("filters-onedrive.txt", "filters.txt"),
            ("filters-onedrive.txt.md5", "filters.txt.md5"),
            ("snapshot-onedrive.json", "snapshot.json"),
        ] {
            assert_eq!(fs::read_to_string(dir.join(f)).unwrap(), content);
        }
        assert!(!dir.join("filters.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_account_dirs_do_not_collide() {
        let home = std::env::temp_dir().join("drivecraft-new-account-dir");
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join("DriveCraft/Work")).unwrap();
        let taken = [home.join("DriveCraft/Work 2")];
        assert_eq!(
            new_account_dir(&home, "Work", &taken),
            home.join("DriveCraft/Work 3")
        );
        assert_eq!(
            new_account_dir(&home, "Personal", &taken),
            home.join("DriveCraft/Personal")
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn files_on_demand_select_no_folder_for_a_download() {
        let mut a = Account {
            awaiting_selection: true,
            ..Account::default()
        };
        a.pending_pin.insert("Docs".into());
        a.start_on_demand();
        assert!(a.in_finder && !a.local_sync && a.awaiting_selection);
        assert_eq!(a.next_entries().count(), 0);
        // An account that synced before keeps its selection.
        let mut synced = Account::default();
        synced.pinned.insert("Docs".into());
        synced.start_on_demand();
        assert!(synced.in_finder && !synced.local_sync && synced.pinned.contains("Docs"));
    }

    #[test]
    fn only_a_folder_that_does_not_sync_follows_the_name() {
        let home = std::env::temp_dir().join("drivecraft-renamed-dir");
        let _ = fs::remove_dir_all(&home);
        let root = home.join("DriveCraft");
        fs::create_dir_all(root.join("Taken")).unwrap();
        let dir = |name: &str, change: &dyn Fn(&mut Account)| {
            let mut a = Account {
                id: "a".into(),
                name: name.into(),
                local_dir: root.join("OneDrive"),
                local_sync: false,
                in_finder: true,
                ..Account::default()
            };
            change(&mut a);
            let mut s = Settings::default();
            s.accounts.push(a);
            renamed_dir(&s, "a", &home)
        };
        let same = |_: &mut Account| {};
        assert_eq!(dir("Personal", &same), Some(root.join("Personal")));
        assert_eq!(dir("OneDrive", &same), None);
        assert_eq!(dir("Taken", &same), Some(root.join("Taken 2")));
        assert_eq!(dir("Home: a/b", &same), Some(root.join("Home- a-b")));
        for name in ["..", " . ", ""] {
            assert_eq!(dir(name, &same), None, "{name}");
        }
        // A folder that syncs, and a folder that the user selected.
        assert_eq!(dir("Personal", &|a| a.local_sync = true), None);
        let other = |a: &mut Account| a.local_dir = home.join("Files");
        assert_eq!(dir("Personal", &other), None);
        // Before the first sync.
        let waits = |a: &mut Account| (a.local_sync, a.awaiting_selection) = (true, true);
        assert_eq!(dir("Personal", &waits), Some(root.join("Personal")));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn safe_relative_rejects_parent_components() {
        assert!(is_safe_relative("Docs/Work"));
        assert!(!is_safe_relative("../etc"));
        assert!(!is_safe_relative("Docs/../.."));
        assert!(!is_safe_relative("/abs"));
        assert!(!is_safe_relative(""));
        // On Windows, these leave the local folder. Elsewhere, `\` and `:`
        // are plain characters of a name.
        for path in [
            r"..\etc",
            r"Docs\..\..",
            r"C:\Windows",
            r"\\server\share",
            "C:x",
        ] {
            assert_eq!(is_safe_relative(path), cfg!(not(windows)), "{path}");
        }
    }
}
