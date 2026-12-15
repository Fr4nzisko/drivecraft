//! The DriveCraft desktop UI. This is a thin egui layer on top of
//! `drivecraft-core`. It holds no sync logic. It only sends commands.

// A release build on Windows opens no console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod art;
mod autostart;
#[cfg(target_os = "linux")]
mod bundled;
mod disk;
mod drive;
mod file_icons;
mod finder;
#[cfg(target_os = "macos")]
mod finder_menu;
mod gpu;
mod icons;
mod instance;
mod pages;
// The panel of the menu bar. Windows and Linux have only the window.
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod panel;
#[cfg(target_os = "macos")]
mod panel_window;
mod storage;
mod theme;
mod tray;
mod widgets;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use drivecraft_core::i18n::{self, t, tf, tn, tnf};
use drivecraft_core::links::{Action, Audience, Link, Target};
use drivecraft_core::{
    Account, ChangeKind, Command, DirList, EngineHandle, Event, FileChange, FolderSize, Perf,
    Settings, SignInStep, Transfer,
};
use eframe::egui::{self, ViewportCommand};

use crate::tray::{Tray, TrayAction, TrayState};

fn main() -> eframe::Result {
    // Before winit loads libxkbcommon.
    #[cfg(target_os = "linux")]
    bundled::load();
    let dir = Settings::dir();
    let (guard, show_request) = match instance::start(&dir) {
        Ok(instance::Start::First(guard, request)) => (Some(guard), Some(request)),
        // The running DriveCraft shows its window.
        Ok(instance::Start::Other) => return Ok(()),
        Err(e) => {
            eprintln!("Cannot check for a running DriveCraft: {e}");
            (None, None)
        }
    };
    let gpu = gpu::choose(&dir);
    let backends = gpu.as_ref().map(gpu::Probe::backends);
    let start_again = gpu.as_ref().is_some_and(|p| !p.tried_all());
    // After a start at login, DriveCraft waits in the tray. On Wayland, winit
    // cannot hide the window, so there the window starts minimized.
    let autostart = std::env::args().any(|a| a == autostart::ARG);
    let hidden = autostart && tray::hides_window();

    let icon = art::render(art::APP_ICON, 256);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(WINDOW_TITLE)
            // On Linux, the desktop file and the icon have this name.
            .with_app_id("io.github.fballiano.drivecraft")
            .with_inner_size([980.0, 660.0])
            .with_min_inner_size([780.0, 540.0])
            .with_visible(!hidden)
            .with_icon(Arc::new(egui::IconData {
                rgba: icon.pixels,
                width: icon.size,
                height: icon.size,
            })),
        wgpu_options: wgpu_options(backends),
        ..Default::default()
    };
    let result = eframe::run_native(
        "DriveCraft",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, show_request, gpu, autostart)))),
    );
    // Without a GPU device, eframe returns an error. gpu.txt has no
    // confirmation, so a new start takes the next backend. It needs the lock.
    if let Err(e) = &result
        && start_again
    {
        eprintln!(
            "The window cannot start ({e}). DriveCraft starts again with a different GPU backend."
        );
        drop(guard);
        // In an AppImage, the AppImage file: its mount goes away at this exit.
        if let Ok(exe) = autostart::exe() {
            let _ = std::process::Command::new(exe)
                .args(std::env::args_os().skip(1))
                .spawn();
        }
    }
    result
}

/// The graphics setup of the window.
/// - `backends`: the choice of `gpu::choose`. None keeps the default of
///   egui-wgpu, which also reads `WGPU_BACKEND`.
/// - All systems: the GPU with the lower power use. An app in the tray must
///   not wake up the discrete GPU of a laptop. `WGPU_POWER_PREF` overrides it.
fn wgpu_options(backends: Option<eframe::wgpu::Backends>) -> eframe::WgpuConfiguration {
    use eframe::egui_wgpu::{WgpuSetup, WgpuSetupCreateNew};
    use eframe::wgpu::PowerPreference;

    let mut setup = WgpuSetupCreateNew::without_display_handle();
    if let Some(backends) = backends {
        setup.instance_descriptor.backends = backends;
    }
    if PowerPreference::from_env().is_none() {
        setup.power_preference = PowerPreference::LowPower;
    }
    eframe::WgpuConfiguration {
        wgpu_setup: WgpuSetup::CreateNew(setup),
        ..Default::default()
    }
}

/// The title of the main window. On macOS, it also finds the window.
const WINDOW_TITLE: &str = "DriveCraft";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Page {
    /// The pages with the files online (drive.rs).
    Home,
    MyFiles,
    Shared,
    Bin,
    People,
    Photos,
    Overview,
    Activity,
    Storage,
    Settings,
    /// The page of one account, by its id.
    Account(String),
    AddAccount,
}

/// The tabs of an account page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AccountTab {
    Folders,
    Account,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Appearance {
    System,
    Light,
    Dark,
}

impl Appearance {
    fn key(self) -> &'static str {
        match self {
            Appearance::System => "system",
            Appearance::Light => "light",
            Appearance::Dark => "dark",
        }
    }

    fn from_key(key: &str) -> Self {
        match key {
            "light" => Appearance::Light,
            "dark" => Appearance::Dark,
            _ => Appearance::System,
        }
    }

    fn preference(self) -> egui::ThemePreference {
        match self {
            Appearance::System => egui::ThemePreference::System,
            Appearance::Light => egui::ThemePreference::Light,
            Appearance::Dark => egui::ThemePreference::Dark,
        }
    }
}

enum DirNode {
    Loading,
    Loaded(DirList),
    Failed(String),
}

/// The folder tree of one account, as far as the user opened it.
#[derive(Default)]
struct Tree {
    nodes: HashMap<String, DirNode>,
    expanded: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Success,
    Info,
    Error,
    File(ChangeKind),
}

struct Entry {
    kind: EntryKind,
    /// The id of the account, or None for a message about the app.
    account: Option<String>,
    /// The message, or the file name for a file entry.
    text: String,
    /// The folder of a file entry.
    folder: Option<String>,
    time: String,
}

/// The maximum number of file entries that one report adds to the activity.
const MAX_FILES_PER_SYNC: usize = 200;

/// What a status card and the tray icon show.
#[derive(Clone, PartialEq)]
enum Status {
    Starting,
    Syncing {
        text: String,
        fraction: Option<f32>,
    },
    Error(String),
    /// After a sign-in: the first sync waits for the folder selection.
    ChooseFolders,
    /// The local folder does not sync (`Account::local_sync`).
    OnDemand,
    /// The provider ended the sign-in. The sync waits for a new one.
    SignIn,
    /// `Command::Pause`.
    Paused,
    /// `Command::StopSync` stopped the last sync before its end.
    Stopped,
    UpToDate,
}

/// The form of a sign-in with a password (`SignIn::Password`, and
/// `SignIn::SshKey`).
struct PasswordForm {
    provider: String,
    /// None for a new account, else the account that signs in again.
    account: Option<String>,
    /// The server address (`Provider::field` of an SFTP server), or empty.
    server: String,
    /// The folder on the server that a new SFTP account syncs, or empty.
    folder: String,
    user: String,
    password: String,
    /// The optional code (`SignIn::Password::code`).
    code: String,
}

/// The form of a sign-in with an access key (`SignIn::Keys`, S3), or with
/// an API key (`SignIn::ApiKey`, pixeldrain: only `secret`).
struct KeysForm {
    provider: String,
    /// None for a new account, else the account that signs in again. Then
    /// the form has only the keys: the server and the bucket stay.
    account: Option<String>,
    endpoint: String,
    region: String,
    /// The bucket, with an optional folder: "bucket/folder".
    bucket: String,
    key_id: String,
    secret: String,
}

impl KeysForm {
    fn new(provider: &str, account: Option<String>) -> KeysForm {
        KeysForm {
            provider: provider.to_string(),
            account,
            endpoint: String::new(),
            region: String::new(),
            bucket: String::new(),
            key_id: String::new(),
            secret: String::new(),
        }
    }
}

/// What the user asked for in the context menu of Finder.
struct ItemDialog {
    /// The name of the file or folder. Empty when it is not known.
    name: String,
    content: ItemContent,
}

enum ItemContent {
    /// `copied`: the link is in the clipboard.
    Link {
        url: String,
        audience: Audience,
        copied: bool,
    },
    Path(String),
    Error(String),
}

/// The state of the sign-out dialog.
struct SignOut {
    account: String,
    /// True: move the folder to the Trash after a last sync.
    trash: bool,
    /// The hidden folders with files (`Account::hidden_folders_with_files`),
    /// read once when the dialog opens. They go to the Trash too.
    hidden: Vec<String>,
}

/// A sync that runs now.
#[derive(Clone, Default, PartialEq)]
struct Syncing {
    account: String,
    text: String,
    fraction: Option<f32>,
    /// The files that transfer now.
    current: Vec<Transfer>,
    /// The last files that DriveCraft compared, the newest first.
    reading: Vec<String>,
    /// The number of files that wait for their transfer.
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    waiting: u64,
    /// The user stopped this sync, and rclone ends it now.
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    stopping: bool,
}

struct App {
    engine: EngineHandle,
    tray: Option<Tray>,
    tray_rx: Receiver<TrayAction>,
    quitting: bool,
    /// True while the window is on screen. On macOS, DriveCraft has a Dock
    /// icon only then. `dock_icon` is the state that macOS has now.
    window_visible: bool,
    /// True while the window has the focus, and the moment it lost it.
    /// A click on the tray icon can take the focus first, so the toggle
    /// looks a moment back.
    window_focused: bool,
    focus_lost: Option<std::time::Instant>,
    dock_icon: Option<bool>,
    /// The rule for the Spaces that macOS has now for the window.
    #[cfg(target_os = "macos")]
    spaces: Option<Spaces>,
    app_icon: Option<egui::TextureHandle>,

    page: Page,
    account_tab: AccountTab,
    appearance: Appearance,

    fatal: Option<String>,
    rclone: Option<(String, PathBuf)>,
    settings: Option<Settings>,
    /// The step of the sign-in that runs.
    sign_in: SignInStep,
    /// The password form, while it is open.
    password_form: Option<PasswordForm>,
    /// The access key form (S3), while it is open.
    keys_form: Option<KeysForm>,
    /// The answer to `SignInStep::Question`, while the user types it.
    sign_in_answer: String,
    /// True from a sign-in command for a new account until its first
    /// error without an account, or until the account is added. Such an
    /// error in that time is about the sign-in.
    adding: bool,
    /// The last error of a sign-in to a new account. The welcome page has
    /// no Activity, so the provider buttons show it.
    add_error: Option<String>,
    /// A newer release, until the user selects "Not now".
    update: Option<drivecraft_core::update::Update>,
    /// Per account, by id.
    trees: HashMap<String, Tree>,
    /// The folders of the last sync of each account, with their files on
    /// this computer, and the state of their list on the Activity page.
    sync_folders: HashMap<String, Arc<[FolderSize]>>,
    folder_rows: pages::FolderRows,
    storage: HashMap<String, (u64, u64)>,
    /// The disk, and the space of each account on this computer.
    local: storage::Local,
    disk: disk::DiskView,
    drive: drive::Drive,
    /// The accounts whose provider does not report the storage use.
    no_storage: HashSet<String>,
    /// The top-level local folders that do not sync yet. Overview asks
    /// if each one syncs.
    new_folders: HashMap<String, Vec<String>>,
    errors: HashMap<String, String>,
    last_sync: HashMap<String, String>,
    /// The accounts whose last sync the user stopped.
    stopped: HashSet<String>,

    /// The syncs that run, at most one for each account.
    syncing: Vec<Syncing>,
    activity: VecDeque<Entry>,
    paused: bool,
    /// What the panel of the macOS menu bar shows (panel.rs).
    #[cfg(any(target_os = "macos", test))]
    facts: panel::Facts,
    #[cfg(target_os = "macos")]
    panel: panel_window::PanelWindow,
    /// The UI passes since the window is hidden.
    #[cfg(target_os = "macos")]
    hidden_passes: u32,
    /// The context menu of the synced folders in Finder.
    #[cfg(target_os = "macos")]
    finder_menu: Option<finder_menu::FinderMenu>,

    // The forms.
    form_interval: u64,
    /// The transfer engine tuning while the user edits it in Settings.
    /// None means it follows the saved settings.
    form_perf: Option<Perf>,
    /// The account name in the Account tab, while the user edits it.
    form_name: Option<(String, String)>,
    /// The account that waits for a second click on "Sign out".
    /// The answer of "Share Link" or "Get Local Path", while it is open.
    item_dialog: Option<ItemDialog>,
    /// The sign-out dialog, while it is open.
    sign_out: Option<SignOut>,
    /// A provider that needs a value before the sign-in, and the value.
    add_field: Option<(String, String)>,

    /// The requests of later starts to show the window. None in tests.
    show_request: Option<instance::ShowRequest>,
    /// The GPU backend of this run, until the window works with it.
    gpu: Option<gpu::Probe>,
    /// The frames since the window opened last.
    gpu_frames: u32,
    started: std::time::Instant,
    /// The GPU backend for the settings page, for example "DirectX 12".
    gpu_name: Option<&'static str>,
    /// True in the real app: it registers the start at login. Tests do not.
    manage_autostart: bool,
    /// The state of the start at login that this run registered last.
    autostart_applied: Option<bool>,
    /// The locations of the accounts in Finder (macOS).
    finder: finder::Finder,
    /// Finder asked for the window.
    open_window: bool,
    /// The folders of each account in Finder (`Report::Changed`).
    places: HashMap<String, Vec<drivecraft_core::finder::Place>>,
    /// The accounts with files on demand whose local folder has files of its
    /// own (`Event::FolderLink`).
    old_files: HashSet<String>,
    /// The accounts whose location in Finder the user did not enable yet.
    finder_off: HashSet<String>,
    /// The last question to macOS about `finder_off`.
    finder_checked: Option<std::time::Instant>,
    /// The folder dialogs. Each request carries the id of its account.
    dialogs: craft_dialogs::Dialogs<String>,
}

impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        show_request: Option<instance::ShowRequest>,
        gpu: Option<gpu::Probe>,
        autostart: bool,
    ) -> Self {
        theme::install(&cc.egui_ctx);
        let appearance = cc
            .storage
            .and_then(|s| s.get_string("appearance"))
            .map(|k| Appearance::from_key(&k))
            .unwrap_or(Appearance::System);
        cc.egui_ctx.set_theme(appearance.preference());
        // Before the engine starts: it makes its messages in this language.
        if let Some(code) = cc.storage.and_then(|s| s.get_string("language")) {
            i18n::set_language(&code);
        }

        let ctx = cc.egui_ctx.clone();
        let build_rclone = PathBuf::from(env!("DRIVECRAFT_BUILD_RCLONE"));
        let engine =
            drivecraft_core::spawn(Arc::new(move || ctx.request_repaint()), Some(build_rclone));

        let (tray_tx, tray_rx) = channel();
        #[cfg(target_os = "macos")]
        let clicks = tray_tx.clone();
        let tray = match tray::create(cc.egui_ctx.clone(), tray_tx) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("No tray icon: {e}");
                None
            }
        };
        // Without a tray icon, a hidden window cannot open again.
        let hidden = autostart && tray::hides_window() && tray.is_some();
        if !hidden {
            cc.egui_ctx
                .send_viewport_cmd(ViewportCommand::Visible(true));
        }
        if autostart && tray.is_some() && !tray::hides_window() {
            cc.egui_ctx
                .send_viewport_cmd(ViewportCommand::Minimized(true));
        }
        let mut app = App::from_parts(engine, tray, tray_rx, appearance);
        app.window_visible = !hidden;
        #[cfg(target_os = "macos")]
        app.panel.send_clicks_to(clicks);
        #[cfg(target_os = "macos")]
        {
            let ctx = cc.egui_ctx.clone();
            app.finder.wake = Some(ctx.clone());
            app.finder_menu = Some(finder_menu::FinderMenu::new(move || ctx.request_repaint()));
        }
        app.show_request = show_request;
        app.gpu = gpu;
        app.gpu_name = cc
            .wgpu_render_state
            .as_ref()
            .map(|s| gpu::display_name(s.adapter.get_info().backend));
        app.manage_autostart = true;
        if let Some(group) = finder::shared_folder() {
            app.engine.send(Command::StartFinder(group));
        }
        let ctx = cc.egui_ctx.clone();
        app.dialogs =
            craft_dialogs::Dialogs::new(craft_dialogs::Wake::new(move || ctx.request_repaint()));
        app
    }

    fn from_parts(
        engine: EngineHandle,
        tray: Option<Tray>,
        tray_rx: Receiver<TrayAction>,
        appearance: Appearance,
    ) -> Self {
        App {
            engine,
            tray,
            tray_rx,
            quitting: false,
            window_visible: true,
            window_focused: false,
            focus_lost: None,
            dock_icon: None,
            #[cfg(target_os = "macos")]
            spaces: None,
            app_icon: None,
            page: Page::Home,
            account_tab: AccountTab::Folders,
            appearance,
            fatal: None,
            rclone: None,
            settings: None,
            sign_in: SignInStep::Idle,
            password_form: None,
            keys_form: None,
            sign_in_answer: String::new(),
            adding: false,
            add_error: None,
            update: None,
            trees: HashMap::new(),
            sync_folders: HashMap::new(),
            folder_rows: pages::FolderRows::default(),
            storage: HashMap::new(),
            local: storage::Local::default(),
            disk: disk::DiskView::default(),
            drive: drive::Drive::default(),
            no_storage: HashSet::new(),
            new_folders: HashMap::new(),
            errors: HashMap::new(),
            last_sync: HashMap::new(),
            stopped: HashSet::new(),
            syncing: Vec::new(),
            activity: VecDeque::new(),
            paused: false,
            #[cfg(any(target_os = "macos", test))]
            facts: panel::Facts::default(),
            #[cfg(target_os = "macos")]
            panel: panel_window::PanelWindow::default(),
            #[cfg(target_os = "macos")]
            hidden_passes: 0,
            #[cfg(target_os = "macos")]
            finder_menu: None,
            form_interval: 10,
            form_perf: None,
            form_name: None,
            item_dialog: None,
            sign_out: None,
            add_field: None,
            show_request: None,
            gpu: None,
            gpu_frames: 0,
            started: std::time::Instant::now(),
            gpu_name: None,
            manage_autostart: false,
            autostart_applied: None,
            finder: finder::Finder::default(),
            open_window: false,
            places: HashMap::new(),
            old_files: HashSet::new(),
            finder_off: HashSet::new(),
            finder_checked: None,
            dialogs: craft_dialogs::Dialogs::new(craft_dialogs::Wake::none()),
        }
    }

    fn app_icon(&mut self, ctx: &egui::Context) -> egui::TextureHandle {
        self.app_icon
            .get_or_insert_with(|| {
                let icon = art::render(art::APP_ICON, 192);
                let image =
                    egui::ColorImage::from_rgba_unmultiplied([icon.size as usize; 2], &icon.pixels);
                ctx.load_texture("app-icon", image, egui::TextureOptions::LINEAR)
            })
            .clone()
    }

    fn accounts(&self) -> &[Account] {
        self.settings
            .as_ref()
            .map(|s| s.accounts.as_slice())
            .unwrap_or_default()
    }

    fn account(&self, id: &str) -> Option<&Account> {
        self.accounts().iter().find(|a| a.id == id)
    }

    /// The name of an account for the UI. A removed account shows its id.
    fn account_name(&self, id: &str) -> String {
        self.account(id)
            .map_or_else(|| id.to_string(), |a| a.name.clone())
    }

    /// The answers of the folder dialog of "Change…" in the Account tab.
    fn handle_dialogs(&mut self) {
        for (id, answer) in self.dialogs.take_answers() {
            match answer {
                craft_dialogs::Answer::Paths(paths) => {
                    // The account can be gone, or have a new name, since the
                    // dialog opened.
                    let account = self
                        .settings
                        .as_ref()
                        .and_then(|s| s.accounts.iter().find(|a| a.id == id));
                    if let (Some(account), Some(dir)) = (account, paths.into_iter().next()) {
                        self.engine.send(Command::UpdateAccount {
                            account: id,
                            name: account.name.clone(),
                            local_dir: dir,
                        });
                    }
                }
                craft_dialogs::Answer::Unavailable(error) => self.add_activity(
                    EntryKind::Error,
                    Some(id),
                    tf(
                        "Cannot open the folder selection: {error}",
                        &[("error", &error)],
                    ),
                ),
                _ => {}
            }
        }
    }

    fn add_activity(&mut self, kind: EntryKind, account: Option<String>, text: String) {
        self.push_entry(kind, account, text, None);
    }

    fn push_entry(
        &mut self,
        kind: EntryKind,
        account: Option<String>,
        text: String,
        folder: Option<String>,
    ) {
        let time = now_hhmm();
        // The same entry again only updates the time, so periodic syncs
        // do not fill the list.
        if let Some(last) = self.activity.front_mut()
            && last.kind == kind
            && last.account == account
            && last.text == text
            && last.folder == folder
        {
            last.time = time;
            return;
        }
        self.activity.push_front(Entry {
            kind,
            account,
            text,
            folder,
            time,
        });
        self.activity.truncate(1000);
    }

    /// Adds one entry for each changed file. The newest entry is on top,
    /// so the files go in reverse order to show them sorted by path.
    fn add_files(&mut self, account: &str, changes: Vec<FileChange>) {
        let extra = changes.len().saturating_sub(MAX_FILES_PER_SYNC);
        if extra > 0 {
            let text = tn(extra, "{n} more file changed.", "{n} more files changed.");
            self.add_activity(EntryKind::Info, Some(account.to_string()), text);
        }
        for change in changes.into_iter().take(MAX_FILES_PER_SYNC).rev() {
            let (folder, name) = match change.path.rsplit_once('/') {
                Some((folder, name)) => (folder.to_string(), name.to_string()),
                None => (String::new(), change.path),
            };
            self.push_entry(
                EntryKind::File(change.kind),
                Some(account.to_string()),
                name,
                Some(folder),
            );
        }
    }

    fn handle_finder(&mut self, report: drivecraft_core::finder::Report) {
        use drivecraft_core::browse::Section;
        use drivecraft_core::finder::{Access, Report};
        match report {
            Report::Changed { account, places } => {
                self.finder.changed(&account);
                self.drive.changed(&account);
                self.places.insert(account, places);
            }
            Report::Retry(account) => self.finder.retry(&account),
            Report::Conflict { account, name } => {
                let text = tf(
                    "Two versions of a file exist. The version of this Mac is now \"{name}\".",
                    &[("name", &name)],
                );
                self.add_activity(EntryKind::Info, Some(account), text);
            }
            Report::NotYours {
                account,
                name,
                access,
            } => {
                let text = match access {
                    Access::Edit => tf(
                        "\"{name}\" belongs to a different person. You can edit it online, but DriveCraft does not send changes to the files of other people. Your change stays on this Mac. To change the file for all people, right-click it in Finder and select View Online.",
                        &[("name", &name)],
                    ),
                    Access::View => tf(
                        "You can only view \"{name}\". Your change stays on this Mac and does not go online. To change the file, ask its owner for permission to edit.",
                        &[("name", &name)],
                    ),
                    Access::Unknown => tf(
                        "\"{name}\" belongs to a different person. Your change stays on this Mac and does not go online. To keep it, copy the file to a different folder.",
                        &[("name", &name)],
                    ),
                };
                self.add_activity(EntryKind::Error, Some(account), text);
            }
            Report::Free { account, id, quiet } => {
                self.finder.free(&account, &id, quiet);
                self.local.refresh();
            }
            Report::FreeUnused { account, items } => self.finder.free_unused(account, items),
            Report::LocalSize => self.local.refresh(),
            Report::Link {
                account,
                id,
                action: Action::Path,
            } => self.finder.local_path(&account, &id),
            Report::Link {
                account,
                id,
                action,
            } => self.engine.send(Command::Link {
                target: Target::Item { account, id },
                action,
            }),
            Report::Section { account, section } => {
                self.drive.open(account);
                self.page = match section {
                    Section::Home => Page::Home,
                    Section::Photos => Page::Photos,
                    Section::People => Page::People,
                    Section::Bin => Page::Bin,
                    Section::SharedWithMe | Section::SharedByMe => {
                        self.drive.shared_by_me = section == Section::SharedByMe;
                        Page::Shared
                    }
                };
                self.open_window = true;
            }
            Report::Open(account) => {
                self.page = Page::Account(account);
                let on_demand = self
                    .accounts()
                    .iter()
                    .any(|a| a.in_finder && Page::Account(a.id.clone()) == self.page);
                self.account_tab = match on_demand {
                    true => AccountTab::Folders,
                    false => AccountTab::Account,
                };
                self.open_window = true;
            }
        }
    }

    /// Shows the answer of the context menu of Finder in the window.
    fn show_item(&mut self, name: String, content: ItemContent) {
        self.item_dialog = Some(ItemDialog { name, content });
        self.open_window = true;
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn show_local_path(&mut self, path: &Path) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let known = self
            .settings
            .as_ref()
            .is_some_and(|s| drivecraft_core::finder_menu::item(&s.accounts, path).is_some());
        let content = match known {
            true => ItemContent::Path(path.to_string_lossy().into_owned()),
            false => ItemContent::Error(t("DriveCraft does not sync this item.").into()),
        };
        self.show_item(name.into_owned(), content);
    }

    fn handle_link(&mut self, name: String, result: Result<Link, String>) {
        match result {
            Ok(link) => match link.audience {
                Some(audience) => self.show_item(
                    name,
                    ItemContent::Link {
                        url: link.url,
                        audience,
                        copied: false,
                    },
                ),
                None => open_url(&link.url),
            },
            Err(e) => self.show_item(name, ItemContent::Error(e)),
        }
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        for notice in self.finder.notices() {
            match notice {
                finder::Notice::LocalPath(Ok(path)) => {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    let text = path.to_string_lossy().into_owned();
                    self.show_item(name.into_owned(), ItemContent::Path(text));
                }
                finder::Notice::LocalPath(Err(e)) => {
                    self.show_item(String::new(), ItemContent::Error(e));
                }
                #[cfg(target_os = "macos")]
                finder::Notice::Location(account, location) => {
                    self.drive
                        .locations
                        .insert(account.clone(), location.clone());
                    self.drive.read_again();
                    self.engine.send(Command::LinkFolder { account, location });
                    // Now the engine knows where the files are.
                    self.local.refresh();
                }
                #[cfg(not(target_os = "macos"))]
                finder::Notice::Location(..) => {}
                finder::Notice::Error(error) => {
                    let text = tf(
                        "macOS could not change the location in Finder: {error}",
                        &[("error", &error)],
                    );
                    self.add_activity(EntryKind::Error, None, text);
                }
                finder::Notice::Kept(path) => {
                    let text = tf(
                        "Some changes were not online yet. They are in {folder}.",
                        &[("folder", &path.to_string_lossy())],
                    );
                    self.add_activity(EntryKind::Error, None, text);
                }
                finder::Notice::Freed(account, files, bytes) => {
                    let text = tnf(
                        files,
                        "DriveCraft freed {size}: the local copy of {n} file that you did not use. It stays online.",
                        "DriveCraft freed {size}: the local copies of {n} files that you did not use. They stay online.",
                        &[("size", &i18n::disk_bytes(bytes))],
                    );
                    self.add_activity(EntryKind::Success, Some(account.clone()), text);
                    self.drive.changed(&account);
                    self.local.refresh();
                }
                finder::Notice::NotFree(error) => {
                    let text = tf(
                        "macOS could not free the space: {error}",
                        &[("error", &error)],
                    );
                    self.add_activity(EntryKind::Error, None, text);
                }
                finder::Notice::Enabled(id, true) => {
                    if self.finder_off.remove(&id) {
                        self.finder.retry(&id);
                        self.finder.location(&id);
                    }
                }
                finder::Notice::Enabled(id, false) => {
                    if self.finder_off.insert(id.clone()) {
                        let text = t(pages::ENABLE).to_string();
                        self.add_activity(EntryKind::Info, Some(id), text);
                    }
                }
            }
        }
        while let Ok(ev) = self.engine.rx.try_recv() {
            match ev {
                Event::Started {
                    rclone_version,
                    rclone_path,
                } => self.rclone = Some((rclone_version, rclone_path)),
                Event::Fatal(e) => self.fatal = Some(e),
                Event::Settings(s) => self.apply_settings(s),
                Event::SignIn(step) => {
                    if !matches!(step, SignInStep::Question { .. }) {
                        self.sign_in_answer.clear();
                    }
                    // The login page of a Login Flow sign-in (Nextcloud). The
                    // engine sends it once.
                    if let SignInStep::Browser { url: Some(url), .. } = &step {
                        open_url(url);
                    }
                    // A new try of a sign-in to a new account.
                    if !step.is_idle() && step.account().is_none() {
                        self.add_error = None;
                    }
                    self.sign_in = step;
                }
                Event::Dir {
                    account,
                    path,
                    result,
                } => {
                    let node = match result {
                        Ok(list) => DirNode::Loaded(list),
                        Err(e) => DirNode::Failed(e),
                    };
                    self.trees
                        .entry(account)
                        .or_default()
                        .nodes
                        .insert(path, node);
                }
                Event::About {
                    account,
                    used,
                    total,
                } => match used.zip(total) {
                    Some(u) => {
                        self.no_storage.remove(&account);
                        self.storage.insert(account, u);
                    }
                    None => {
                        self.storage.remove(&account);
                        self.no_storage.insert(account);
                    }
                },
                // The answer to a question from before the user hid it.
                Event::DiskProgress(_) | Event::DiskReport(_) | Event::FolderList { .. }
                    if !self.disk.on => {}
                Event::Disk(disk) => {
                    self.local.disk = Some(disk);
                    self.disk.purgeable = finder::purgeable(disk.free);
                }
                Event::LocalUse(used) => {
                    self.local.set_used(used);
                    // The copies of the folder on screen can be gone.
                    self.disk.reload();
                }
                // The analysis failed, and there is no earlier one to show.
                Event::DiskProgress(None) if self.disk.report.is_none() => disk::hide(self),
                Event::DiskProgress(files) => self.disk.progress = files,
                Event::DiskReport(report) => self.disk.set_report(report),
                Event::FolderList { path, result } => self.disk.list = Some((path, result)),
                Event::SyncProgress {
                    account,
                    text,
                    fraction,
                    current,
                    reading,
                    waiting,
                    stopping,
                } => {
                    self.stopped.remove(&account);
                    let now = Syncing {
                        account,
                        text,
                        fraction,
                        current,
                        reading,
                        waiting,
                        stopping,
                    };
                    match self.syncing.iter_mut().find(|s| s.account == now.account) {
                        Some(before) => *before = now,
                        None => self.syncing.push(now),
                    }
                }
                Event::SyncFolders { account, folders } => {
                    self.sync_folders.insert(account, folders.into());
                }
                Event::SyncStopped { account } => {
                    self.syncing.retain(|s| s.account != account);
                    // The state of the last complete sync is not known any more.
                    self.errors.remove(&account);
                    self.stopped.insert(account);
                }
                Event::Paused(paused) => self.paused = paused,
                #[cfg(any(target_os = "macos", test))]
                Event::Queue(accounts) => self.facts.queue = accounts,
                #[cfg(any(target_os = "macos", test))]
                Event::Traffic(traffic) => self.facts.traffic = traffic,
                #[cfg(any(target_os = "macos", test))]
                Event::History(history) => self.facts.history = history.into(),
                #[cfg(not(any(target_os = "macos", test)))]
                Event::Queue(_) | Event::Traffic(_) | Event::History(_) => {}
                Event::SyncFinished {
                    account,
                    ok,
                    message,
                } => {
                    self.syncing.retain(|s| s.account != account);
                    self.local.refresh();
                    if ok {
                        self.errors.remove(&account);
                        self.last_sync.insert(account.clone(), now_hhmm());
                        self.add_activity(EntryKind::Success, Some(account), message);
                    } else {
                        self.errors.insert(account.clone(), message.clone());
                        self.add_activity(EntryKind::Error, Some(account), message);
                    }
                }
                Event::FilesChanged { account, changes } => self.add_files(&account, changes),
                Event::NewLocalFolders { account, names } => {
                    self.new_folders.insert(account, names);
                }
                Event::Log { account, text } => self.add_activity(EntryKind::Info, account, text),
                Event::View {
                    account,
                    view,
                    result,
                } => self.drive.set(account, view, result),
                Event::Thumbnail { id, data, .. } => self.drive.set_picture(ctx, id, data),
                Event::Restored {
                    account,
                    id,
                    result,
                } => {
                    self.drive.restored(&account, &id, result.is_ok());
                    if let Err(e) = result {
                        self.show_item(String::new(), ItemContent::Error(e));
                    }
                }
                Event::FinderReady => {
                    self.drive.read_again();
                    self.finder.ready();
                    if let Some(s) = &self.settings {
                        self.finder.show(&s.accounts);
                    }
                }
                Event::FolderLink { account, state } => {
                    use drivecraft_core::cloud_link::State;
                    match state {
                        State::HasFiles => self.old_files.insert(account),
                        State::Linked => self.old_files.remove(&account),
                    };
                }
                Event::Finder(report) => self.handle_finder(report),
                Event::Link { name, result, .. } => self.handle_link(name, result),
                Event::UpdateAvailable(update) => self.update = Some(update),
                Event::Error { account, text } => {
                    // Only the first one: a later error without an account
                    // (for example, from Settings) is not about the sign-in.
                    if self.adding && account.is_none() {
                        self.adding = false;
                        self.add_error = Some(text.clone());
                    }
                    self.add_activity(EntryKind::Error, account, text);
                }
            }
        }
    }

    /// New settings from the engine. A new account opens its page, so the
    /// user chooses its folders first.
    fn apply_settings(&mut self, s: Settings) {
        #[cfg(target_os = "macos")]
        if let Some(menu) = &self.finder_menu {
            menu.update(drivecraft_core::finder_menu::state(&s));
        }
        let first = self.settings.is_none();
        let old: HashSet<String> = self.accounts().iter().map(|a| a.id.clone()).collect();
        let added = s
            .accounts
            .iter()
            .find(|a| !old.contains(&a.id) && (!first || (a.awaiting_selection && a.local_sync)));
        if let Some(a) = added {
            self.adding = false;
            self.add_error = None;
            self.account_tab = AccountTab::Folders;
            if a.in_finder {
                // Files on demand: all files are there, without a question.
                self.drive.choose(&a.id);
                drive::go(self, Page::MyFiles);
            } else {
                self.page = Page::Account(a.id.clone());
            }
        }
        if first {
            self.form_interval = s.sync_interval_minutes;
            self.form_perf = None;
        }
        // Forget the state of removed accounts.
        let ids: HashSet<String> = s.accounts.iter().map(|a| a.id.clone()).collect();
        self.trees.retain(|k, _| ids.contains(k));
        self.old_files.retain(|k| ids.contains(k));
        let in_finder = |id: &String| s.accounts.iter().any(|a| a.in_finder && &a.id == id);
        self.finder_off.retain(in_finder);
        self.sync_folders.retain(|k, _| ids.contains(k));
        self.storage.retain(|k, _| ids.contains(k));
        self.local.retain(&ids);
        self.no_storage.retain(|k| ids.contains(k));
        self.new_folders.retain(|k, _| ids.contains(k));
        self.errors.retain(|k, _| ids.contains(k));
        // The sign-in form of a removed account: it would block the forms of
        // the other accounts, and nothing could close it.
        let removed = |account: Option<&String>| account.is_some_and(|id| !ids.contains(id));
        if removed(self.password_form.as_ref().and_then(|f| f.account.as_ref())) {
            self.password_form = None;
        }
        if removed(self.keys_form.as_ref().and_then(|f| f.account.as_ref())) {
            self.keys_form = None;
        }
        if let Page::Account(id) = &self.page
            && !ids.contains(id)
        {
            self.page = Page::Home;
        }
        self.drive.retain(|id| ids.contains(id));
        self.finder.show(&s.accounts);
        self.settings = Some(s);
        self.apply_autostart();
    }

    /// Registers or removes the start at login. DriveCraft registers only
    /// while at least one account exists: without an account, a start at
    /// login has nothing to sync.
    fn apply_autostart(&mut self) {
        let Some(s) = &self.settings else {
            return;
        };
        if !self.manage_autostart || !autostart::supported() {
            return;
        }
        let wanted = s.start_at_login && !s.accounts.is_empty();
        if self.autostart_applied == Some(wanted) {
            return;
        }
        self.autostart_applied = Some(wanted);
        if let Err(e) = autostart::set(wanted) {
            let text = tf(
                "Cannot change the start at login: {error}",
                &[("error", &e)],
            );
            self.add_activity(EntryKind::Error, None, text);
        }
    }

    /// The status of one account.
    fn account_status(&self, id: &str) -> Status {
        if let Some(s) = self.syncing.iter().find(|s| s.account == id) {
            return Status::Syncing {
                text: s.text.clone(),
                fraction: s.fraction,
            };
        }
        if self.account(id).is_some_and(|a| a.needs_sign_in) {
            return Status::SignIn;
        }
        if self.account(id).is_some_and(|a| !a.local_sync) {
            return Status::OnDemand;
        }
        if let Some(e) = self.errors.get(id) {
            return Status::Error(e.clone());
        }
        if self.account(id).is_some_and(|a| a.awaiting_selection) {
            return Status::ChooseFolders;
        }
        if self.paused {
            return Status::Paused;
        }
        if self.stopped.contains(id) {
            return Status::Stopped;
        }
        Status::UpToDate
    }

    fn syncs(&self, id: &str) -> bool {
        self.syncing.iter().any(|s| s.account == id)
    }

    /// Syncs one account now (issue #31), also while other accounts sync.
    fn sync_account(&self, id: &str) {
        self.engine.send(Command::SyncAccount(id.to_string()));
    }

    /// The status of the app: a sync that runs, else the first problem.
    fn status(&self) -> Status {
        if self.settings.is_none() {
            return Status::Starting;
        }
        let all: Vec<Status> = self
            .accounts()
            .iter()
            .map(|a| self.account_status(&a.id))
            .collect();
        all.iter()
            .find(|s| matches!(s, Status::Syncing { .. }))
            .or_else(|| all.iter().find(|s| matches!(s, Status::SignIn)))
            .or_else(|| all.iter().find(|s| matches!(s, Status::Error(_))))
            .or_else(|| all.iter().find(|s| matches!(s, Status::ChooseFolders)))
            .or_else(|| all.iter().find(|s| matches!(s, Status::Paused)))
            .or_else(|| all.iter().find(|s| matches!(s, Status::Stopped)))
            .or_else(|| all.iter().find(|s| matches!(s, Status::UpToDate)))
            .or_else(|| all.first())
            .cloned()
            .unwrap_or(Status::UpToDate)
    }

    /// The folder that "Open DriveCraft folder" opens: `~/DriveCraft`, or the
    /// folder of the only account if it is somewhere else.
    fn drive_folder(&self) -> Option<PathBuf> {
        let root = dirs_home().map(|h| drivecraft_core::settings::accounts_root(&h))?;
        match self.accounts() {
            [] => None,
            [only] if !only.local_dir.starts_with(&root) => Some(only.local_dir.clone()),
            _ => Some(root),
        }
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        // A driver can crash when the window draws, so the backend counts
        // as confirmed again only after some frames.
        if let Some(gpu) = &mut self.gpu {
            gpu.unconfirm();
        }
        self.gpu_frames = 0;
        self.window_visible = true;
        self.local.refresh_old();
        // Before the window shows: then macOS selects its Space.
        #[cfg(target_os = "macos")]
        self.update_spaces();
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        // On Wayland, winit cannot unminimize or focus a window. It can ask
        // the compositor for attention: the compositor shows the window, or
        // marks it in the taskbar.
        if !tray::hides_window() {
            ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Critical,
            ));
        }
    }

    /// Keeps the window out of the full-screen Space of a different app.
    #[cfg(target_os = "macos")]
    fn update_spaces(&mut self) {
        let spaces = if !self.window_visible {
            Spaces::Hidden
        } else if self.window_focused || self.spaces == Some(Spaces::Open) {
            Spaces::Open
        } else {
            Spaces::Opening
        };
        if self.spaces != Some(spaces) && set_spaces(spaces) {
            self.spaces = Some(spaces);
        }
    }

    /// Hides the window. DriveCraft continues in the tray. On Wayland, winit
    /// cannot hide a window, so there the window is minimized.
    fn hide_window(&mut self, ctx: &egui::Context) {
        if tray::hides_window() {
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            self.window_visible = false;
            self.drive.forget();
        } else {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }
    }

    /// True when the window is on screen and in front.
    fn window_in_front(&self, ctx: &egui::Context) -> bool {
        let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        self.window_visible
            && !minimized
            && (self.window_focused
                || self
                    .focus_lost
                    .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1)))
    }

    fn handle_tray(&mut self, ctx: &egui::Context) {
        // A change of focus repaints, so this sees each change at once.
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(false);
        if self.window_focused && !focused {
            self.focus_lost = Some(std::time::Instant::now());
        }
        self.window_focused = focused;
        while let Ok(action) = self.tray_rx.try_recv() {
            match action {
                #[cfg(target_os = "macos")]
                TrayAction::ClickOutside => self.panel.close(ctx),
                #[cfg(target_os = "macos")]
                TrayAction::Toggle if self.toggle_panel(ctx) => {}
                TrayAction::Toggle if self.window_in_front(ctx) => self.hide_window(ctx),
                TrayAction::Toggle | TrayAction::Open => self.show_window(ctx),
                TrayAction::SyncNow => self.engine.send(Command::SyncNow),
                TrayAction::OpenDrive => self.open_drive_folder(),
                TrayAction::Quit => self.quit(ctx),
            }
        }

        // Closing the window hides it (on Wayland, minimizes it). DriveCraft
        // continues in the tray. Without a tray, closing it stops DriveCraft.
        if ctx.input(|i| i.viewport().close_requested()) && self.tray.is_some() && !self.quitting {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.hide_window(ctx);
        }
        if self.dock_icon != Some(self.window_visible) {
            set_dock_icon(self.window_visible);
            self.dock_icon = Some(self.window_visible);
        }
        #[cfg(target_os = "macos")]
        self.update_spaces();

        let (state, text) = self.tray_state();
        if let Some(tray) = &mut self.tray {
            tray.set_state(state, text);
        }
    }

    /// What the tray icon shows. It shows "done" only after a complete sync
    /// of each account, when no account waits for a sync.
    fn tray_state(&self) -> (TrayState, &'static str) {
        #[cfg(any(target_os = "macos", test))]
        let waits = !self.facts.queue.is_empty();
        #[cfg(not(any(target_os = "macos", test)))]
        let waits = false;
        let (state, text) = match self.status() {
            Status::Starting => (TrayState::Idle, t("Starting…")),
            Status::Syncing { .. } => (TrayState::Syncing, t("Syncing…")),
            Status::Error(_) => (TrayState::Error, t("Sync problem")),
            Status::ChooseFolders => (TrayState::Idle, t("Choose your folders")),
            Status::SignIn => (TrayState::Error, t("Sign in again")),
            Status::Paused => (TrayState::Idle, t("The sync is paused")),
            Status::Stopped => (TrayState::Idle, t("Not synced")),
            Status::OnDemand => (TrayState::Idle, t("On demand")),
            Status::UpToDate if self.accounts().is_empty() => {
                (TrayState::Idle, t("Sign in to start"))
            }
            Status::UpToDate if waits => (TrayState::Syncing, t("Syncing…")),
            Status::UpToDate
                if self
                    .accounts()
                    .iter()
                    .any(|a| a.local_sync && !self.last_sync.contains_key(&a.id)) =>
            {
                (TrayState::Idle, t("Starting…"))
            }
            Status::UpToDate => (TrayState::UpToDate, t("Up to date")),
        };
        if self.fatal.is_some() {
            (TrayState::Error, text)
        } else {
            (state, text)
        }
    }

    /// Opens or closes the panel of the menu bar. False when it cannot open:
    /// then the click shows the window.
    #[cfg(target_os = "macos")]
    fn toggle_panel(&mut self, ctx: &egui::Context) -> bool {
        if self.panel.is_open() {
            self.panel.close(ctx);
            return true;
        }
        let Some(place) = self.tray.as_ref().and_then(Tray::place) else {
            return false;
        };
        let view = panel::View::new(self);
        self.panel.open(ctx, &place, view);
        true
    }

    /// Gives the panel the new state, and does what the user clicked in it.
    #[cfg(target_os = "macos")]
    fn update_panel(&mut self, ctx: &egui::Context) {
        if !self.panel.is_open() {
            return;
        }
        for action in self.panel.take_actions() {
            self.panel_action(ctx, action);
        }
        // A closed panel needs no state.
        if self.panel.is_open() {
            let view = panel::View::new(self);
            self.panel.update(ctx, view);
        }
    }

    #[cfg(target_os = "macos")]
    fn panel_action(&mut self, ctx: &egui::Context, action: panel::Action) {
        use panel::Action;
        let page = match action {
            Action::Send(command) => {
                self.engine.send(command);
                return;
            }
            Action::Close => {
                self.panel.close(ctx);
                return;
            }
            Action::OpenFolder => {
                self.panel.close(ctx);
                self.open_drive_folder();
                return;
            }
            Action::Quit => {
                self.panel.close(ctx);
                self.quit(ctx);
                return;
            }
            Action::AccountFolder(id) => {
                self.panel.close(ctx);
                self.open_account_folder(&id);
                return;
            }
            Action::Window(page) => page,
            Action::Account(id) => {
                if let Some(account) = self.account(&id).cloned() {
                    drive::select(self, &account);
                }
                None
            }
            Action::ChooseFolders(id) => {
                self.account_tab = AccountTab::Folders;
                Some(Page::Account(id))
            }
            Action::SignInAgain(id) => {
                if let Some(account) = self.account(&id).cloned()
                    && self.sign_in.is_idle()
                {
                    pages::start_sign_in_again(self, &account);
                }
                Some(Page::Account(id))
            }
        };
        self.panel.close(ctx);
        if let Some(page) = page {
            self.page = page;
        }
        self.show_window(ctx);
    }

    fn open_drive_folder(&self) {
        if let Some(dir) = self.drive_folder() {
            let _ = std::fs::create_dir_all(&dir);
            open_in_file_manager(&dir);
        }
    }

    /// Opens the location in Finder of an account with files on demand, else
    /// its local folder. It never makes a missing folder: an empty local
    /// folder would look like a delete of all files to the next sync.
    #[cfg(target_os = "macos")]
    fn open_account_folder(&self, id: &str) {
        let Some(account) = self.account(id) else {
            return;
        };
        let location = self.drive.locations.get(id);
        let dir = location.filter(|_| account.in_finder);
        open_in_file_manager(dir.unwrap_or(&account.local_dir));
    }

    fn quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        if let Some(err) = self.fatal.clone() {
            pages::fatal(self, ui, &err);
        } else if self
            .settings
            .as_ref()
            .is_some_and(|s| s.accounts.is_empty())
        {
            pages::welcome(self, ui);
        } else {
            pages::main_layout(self, ui);
        }
        pages::item_dialog(self, ui);
    }

    fn set_appearance(&mut self, ctx: &egui::Context, a: Appearance) {
        self.appearance = a;
        ctx.set_theme(a.preference());
    }
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events(ctx);
        self.handle_dialogs();
        if std::mem::take(&mut self.open_window) {
            self.show_window(ctx);
        }
        self.handle_tray(ctx);
        #[cfg(target_os = "macos")]
        {
            self.update_panel(ctx);
            if let Some(menu) = &self.finder_menu {
                let requests: Vec<_> = menu.requests().collect();
                for request in requests {
                    self.engine.send(match request {
                        finder_menu::Request::Keep(paths) => Command::AlwaysKeep(paths),
                        finder_menu::Request::Free(paths) => Command::FreeUpSpace(paths),
                        finder_menu::Request::Item(r) if r.action == Action::Path => {
                            self.show_local_path(&r.path);
                            continue;
                        }
                        finder_menu::Request::Item(r) => Command::Link {
                            target: Target::Local(r.path),
                            action: r.action,
                        },
                    });
                }
            }
        }
        // A second start of DriveCraft asks this one to show its window.
        if let Some(request) = &mut self.show_request {
            if request.take() {
                self.show_window(ctx);
            }
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        // A hidden window draws nothing. The GPU device works if the app
        // runs for some seconds.
        if !self.window_visible
            && self.started.elapsed() > std::time::Duration::from_secs(5)
            && let Some(gpu) = &mut self.gpu
        {
            gpu.confirm();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // eframe shows the window after its first frame. On X11, egui draws a
        // hidden window at the start (it knows no occlusion yet), so the
        // window would show after a start at login. eframe applies this
        // command after its own show, in the same frame.
        #[cfg(target_os = "macos")]
        {
            self.panel.show(ui.ctx());
            if self.window_visible {
                self.hidden_passes = 0;
            } else {
                // The pass is only for the panel: a hidden window draws
                // nothing. The command asks for one more pass, so only the
                // first passes send it. Else they would never end.
                self.hidden_passes = self.hidden_passes.saturating_add(1);
                if self.hidden_passes <= 3 || self.panel.is_new() {
                    ui.ctx().send_viewport_cmd(ViewportCommand::Visible(false));
                }
                return;
            }
        }
        #[cfg(not(target_os = "macos"))]
        if !self.window_visible {
            ui.ctx().send_viewport_cmd(ViewportCommand::Visible(false));
        }
        if self.window_visible {
            let engine = &self.engine;
            self.local.poll(ui.ctx(), |c| engine.send(c));
        }
        self.draw(ui);
        // The dialogs that this frame asked for, with the window as parent.
        self.dialogs.show_pending(Some(&*frame));
        // The third frame on screen: the first two were drawn without a
        // crash of the driver.
        if self.window_visible
            && let Some(gpu) = &mut self.gpu
        {
            self.gpu_frames += 1;
            if self.gpu_frames >= 3 && !gpu.is_confirmed() {
                gpu.confirm();
            }
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        storage.set_string("appearance", self.appearance.key().to_string());
        storage.set_string("language", i18n::selected());
    }

    fn on_exit(&mut self) {
        // A normal exit: the backend did not crash.
        if let Some(gpu) = &mut self.gpu {
            gpu.confirm();
        }
        self.engine.shutdown();
    }
}

/// On macOS, shows the Dock icon while the window is open, so the window
/// is in Command-Tab and has a menu bar. With the window closed,
/// DriveCraft is only in the menu bar, like OneDrive.
#[cfg(target_os = "macos")]
fn set_dock_icon(visible: bool) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    // `logic` runs on the main thread, so this is always Some.
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let policy = if visible {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    };
    NSApplication::sharedApplication(mtm).setActivationPolicy(policy);
}

#[cfg(not(target_os = "macos"))]
fn set_dock_icon(_visible: bool) {}

/// The Spaces where macOS can put the main window.
///
/// macOS puts a window of a menu bar app into the active Space, also into the
/// full-screen Space of a different app. There the window stays over that app,
/// a click cannot put it behind, and each later opening goes back to that
/// Space.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Spaces {
    /// The window belongs to all Spaces, so it forgets its last one.
    Hidden,
    /// The window opens on a desktop, never in a full-screen Space.
    Opening,
    /// The window has its Space. The green button can make it full screen.
    Open,
}

/// Sets the Spaces of the main window. False when the window does not exist
/// yet, or is full screen now.
#[cfg(target_os = "macos")]
fn set_spaces(spaces: Spaces) -> bool {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSWindowCollectionBehavior, NSWindowStyleMask};
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let windows = NSApplication::sharedApplication(mtm).windows();
    let Some(window) = windows
        .iter()
        .find(|w| w.title().to_string() == WINDOW_TITLE)
    else {
        return false;
    };
    if window.styleMask().contains(NSWindowStyleMask::FullScreen) {
        return false;
    }
    window.setCollectionBehavior(match spaces {
        Spaces::Hidden => {
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenNone
        }
        Spaces::Opening => NSWindowCollectionBehavior::FullScreenNone,
        Spaces::Open => NSWindowCollectionBehavior::Default,
    });
    true
}

fn now_hhmm() -> String {
    jiff::ZonedDateTime::now().strftime("%H:%M").to_string()
}

pub fn file_manager_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Finder"
    } else if cfg!(windows) {
        t("File Explorer")
    } else {
        t("Files")
    }
}

/// Opens a web page in the default browser.
pub fn open_url(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program).arg(url).spawn();
}

/// Shows a file or folder in the file manager, without opening it.
pub fn reveal(path: &Path) {
    if cfg!(target_os = "macos") {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    } else if let Some(folder) = path.parent() {
        open_in_file_manager(folder);
    }
}

pub fn open_in_file_manager(path: &Path) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program).arg(path).spawn();
}

/// Renders each page with demo data to `target/screenshots/*.png`.
/// Run it with `cargo test -p drivecraft screenshots -- --ignored`.
#[cfg(test)]
mod preview {
    use super::*;
    use drivecraft_core::engine::progress_text;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    /// The Add account page while a kDrive and a OneDrive sign-in wait for
    /// the choice of a drive.
    fn choose_drive_demos() -> Vec<(&'static str, App)> {
        let drive = |id: &str, name: &str| drivecraft_core::signin::Drive {
            id: id.into(),
            name: name.into(),
        };
        let choose = |provider: &str, drives| {
            let mut app = demo_app(Page::AddAccount);
            app.sign_in = SignInStep::Choose {
                account: None,
                provider: provider.into(),
                drives,
            };
            app
        };
        vec![
            (
                "add-account-kdrive",
                choose(
                    "kdrive",
                    vec![
                        drive("1111111", "someone@example.com"),
                        drive("1234567", "Example Company"),
                    ],
                ),
            ),
            (
                "add-account-onedrive-drives",
                choose(
                    "onedrive",
                    vec![
                        drive("b!mine", t("Your OneDrive")),
                        drive("b!team", "Team Documents"),
                    ],
                ),
            ),
        ]
    }

    /// The access key form of S3: a new account, a value that is not valid,
    /// and an account that signs in again. The API key form of pixeldrain,
    /// and the Google app form of Google Drive: a new account, and an
    /// account that signs in again.
    fn keys_form_demos() -> Vec<(&'static str, App)> {
        let mut new = demo_app(Page::AddAccount);
        new.keys_form = Some(KeysForm {
            endpoint: "s3.eu-central-1.amazonaws.com".into(),
            bucket: "photos/2026".into(),
            key_id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret: "secret".into(),
            ..KeysForm::new("s3", None)
        });
        let mut invalid = demo_app(Page::AddAccount);
        invalid.keys_form = Some(KeysForm {
            endpoint: "http://s3.example.com".into(),
            ..KeysForm::new("s3", None)
        });
        let mut again = demo_app(Page::Account("s3".into()));
        if let Some(s) = &mut again.settings {
            s.accounts.push(Account {
                id: "s3".into(),
                name: "S3".into(),
                provider: "s3".into(),
                remote_path: "photos/2026".into(),
                local_dir: PathBuf::from("/home/demo/DriveCraft/S3"),
                needs_resync: false,
                needs_sign_in: true,
                ..Account::default()
            });
        }
        again.account_tab = AccountTab::Account;
        again.keys_form = Some(KeysForm::new("s3", Some("s3".into())));
        let mut api_key = demo_app(Page::AddAccount);
        api_key.keys_form = Some(KeysForm {
            secret: "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0".into(),
            ..KeysForm::new("pixeldrain", None)
        });
        let mut api_key_again = demo_app(Page::Account("pixeldrain".into()));
        if let Some(s) = &mut api_key_again.settings {
            s.accounts.push(Account {
                id: "pixeldrain".into(),
                name: "pixeldrain".into(),
                provider: "pixeldrain".into(),
                local_dir: PathBuf::from("/home/demo/DriveCraft/pixeldrain"),
                needs_resync: false,
                needs_sign_in: true,
                ..Account::default()
            });
        }
        api_key_again.account_tab = AccountTab::Account;
        api_key_again.keys_form = Some(KeysForm::new("pixeldrain", Some("pixeldrain".into())));
        let mut client = demo_app(Page::AddAccount);
        client.keys_form = Some(KeysForm {
            key_id: "123456789012-abc123def456.apps.googleusercontent.com".into(),
            secret: "GOCSPX-secret".into(),
            ..KeysForm::new("drive", None)
        });
        let mut client_again = demo_app(Page::Account("drive".into()));
        if let Some(s) = &mut client_again.settings {
            s.accounts.push(Account {
                id: "drive".into(),
                name: "Google Drive".into(),
                provider: "drive".into(),
                local_dir: PathBuf::from("/home/demo/DriveCraft/Google Drive"),
                needs_resync: false,
                needs_sign_in: true,
                ..Account::default()
            });
        }
        client_again.account_tab = AccountTab::Account;
        client_again.keys_form = Some(KeysForm::new("drive", Some("drive".into())));
        vec![
            ("add-account-s3", new),
            ("add-account-s3-invalid", invalid),
            ("account-sign-in-s3", again),
            ("add-account-pixeldrain", api_key),
            ("account-sign-in-pixeldrain", api_key_again),
            ("add-account-google-drive", client),
            ("account-sign-in-google-drive", client_again),
        ]
    }

    /// Two accounts: "Personal" syncs, "Work" waits for its folder selection.
    fn demo_app(page: Page) -> App {
        let (engine, _events) = EngineHandle::detached();
        let (_tx, rx) = channel();
        let mut app = App::from_parts(engine, None, rx, Appearance::System);
        let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/home/demo".into()));
        let personal = Account {
            id: "onedrive".into(),
            name: "Personal".into(),
            provider: "onedrive".into(),
            local_dir: home.join("DriveCraft/Personal"),
            pinned: ["Documents".to_string(), "Photos/2026".to_string()].into(),
            pending_pin: ["Projects".to_string()].into(),
            files_off: ["Travel plan.docx".to_string()].into(),
            local_only: ["Scratch".to_string()].into(),
            blocked_files: ["Mail/backup 1999.tar.gz".to_string()].into(),
            needs_resync: false,
            ..Account::default()
        };
        let work = Account {
            id: "onedrive-2".into(),
            name: "Work".into(),
            provider: "onedrive".into(),
            local_dir: home.join("DriveCraft/Work"),
            pending_pin: ["Clients".to_string(), "Templates".to_string()].into(),
            awaiting_selection: true,
            ..Account::default()
        };
        let dropbox = Account {
            id: "dropbox".into(),
            name: "Dropbox".into(),
            provider: "dropbox".into(),
            local_dir: home.join("DriveCraft/Dropbox"),
            pinned: ["Camera Uploads".to_string()].into(),
            needs_resync: false,
            ..Account::default()
        };
        app.settings = Some(Settings {
            accounts: vec![personal, work, dropbox],
            ..Settings::default()
        });
        app.form_interval = 10;
        app.page = page;
        app.storage.insert(
            "onedrive".into(),
            (16 * 1024u64.pow(3), 33 * 1024u64.pow(3)),
        );
        app.storage
            .insert("onedrive-2".into(), (2 * 1024u64.pow(3), 1024u64.pow(4)));
        app.storage.insert(
            "dropbox".into(),
            (1536 * 1024u64.pow(2), 2 * 1024u64.pow(3)),
        );
        app.last_sync.insert("dropbox".into(), "15:38".into());
        app.rclone = Some(("v1.76.0".into(), PathBuf::from("rclone")));
        app.last_sync.insert("onedrive".into(), "15:42".into());
        app.new_folders.insert(
            "onedrive".into(),
            vec!["Band photos".into(), "Recipes".into()],
        );
        let list = |folders: &[&str], files: &[(&str, u64)]| {
            DirNode::Loaded(DirList {
                folders: folders.iter().map(|s| s.to_string()).collect(),
                files: files
                    .iter()
                    .map(|(name, size)| drivecraft_core::RemoteFile {
                        name: name.to_string(),
                        size: Some(*size),
                    })
                    .collect(),
            })
        };
        let dirs = |v: &[&str]| list(v, &[]);
        let tree = app.trees.entry("onedrive".into()).or_default();
        tree.nodes.insert(
            "".into(),
            list(
                &[
                    "Desktop",
                    "Documents",
                    "Music",
                    "Photos",
                    "Projects",
                    "Shared with me",
                ],
                &[("Budget 2026.xlsx", 48_200), ("Travel plan.docx", 337_000)],
            ),
        );
        tree.nodes
            .insert("Photos".into(), dirs(&["2024", "2025", "2026"]));
        tree.nodes.insert(
            "Documents".into(),
            list(&["Invoices", "Taxes"], &[("Contract.pdf", 92_600)]),
        );
        for p in [
            "Photos/2024",
            "Photos/2025",
            "Photos/2026",
            "Documents/Invoices",
            "Documents/Taxes",
        ] {
            tree.nodes.insert(p.into(), dirs(&[]));
        }
        tree.expanded = ["Photos".to_string(), "Documents".to_string()].into();
        let work_tree = app.trees.entry("onedrive-2".into()).or_default();
        work_tree
            .nodes
            .insert("".into(), dirs(&["Archive", "Clients", "Templates"]));
        for p in ["Archive", "Clients", "Templates"] {
            work_tree.nodes.insert(p.into(), dirs(&[]));
        }
        let personal_id = Some("onedrive".to_string());
        // Messages of the engine, in the language of the test.
        for (kind, account, text) in [
            (
                EntryKind::Info,
                None,
                tf(
                    "You signed out of \"{name}\". Its folder {folder} stays on this computer.",
                    &[("name", "School"), ("folder", "~/DriveCraft/School")],
                ),
            ),
            (
                EntryKind::Info,
                Some("onedrive-2".to_string()),
                tf("The account \"{name}\" is connected.", &[("name", "Work")]),
            ),
            (
                EntryKind::Info,
                personal_id.clone(),
                tf("\"{folder}\" is now only online.", &[("folder", "Music")]),
            ),
            (
                EntryKind::Error,
                personal_id.clone(),
                tf(
                    "The sync failed: {error}",
                    &[(
                        "error",
                        "a file in \"Photos/2026\" changed during the sync.",
                    )],
                ),
            ),
            (
                EntryKind::Success,
                personal_id.clone(),
                t("The sync is complete. Nothing changed.").to_string(),
            ),
        ] {
            app.add_activity(kind, account, text);
        }
        let change = |kind, path: &str| FileChange {
            kind,
            path: path.into(),
        };
        app.add_files(
            "onedrive",
            vec![
                change(ChangeKind::Downloaded, "Documents/Taxes/2025 return.pdf"),
                change(ChangeKind::Uploaded, "Documents/notes.md"),
                change(ChangeKind::DeletedHere, "Photos/2026/IMG_2041.HEIC"),
                change(ChangeKind::DeletedOnline, "Projects/old draft.docx"),
                change(ChangeKind::Downloaded, "budget.xlsx"),
                change(ChangeKind::Conflict, "Documents/plan.conflict1.docx"),
            ],
        );
        app.add_activity(
            EntryKind::Success,
            personal_id,
            tn(
                5,
                "The sync is complete. {n} file changed.",
                "The sync is complete. {n} files changed.",
            ),
        );
        app
    }

    /// The tests draw in English, also on a computer in a different language.
    fn english() {
        i18n::set_thread_language(Some("en"));
    }

    /// The demo without the "Work" account that waits for its folders.
    /// The account page with all files in Finder.
    fn finder_demo() -> App {
        use drivecraft_core::finder::{Mode, Place};
        let mut app = demo_app(Page::Account("onedrive".into()));
        app.account_tab = AccountTab::Account;
        for a in app.settings.iter_mut().flat_map(|s| &mut s.accounts) {
            a.in_finder = a.id == "onedrive";
        }
        let place = |path: &str, mode| Place {
            id: path.into(),
            path: path.into(),
            mode,
        };
        app.places.insert(
            "onedrive".into(),
            vec![
                place("Documents", Mode::Keep),
                place("Documents/Archive/Very long folder name 2019", Mode::Online),
                place("Photos", Mode::Demand),
            ],
        );
        app
    }

    /// The pages with the files online, with files of three types of account.
    fn drive_demo(page: Page) -> App {
        use drivecraft_core::browse::{CloudItem, View};
        let mut app = finder_demo();
        for a in app.settings.iter_mut().flat_map(|s| &mut s.accounts) {
            a.awaiting_selection = false;
            a.drive_type = "personal".into();
        }
        app.page = page;
        let now = jiff::Timestamp::now().as_millisecond();
        let item = |path: &str, kb: u64, hours: i64, people: &[&str]| CloudItem {
            id: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
            is_dir: !path.contains('.'),
            size: Some(kb * 1024),
            time: now - hours * 3_600_000,
            people: people.iter().map(|p| p.to_string()).collect(),
            by_link: false,
            here: kb.is_multiple_of(2),
        };
        let folders = vec![
            item("Documents", 5_120_000, 2, &[]),
            item("Photos", 92_000_000, 30, &[]),
            item("Projects", 812_000, 50, &[]),
            item(
                "Invoices of the last years and other papers",
                4_000,
                400,
                &[],
            ),
            item("Music", 12_000_000, 4000, &[]),
            item("Notes.txt", 2, 90, &[]),
            item("Manual.pdf", 2_301, 900, &[]),
        ];
        let mut recent = vec![
            item("Documents/Budget 2027.xlsx", 48, 0, &[]),
            item("Documents/Offer for the new office.docx", 121, 3, &[]),
            item(
                "Projects/Launch/Presentation of the third quarter with all results.pptx",
                8_400,
                26,
                &[],
            ),
            item("Manual.pdf", 2_301, 60, &[]),
            item("Photos/2026/Beach.jpg", 3_210, 80, &[]),
            item("Projects/Video.mp4", 310_000, 100, &[]),
            item("Documents/Archive.zip", 9_001, 130, &[]),
        ];
        recent.extend((0..9).map(|i| {
            item(
                &format!("Documents/Letter {i}.docx"),
                30 + i,
                200 + i as i64,
                &[],
            )
        }));
        let with = vec![
            item("Travel plan.docx", 80, 20, &["Ana Ruiz"]),
            item("Team", 80_000, 70, &["Luis Ortega"]),
            item("Sales.xlsx", 301, 700, &["Ana Ruiz"]),
        ];
        let by = vec![
            item(
                "Photos",
                92_000_000,
                30,
                &["Ana Ruiz", "Marta Gil", "Luis Ortega"],
            ),
            CloudItem {
                by_link: true,
                ..item("Projects/Plan.pptx", 900, 90, &[])
            },
        ];
        let bin = vec![
            item("Documents/Old letter.docx", 42, 5, &[]),
            item("Projects/Draft.xlsx", 17, 60, &[]),
        ];
        let photos = (0..40)
            .map(|i| item(&format!("Photos/IMG_{i}.jpg"), 2000 + i, i as i64 * 9, &[]))
            .collect();
        for (view, items) in [
            (View::Folder(String::new()), folders.clone()),
            (View::Folder("Projects/Launch/2027/Files".into()), folders),
            (View::Recent, recent),
            (View::SharedWithMe, with),
            (View::SharedByMe, by),
            (View::Bin, bin),
            (View::Photos, photos),
        ] {
            app.drive.demo("onedrive", view, items);
        }
        app
    }

    /// The demo of one page, with its name.
    fn drive_demos() -> Vec<(&'static str, App)> {
        let mut folder = drive_demo(Page::MyFiles);
        folder.drive.folder = "Projects/Launch/2027/Files".into();
        let mut by_me = drive_demo(Page::Shared);
        by_me.drive.shared_by_me = true;
        let mut person = drive_demo(Page::People);
        person.drive.person = Some("Ana Ruiz".into());
        let mut word = drive_demo(Page::Home);
        word.drive.kind = Some(0);
        let mut hide = drive_demo(Page::Home);
        hide.new_folders.clear();
        let file = |path: &str| drivecraft_core::settings::HiddenFile {
            id: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            path: path.into(),
        };
        let account = &mut hide.settings.as_mut().unwrap().accounts[0];
        account.hide_recent(file("Documents/Budget 2027.xlsx"), true);
        account.hide_recent(file("Documents/Old secret.docx"), true);
        let mut hidden = drive_demo(Page::Home);
        hidden.new_folders.clear();
        hidden.settings = hide.settings.clone();
        hidden.drive.hidden = true;
        let mut one_note = drive_demo(Page::Home);
        one_note.drive.kind = Some(3);
        let mut no_demand = drive_demo(Page::Photos);
        no_demand.settings.as_mut().unwrap().accounts[0].in_finder = false;
        let mut unused = drive_demo(Page::Settings);
        unused.settings.as_mut().unwrap().free_unused = true;
        vec![
            ("settings", unused),
            ("home", drive_demo(Page::Home)),
            ("home-word", word),
            ("home-onenote", one_note),
            ("home-hide", hide),
            ("home-hidden", hidden),
            ("files", drive_demo(Page::MyFiles)),
            ("files-folder", folder),
            ("shared", drive_demo(Page::Shared)),
            ("shared-by-me", by_me),
            ("bin", drive_demo(Page::Bin)),
            ("people", drive_demo(Page::People)),
            ("person", person),
            ("photos", drive_demo(Page::Photos)),
            ("photos-no-demand", no_demand),
            ("wait", demo_app(Page::Home)),
        ]
    }

    /// Only the pages with the files online, also in Spanish.
    #[test]
    #[ignore = "writes PNG files; run on demand"]
    fn screenshots_drive() {
        english();
        for dark in [false, true] {
            for (name, app) in drive_demos() {
                shoot(&format!("drive-{name}"), app, dark);
            }
        }
        i18n::set_thread_language(Some("es"));
        for (name, app) in drive_demos() {
            let name = format!("drive-{name}-es");
            render_at(app, false, egui::vec2(780.0, 900.0), "screenshots", &name);
        }
        i18n::set_thread_language(None);
    }

    /// A page shows its list, and a click on a folder opens it.
    #[test]
    fn the_drive_pages_read_and_open() {
        use drivecraft_core::browse::View;
        english();
        let mut app = drive_demo(Page::MyFiles);
        let (engine, _events, commands) = EngineHandle::detached_with_commands();
        app.engine = engine;
        let mut harness = harness_of(app, false, egui::vec2(980.0, 660.0));
        harness.run_steps(3);
        assert!(commands.try_recv().is_err(), "the list is new");
        harness.get_by_label("Projects").click();
        harness.run_steps(3);
        assert!(commands.try_iter().any(|c| matches!(
            c,
            Command::ReadView { view: View::Folder(f), .. } if f == "Projects"
        )));
    }

    /// "Hide from Recent" hides the row at once, only for its account, and
    /// the list of the hidden files brings it back.
    #[test]
    fn a_recent_file_hides_and_shows_again() {
        english();
        let mut app = drive_demo(Page::Home);
        let (engine, _events, commands) = EngineHandle::detached_with_commands();
        app.engine = engine;
        app.new_folders.clear();
        let mut harness = harness_of(app, false, egui::vec2(980.0, 900.0));
        harness.run_steps(3);
        let file = "Budget 2027.xlsx";
        harness.get_by_label(file).click_secondary();
        harness.run_steps(3);
        // The menu is wider than the buttons of the rows.
        let buttons = harness.get_all_by_label("Hide from Recent");
        buttons
            .into_iter()
            .find(|b| b.rect().width() > 40.0)
            .unwrap()
            .click();
        harness.run_steps(3);
        assert!(harness.query_by_label(file).is_none());
        let sent: Vec<_> = commands.try_iter().collect();
        assert!(matches!(
            sent.as_slice(),
            [Command::HideRecent { account, file: f, hide: true }]
                if account == "onedrive" && f.path == "Documents/Budget 2027.xlsx"
        ));
        let accounts = &harness.state().0.settings.as_ref().unwrap().accounts;
        assert!(accounts[1].hidden_recent.is_empty());
        harness.get_by_label("1 hidden file").click();
        harness.run_steps(3);
        assert!(harness.query_by_label(file).is_some());
        harness.get_by_label("Show in Recent").click();
        harness.run_steps(3);
        assert!(harness.query_by_label("1 hidden file").is_none());
        assert!(harness.query_by_label(file).is_some());
        assert!(harness.query_by_label("Manual.pdf").is_some());
    }

    /// An account in the sidebar selects the files of the pages. The small
    /// button of its row opens the page of the account.
    #[test]
    fn the_sidebar_selects_the_account() {
        use drivecraft_core::browse::View;
        english();
        let mut app = drive_demo(Page::MyFiles);
        let (engine, _events, commands) = EngineHandle::detached_with_commands();
        app.engine = engine;
        app.drive.folder = "Projects".into();
        let accounts = &mut app.settings.as_mut().unwrap().accounts;
        accounts[1].in_finder = true;
        let (first, second) = (accounts[0].clone(), accounts[1].clone());
        let mut harness = harness_of(app, false, egui::vec2(980.0, 900.0));
        harness.run_steps(3);
        harness.get_by_label(&second.name).click();
        harness.run_steps(3);
        assert!(harness.state().0.page == Page::MyFiles, "the page stays");
        assert!(commands.try_iter().any(|c| matches!(
            c,
            Command::ReadView { account, view: View::Folder(f), .. }
                if account == second.id && f.is_empty()
        )));
        let button = format!("Open the account: {}", first.name);
        harness.get_by_label(&button).click();
        harness.run_steps(3);
        assert!(harness.state().0.page == Page::Account(first.id.clone()));
        harness.get_by_label("Home").click();
        harness.run_steps(3);
        let shown = drive::current(&harness.state().0).unwrap();
        assert_eq!(shown.id, first.id);
        // Without files on demand, the account has only its own page.
        let app = &mut harness.state_mut().0;
        app.settings.as_mut().unwrap().accounts[1].in_finder = false;
        harness.get_by_label(&second.name).click();
        harness.run_steps(3);
        assert!(harness.state().0.page == Page::Account(second.id.clone()));
    }

    /// Without a folder on this computer, "Open folder" on a recent file shows
    /// the folder on My files, with the file marked and on screen.
    #[test]
    fn a_recent_file_shows_its_folder() {
        use drivecraft_core::browse::{CloudItem, View};
        english();
        let mut app = drive_demo(Page::Home);
        let (engine, _events, commands) = EngineHandle::detached_with_commands();
        app.engine = engine;
        let mut inside: Vec<_> = (0..60)
            .map(|i| CloudItem {
                id: format!("{i}"),
                name: format!("A{i}.txt"),
                path: format!("Documents/A{i}.txt"),
                ..CloudItem::default()
            })
            .collect();
        inside.push(CloudItem {
            id: "budget".into(),
            name: "Budget 2027.xlsx".into(),
            path: "Documents/Budget 2027.xlsx".into(),
            ..CloudItem::default()
        });
        let view = View::Folder("Documents".into());
        app.drive.demo("onedrive", view, inside);
        let mut harness = harness_of(app, false, egui::vec2(980.0, 900.0));
        harness.run_steps(3);
        harness
            .get_all_by_label("Open folder")
            .next()
            .unwrap()
            .click();
        harness.run_steps(5);
        assert!(harness.query_by_label("Budget 2027.xlsx").is_some());
        assert!(harness.query_by_label("A0.txt").is_none(), "it scrolled");
        assert!(
            !commands
                .try_iter()
                .any(|c| matches!(c, Command::Link { .. })),
            "the website stays closed"
        );
    }

    /// The Storage page: files on demand, and local folders that sync.
    const ACCOUNT: &str = "/Users/alice/Library/CloudStorage/DriveCraft-OneDrive";

    fn storage_demo() -> App {
        use drivecraft_core::storage::{AccountUse, Area, Disk, FolderUse, Use};
        const GB: u64 = 1_000_000_000;
        let mut app = finder_demo();
        app.page = Page::Storage;
        app.storage.insert("onedrive".into(), (205 << 30, 1 << 40));
        for a in app.settings.iter_mut().flat_map(|s| &mut s.accounts) {
            a.local_sync = a.id != "onedrive";
        }
        let used = |files, bytes, online, online_folders| Use {
            files,
            bytes,
            online,
            online_folders,
        };
        let folder = |path: &str, used| FolderUse {
            path: path.into(),
            used,
        };
        app.local.disk = Some(Disk {
            total: 494 * GB,
            free: 181 * GB,
        });
        app.local.set_used(vec![
            AccountUse {
                account: "onedrive".into(),
                areas: vec![Area {
                    on_demand: true,
                    root: ACCOUNT.into(),
                    used: used(1_912, 85 * GB, 252_505, 12),
                    loose: used(2, 385_000, 1, 0),
                    folders: vec![
                        folder("Documents", used(410, 14 * GB, 0, 0)),
                        folder("Photos", used(1_500, 71 * GB, 8_204, 0)),
                        folder("Photos/2025", used(400, 20 * GB, 8_204, 0)),
                        folder("Photos/2026", used(1_100, 51 * GB, 0, 0)),
                    ],
                }],
            },
            AccountUse {
                account: "onedrive-2".into(),
                areas: Vec::new(),
            },
            AccountUse {
                account: "dropbox".into(),
                areas: vec![Area {
                    on_demand: false,
                    root: "/".into(),
                    used: used(320, 3 * GB / 2, 0, 0),
                    loose: Use::default(),
                    folders: vec![folder("Camera Uploads", used(320, 3 * GB / 2, 0, 0))],
                }],
            },
        ]);
        app.disk.on = true;
        app.disk.purgeable = 12 * GB;
        app.disk.set_report(std::sync::Arc::new(disk_demo()));
        app
    }

    fn disk_demo() -> drivecraft_core::disk::Report {
        use drivecraft_core::disk::{Entry, Kind, Related, Report, Root, Sum};
        const MB: u64 = 1_000_000;
        let mut report = Report::default();
        report.at = jiff::Timestamp::now().as_second() - 60;
        for (path, kind, megabytes, files) in [
            ("/Applications", Kind::Applications, 43_100, 210_400),
            ("/Users/alice/Documents", Kind::Documents, 21_300, 18_220),
            ("/Users/alice/Desktop", Kind::Documents, 1_900, 88),
            ("/Users/alice/Downloads", Kind::Downloads, 9_800, 412),
            ("/Users/alice/Pictures", Kind::Photos, 17_600, 9_300),
            (ACCOUNT, Kind::OneDrive, 85_000, 1_912),
            (
                "/Users/alice/Library/Developer",
                Kind::Developer,
                23_000,
                88_000,
            ),
            ("/Users/alice/.Trash", Kind::Trash, 10_600, 31),
            ("/Users/alice", Kind::Other, 24_000, 120_000),
            ("/Users/alice/Library", Kind::System, 31_000, 402_000),
            ("/private", Kind::System, 6_100, 9_000),
            ("VM", Kind::System, 4_300, 0),
            ("System", Kind::MacOs, 21_400, 0),
        ] {
            let mut sum = Sum {
                files,
                bytes: megabytes * MB,
                length: megabytes * MB,
                ..Sum::default()
            };
            if kind == Kind::OneDrive {
                sum.online = 252_505;
                sum.online_length = 190_000 * MB;
                sum.online_folders = 12;
            }
            report.kinds.entry(kind).or_default().add(sum);
            report.roots.push(Root {
                path: path.into(),
                kind,
                sum,
            });
        }
        for (path, megabytes, cache) in [
            ("Containers/com.microsoft.OneDrive-mac", 2_168, 640),
            ("Application Support/drivecraft", 159, 0),
            ("Caches/com.microsoft.OneDrive", 96, 96),
        ] {
            report.related.push(Related {
                path: format!("/Users/alice/Library/{path}").into(),
                sum: Sum {
                    files: 40,
                    bytes: megabytes * MB,
                    length: megabytes * MB,
                    ..Sum::default()
                },
                cache: cache * MB,
            });
        }
        report.unreadable = vec!["/Users/alice/Library/Mail".into()];
        report.largest = [
            (format!("{ACCOUNT}/Photos/2026/Trip.mov"), 8_900),
            ("/Users/alice/Downloads/Installer.dmg".into(), 6_200),
            (
                "/Users/alice/Movies/Wedding of Ana and Luis.mov".into(),
                5_100,
            ),
        ]
        .map(|(path, megabytes)| Entry {
            path: path.into(),
            is_dir: false,
            online: false,
            bytes: Some(megabytes * MB),
            length: Some(megabytes * MB),
            online_files: 0,
            modified: 1_780_000_000,
        })
        .into();
        report
    }

    /// The Storage page with one of its views.
    fn storage_view(view: &str) -> App {
        use disk::View;
        use drivecraft_core::disk::{Entry, Kind};
        let mut app = storage_demo();
        let key = |path: &str| ("onedrive".to_string(), true, path.to_string());
        match view {
            "first" => {
                app.disk = disk::DiskView::default();
            }
            "running" => {
                app.disk.report = None;
                app.disk.progress = Some(412_300);
            }
            "system" => app.disk.view = View::Category(Kind::System),
            "largest" => app.disk.view = View::Largest,
            "onedrive" => {
                app.disk.view = View::Category(Kind::OneDrive);
                app.local.open.insert(key("Photos"));
            }
            "folder" => {
                let dir = PathBuf::from(ACCOUNT).join("Photos");
                let entry = |name: &str, is_dir, online, size: u64, online_files| Entry {
                    path: dir.join(name),
                    is_dir,
                    online,
                    bytes: Some(if online { 0 } else { size }),
                    length: Some(size),
                    online_files,
                    modified: 1_780_000_000 - size as i64 / 1_000,
                };
                let list = vec![
                    entry("2025", true, false, 20_000_000_000, 8_204),
                    entry("2026", true, false, 51_000_000_000, 0),
                    entry(
                        "Cover photo for the family album.heic",
                        false,
                        false,
                        4_200_000,
                        0,
                    ),
                    entry("Scan.pdf", false, true, 81_000_000, 0),
                    entry("Old", true, true, 0, 0),
                ];
                app.disk.list = Some((dir.clone(), Ok(list)));
                app.disk.view = View::Folder(Kind::OneDrive, dir);
                app.local.confirm = Some(key("Photos/2025"));
            }
            _ => {}
        }
        app
    }

    const STORAGE_VIEWS: [&str; 7] = [
        "disk", "first", "running", "system", "largest", "onedrive", "folder",
    ];

    fn demo_synced(page: Page) -> App {
        let mut app = demo_app(page);
        if let Some(s) = &mut app.settings {
            s.accounts.retain(|a| !a.awaiting_selection);
        }
        app
    }

    fn shoot(name: &str, app: App, dark: bool) {
        shoot_sized(name, app, dark, 1080.0);
    }

    fn shoot_sized(name: &str, app: App, dark: bool, width: f32) {
        let mode = if dark { "dark" } else { "light" };
        render(app, dark, width, "screenshots", &format!("{name}-{mode}"));
    }

    fn shoot_storage(dark: bool) {
        for width in [1080.0, 780.0] {
            let size = egui::vec2(width, 1100.0);
            let mode = if dark { "dark" } else { "light" };
            for view in STORAGE_VIEWS {
                let name = format!("storage-{view}-{width}-{mode}");
                render_at(storage_view(view), dark, size, "screenshots", &name);
            }
        }
    }

    #[test]
    fn hide_frees_only_the_analysis() {
        let mut app = storage_demo();
        let report = std::sync::Arc::downgrade(app.disk.report.as_ref().unwrap());
        disk::hide(&mut app);
        assert!(!app.disk.on);
        assert!(report.upgrade().is_none());
        // The space of the accounts does not need the analysis.
        assert!(app.accounts().iter().any(|a| app.local.of(a).is_some()));
    }

    /// Only the Storage page, also in Spanish.
    #[test]
    #[ignore = "writes PNG files; run on demand"]
    fn screenshots_storage() {
        english();
        shoot_storage(false);
        shoot_storage(true);
        i18n::set_thread_language(Some("es"));
        let size = egui::vec2(780.0, 1100.0);
        for view in STORAGE_VIEWS {
            let name = format!("storage-{view}-es");
            render_at(storage_view(view), false, size, "screenshots", &name);
        }
    }

    /// Renders `app` to `target/<dir>/<name>.png`.
    fn render(app: App, dark: bool, width: f32, dir: &str, name: &str) {
        render_at(app, dark, egui::vec2(width, 720.0), dir, name);
    }

    fn render_at(app: App, dark: bool, size: egui::Vec2, dir: &str, name: &str) {
        let mut harness = harness_of(app, dark, size);
        harness.run_steps(5);
        let image = harness.render().expect("render");
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        image.save(dir.join(format!("{name}.png"))).unwrap();
    }

    /// The window with `app`.
    fn harness_of(mut app: App, dark: bool, size: egui::Vec2) -> Harness<'static, (App, bool)> {
        app.appearance = if dark {
            Appearance::Dark
        } else {
            Appearance::Light
        };
        Harness::builder()
            .with_size(size)
            .with_pixels_per_point(2.0)
            .build_ui_state(
                move |ui, (app, ready): &mut (App, bool)| {
                    // Fonts become active in the next pass, so the first pass only installs them.
                    if !*ready {
                        theme::install(ui.ctx());
                        ui.ctx().set_theme(if dark {
                            egui::Theme::Dark
                        } else {
                            egui::Theme::Light
                        });
                        *ready = true;
                        ui.ctx().request_repaint();
                        return;
                    }
                    app.drive.demo_answers(ui.ctx());
                    app.draw(ui);
                },
                (app, false),
            )
    }

    /// Issue #7: on the welcome page, an open sign-in form is lower than
    /// the window. The mouse wheel must bring its buttons into view.
    #[test]
    fn welcome_page_scrolls() {
        english();
        let mut app = demo_app(Page::Overview);
        if let Some(s) = &mut app.settings {
            s.accounts.clear();
        }
        app.password_form = Some(PasswordForm {
            provider: "mega".into(),
            account: None,
            user: String::new(),
            password: String::new(),
            server: String::new(),
            folder: String::new(),
            code: String::new(),
        });
        // The default window size.
        let size = egui::vec2(980.0, 660.0);
        let mut harness = Harness::builder().with_size(size).build_ui_state(
            |ui, app: &mut App| {
                theme::install(ui.ctx());
                app.draw(ui);
            },
            app,
        );
        harness.run_steps(5);
        let bottom = || harness.get_by_label("Sign in").rect().bottom();
        assert!(bottom() > size.y, "the form must start below the window");
        harness.hover_at(egui::pos2(size.x / 2.0, size.y / 2.0));
        harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -2000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(30);
        let bottom = harness.get_by_label("Sign in").rect().bottom();
        assert!(
            bottom <= size.y,
            "the button is at {bottom}, below the window"
        );
    }

    /// The frames of `docs/demo.gif`: one more account, from the sign-in to the end of its first sync.
    /// Run it with `cargo test -p drivecraft demo_frames -- --ignored`, then `scripts/demo-gif.sh`.
    #[test]
    #[ignore = "writes PNG files; run on demand"]
    fn demo_frames() {
        english();
        let work = || Page::Account("onedrive-2".into());
        let set_work = |app: &mut App, f: &dyn Fn(&mut Account)| {
            if let Some(s) = &mut app.settings {
                s.accounts
                    .iter_mut()
                    .filter(|a| a.id == "onedrive-2")
                    .for_each(f);
            }
        };
        let syncing = |fraction: f32, done: u32, current: Vec<Transfer>| Syncing {
            account: "onedrive-2".into(),
            text: progress_text(
                done.into(),
                418,
                (862e6 * fraction as f64) as u64,
                862_000_000,
            ),
            fraction: Some(fraction),
            current,
            ..Syncing::default()
        };
        let mut frames = Vec::new();

        frames.push(demo_app(Page::AddAccount));
        frames.push(demo_app(work()));
        let mut archive = demo_app(work());
        set_work(&mut archive, &|a| {
            a.pending_pin.insert("Archive".into());
        });
        frames.push(archive);
        let mut overview = demo_app(Page::Overview);
        set_work(&mut overview, &|a| {
            a.awaiting_selection = false;
            a.pending_pin.insert("Archive".into());
        });
        overview.syncing = vec![syncing(0.18, 74, Vec::new())];
        frames.push(overview);
        let mut activity = demo_app(Page::Activity);
        set_work(&mut activity, &|a| a.awaiting_selection = false);
        activity.syncing = vec![syncing(
            0.62,
            259,
            vec![
                Transfer {
                    kind: ChangeKind::Downloaded,
                    path: "Clients/Acme/contract.pdf".into(),
                    fraction: Some(0.48),
                },
                Transfer {
                    kind: ChangeKind::Downloaded,
                    path: "Templates/invoice.xlsx".into(),
                    fraction: Some(0.81),
                },
            ],
        )];
        frames.push(activity);
        let mut done = demo_app(Page::Overview);
        set_work(&mut done, &|a| {
            a.awaiting_selection = false;
            a.pinned = ["Archive", "Clients", "Templates"].map(String::from).into();
            a.pending_pin.clear();
        });
        done.last_sync.insert("onedrive-2".into(), "15:47".into());
        frames.push(done);

        for (i, mut app) in frames.into_iter().enumerate() {
            app.new_folders.clear();
            render(app, false, 1080.0, "demo-frames", &format!("{i:02}"));
        }
    }

    #[test]
    #[ignore = "writes PNG files; run on demand"]
    fn screenshots() {
        english();
        let personal = || Page::Account("onedrive".into());
        for dark in [false, true] {
            shoot("overview", demo_synced(Page::Overview), dark);
            shoot("overview-first-sync", demo_app(Page::Overview), dark);
            let mut syncing = demo_synced(Page::Overview);
            syncing.syncing = vec![Syncing {
                account: "onedrive".into(),
                text: progress_text(128, 342, 1_210_400_000, 3_402_000_000),
                fraction: Some(0.37),
                current: Vec::new(),
                ..Syncing::default()
            }];
            shoot("overview-syncing", syncing, dark);
            // Two accounts sync at the same time.
            let mut both = demo_app(Page::Overview);
            if let Some(s) = &mut both.settings {
                s.accounts
                    .iter_mut()
                    .for_each(|a| a.awaiting_selection = false);
            }
            both.syncing = vec![Syncing {
                account: "onedrive".into(),
                text: progress_text(128, 342, 1_210_400_000, 3_402_000_000),
                fraction: Some(0.37),
                current: Vec::new(),
                ..Syncing::default()
            }];
            let mut second = both.syncing[0].clone();
            second.account = "onedrive-2".into();
            second.text = t("Preparing a full sync…").into();
            second.fraction = None;
            both.syncing.push(second);
            shoot("overview-sync-both", both, dark);
            let mut paused = demo_synced(Page::Overview);
            paused.paused = true;
            shoot("overview-paused", paused, dark);
            shoot("account-folders", demo_app(personal()), dark);
            // After a sign-in to OneDrive: no folder downloads.
            let work = Page::Account("onedrive-2".into());
            shoot("account-first-sync", demo_app(work), dark);
            let mut enable = finder_demo();
            enable.page = Page::MyFiles;
            enable.finder_off.insert("onedrive".into());
            shoot("files-enable", enable, dark);
            // The files are under the folders.
            let mut files = demo_app(personal());
            files.trees.get_mut("onedrive").unwrap().expanded.clear();
            shoot("account-files", files, dark);
            let mut account = demo_app(personal());
            account.account_tab = AccountTab::Account;
            shoot("account-settings", account, dark);
            let mut confirm = demo_app(personal());
            confirm.account_tab = AccountTab::Account;
            confirm.sign_out = Some(SignOut {
                account: "onedrive".into(),
                trash: true,
                hidden: Vec::new(),
            });
            shoot("account-sign-out", confirm, dark);
            let link = ItemContent::Link {
                url: "https://1drv.ms/b/c/4f2a91c07be35d18/EQb7kX2mT9dJr0sVwYh3nLcBq8Zf".into(),
                audience: Audience::Anyone,
                copied: false,
            };
            let path = "/Users/demo/DriveCraft/OneDrive/Documents/Contracts/Contract 2026.pdf";
            let error = "\"Contract 2026.pdf\" is not in OneDrive yet. Sync it first.";
            for (name, content) in [
                ("link", link),
                ("path", ItemContent::Path(path.into())),
                ("error", ItemContent::Error(error.into())),
            ] {
                let mut item = demo_app(personal());
                item.show_item("Contract 2026.pdf".into(), content);
                shoot(&format!("item-{name}"), item, dark);
            }
            shoot_storage(dark);
            for width in [1080.0, 780.0] {
                let mut demand = finder_demo();
                demand.account_tab = AccountTab::Folders;
                for a in demand.settings.iter_mut().flat_map(|s| &mut s.accounts) {
                    a.local_sync = !a.in_finder;
                }
                demand.old_files.insert("onedrive".into());
                shoot_sized(&format!("account-on-demand-{width}"), demand, dark, width);
                // Files on demand and a local folder that syncs.
                let mut both = finder_demo();
                both.account_tab = AccountTab::Folders;
                render_at(
                    both,
                    dark,
                    egui::vec2(width, 1300.0),
                    "screenshots",
                    &format!(
                        "account-both-{width}-{}",
                        if dark { "dark" } else { "light" }
                    ),
                );
                let name = format!("account-finder-{width}");
                render_at(
                    finder_demo(),
                    dark,
                    egui::vec2(width, 1300.0),
                    "screenshots",
                    &format!("{name}-{}", if dark { "dark" } else { "light" }),
                );
            }
            shoot(
                "account-first-sync",
                demo_app(Page::Account("onedrive-2".into())),
                dark,
            );
            shoot("add-account", demo_app(Page::AddAccount), dark);
            // kDrive and OneDrive: an account with more than one drive.
            for (name, app) in choose_drive_demos() {
                shoot(name, app, dark);
            }
            shoot_sized(
                "add-account-narrow",
                demo_app(Page::AddAccount),
                dark,
                780.0,
            );
            shoot("activity", demo_app(Page::Activity), dark);
            let mut busy = demo_app(Page::Activity);
            busy.syncing = vec![Syncing {
                account: "onedrive".into(),
                text: progress_text(96, 2294, 376_000_000, 1_752_000_000),
                fraction: Some(0.21),
                current: vec![
                    Transfer {
                        kind: ChangeKind::Downloaded,
                        path: "Personali/2019/contract.zip".into(),
                        fraction: Some(0.64),
                    },
                    Transfer {
                        kind: ChangeKind::Uploaded,
                        path: "notes.md".into(),
                        fraction: None,
                    },
                ],
                ..Syncing::default()
            }];
            shoot("activity-syncing", busy, dark);
            shoot("activity-checking", checking_demo(false), dark);
            shoot("activity-confirm", checking_demo(true), dark);
            let mut overview = checking_demo(false);
            overview.page = Page::Overview;
            shoot("overview-checking", overview, dark);
            shoot("settings", demo_app(Page::Settings), dark);
            let mut welcome = demo_app(Page::Overview);
            if let Some(s) = &mut welcome.settings {
                s.accounts.clear();
            }
            shoot("welcome", welcome, dark);
            // A sign-in to a new account failed: the error shows under the
            // provider buttons.
            let mut failed = demo_app(Page::Overview);
            if let Some(s) = &mut failed.settings {
                s.accounts.clear();
            }
            failed.add_error = Some(
                "Cannot connect the account: kDrive did not give the list of your drives: \
                 Not authorized"
                    .into(),
            );
            shoot_sized("welcome-sign-in-error", failed, dark, 780.0);
            // The narrowest window: text must wrap, never run under buttons.
            shoot_sized("overview-narrow", demo_app(Page::Overview), dark, 780.0);
            shoot_sized(
                "account-first-sync-narrow",
                demo_app(Page::Account("onedrive-2".into())),
                dark,
                780.0,
            );
            let mut narrow = demo_app(personal());
            narrow.account_tab = AccountTab::Account;
            shoot_sized("account-settings-narrow", narrow, dark, 780.0);
            // A provider ended the sign-in.
            let expired = |page: Page| {
                let mut app = demo_synced(page);
                if let Some(s) = &mut app.settings {
                    s.accounts[0].needs_sign_in = true;
                }
                app
            };
            shoot("overview-sign-in", expired(Page::Overview), dark);
            let mut update = demo_synced(Page::Overview);
            update.update = Some(drivecraft_core::update::Update {
                version: "1.0.0".into(),
                url: "https://github.com/fballiano/drivecraft/releases/latest".into(),
            });
            shoot("overview-update", update, dark);
            shoot("account-sign-in", expired(personal()), dark);
            let mut browser = expired(personal());
            browser.sign_in = SignInStep::Browser {
                account: Some("onedrive".into()),
                url: None,
            };
            shoot("account-sign-in-browser", browser, dark);
            // Nextcloud: the server address, then the Login Flow page.
            let mut nextcloud = demo_app(Page::AddAccount);
            nextcloud.add_field = Some(("nextcloud".into(), "cloud.example.com".into()));
            shoot("add-account-nextcloud", nextcloud, dark);
            let mut flow = demo_app(Page::AddAccount);
            flow.sign_in = SignInStep::Browser {
                account: None,
                url: Some("https://cloud.example.com/login/v2/flow/x".into()),
            };
            shoot("add-account-nextcloud-browser", flow, dark);
            // iCloud: the password form, then the code.
            let mut icloud = demo_app(Page::AddAccount);
            icloud.password_form = Some(PasswordForm {
                provider: "iclouddrive".into(),
                account: None,
                user: "someone@example.com".into(),
                password: "password".into(),
                server: String::new(),
                folder: String::new(),
                code: String::new(),
            });
            shoot("add-account-icloud", icloud, dark);
            let mut code = demo_app(Page::AddAccount);
            code.sign_in = SignInStep::Question {
                account: None,
                name: "config_2fa".into(),
                help: String::new(),
                error: "The code is not valid.".into(),
            };
            code.sign_in_answer = "1234".into();
            shoot("add-account-icloud-code", code, dark);
            let mut narrow_form = demo_app(Page::AddAccount);
            narrow_form.password_form = Some(PasswordForm {
                provider: "iclouddrive".into(),
                account: None,
                user: String::new(),
                password: String::new(),
                server: String::new(),
                folder: String::new(),
                code: String::new(),
            });
            shoot_sized("add-account-icloud-narrow", narrow_form, dark, 780.0);
            let mut mega = demo_app(Page::AddAccount);
            mega.password_form = Some(PasswordForm {
                provider: "mega".into(),
                account: None,
                user: "someone@example.com".into(),
                password: "password".into(),
                server: String::new(),
                folder: String::new(),
                code: String::new(),
            });
            shoot("add-account-mega", mega, dark);
            // Issue #7: the form is higher than the window, so the page scrolls.
            let mut welcome_mega = demo_app(Page::Overview);
            if let Some(s) = &mut welcome_mega.settings {
                s.accounts.clear();
            }
            welcome_mega.password_form = Some(PasswordForm {
                provider: "mega".into(),
                account: None,
                user: String::new(),
                password: String::new(),
                server: String::new(),
                folder: String::new(),
                code: String::new(),
            });
            shoot("welcome-mega", welcome_mega, dark);
            // SFTP: the server address, the user name, and the password.
            for (name, provider, server, user) in sftp_demos() {
                let mut sftp = demo_app(Page::AddAccount);
                sftp.password_form = Some(PasswordForm {
                    provider: provider.into(),
                    account: None,
                    server: server.into(),
                    folder: drivecraft_core::sftp::DEFAULT_FOLDER.into(),
                    user: user.into(),
                    password: "password".into(),
                    code: String::new(),
                });
                shoot(name, sftp, dark);
            }
            // The S3 form is long: a high window shows all of it.
            let mode = if dark { "dark" } else { "light" };
            for width in [1080.0, 780.0] {
                for (name, app) in keys_form_demos() {
                    let size = egui::vec2(width, 1300.0);
                    render_at(
                        app,
                        dark,
                        size,
                        "screenshots",
                        &format!("{name}-{width}-{mode}"),
                    );
                }
            }
        }
    }

    /// The states of the panel of the menu bar, with the open tab.
    fn panel_demos() -> Vec<(&'static str, App, panel::Tab)> {
        use drivecraft_core::{HistoryEntry, Traffic};
        use panel::Tab;
        let now = jiff::Timestamp::now().as_second();
        let entry = |kind, path: &str, error: Option<&str>, ago: i64| HistoryEntry {
            account: "onedrive".into(),
            path: path.into(),
            kind,
            error: error.map(String::from),
            time: now - ago,
        };
        let facts = panel::Facts {
            queue: Vec::new(),
            traffic: Traffic {
                total_uploaded: 48_300_000,
                total_downloaded: 1_310_000_000,
                ..Traffic::default()
            },
            history: [
                entry(ChangeKind::Uploaded, "Documents/notes.md", None, 60),
                entry(
                    ChangeKind::Uploaded,
                    "Documents/Invoices/2026 annual report of the company.pdf",
                    Some("the server closed the connection"),
                    120,
                ),
                entry(
                    ChangeKind::Downloaded,
                    "Documents/Taxes/2025 return.pdf",
                    None,
                    3600,
                ),
                entry(
                    ChangeKind::DeletedHere,
                    "Photos/2026/IMG_2041.HEIC",
                    None,
                    90_000,
                ),
                entry(
                    ChangeKind::DeletedOnline,
                    "Projects/old draft.docx",
                    None,
                    90_000,
                ),
                entry(ChangeKind::Downloaded, "budget.xlsx", None, 90_100),
                entry(
                    ChangeKind::Conflict,
                    "Documents/plan.conflict1.docx",
                    None,
                    90_200,
                ),
            ]
            .into(),
        };
        let idle = || {
            let mut app = demo_synced(Page::Overview);
            app.facts = facts.clone();
            app
        };
        let syncing = || {
            let mut app = idle();
            app.facts.queue = vec!["dropbox".into()];
            app.facts.traffic = Traffic {
                upload_speed: 1_240_000,
                download_speed: 8_700_000,
                uploaded: 14_000_000,
                downloaded: 362_000_000,
                ..facts.traffic
            };
            app.syncing = vec![Syncing {
                account: "onedrive".into(),
                text: progress_text(96, 2294, 376_000_000, 1_752_000_000),
                fraction: Some(0.21),
                current: vec![
                    Transfer {
                        kind: ChangeKind::Downloaded,
                        path: "Personali/2019/contract.zip".into(),
                        fraction: Some(0.64),
                    },
                    Transfer {
                        kind: ChangeKind::Uploaded,
                        path: "notes.md".into(),
                        fraction: None,
                    },
                ],
                reading: Vec::new(),
                waiting: 2196,
                stopping: false,
            }];
            app
        };
        let comparing = |page: Page| {
            let mut app = checking_demo(false);
            app.page = page;
            app.facts = facts.clone();
            app
        };
        let mut limits = syncing();
        if let Some(s) = &mut limits.settings {
            s.upload_limit = 1024 * 1024;
        }
        let mut stopping = syncing();
        for s in &mut stopping.syncing {
            s.stopping = true;
            s.text = t("Stopping the sync…").into();
            s.fraction = Some(0.21);
            s.current.clear();
        }
        let mut pausing = syncing();
        pausing.paused = true;
        for s in &mut pausing.syncing {
            s.stopping = true;
            s.text = t("Stopping the sync…").into();
        }
        let mut paused = idle();
        paused.paused = true;
        let mut welcome = demo_app(Page::Overview);
        if let Some(s) = &mut welcome.settings {
            s.accounts.clear();
        }
        let mut stopped = idle();
        stopped.stopped.insert("onedrive".into());
        let mut sign_in = idle();
        if let Some(s) = &mut sign_in.settings {
            s.accounts[0].needs_sign_in = true;
        }
        let mut error = idle();
        error.errors.insert(
            "onedrive".into(),
            tf(
                "The sync failed: {error}",
                &[(
                    "error",
                    "a file in \"Photos/2026\" changed during the sync.",
                )],
            ),
        );
        // Files on demand, as on a Mac with two accounts, and more accounts
        // than the list shows at once.
        let mut on_demand = idle();
        let mut many = idle();
        if let Some(s) = &mut on_demand.settings {
            for a in &mut s.accounts {
                a.local_sync = false;
                a.in_finder = true;
            }
        }
        if let Some(s) = &mut many.settings {
            for n in 1..=3 {
                let mut a = s.accounts[0].clone();
                a.id = format!("more-{n}");
                a.name = format!("A company with a very long account name {n}");
                s.accounts.push(a);
            }
        }
        let mut one = idle();
        if let Some(s) = &mut one.settings {
            s.accounts.truncate(1);
        }
        let mut empty = demo_app(Page::Overview);
        empty.facts = panel::Facts::default();
        vec![
            ("idle", idle(), Tab::Files),
            ("on-demand", on_demand, Tab::Files),
            ("many", many, Tab::Files),
            ("one", one, Tab::Files),
            ("syncing", syncing(), Tab::Files),
            ("comparing", comparing(Page::Overview), Tab::Files),
            ("folders", comparing(Page::Overview), Tab::Folders),
            ("no-folders", idle(), Tab::Folders),
            ("limits", limits, Tab::Limits),
            ("stopping", stopping, Tab::Files),
            ("pausing", pausing, Tab::Files),
            ("paused", paused, Tab::Files),
            ("stopped", stopped, Tab::Files),
            ("welcome", welcome, Tab::Files),
            ("sign-in", sign_in, Tab::Files),
            ("error", error, Tab::Files),
            ("choose-folders", empty, Tab::Files),
        ]
    }

    /// The panel in a window of its size. The state is (view, local, fonts
    /// installed, actions).
    type PanelState = (panel::View, panel::Local, bool, Vec<panel::Action>);

    fn panel_harness(app: &App, tab: panel::Tab, dark: bool) -> Harness<'static, PanelState> {
        let mut local = panel::Local::default();
        local.tab = tab;
        let mut harness = Harness::builder()
            .with_size(panel::SIZE)
            .with_pixels_per_point(2.0)
            .build_ui_state(
                move |ui, (view, local, ready, actions): &mut PanelState| {
                    if !*ready {
                        theme::install(ui.ctx());
                        ui.ctx().set_theme(if dark {
                            egui::Theme::Dark
                        } else {
                            egui::Theme::Light
                        });
                        *ready = true;
                        ui.ctx().request_repaint();
                        return;
                    }
                    actions.extend(panel::show(ui, view, local));
                },
                (panel::View::new(app), local, false, Vec::new()),
            );
        harness.run_steps(5);
        harness
    }

    fn shoot_panel(harness: &mut Harness<'static, PanelState>, dir: &str, name: &str) {
        let image = harness.render().expect("render");
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        image.save(dir.join(format!("{name}.png"))).unwrap();
    }

    /// The panel in light and dark mode, and in each language.
    #[test]
    #[ignore = "writes PNG files; run on demand"]
    fn screenshots_panel() {
        english();
        for dark in [false, true] {
            let mode = if dark { "dark" } else { "light" };
            for (name, app, tab) in panel_demos() {
                let mut harness = panel_harness(&app, tab, dark);
                shoot_panel(&mut harness, "screenshots", &format!("panel-{name}-{mode}"));
            }
            let (_, app, tab) = panel_demos().remove(0);
            let mut harness = panel_harness(&app, tab, dark);
            harness.get_by_label("More").click();
            harness.run_steps(5);
            shoot_panel(&mut harness, "screenshots", &format!("panel-menu-{mode}"));
        }
        for (code, _) in i18n::languages() {
            i18n::set_thread_language(Some(&code));
            for (name, app, tab) in panel_demos() {
                let mut harness = panel_harness(&app, tab, false);
                let file = format!("{code}-panel-{name}");
                shoot_panel(&mut harness, "screenshots/languages", &file);
            }
        }
        i18n::set_thread_language(None);
    }

    fn panel_demo(name: &str) -> (App, panel::Tab) {
        let (_, app, tab) = panel_demos().into_iter().find(|d| d.0 == name).unwrap();
        (app, tab)
    }

    /// The buttons of the panel send the commands of the engine.
    #[test]
    fn the_panel_controls_the_sync() {
        english();
        let click = |demo: &str, label: &str| {
            let (app, tab) = panel_demo(demo);
            let mut harness = panel_harness(&app, tab, false);
            harness.get_by_label_contains(label).click();
            harness.run_steps(3);
            format!("{:?}", harness.state().3)
        };
        assert_eq!(click("syncing", "Pause"), "[Send(Pause)]");
        assert_eq!(click("syncing", "Stop"), "[Send(StopSync)]");
        assert_eq!(click("paused", "Resume"), "[Send(Resume)]");
        assert_eq!(click("idle", "Sync now"), "[Send(SyncNow)]");
        // "Do not sync" asks first.
        assert_eq!(click("folders", "Do not sync Documents"), "[]");
        assert_eq!(click("welcome", "Open DriveCraft"), "[Window(None)]");
        assert_eq!(
            click("choose-folders", "Choose folders"),
            "[ChooseFolders(\"onedrive-2\")]"
        );
        assert_eq!(
            click("sign-in", "Sign in again"),
            "[SignInAgain(\"onedrive\")]"
        );
        assert_eq!(
            click("on-demand", "Open the account: Dropbox"),
            "[Account(\"dropbox\")]"
        );
        assert_eq!(
            click("on-demand", "Open folder: Personal"),
            "[AccountFolder(\"onedrive\")]"
        );
        // rclone stops the sync already.
        assert_eq!(click("stopping", "Pause"), "[]");
        // A pause that rclone did not complete yet: the user can resume.
        assert_eq!(click("pausing", "Resume"), "[Send(Resume)]");
        // The switch of the upload limit is on: a click removes the limit.
        let (app, tab) = panel_demo("limits");
        let mut harness = panel_harness(&app, tab, false);
        harness
            .get_by_role_and_label(egui::accesskit::Role::Switch, "Limit the upload speed")
            .click();
        harness.run_steps(5);
        assert_eq!(
            format!("{:?}", harness.state().3),
            "[Send(SetLimits { upload: 0, download: 0 })]"
        );
    }

    #[test]
    fn escape_closes_the_panel() {
        english();
        let (app, tab) = panel_demo("idle");
        let mut harness = panel_harness(&app, tab, false);
        harness.key_press(egui::Key::Escape);
        harness.run_steps(2);
        assert_eq!(format!("{:?}", harness.state().3), "[Close]");
    }

    /// An account that compares its files: the folders, the last files, and
    /// a folder that the user switches off.
    fn checking_demo(confirm: bool) -> App {
        let mut app = demo_synced(Page::Activity);
        app.syncing = vec![Syncing {
            account: "onedrive".into(),
            text: i18n::tnf(
                58_032,
                "Checking for changes… {count} item read",
                "Checking for changes… {count} items read",
                &[("count", &drivecraft_core::i18n::integer(58_032))],
            ),
            reading: [
                "Documents/Archive/2019/Invoices/invoice-0412.pdf",
                "Documents/Archive/2019/Invoices/invoice-0411.pdf",
                "Documents/Archive/2019/Contracts/lease.docx",
            ]
            .map(String::from)
            .into(),
            ..Syncing::default()
        }];
        let folders = [
            ("Documents", 9214, 4_210_000_000),
            ("Documents/Archive", 7480, 3_100_000_000),
            ("Documents/Archive/2019", 4100, 2_000_000_000),
            ("Documents/Work", 1702, 1_100_000_000),
            ("Photos", 2380, 11_400_000_000),
            ("Photos/2026", 2380, 11_400_000_000),
            ("Projects", 0, 0),
        ];
        let folders = folders.map(|(path, files, bytes)| FolderSize {
            path: path.into(),
            files,
            bytes,
        });
        app.sync_folders.insert("onedrive".into(), folders.into());
        let key = |path: &str| ("onedrive".to_string(), path.to_string());
        app.folder_rows.open.insert(key("Documents"));
        app.folder_rows.confirm = confirm.then(|| key("Documents/Archive"));
        app
    }

    /// "Do not sync" asks first, and then sends the change.
    #[test]
    fn a_folder_of_a_running_sync_can_be_switched_off() {
        english();
        let (engine, _events, commands) = EngineHandle::detached_with_commands();
        let mut app = checking_demo(false);
        app.engine = engine;
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1080.0, 900.0))
            .build_ui_state(
                move |ui, (app, ready): &mut (App, bool)| {
                    if !*ready {
                        theme::install(ui.ctx());
                        *ready = true;
                        ui.ctx().request_repaint();
                        return;
                    }
                    app.draw(ui);
                },
                (app, false),
            );
        harness.run_steps(4);
        use egui_kittest::kittest::Queryable;
        harness
            .get_by_label("Do not sync Documents/Archive")
            .click();
        harness.run_steps(3);
        assert!(commands.try_iter().next().is_none());
        harness.get_by_label("Stop syncing this folder").click();
        harness.run_steps(3);
        let sent = format!("{:?}", commands.try_iter().collect::<Vec<_>>());
        assert!(
            sent.contains("SetKeep") && sent.contains("Documents/Archive"),
            "{sent}"
        );
    }

    /// The engine events of a pause and of a stop.
    #[test]
    fn the_tray_icon_follows_the_sync() {
        english();
        let mut app = demo_synced(Page::Overview);
        let ids: Vec<String> = app.accounts().iter().map(|a| a.id.clone()).collect();
        app.syncing.clear();
        app.errors.clear();
        app.facts.queue.clear();
        app.last_sync.clear();
        // No sync ended yet.
        assert_eq!(app.tray_state().0, TrayState::Idle);
        for id in &ids {
            app.last_sync.insert(id.clone(), "15:42".into());
        }
        assert_eq!(app.tray_state().0, TrayState::UpToDate);
        // An account waits for its sync, then it syncs.
        app.facts.queue = vec![ids[0].clone()];
        assert_eq!(app.tray_state().0, TrayState::Syncing);
        app.facts.queue.clear();
        app.syncing.push(Syncing {
            account: ids[0].clone(),
            text: String::new(),
            fraction: None,
            current: Vec::new(),
            reading: Vec::new(),
            waiting: 0,
            stopping: false,
        });
        assert_eq!(app.tray_state().0, TrayState::Syncing);
        app.syncing.clear();
        app.errors.insert(ids[0].clone(), "no connection".into());
        assert_eq!(app.tray_state().0, TrayState::Error);
        app.errors.clear();
        app.paused = true;
        assert_eq!(app.tray_state().0, TrayState::Idle);
        app.paused = false;
        app.settings.as_mut().unwrap().accounts.clear();
        assert_eq!(app.tray_state().0, TrayState::Idle);
    }

    #[test]
    fn a_paused_app_shows_the_pause() {
        english();
        let mut app = demo_synced(Page::Overview);
        let (engine, events) = EngineHandle::detached();
        app.engine = engine;
        events
            .send(Event::SyncProgress {
                account: "onedrive".into(),
                text: String::new(),
                fraction: None,
                current: Vec::new(),
                reading: Vec::new(),
                waiting: 3,
                stopping: true,
            })
            .unwrap();
        events.send(Event::Paused(true)).unwrap();
        app.handle_events(&egui::Context::default());
        assert!(matches!(app.status(), Status::Syncing { .. }));
        assert!(app.syncing.iter().any(|s| s.stopping));
        events
            .send(Event::SyncStopped {
                account: "onedrive".into(),
            })
            .unwrap();
        app.handle_events(&egui::Context::default());
        assert!(app.status() == Status::Paused);
        // A problem that needs the user stays visible.
        if let Some(s) = &mut app.settings {
            s.accounts[0].needs_sign_in = true;
        }
        assert!(app.status() == Status::SignIn);
        events.send(Event::Paused(false)).unwrap();
        if let Some(s) = &mut app.settings {
            s.accounts[0].needs_sign_in = false;
        }
        app.handle_events(&egui::Context::default());
        assert!(app.status() == Status::Stopped);
    }

    /// The sign-in form of SFTP: (screenshot, provider, server, user name).
    fn sftp_demos() -> [(&'static str, &'static str, &'static str, &'static str); 1] {
        [(
            "add-account-sftp",
            "sftp",
            "sftp.example.com:2222",
            "someone",
        )]
    }

    /// The pages with the longest text, in each language, at the default
    /// and at the smallest window width. Writes `target/screenshots/languages`.
    #[test]
    #[ignore = "writes PNG files; run on demand"]
    fn screenshots_languages() {
        let personal = || Page::Account("onedrive".into());
        for (code, _) in i18n::languages() {
            i18n::set_thread_language(Some(&code));
            let shoot = |name: &str, app: App, width: f32| {
                let file = format!("{code}-{name}-{width}");
                // Higher than the window, so the Language card of Settings shows.
                let size = egui::vec2(width, 940.0);
                render_at(app, false, size, "screenshots/languages", &file);
            };
            for width in [1080.0, 780.0] {
                shoot("overview", demo_app(Page::Overview), width);
                shoot("overview-synced", demo_synced(Page::Overview), width);
                let mut account = demo_app(personal());
                account.account_tab = AccountTab::Account;
                shoot("account-settings", account, width);
                shoot("account-folders", demo_app(personal()), width);
                let mut confirm = demo_app(personal());
                confirm.account_tab = AccountTab::Account;
                confirm.sign_out = Some(SignOut {
                    account: "onedrive".into(),
                    trash: true,
                    hidden: Vec::new(),
                });
                shoot("account-sign-out", confirm, width);
                shoot("settings", demo_app(Page::Settings), width);
                let mut busy = demo_app(Page::Activity);
                busy.syncing = vec![Syncing {
                    account: "onedrive".into(),
                    text: progress_text(96, 2294, 376_000_000, 1_752_000_000),
                    fraction: Some(0.21),
                    current: vec![Transfer {
                        kind: ChangeKind::Downloaded,
                        path: "Personali/2019/contract.zip".into(),
                        fraction: Some(0.64),
                    }],
                    ..Syncing::default()
                }];
                shoot("activity", busy, width);
                let mut mega = demo_app(Page::AddAccount);
                mega.password_form = Some(PasswordForm {
                    provider: "mega".into(),
                    account: None,
                    user: String::new(),
                    password: String::new(),
                    server: String::new(),
                    folder: String::new(),
                    code: String::new(),
                });
                shoot("add-account-mega", mega, width);
                for (name, app) in choose_drive_demos() {
                    shoot(name, app, width);
                }
                for (name, provider, server, user) in sftp_demos() {
                    let mut sftp = demo_app(Page::AddAccount);
                    sftp.password_form = Some(PasswordForm {
                        provider: provider.into(),
                        account: None,
                        server: server.into(),
                        folder: drivecraft_core::sftp::DEFAULT_FOLDER.into(),
                        user: user.into(),
                        password: String::new(),
                        code: String::new(),
                    });
                    shoot(name, sftp, width);
                }
                for (name, app) in keys_form_demos() {
                    let file = format!("{code}-{name}-{width}");
                    let size = egui::vec2(width, 1400.0);
                    render_at(app, false, size, "screenshots/languages", &file);
                }
                let mut welcome = demo_app(Page::Overview);
                if let Some(s) = &mut welcome.settings {
                    s.accounts.clear();
                }
                shoot("welcome", welcome, width);
            }
        }
        i18n::set_thread_language(None);
    }
}
