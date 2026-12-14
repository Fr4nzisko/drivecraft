//! The screens of DriveCraft.
//!
//! The sidebar has the pages for all accounts (Overview, Activity, Storage,
//! Settings), then one row for each account. An account page has two tabs: Folders and
//! Account.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use drivecraft_core::i18n::{self, t, tc, tf, tn, tnf};
use drivecraft_core::links::Audience;
use drivecraft_core::{
    Account, ChangeKind, Command, FolderSize, KeepState, Prefs, RemoteFile, SignIn, SignInStep,
    Step, Transfer, available_providers, provider, provider_label,
};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Frame, Id, Layout, Margin, Rect,
    RichText, ScrollArea, Sense, Stroke, Ui, pos2, vec2,
};

use crate::theme::{RADIUS, RADIUS_LG, Tokens, icon_font, medium, regular, semibold};
use crate::widgets::{self, card, card_title, list_card, page_header, primary, secondary};
use crate::{
    AccountTab, App, Appearance, DirNode, Entry, EntryKind, ItemContent, KeysForm, Page,
    PasswordForm, SignOut, Status, Syncing, Tree, dirs_home, file_manager_name, icons,
    open_in_file_manager,
};

// ---------------------------------------------------------------- layout

pub fn main_layout(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    egui::Panel::left("sidebar")
        .exact_size(232.0)
        .resizable(false)
        .show_separator_line(false)
        .frame(Frame::new().fill(tk.dock).inner_margin(Margin {
            left: 14,
            right: 14,
            top: 18,
            bottom: 16,
        }))
        .show(ui, |ui| sidebar(app, ui));
    egui::CentralPanel::default()
        .frame(Frame::new().fill(tk.chrome).inner_margin(Margin {
            left: 32,
            right: 32,
            top: 26,
            bottom: 20,
        }))
        .show(ui, |ui| match app.page.clone() {
            Page::Home | Page::MyFiles | Page::Shared | Page::Bin | Page::People | Page::Photos => {
                crate::drive::page(app, ui)
            }
            Page::Overview => overview(app, ui),
            Page::Activity => activity(app, ui),
            Page::Storage => crate::disk::page(app, ui),
            Page::Settings => settings(app, ui),
            Page::Account(id) => match app.account(&id).cloned() {
                Some(account) => account_page(app, ui, &account),
                None => overview(app, ui),
            },
            Page::AddAccount => add_account(app, ui),
        });
}

fn sidebar(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    ui.horizontal(|ui| {
        let icon = app.app_icon(ui.ctx());
        ui.add(egui::Image::new(&icon).fit_to_exact_size(vec2(30.0, 30.0)));
        ui.add_space(2.0);
        ui.label(
            RichText::new("DriveCraft")
                .font(semibold(16.0))
                .color(tk.text),
        );
    });
    ui.add_space(10.0);
    ui.spacing_mut().item_spacing.y = 2.0;
    // A small window has no room for all of it.
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        sidebar_accounts(app, ui);
        ui.add_space(8.0);
        let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
        ui.painter().rect_filled(line, 0.0, tk.field_border);
        ui.add_space(8.0);
        for (page, icon, label) in [
            (Page::Home, icons::HOUSE, t("Home")),
            (Page::MyFiles, icons::FOLDER, t("My files")),
            (Page::Shared, icons::USERS, t("Shared")),
            (Page::Bin, icons::TRASH, t("Recycle bin")),
        ] {
            if widgets::nav_item(ui, icon, label, app.page == page).clicked() {
                crate::drive::go(app, page);
            }
        }
        sidebar_heading(ui, t("Browse files by"));
        if widgets::nav_item(ui, icons::USER, t("People"), app.page == Page::People).clicked() {
            crate::drive::go(app, Page::People);
        }
        sidebar_heading(ui, t("This computer"));
        for (page, icon, label) in [
            (Page::Overview, icons::GAUGE, t("Overview")),
            (Page::Activity, icons::ACTIVITY, t("Activity")),
            (Page::Storage, icons::HARD_DRIVE, t("Storage")),
            (Page::Settings, icons::SETTINGS, t("Settings")),
        ] {
            if widgets::nav_item(ui, icon, label, app.page == page).clicked() {
                // A second click goes back to the whole disk.
                app.disk.view = Default::default();
                app.page = page;
            }
        }
    });
}

/// The accounts. The selected one gives the files of the pages below.
fn sidebar_accounts(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    // Other parts of the app open an account page too.
    if let Page::Account(id) = &app.page {
        app.drive.choose(id);
    }
    sidebar_heading(ui, t("Accounts"));
    let current = crate::drive::current(app).map(|a| a.id);
    let accounts: Vec<Account> = app.accounts().to_vec();
    for a in &accounts {
        let dot = status_color(tk, &app.account_status(&a.id));
        let selected = current.as_ref() == Some(&a.id);
        let storage = app.storage.get(&a.id).copied();
        let local = match app.local.of(a) {
            Some(used) => Some(tf(
                "{size} on this computer",
                &[("size", &i18n::disk_bytes(used.bytes))],
            )),
            None if app.local.is_reading() => Some(t("Reading the folders…").into()),
            None => None,
        };
        let (row, settings) = widgets::account_item(
            ui,
            &a.name,
            dot,
            storage,
            local,
            selected,
            t("Open the account"),
        );
        if settings.clicked() {
            app.page = Page::Account(a.id.clone());
        } else if row.clicked() {
            crate::drive::select(app, a);
        }
    }
    if widgets::nav_item(
        ui,
        icons::PLUS,
        t("Add account"),
        app.page == Page::AddAccount,
    )
    .clicked()
    {
        app.page = Page::AddAccount;
    }
}

fn sidebar_heading(ui: &mut Ui, text: &str) {
    let tk = Tokens::of(ui);
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.add_space(14.0);
        ui.label(
            RichText::new(text.to_uppercase())
                .font(medium(10.5))
                .color(tk.text_faint),
        );
    });
    ui.add_space(2.0);
}

/// The color of the status dot of an account.
pub fn status_color(tk: &Tokens, status: &Status) -> Color32 {
    match status {
        Status::Starting | Status::OnDemand => tk.text_faint,
        Status::Syncing { .. } => tk.accent,
        Status::Error(_) => tk.danger,
        Status::ChooseFolders => tk.warning,
        Status::SignIn => tk.danger,
        Status::Paused | Status::Stopped => tk.warning,
        Status::UpToDate => tk.success,
    }
}

/// A short status text for an account.
pub fn status_text(app: &App, id: &str, status: &Status) -> String {
    match status {
        Status::Starting => t("Starting…").into(),
        Status::Syncing { text, .. } => tf("Syncing · {status}", &[("status", text)]),
        Status::Error(e) => e.clone(),
        Status::ChooseFolders => t("Choose the folders for this computer.").into(),
        Status::SignIn => t("Sign in again. The sync waits.").into(),
        Status::Paused => t("The sync is paused").into(),
        Status::Stopped => t("You stopped the sync. The next sync continues it.").into(),
        Status::OnDemand => t("On demand. The local folder does not sync.").into(),
        Status::UpToDate => match app.last_sync.get(id) {
            Some(time) => tf("Up to date · last sync at {time}", &[("time", time)]),
            None => t("Waiting for the first sync.").into(),
        },
    }
}

// ---------------------------------------------------------------- overview

fn overview(app: &mut App, ui: &mut Ui) {
    let status = app.status();
    let theme_icon = match app.appearance {
        Appearance::System => icons::SUN_MOON,
        Appearance::Light => icons::SUN,
        Appearance::Dark => icons::MOON,
    };
    page_header(
        ui,
        t("Overview"),
        t("Your accounts on this computer."),
        |ui| {
            if widgets::icon_button(ui, theme_icon, t("Change the appearance")).clicked() {
                let next = match app.appearance {
                    Appearance::System => Appearance::Light,
                    Appearance::Light => Appearance::Dark,
                    Appearance::Dark => Appearance::System,
                };
                app.set_appearance(ui.ctx(), next);
            }
        },
    );

    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        status_card(app, ui, &status);
        ui.add_space(14.0);
        if app.update.is_some() {
            update_card(app, ui);
            ui.add_space(14.0);
        }

        new_folders(app, ui);
        let accounts: Vec<Account> = app.accounts().to_vec();
        accounts_card(app, ui, &accounts);
        ui.add_space(14.0);

        recent_activity(app, ui, None);
    });
}

/// The questions about the new local folders of each account.
pub fn new_folders(app: &mut App, ui: &mut Ui) {
    for a in &app.accounts().to_vec() {
        let names = app.new_folders.get(&a.id).cloned().unwrap_or_default();
        if !names.is_empty() {
            new_folders_card(app, ui, a, &names);
            ui.add_space(14.0);
        }
    }
}

/// The last entries: of all accounts, or of one account and of the app.
pub fn recent_activity(app: &mut App, ui: &mut Ui, account: Option<&str>) {
    let tk = Tokens::of(ui);
    card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(icons::ACTIVITY)
                    .font(icon_font(16.0))
                    .color(tk.icon),
            );
            ui.label(
                RichText::new(t("Recent activity"))
                    .font(semibold(14.0))
                    .color(tk.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if widgets::link(ui, t("View all")).clicked() {
                    app.page = Page::Activity;
                }
            });
        });
        ui.add_space(4.0);
        let shown = |e: &&Entry| {
            account.is_none() || e.account.is_none() || e.account.as_deref() == account
        };
        if !app.activity.iter().any(|e| shown(&e)) {
            ui.label(
                RichText::new(t("Nothing yet."))
                    .font(regular(12.5))
                    .color(tk.text_faint),
            );
        }
        let names = account_names(app);
        for entry in app.activity.iter().filter(shown).take(4) {
            activity_row(ui, entry, &names);
        }
    });
}

/// A newer release of DriveCraft. DriveCraft does not install it itself:
/// the user downloads it from the release page.
pub fn update_card(app: &mut App, ui: &mut Ui) {
    let Some(update) = app.update.clone() else {
        return;
    };
    card(ui, |ui| {
        widgets::text_and_actions(
            ui,
            Align::Center,
            |ui| {
                card_title(
                    ui,
                    icons::DOWNLOAD,
                    &tf(
                        "DriveCraft {version} is available",
                        &[("version", &update.version)],
                    ),
                    Some(&tf(
                        "You have version {version}. Download the new version and install it \
                         as the first time. Your accounts and settings stay.",
                        &[("version", drivecraft_core::update::CURRENT)],
                    )),
                );
            },
            |ui, ()| {
                if secondary(ui, true, t("Not now")).clicked() {
                    app.update = None;
                }
                if primary(ui, true, &format!("{}  {}", icons::DOWNLOAD, t("Download"))).clicked() {
                    crate::open_url(&update.url);
                }
            },
        );
    });
}

/// The icon of a status, its color, and the color behind it.
pub fn status_look(tk: &Tokens, status: &Status) -> (&'static str, Color32, Color32) {
    match status {
        Status::Starting | Status::OnDemand => (icons::CLOUD, tk.icon, tk.field),
        Status::Syncing { .. } => (icons::CLOUD, tk.accent, tk.accent_soft),
        Status::Error(_) | Status::SignIn => (icons::CLOUD_ALERT, tk.danger, tk.danger_soft),
        Status::ChooseFolders => (icons::FOLDER, tk.accent, tk.accent_soft),
        Status::Paused => (icons::PAUSE, tk.warning, tk.warning_soft),
        Status::Stopped => (icons::CLOUD, tk.warning, tk.warning_soft),
        Status::UpToDate => (icons::CLOUD_CHECK, tk.success, tk.success_soft),
    }
}

/// The text of a status of the app, for Overview and for the panel of the
/// menu bar.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatusWords {
    /// The account that the status is about, if it is about one account.
    pub about: Option<String>,
    pub title: String,
    pub subtitle: String,
}

pub fn status_words(app: &App, status: &Status) -> StatusWords {
    let first = |found: &dyn Fn(&&Account) -> bool| {
        app.accounts()
            .iter()
            .find(|a| found(a))
            .map(|a| a.id.clone())
    };
    let about = match status {
        Status::Syncing { .. } => match &app.syncing[..] {
            [one] => Some(one.account.clone()),
            _ => None,
        },
        Status::Error(_) => first(&|a| app.errors.contains_key(&a.id)),
        Status::ChooseFolders => first(&|a| a.awaiting_selection && a.local_sync),
        Status::SignIn => first(&|a| a.needs_sign_in),
        _ => None,
    };
    let about_account = about.as_deref().and_then(|id| app.account(id));
    let name = about
        .as_deref()
        .map(|id| app.account_name(id))
        .unwrap_or_default();
    let name = [("name", name.as_str())];
    let (title, subtitle) = match status {
        Status::Starting => (t("Starting…").to_string(), String::new()),
        Status::Syncing { text, .. } if about.is_some() => {
            (tf("Syncing {name}", &name), text.clone())
        }
        Status::Syncing { .. } => {
            let names: Vec<String> = app
                .accounts()
                .iter()
                .filter(|a| app.syncs(&a.id))
                .map(|a| a.name.clone())
                .collect();
            (
                tn(
                    app.syncing.len(),
                    "Syncing {n} account",
                    "Syncing {n} accounts",
                ),
                names.join(", "),
            )
        }
        Status::Error(e) => (tf("Sync problem in {name}", &name), e.clone()),
        Status::ChooseFolders => (
            tf("Choose the folders of {name}", &name),
            t("Its first sync starts after you choose the folders for this computer.").into(),
        ),
        Status::SignIn => (
            tf("Sign in to {name} again", &name),
            match about_account
                .and_then(|a| provider(&a.provider))
                .map(|p| &p.sign_in)
            {
                Some(SignIn::Keys) => t(
                    "The access key does not work. The sync of this account waits until \
                     you sign in again with a new key.",
                )
                .into(),
                Some(SignIn::SshKey { .. }) => t(
                    "The server does not accept the key of this computer. The sync of \
                     this account waits until you sign in again.",
                )
                .into(),
                Some(SignIn::ApiKey { .. }) => t(
                    "The API key does not work. The sync of this account waits until \
                     you sign in again with a new key.",
                )
                .into(),
                _ => tf(
                    "{provider} ended the sign-in. The sync of this account waits until \
                     you sign in again.",
                    &[(
                        "provider",
                        // Always an account: its provider ended the sign-in.
                        about_account.map_or("", |a| provider_label(&a.provider)),
                    )],
                ),
            },
        ),
        Status::Paused => (
            t("The sync is paused").into(),
            t("DriveCraft does not sync until you resume it, or until its next start.").into(),
        ),
        Status::Stopped => (
            t("Not synced").into(),
            t("You stopped the sync. The next sync continues it.").into(),
        ),
        Status::OnDemand => (
            t("On demand").into(),
            t("DriveCraft downloads a file only when you open it, or when you ask for it in Finder.").into(),
        ),
        Status::UpToDate => (
            t("Up to date").into(),
            match app.accounts().iter().filter(|a| a.local_sync).count() {
                1 => t("Your account is in sync.").into(),
                n => tn(
                    n,
                    "All {n} account is in sync.",
                    "All {n} accounts are in sync.",
                ),
            },
        ),
    };
    StatusWords {
        about,
        title,
        subtitle,
    }
}

/// The status of the app: the running sync, or the first problem.
pub fn status_card(app: &mut App, ui: &mut Ui, status: &Status) {
    let tk = Tokens::of(ui);
    let StatusWords {
        about,
        title,
        subtitle,
    } = status_words(app, status);
    let about_account = about.as_deref().and_then(|id| app.account(id)).cloned();
    card(ui, |ui| {
        // Top-aligned: the text block starts at the top of the icon.
        ui.horizontal_top(|ui| {
            let (icon, fg, bg) = status_look(tk, status);
            if matches!(status, Status::Syncing { .. }) {
                let (rect, _) = ui.allocate_exact_size(vec2(56.0, 56.0), Sense::hover());
                ui.painter().circle_filled(rect.center(), 28.0, bg);
                let spinner = Rect::from_center_size(rect.center(), vec2(24.0, 24.0));
                egui::Spinner::new()
                    .size(24.0)
                    .color(fg)
                    .paint_at(ui, spinner);
            } else {
                widgets::icon_circle(ui, icon, 56.0, fg, bg);
            }
            ui.add_space(8.0);
            widgets::text_and_actions(
                ui,
                Align::Center,
                |ui| {
                    ui.add_space(6.0);
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.label(RichText::new(title).font(semibold(18.0)).color(tk.text));
                    ui.add(
                        egui::Label::new(
                            RichText::new(subtitle)
                                .font(regular(13.0))
                                .color(tk.text_dim),
                        )
                        .wrap(),
                    );
                },
                |ui, ()| {
                    if *status == Status::SignIn {
                        if primary(ui, app.sign_in.is_idle(), t("Sign in again")).clicked()
                            && let Some(a) = &about_account
                        {
                            start_sign_in_again(app, a);
                        }
                        return;
                    }
                    if *status == Status::ChooseFolders {
                        if primary(
                            ui,
                            true,
                            &format!("{}  {}", icons::FOLDER, t("Choose folders")),
                        )
                        .clicked()
                            && let Some(id) = &about
                        {
                            app.page = Page::Account(id.clone());
                            app.account_tab = AccountTab::Folders;
                        }
                        return;
                    }
                    let pausing = app.paused && app.syncing.iter().any(|s| s.stopping);
                    if *status == Status::Paused || pausing {
                        if primary(ui, true, &format!("{}  {}", icons::PLAY, t("Resume"))).clicked()
                        {
                            app.engine.send(Command::Resume);
                        }
                        return;
                    }
                    let syncing = matches!(status, Status::Syncing { .. })
                        && app.accounts().iter().all(|a| app.syncs(&a.id));
                    if primary(
                        ui,
                        !syncing,
                        &format!("{}  {}", icons::REFRESH, t("Sync now")),
                    )
                    .clicked()
                    {
                        app.engine.send(Command::SyncNow);
                    }
                },
            );
        });
        if let Status::Syncing { fraction, .. } = status {
            ui.add_space(10.0);
            // One bar cannot show the progress of more than one sync.
            widgets::progress(ui, fraction.filter(|_| app.syncing.len() == 1));
            ui.add_space(8.0);
            widgets::text_and_actions(
                ui,
                Align::Center,
                |ui| {
                    let folder = app.syncing.iter().find_map(reading_folder);
                    let text = folder.map(|f| tf("Comparing: {folder}", &[("folder", f)]));
                    ui.add(
                        egui::Label::new(
                            RichText::new(text.unwrap_or_default())
                                .font(regular(12.5))
                                .color(tk.text_dim),
                        )
                        .truncate(),
                    );
                },
                |ui, ()| {
                    if widgets::link(ui, t("Show files and folders")).clicked() {
                        app.page = Page::Activity;
                    }
                },
            );
        }
    });
}

/// True when "Sync now" of one account can start a sync: the account does
/// not sync already, and it needs no sign-in or folder choice.
fn can_sync_now(status: &Status) -> bool {
    matches!(
        status,
        Status::UpToDate | Status::Stopped | Status::Error(_)
    )
}

/// One row for each account: its status, its folder, and shortcuts.
fn accounts_card(app: &mut App, ui: &mut Ui, accounts: &[Account]) {
    let tk = Tokens::of(ui);
    card(ui, |ui| {
        card_title(ui, icons::LAPTOP, t("Accounts on this computer"), None);
        ui.add_space(4.0);
        let n = accounts.len();
        for (i, a) in accounts.iter().enumerate() {
            let status = app.account_status(&a.id);
            let line = status_text(app, &a.id, &status);
            widgets::text_and_actions(
                ui,
                Align::Center,
                |ui| {
                    ui.horizontal(|ui| {
                        ui.set_min_height(52.0);
                        let (rect, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                        ui.painter()
                            .circle_filled(rect.center(), 4.0, status_color(tk, &status));
                        ui.add_space(4.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(
                                RichText::new(format!(
                                    "{} · {}",
                                    a.name,
                                    provider_label(&a.provider)
                                ))
                                .font(medium(13.5))
                                .color(tk.text),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&line).font(regular(12.0)).color(tk.text_dim),
                                )
                                .truncate(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(short_path(&a.local_dir))
                                        .font(egui::FontId::monospace(11.0))
                                        .color(tk.text_faint),
                                )
                                .truncate(),
                            );
                        });
                    });
                },
                |ui, ()| {
                    if secondary(ui, true, t("Folders")).clicked() {
                        app.page = Page::Account(a.id.clone());
                        app.account_tab = AccountTab::Folders;
                    }
                    if secondary(ui, true, &format!("{}  {}", icons::FOLDER_OPEN, t("Open")))
                        .on_hover_text(tf("Open in {app}", &[("app", file_manager_name())]))
                        .clicked()
                    {
                        let _ = std::fs::create_dir_all(&a.local_dir);
                        open_in_file_manager(&a.local_dir);
                    }
                    if secondary(
                        ui,
                        can_sync_now(&status),
                        &format!("{}  {}", icons::REFRESH, t("Sync now")),
                    )
                    .on_hover_text(t("Sync only this account now"))
                    .clicked()
                    {
                        app.sync_account(&a.id);
                    }
                },
            );
            if i + 1 < n {
                widgets::separator(ui);
            }
        }
    });
}

/// Asks for each new local folder of an account if it syncs or stays only
/// on this computer.
fn new_folders_card(app: &mut App, ui: &mut Ui, account: &Account, names: &[String]) {
    let tk = Tokens::of(ui);
    let mut commands = Vec::new();
    card(ui, |ui| {
        let title = tnf(
            names.len(),
            "{n} new folder in {name}",
            "{n} new folders in {name}",
            &[("name", &account.name)],
        );
        card_title(
            ui,
            icons::FOLDER_PLUS,
            &title,
            Some(&tf(
                "You made these folders in {folder}. They do not sync yet. \
                 Select \"Sync\" to upload a folder to {provider}.",
                &[
                    ("folder", &short_path(&account.local_dir)),
                    ("provider", provider_label(&account.provider)),
                ],
            )),
        );
        ui.add_space(6.0);
        let n = names.len();
        for (i, name) in names.iter().enumerate() {
            widgets::text_and_actions(
                ui,
                Align::Center,
                |ui| {
                    ui.horizontal(|ui| {
                        ui.set_min_height(40.0);
                        ui.label(
                            RichText::new(icons::FOLDER)
                                .font(icon_font(16.0))
                                .color(tk.icon),
                        );
                        ui.add(
                            egui::Label::new(RichText::new(name).font(medium(13.5)).color(tk.text))
                                .truncate(),
                        );
                    });
                },
                |ui, ()| {
                    if primary(ui, true, &format!("{}  {}", icons::UPLOAD, t("Sync")))
                        .on_hover_text(t("Upload this folder and keep it in sync"))
                        .clicked()
                    {
                        commands.push(Command::SetKeep {
                            account: account.id.clone(),
                            path: name.clone(),
                            keep: true,
                        });
                    }
                    if secondary(ui, true, t("Do not sync"))
                        .on_hover_text(t("Keep this folder only on this computer"))
                        .clicked()
                    {
                        commands.push(Command::KeepLocalOnly {
                            account: account.id.clone(),
                            name: name.clone(),
                        });
                    }
                },
            );
            if i + 1 < n {
                widgets::separator(ui);
            }
        }
    });
    for c in commands {
        app.engine.send(c);
    }
}

/// A path for the UI, with "~" for the home folder.
fn short_path(path: &Path) -> String {
    match dirs_home().and_then(|h| {
        path.strip_prefix(h)
            .ok()
            .map(|p| PathBuf::from("~").join(p))
    }) {
        Some(p) => p.display().to_string(),
        None => path.display().to_string(),
    }
}

fn path_label(ui: &mut Ui, path: &Path) {
    let tk = Tokens::of(ui);
    Frame::new()
        .fill(tk.field)
        .corner_radius(CornerRadius::same(RADIUS - 2))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(short_path(path))
                        .font(egui::FontId::monospace(11.5))
                        .color(tk.text_dim),
                )
                .truncate(),
            );
        });
}

// ---------------------------------------------------------------- activity

/// The account names by id, for the activity rows.
pub fn account_names(app: &App) -> HashMap<String, String> {
    app.accounts()
        .iter()
        .map(|a| (a.id.clone(), a.name.clone()))
        .collect()
}

/// The second line of a file: what happened, the account, and the folder.
/// An empty folder is the root of the account.
pub fn place(action: &str, account: Option<&str>, folder: &str) -> String {
    match (account, folder.is_empty()) {
        (Some(a), true) => tf(
            "{action} · {account} · in the root",
            &[("action", action), ("account", a)],
        ),
        (Some(a), false) => tf(
            "{action} · {account} · in {folder}",
            &[("action", action), ("account", a), ("folder", folder)],
        ),
        (None, true) => tf("{action} · in the root", &[("action", action)]),
        (None, false) => tf(
            "{action} · in {folder}",
            &[("action", action), ("folder", folder)],
        ),
    }
}

/// The icon of a file change, its color, and what happened.
pub fn change_look(tk: &Tokens, kind: ChangeKind) -> (&'static str, Color32, &'static str) {
    match kind {
        ChangeKind::Downloaded => (icons::DOWNLOAD, tk.accent, t("Downloaded")),
        ChangeKind::Uploaded => (icons::UPLOAD, tk.accent, t("Uploaded")),
        ChangeKind::DeletedHere => (
            icons::TRASH,
            tk.text_dim,
            t("Deleted on this computer (deleted online)"),
        ),
        ChangeKind::Conflict => (
            icons::COPY,
            tk.warning,
            t("Conflict copy (changed on both sides)"),
        ),
        ChangeKind::DeletedOnline => (
            icons::TRASH,
            tk.text_dim,
            t("Deleted online (deleted on this computer)"),
        ),
    }
}

fn activity_row(ui: &mut Ui, entry: &Entry, names: &HashMap<String, String>) {
    let tk = Tokens::of(ui);
    let (icon, color, action) = match entry.kind {
        EntryKind::Success => (icons::CIRCLE_CHECK, tk.success, ""),
        EntryKind::Info => (icons::INFO, tk.text_faint, ""),
        EntryKind::Error => (icons::TRIANGLE_ALERT, tk.danger, ""),
        EntryKind::File(kind) => change_look(tk, kind),
    };
    let account = entry
        .account
        .as_ref()
        .map(|id| names.get(id).cloned().unwrap_or_else(|| id.clone()));
    // A file has a second line; a message has one when it is about an account.
    let two_lines = entry.folder.is_some() || account.is_some();
    ui.horizontal(|ui| {
        ui.set_min_height(if two_lines { 40.0 } else { 28.0 });
        ui.label(RichText::new(icon).font(icon_font(15.0)).color(color));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(&entry.time)
                    .font(regular(12.0))
                    .color(tk.text_faint),
            );
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let second = match (&entry.folder, &account) {
                    (Some(folder), account) => Some(place(action, account.as_deref(), folder)),
                    (None, Some(a)) => Some(a.clone()),
                    (None, None) => None,
                };
                let font = if entry.folder.is_some() {
                    medium(13.0)
                } else {
                    regular(13.0)
                };
                let Some(second) = second else {
                    // A message: one line, centered on the icon.
                    ui.add(
                        egui::Label::new(RichText::new(&entry.text).font(font).color(tk.text))
                            .truncate(),
                    );
                    return;
                };
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.add(
                        egui::Label::new(RichText::new(&entry.text).font(font).color(tk.text))
                            .truncate(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(second)
                                .font(regular(11.5))
                                .color(tk.text_faint),
                        )
                        .truncate(),
                    );
                });
            });
        });
    });
}

fn activity(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    page_header(
        ui,
        t("Activity"),
        t("What DriveCraft did recently."),
        |ui| {
            if widgets::icon_button(ui, icons::EXTERNAL_LINK, t("Open the rclone log")).clicked() {
                open_in_file_manager(&drivecraft_core::Settings::log_file());
            }
        },
    );
    let names = account_names(app);
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        for s in app.syncing.clone() {
            let name = names.get(&s.account).cloned().unwrap_or_default();
            syncing_now_card(ui, &name, &s);
            ui.add_space(14.0);
            sync_folders_card(app, ui, &name, &s);
        }
        card(ui, |ui| {
            if app.activity.is_empty() {
                ui.label(
                    RichText::new(t("Nothing yet."))
                        .font(regular(13.0))
                        .color(tk.text_faint),
                );
            }
            let n = app.activity.len();
            for (i, entry) in app.activity.iter().enumerate() {
                activity_row(ui, entry, &names);
                if i + 1 < n {
                    widgets::separator(ui);
                }
            }
        });
    });
}

/// A sync that runs now: its progress, and the files that transfer now.
/// Finished files go to the list below at once.
fn syncing_now_card(ui: &mut Ui, account: &str, s: &Syncing) {
    let tk = Tokens::of(ui);
    card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(15.0).color(tk.accent));
            ui.label(
                RichText::new(tf("Syncing {name} now", &[("name", account)]))
                    .font(semibold(14.0))
                    .color(tk.text),
            );
        });
        ui.add_space(2.0);
        ui.label(
            RichText::new(&s.text)
                .font(regular(12.5))
                .color(tk.text_dim),
        );
        ui.add_space(8.0);
        widgets::progress(ui, s.fraction);
        if !s.current.is_empty() {
            ui.add_space(6.0);
        }
        for tr in s.current.iter().take(8) {
            transfer_row(ui, tr);
        }
        if s.current.is_empty() && !s.reading.is_empty() {
            ui.add_space(8.0);
            ui.label(
                RichText::new(t(
                    "DriveCraft compares these files now. It copies only the files that changed.",
                ))
                .font(regular(12.5))
                .color(tk.text_dim),
            );
            ui.add_space(4.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            for path in &s.reading {
                reading_row(ui, path);
            }
        }
    });
}

/// A file that DriveCraft compares now.
pub fn reading_row(ui: &mut Ui, path: &str) {
    let tk = Tokens::of(ui);
    ui.horizontal(|ui| {
        ui.set_min_height(22.0);
        ui.label(
            RichText::new(icons::FILE)
                .font(icon_font(13.0))
                .color(tk.text_faint),
        );
        widgets::path_label(ui, path, regular(12.5), tk.text_dim);
    });
}

/// The folder of the file that DriveCraft compares now, if any.
pub fn reading_folder(s: &Syncing) -> Option<&str> {
    let (folder, _) = s.reading.first()?.rsplit_once('/')?;
    s.current.is_empty().then_some(folder)
}

/// The folders of a sync that runs, the largest first. The user can switch
/// off each one.
fn sync_folders_card(app: &mut App, ui: &mut Ui, name: &str, s: &Syncing) {
    let Some(account) = app.account(&s.account).cloned() else {
        return;
    };
    let Some(folders) = app.sync_folders.get(&s.account).cloned() else {
        return;
    };
    if folders.is_empty() {
        return;
    }
    card(ui, |ui| {
        card_title(
            ui,
            icons::FOLDER,
            &tf("Folders that sync in {name}", &[("name", name)]),
            Some(t(
                "Select \"Do not sync\" for a folder that you do not need on this computer.",
            )),
        );
        ui.add_space(6.0);
        let list = FolderList {
            account: &account,
            folders: &folders,
            reading: reading_folder(s),
            small: false,
        };
        for command in list.show(ui, &mut app.folder_rows) {
            app.engine.send(command);
        }
    });
    ui.add_space(14.0);
}

/// What the user opened in a list of folders.
#[derive(Default)]
pub struct FolderRows {
    /// The open folders: (account, path).
    pub open: HashSet<(String, String)>,
    /// The folder whose "Do not sync" waits for an answer.
    pub confirm: Option<(String, String)>,
}

/// The folders of an account that sync, the largest first. Activity and the
/// panel of the menu bar show it.
pub struct FolderList<'a> {
    pub account: &'a Account,
    /// Sorted by path.
    pub folders: &'a [FolderSize],
    /// The folder that DriveCraft compares now.
    pub reading: Option<&'a str>,
    /// For the panel: less space.
    pub small: bool,
}

impl FolderList<'_> {
    /// Draws the list. Returns the changes of the user.
    pub fn show(&self, ui: &mut Ui, state: &mut FolderRows) -> Vec<Command> {
        let mut commands = Vec::new();
        self.rows(ui, state, "", 0, &mut commands);
        commands
    }

    fn rows(
        &self,
        ui: &mut Ui,
        state: &mut FolderRows,
        parent: &str,
        depth: usize,
        commands: &mut Vec<Command>,
    ) {
        let mut rows: Vec<&FolderSize> = self
            .folders
            .iter()
            .filter(|f| f.path.rsplit_once('/').map_or("", |(p, _)| p) == parent)
            .collect();
        rows.sort_by(|a, b| b.files.cmp(&a.files).then(a.path.cmp(&b.path)));
        for (i, folder) in rows.into_iter().enumerate() {
            if i > 0 || depth > 0 {
                widgets::separator(ui);
            }
            let key = (self.account.id.clone(), folder.path.clone());
            let open = state.open.contains(&key);
            self.row(ui, state, folder, depth, commands);
            if open {
                self.rows(ui, state, &folder.path, depth + 1, commands);
            }
        }
    }

    fn row(
        &self,
        ui: &mut Ui,
        state: &mut FolderRows,
        folder: &FolderSize,
        depth: usize,
        commands: &mut Vec<Command>,
    ) {
        let FolderList {
            account,
            folders,
            reading,
            small,
        } = *self;
        let tk = Tokens::of(ui);
        let path = &folder.path;
        let key = (account.id.clone(), path.clone());
        let name = path.rsplit('/').next().unwrap_or(path);
        let inside = format!("{path}/");
        let next = folders.partition_point(|f| f.path < inside);
        let has_folders = folders
            .get(next)
            .is_some_and(|f| f.path.starts_with(&inside));
        let open = state.open.contains(&key);
        let reads = reading.is_some_and(|r| r == path || r.starts_with(&inside));
        let keep = account.keep_state(path);
        let confirm = state.confirm.as_ref() == Some(&key);
        let mut toggle_open = false;
        widgets::text_and_actions(
            ui,
            Align::Center,
            |ui| {
                ui.horizontal(|ui| {
                    ui.set_min_height(if small { 38.0 } else { 44.0 });
                    ui.add_space(depth as f32 * if small { 12.0 } else { 20.0 });
                    if small {
                        ui.spacing_mut().item_spacing.x = 4.0;
                    }
                    if has_folders {
                        let (icon, tip) = match open {
                            true => (icons::CHEVRON_DOWN, tf("Close {name}", &[("name", path)])),
                            false => (icons::CHEVRON_RIGHT, tf("Open {name}", &[("name", path)])),
                        };
                        toggle_open = widgets::icon_button(ui, icon, &tip).clicked();
                    } else {
                        ui.add_space(32.0 + ui.spacing().item_spacing.x);
                    }
                    let color = if reads { tk.accent } else { tk.icon };
                    ui.label(
                        RichText::new(icons::FOLDER)
                            .font(icon_font(16.0))
                            .color(color),
                    );
                    ui.add_space(if small { 4.0 } else { 0.0 });
                    ui.vertical(|ui| {
                        ui.add_space(6.0);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.add(
                            egui::Label::new(RichText::new(name).font(medium(13.5)).color(tk.text))
                                .truncate(),
                        )
                        .on_hover_text(path);
                        let size = match folder.files {
                            0 => t("No files on this computer yet").to_string(),
                            n => tnf(
                                n as usize,
                                "{count} file · {size}",
                                "{count} files · {size}",
                                &[
                                    ("count", &drivecraft_core::i18n::integer(n)),
                                    ("size", &drivecraft_core::i18n::bytes(folder.bytes)),
                                ],
                            ),
                        };
                        let off = keep == KeepState::Pending { keep: false };
                        let (line, color) = match reads {
                            _ if off && small => {
                                (t("Removed at next sync").to_string(), tk.warning)
                            }
                            true if small => (size, tk.accent),
                            true => (tf("{size} · comparing now", &[("size", &size)]), tk.accent),
                            false => (size, tk.text_faint),
                        };
                        ui.add(
                            egui::Label::new(RichText::new(line).font(regular(11.5)).color(color))
                                .truncate(),
                        );
                    });
                });
            },
            |ui, ()| match keep {
                KeepState::Pending { keep: false } => {
                    if secondary(ui, true, t("Undo")).clicked() {
                        commands.push(Command::SetKeep {
                            account: account.id.clone(),
                            path: path.clone(),
                            keep: true,
                        });
                    }
                    if !small {
                        ui.label(
                            RichText::new(t("Removed at next sync"))
                                .font(regular(12.0))
                                .color(tk.warning),
                        );
                    }
                }
                _ if keep.is_on() && !confirm => {
                    let button = secondary(ui, true, t("Do not sync"));
                    let label = tf("Do not sync {folder}", &[("folder", path)]);
                    button.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, true, &label)
                    });
                    if button.clicked() {
                        state.confirm = Some(key.clone());
                    }
                }
                _ => {}
            },
        );
        if confirm && keep.is_on() {
            ui.label(
                RichText::new(tf(
                    "The files stay in {provider}. DriveCraft stops the downloads of \"{folder}\" now, \
                     and removes its copy from this computer.",
                    &[
                        ("provider", provider_label(&account.provider)),
                        ("folder", path),
                    ],
                ))
                .font(regular(12.5))
                .color(tk.text_dim),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if widgets::danger(ui, true, t("Stop syncing this folder")).clicked() {
                    commands.push(Command::SetKeep {
                        account: account.id.clone(),
                        path: path.clone(),
                        keep: false,
                    });
                    state.confirm = None;
                }
                if secondary(ui, true, t("Cancel")).clicked() {
                    state.confirm = None;
                }
            });
            ui.add_space(8.0);
        }
        if toggle_open && !state.open.remove(&key) {
            state.open.insert(key);
        }
    }
}

pub fn transfer_row(ui: &mut Ui, tr: &Transfer) {
    let tk = Tokens::of(ui);
    let (icon, action) = match tr.kind {
        ChangeKind::Uploaded => (icons::UPLOAD, t("Uploading")),
        _ => (icons::DOWNLOAD, t("Downloading")),
    };
    let (folder, name) = tr.path.rsplit_once('/').unwrap_or(("", &tr.path));
    widgets::text_and_actions(
        ui,
        Align::Center,
        |ui| {
            ui.horizontal(|ui| {
                ui.set_min_height(40.0);
                ui.label(RichText::new(icon).font(icon_font(15.0)).color(tk.accent));
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.add(
                        egui::Label::new(RichText::new(name).font(medium(13.0)).color(tk.text))
                            .truncate(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(place(action, None, folder))
                                .font(regular(11.5))
                                .color(tk.text_faint),
                        )
                        .truncate(),
                    );
                });
            });
        },
        |ui, ()| {
            if let Some(f) = tr.fraction {
                ui.label(
                    RichText::new(format!("{:.0}%", f * 100.0))
                        .font(regular(12.0))
                        .color(tk.text_faint),
                );
            }
        },
    );
}

// ---------------------------------------------------------------- settings

/// The settings of the app. The settings of an account are on its page.
fn settings(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    page_header(
        ui,
        t("Settings"),
        t("Sync, appearance, and language, for all accounts."),
        |_| {},
    );
    let Some(s) = app.settings.clone() else {
        return;
    };
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        card(ui, |ui| {
            card_title(ui, icons::REFRESH, tc("heading", "Sync"), None);
            ui.add_space(6.0);
            setting_row(
                ui,
                t("Sync every"),
                t("How often DriveCraft checks each account for changes."),
                |ui, label| {
                    ui.add(
                        egui::DragValue::new(&mut app.form_interval)
                            .range(1..=1440)
                            .suffix(format!(" {}", t("min"))),
                    )
                    .labelled_by(label);
                },
            );
            if app.form_interval != s.sync_interval_minutes {
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary(ui, true, t("Apply")).clicked() {
                        let mut prefs = Prefs::from_settings(&s);
                        prefs.sync_interval_minutes = app.form_interval;
                        app.engine.send(Command::UpdatePrefs(prefs));
                    }
                    if secondary(ui, true, t("Cancel")).clicked() {
                        app.form_interval = s.sync_interval_minutes;
                    }
                });
            }
            widgets::separator(ui);
            let blocked: usize = s.accounts.iter().map(|a| a.blocked_files.len()).sum();
            let mut description = String::from(t(
                "Cloud providers can block files that they mark as infected with a virus. \
                 Turn this on to download them anyway. Scan such files before you open them.",
            ));
            if blocked > 0 {
                description.push(' ');
                description.push_str(&tn(
                    blocked,
                    "{n} file is blocked now.",
                    "{n} files are blocked now.",
                ));
            }
            setting_row(ui, t("Download blocked files"), &description, |ui, _| {
                let (rect, _) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::hover());
                let on = s.download_blocked_files;
                if widgets::toggle_at(
                    ui,
                    rect,
                    Id::unique("download-blocked-files"),
                    on,
                    true,
                    t("Download blocked files"),
                )
                .clicked()
                {
                    let mut prefs = Prefs::from_settings(&s);
                    prefs.download_blocked_files = !on;
                    app.engine.send(Command::UpdatePrefs(prefs));
                }
            });
            // The screenshot tests show the switch too.
            if crate::autostart::supported() || cfg!(test) {
                widgets::separator(ui);
                setting_row(
                    ui,
                    t("Start at login"),
                    t("DriveCraft starts when you sign in to this computer, so your files stay in sync."),
                    |ui, _| {
                        let (rect, _) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::hover());
                        let on = s.start_at_login;
                        if widgets::toggle_at(
                            ui,
                            rect,
                            Id::unique("start-at-login"),
                            on,
                            true,
                            t("Start at login"),
                        )
                        .clicked()
                        {
                            let mut prefs = Prefs::from_settings(&s);
                            prefs.start_at_login = !on;
                            app.engine.send(Command::UpdatePrefs(prefs));
                        }
                    },
                );
            }
            widgets::separator(ui);
            setting_row(
                ui,
                t("Check for updates"),
                t("Once a day, DriveCraft asks GitHub for a new version. It sends no data about \
                   you. Homebrew, Scoop, Flatpak, and the AUR update DriveCraft themselves."),
                |ui, _| {
                    let (rect, _) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::hover());
                    let on = s.check_updates;
                    if widgets::toggle_at(
                        ui,
                        rect,
                        Id::unique("check-updates"),
                        on,
                        true,
                        t("Check for updates"),
                    )
                    .clicked()
                    {
                        let mut prefs = Prefs::from_settings(&s);
                        prefs.check_updates = !on;
                        app.engine.send(Command::UpdatePrefs(prefs));
                    }
                },
            );
        });
        ui.add_space(14.0);

        // Only macOS has files on demand. The screenshot tests show it too.
        if crate::finder::supported() || cfg!(test) {
            crate::drive::unused_files(app, ui);
        }

        // Transfer engine tuning for OneDrive and other Graph providers.
        card(ui, |ui| {
            card_title(ui, icons::UPLOAD, t("Performance"), Some(t(
                "How rclone moves files. Higher values use more requests and \
                 bandwidth. OneDrive limits the requests, so DriveCraft sends them at a steady rate.",
            )));
            ui.add_space(6.0);
            let dirty = {
                let perf = app.form_perf.get_or_insert_with(|| s.perf.clone());
                *perf != s.perf
            };
            let number = |ui: &mut Ui, label: &str, value: &mut u32,
                              range: std::ops::RangeInclusive<u32>, hint: &str| {
                setting_row(ui, label, hint, |ui, id| {
                    ui.add(egui::DragValue::new(value).range(range)).labelled_by(id);
                });
            };
            {
                let perf = app.form_perf.as_mut().expect("just inserted");
                number(ui, t("Transfers"), &mut perf.transfers, 1..=64,
                    t("Files moved in parallel."));
                number(ui, t("Checkers"), &mut perf.checkers, 1..=64,
                    t("Files compared in parallel while listing."));
                number(ui, t("Retries"), &mut perf.retries, 0..=100,
                    t("Times a whole transfer is retried before giving up."));
                number(ui, t("Low-level retries"), &mut perf.low_level_retries, 0..=1000,
                    t("Retries of a single read, write, or HTTP call."));
                number(ui, t("Multithread streams"), &mut perf.multi_thread_streams, 0..=64,
                    t("Parallel connections to download one large file (OneDrive only)."));
            }
            if dirty {
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary(ui, true, t("Apply")).clicked() {
                        let mut prefs = Prefs::from_settings(&s);
                        prefs.perf = app.form_perf.clone().expect("just inserted");
                        app.engine.send(Command::UpdatePrefs(prefs));
                        app.form_perf = None;
                    }
                    if secondary(ui, true, t("Cancel")).clicked() {
                        app.form_perf = None;
                    }
                });
            }
        });
        ui.add_space(14.0);

        card(ui, |ui| {
            card_title(ui, icons::SUN_MOON, t("Appearance"), None);
            ui.add_space(6.0);
            setting_row(
                ui,
                t("Theme"),
                t("Follow the system, or select light or dark."),
                |ui, _| {
                    let items = [
                        (icons::SUN_MOON, t("System")),
                        (icons::SUN, t("Light")),
                        (icons::MOON, t("Dark")),
                    ];
                    let selected = match app.appearance {
                        Appearance::System => 0,
                        Appearance::Light => 1,
                        Appearance::Dark => 2,
                    };
                    if let Some(i) = widgets::segmented(ui, &items, selected) {
                        let a = [Appearance::System, Appearance::Light, Appearance::Dark][i];
                        app.set_appearance(ui.ctx(), a);
                    }
                },
            );
        });
        ui.add_space(14.0);

        card(ui, |ui| {
            card_title(ui, icons::LANGUAGES, t("Language"), None);
            ui.add_space(6.0);
            setting_row(
                ui,
                t("Language of DriveCraft"),
                t("The default is the language of the system. Messages that DriveCraft \
                   showed before do not change."),
                language_menu,
            );
        });
        ui.add_space(10.0);
        if let Some((version, _)) = &app.rclone {
            ui.label(
                RichText::new(format!(
                    "{}{}",
                    tf(
                        "DriveCraft {version} · bundled rclone {rclone}",
                        &[("version", env!("CARGO_PKG_VERSION")), ("rclone", version)],
                    ),
                    app.gpu_name.map(|g| format!(" · {g}")).unwrap_or_default()
                ))
                .font(regular(11.5))
                .color(tk.text_faint),
            );
        }
    });
}

/// The list of languages: the language of the system, then each language
/// by its own name. The selection applies at once.
fn language_menu(ui: &mut Ui, label: Id) {
    let selected = i18n::selected();
    let system = tf(
        "System ({language})",
        &[("language", &i18n::name(i18n::system_language()))],
    );
    let languages = i18n::languages();
    let shown = languages
        .iter()
        .find(|(code, _)| *code == selected)
        .map_or(system.clone(), |(_, name)| name.clone());
    let mut choice = None;
    egui::ComboBox::from_id_salt("language")
        .selected_text(shown)
        .width(190.0)
        .show_ui(ui, |ui| {
            if ui.selectable_label(selected.is_empty(), &system).clicked() {
                choice = Some(String::new());
            }
            for (code, name) in &languages {
                if ui.selectable_label(*code == selected, name).clicked() {
                    choice = Some(code.clone());
                }
            }
        })
        .response
        .labelled_by(label);
    if let Some(code) = choice {
        i18n::set_language(&code);
        ui.ctx().request_repaint();
    }
}

/// A settings row: the title and description on the left, controls on the right.
/// `controls` gets the id of the title label, to name its control for screen readers.
/// The folders in Finder: where the content of each one is.
fn finder_places(app: &mut App, ui: &mut Ui, account: &str) {
    use drivecraft_core::finder::Mode;
    let Some(places) = app.places.get(account).filter(|p| !p.is_empty()) else {
        return;
    };
    widgets::separator(ui);
    ui.add_space(8.0);
    ui.label(RichText::new(t("Selective Sync")).font(crate::theme::medium(13.0)));
    ui.label(
        RichText::new(t(
            "Select where the content of each folder is. Finder always shows all folders. You can \
             also right-click a file or a folder in Finder.",
        ))
        .font(egui::FontId::proportional(12.0))
        .color(Tokens::of(ui).text_dim),
    );
    ui.add_space(4.0);
    let items = [
        (icons::LAPTOP, t("Always keep")),
        (icons::DOWNLOAD, t("On demand")),
        (icons::CLOUD, t("Online only")),
    ];
    for place in places {
        ui.push_id(&place.id, |ui| {
            let selected = Mode::ALL.iter().position(|m| *m == place.mode).unwrap_or(1);
            let name =
                egui::Label::new(RichText::new(&place.path).font(crate::theme::medium(13.0)))
                    .truncate();
            let mut clicked = None;
            // The buttons need most of the width of a small window.
            if ui.available_width() < 600.0 {
                ui.add_space(8.0);
                ui.add(name);
                ui.add_space(4.0);
                clicked = widgets::segmented(ui, &items, selected);
            } else {
                ui.allocate_ui_with_layout(
                    vec2(ui.available_width(), 42.0),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        clicked = widgets::segmented(ui, &items, selected);
                        ui.add_space(12.0);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| ui.add(name));
                    },
                );
            }
            if let Some(i) = clicked {
                app.engine.send(Command::SetFinderMode {
                    account: account.into(),
                    id: place.id.clone(),
                    mode: Mode::ALL[i],
                });
            }
        });
    }
}

pub fn setting_row(
    ui: &mut Ui,
    title: &str,
    description: &str,
    controls: impl FnOnce(&mut Ui, Id),
) {
    widgets::text_and_actions(
        ui,
        Align::Center,
        |ui| {
            ui.set_min_height(44.0);
            widgets::setting_label(ui, title, description)
        },
        controls,
    );
}

// ---------------------------------------------------------------- account page

fn account_page(app: &mut App, ui: &mut Ui, account: &Account) {
    let subtitle = format!(
        "{} · {}",
        provider_label(&account.provider),
        short_path(&account.local_dir)
    );
    let tab = app.account_tab;
    page_header(ui, &account.name, &subtitle, |ui| {
        if tab == AccountTab::Folders
            && widgets::icon_button(ui, icons::LIST_RESTART, t("Reload the folder list")).clicked()
        {
            app.trees.remove(&account.id);
        }
    });
    let items = [
        (icons::FOLDER, t("Folders")),
        (icons::CIRCLE_USER, t("Account")),
    ];
    let selected = match tab {
        AccountTab::Folders => 0,
        AccountTab::Account => 1,
    };
    if let Some(i) = widgets::segmented(ui, &items, selected) {
        app.account_tab = [AccountTab::Folders, AccountTab::Account][i];
        app.sign_out = None;
    }
    ui.add_space(14.0);
    sign_in_again_card(app, ui, account);
    match app.account_tab {
        AccountTab::Folders => folders(app, ui, account),
        AccountTab::Account => account_settings(app, ui, account),
    }
}

enum FolderAction {
    Expand(String),
    Collapse(String),
    Load(String),
    Keep(String, bool),
    KeepFile(String, bool),
}

fn folders(app: &mut App, ui: &mut Ui, account: &Account) {
    let on_demand = account.provider == "onedrive" && (crate::finder::supported() || cfg!(test));
    if account.awaiting_selection && account.local_sync {
        // A OneDrive account starts with files on demand: no folder downloads,
        // so there is nothing to choose.
        let choose = !on_demand || account.in_finder;
        first_sync_card(app, ui, account, choose);
        if !choose {
            return;
        }
        ui.add_space(14.0);
    }
    if on_demand {
        if account.in_finder {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                on_demand_card(app, ui, account);
                // The switches of the folders have no effect without a sync.
                if account.local_sync {
                    ui.add_space(14.0);
                    let folder = short_path(&account.local_dir);
                    card_title(
                        ui,
                        icons::FOLDER,
                        &tf("Folders that sync to {folder}", &[("folder", &folder)]),
                        Some(t("A switch downloads the full folder to this computer. \
                             These files are separate from the files on demand.")),
                    );
                    ui.add_space(8.0);
                    folder_switches(app, ui, account);
                }
            });
            return;
        }
        on_demand_card(app, ui, account);
        ui.add_space(14.0);
    }
    ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| folder_switches(app, ui, account));
}

/// The folders of the account, each with a switch for the local folder.
fn folder_switches(app: &mut App, ui: &mut Ui, account: &Account) {
    let tk = Tokens::of(ui);
    let mut actions = Vec::new();
    let blocked = app
        .settings
        .as_ref()
        .is_some_and(|s| s.download_blocked_files);
    let tree = app.trees.entry(account.id.clone()).or_default();
    list_card(ui, |ui| {
        folder_children(ui, tk, 0, "", tree, account, blocked, &mut actions);
    });
    for a in actions {
        let tree = app.trees.entry(account.id.clone()).or_default();
        match a {
            FolderAction::Expand(p) => {
                tree.expanded.insert(p);
            }
            FolderAction::Collapse(p) => {
                tree.expanded.remove(&p);
            }
            FolderAction::Load(p) => {
                tree.nodes.insert(p.clone(), DirNode::Loading);
                app.engine.send(Command::ListDir {
                    account: account.id.clone(),
                    path: p,
                });
            }
            FolderAction::KeepFile(name, keep) => app.engine.send(Command::SetKeepFile {
                account: account.id.clone(),
                name,
                keep,
            }),
            FolderAction::Keep(path, keep) => app.engine.send(Command::SetKeep {
                account: account.id.clone(),
                path,
                keep,
            }),
        }
    }
}

/// All files in Finder, without a download: one click switches it on. Then
/// the card shows where the content of each folder is.
fn on_demand_card(app: &mut App, ui: &mut Ui, account: &Account) {
    let on = account.in_finder;
    card(ui, |ui| {
        widgets::text_and_actions(
            ui,
            Align::Center,
            |ui| {
                let (title, text) = if on {
                    (
                        t("Files on demand"),
                        t(
                            "Finder shows all your files with a cloud icon. A file downloads only \
                           when you open it. The first time, click Enable in Finder. You can \
                           edit them there: DriveCraft uploads each change.",
                        ),
                    )
                } else {
                    (
                        t("See your files without a download"),
                        t(
                            "A switch below downloads the full folder. With files on demand, \
                           Finder shows all your files, and a file downloads only when you open \
                           it. The sync of the local folder then stops.",
                        ),
                    )
                };
                card_title(ui, icons::CLOUD, title, Some(text));
            },
            |ui, ()| {
                if on {
                    if primary(
                        ui,
                        true,
                        &format!("{}  {}", icons::FOLDER_OPEN, t("Open in Finder")),
                    )
                    .clicked()
                    {
                        app.finder.open(&account.id);
                    }
                } else if primary(
                    ui,
                    true,
                    &format!("{}  {}", icons::CLOUD, t("Use files on demand")),
                )
                .clicked()
                {
                    // First the stop: it ends the downloads that run.
                    app.engine.send(Command::SetLocalSync {
                        account: account.id.clone(),
                        on: false,
                    });
                    app.engine.send(Command::ShowInFinder {
                        account: account.id.clone(),
                        show: true,
                    });
                }
            },
        );
        if on && !account.local_sync && app.old_files.contains(&account.id) {
            ui.add_space(8.0);
            widgets::separator(ui);
            let folder = short_path(&account.local_dir);
            setting_row(
                ui,
                &tf("{folder} has old files", &[("folder", &folder)]),
                &tf(
                    "These files do not sync. Move them to a different place, then click Try \
                     again: {folder} then shows all your files on demand.",
                    &[("folder", &folder)],
                ),
                |ui, _| {
                    if secondary(ui, true, t("Try again")).clicked() {
                        app.finder.location(&account.id);
                    }
                    if secondary(ui, true, t("Open folder")).clicked() {
                        open_in_file_manager(&account.local_dir);
                    }
                },
            );
        }
        if on {
            ui.add_space(8.0);
            finder_places(app, ui, &account.id);
        }
    });
}

/// What the user must do once, before Finder shows the files on demand.
pub const ENABLE: &str = i18n::later(
    "To see your files, open Finder, select DriveCraft in the sidebar, and click Enable.",
);

/// `ENABLE`, while macOS waits for the user. It goes away by itself.
pub fn enable_card(app: &mut App, ui: &mut Ui, account: &Account) {
    if !app.finder_off.contains(&account.id) {
        return;
    }
    // macOS does not tell when the user enables the location.
    let pause = std::time::Duration::from_secs(3);
    if app.finder_checked.is_none_or(|at| at.elapsed() >= pause) {
        app.finder_checked = Some(std::time::Instant::now());
        app.finder.check(&account.id);
    }
    ui.ctx().request_repaint_after(pause);
    card(ui, |ui| {
        widgets::text_and_actions(
            ui,
            Align::Center,
            |ui| card_title(ui, icons::CLOUD, t("One step in Finder"), Some(t(ENABLE))),
            |ui, ()| {
                let label = format!("{}  {}", icons::FOLDER_OPEN, t("Open in Finder"));
                if primary(ui, true, &label).clicked() {
                    app.finder.open(&account.id);
                }
            },
        );
    });
    ui.add_space(14.0);
}

/// After a sign-in: the start of the first sync. Nothing downloads before
/// that. With `choose`, the user first selects the folders that download.
/// Without it, the sync shows all files on demand (`starts_on_demand` in the
/// engine), and no file downloads.
fn first_sync_card(app: &mut App, ui: &mut Ui, account: &Account, choose: bool) {
    let (icon, title, text) = if choose {
        (
            icons::FOLDER_CHECK,
            t("Choose the folders for this computer"),
            t("Turn off the folders that you want only online. \
               Nothing downloads until you start the first sync."),
        )
    } else {
        (
            icons::CLOUD,
            t("See your files without a download"),
            t(
                "The sync shows all your files and folders here and in Finder. \
               A file downloads only when you open it.",
            ),
        )
    };
    card(ui, |ui| {
        widgets::text_and_actions(
            ui,
            Align::Center,
            |ui| {
                card_title(ui, icon, title, Some(text));
            },
            |ui, ()| {
                if primary(
                    ui,
                    true,
                    &format!("{}  {}", icons::REFRESH, t("Start sync")),
                )
                .clicked()
                {
                    app.engine
                        .send(Command::ConfirmSelection(account.id.clone()));
                    if choose {
                        app.page = Page::Overview;
                    } else {
                        app.drive.choose(&account.id);
                        crate::drive::go(app, Page::MyFiles);
                    }
                }
            },
        );
    });
}

/// The Account tab: storage, the local folder, sync, and sign out.
fn account_settings(app: &mut App, ui: &mut Ui, account: &Account) {
    let id = account.id.clone();
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        card(ui, |ui| {
            card_title(ui, icons::CIRCLE_USER, t("Account"), None);
            ui.add_space(6.0);
            let about = match account.in_finder && !account.local_sync {
                true => t("The name in DriveCraft and in Finder."),
                false => t("The name in DriveCraft. It does not change the folder."),
            };
            setting_row(ui, t("Name"), about, |ui, label| {
                let editing = app.form_name.as_ref().is_some_and(|(i, _)| *i == id);
                if !editing {
                    app.form_name = Some((id.clone(), account.name.clone()));
                }
                let Some((_, text)) = app.form_name.as_mut() else {
                    return;
                };
                let changed = text.trim() != account.name && !text.trim().is_empty();
                if primary(ui, changed, t("Rename")).clicked() {
                    app.engine.send(Command::UpdateAccount {
                        account: id.clone(),
                        name: text.clone(),
                        local_dir: account.local_dir.clone(),
                    });
                }
                ui.add_sized(
                    vec2(180.0, 32.0),
                    egui::TextEdit::singleline(text).align(Align2::LEFT_CENTER),
                )
                .labelled_by(label);
            });
            widgets::separator(ui);
            let used = match app.storage.get(&id) {
                Some((used, total)) => tf(
                    "{used} of {total} used on {provider}.",
                    &[
                        ("used", &i18n::bytes(*used)),
                        ("total", &i18n::bytes(*total)),
                        ("provider", provider_label(&account.provider)),
                    ],
                ),
                None if app.no_storage.contains(&id) => tf(
                    "{provider} does not report the storage use.",
                    &[("provider", provider_label(&account.provider))],
                ),
                None => t("Reading the storage use…").into(),
            };
            ui.add_space(6.0);
            widgets::setting_label(ui, t("Storage"), &used);
            ui.add_space(6.0);
            let fraction = app
                .storage
                .get(&id)
                .map(|(u, t)| if *t > 0 { *u as f32 / *t as f32 } else { 0.0 });
            if let Some(f) = fraction {
                widgets::progress(ui, Some(f));
                ui.add_space(6.0);
            }
        });
        ui.add_space(14.0);

        card(ui, |ui| {
            card_title(ui, icons::FOLDER, t("Folder on this computer"), None);
            ui.add_space(6.0);
            widgets::text_and_actions(
                ui,
                Align::Center,
                |ui| {
                    widgets::setting_label(
                        ui,
                        t("Location"),
                        t("If you change it, the next sync fills the new folder. \
                           The old folder stays as it is."),
                    );
                    path_label(ui, &account.local_dir);
                },
                |ui, ()| {
                    let busy = app.syncs(&id);
                    if secondary(ui, !busy, t("Change…")).clicked() {
                        // The answer comes in a later frame (App::handle_dialogs).
                        if app.dialogs.is_open() || app.dialogs.queued() > 0 {
                            app.dialogs.raise();
                        } else {
                            app.dialogs.ask(
                                craft_dialogs::FileDialog::folder().directory(&account.local_dir),
                                id.clone(),
                            );
                        }
                    }
                    if secondary(ui, true, &format!("{}  {}", icons::FOLDER_OPEN, t("Open")))
                        .on_hover_text(tf("Open in {app}", &[("app", file_manager_name())]))
                        .clicked()
                    {
                        let _ = std::fs::create_dir_all(&account.local_dir);
                        open_in_file_manager(&account.local_dir);
                    }
                },
            );
            for name in &account.local_only {
                widgets::separator(ui);
                setting_row(
                    ui,
                    name,
                    t("Only on this computer. This folder does not sync."),
                    |ui, _| {
                        if secondary(ui, true, &format!("{}  {}", icons::UPLOAD, t("Sync")))
                            .on_hover_text(t("Upload this folder and keep it in sync"))
                            .clicked()
                        {
                            app.engine.send(Command::SetKeep {
                                account: id.clone(),
                                path: name.clone(),
                                keep: true,
                            });
                        }
                    },
                );
            }
        });
        ui.add_space(14.0);

        // The screenshot tests show the card on each system.
        if account.provider == "onedrive" && (crate::finder::supported() || cfg!(test)) {
            card(ui, |ui| {
                card_title(ui, icons::CLOUD, t("All files in Finder (preview)"), None);
                ui.add_space(6.0);
                setting_row(
                    ui,
                    t("Show all files in Finder"),
                    t(
                        "Finder shows every file of this account without a download. \
                       macOS downloads a file when you open it, and DriveCraft uploads your \
                       changes. DriveCraft must run.",
                    ),
                    |ui, _| {
                        let (rect, _) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::hover());
                        let on = account.in_finder;
                        if widgets::toggle_at(
                            ui,
                            rect,
                            Id::unique("show-in-finder"),
                            on,
                            true,
                            t("Show all files in Finder"),
                        )
                        .clicked()
                        {
                            app.engine.send(Command::ShowInFinder {
                                account: id.clone(),
                                show: !on,
                            });
                        }
                    },
                );
                if account.in_finder {
                    finder_places(app, ui, &id);
                }
            });
            ui.add_space(14.0);
        }

        card(ui, |ui| {
            card_title(ui, icons::REFRESH, tc("heading", "Sync"), None);
            ui.add_space(6.0);
            let busy = app.syncs(&id);
            let status = app.account_status(&id);
            // Without the files in Finder, this switch would leave nothing.
            // It stays while it is off, so that the user can switch it on.
            if account.in_finder || !account.local_sync {
                let folder = short_path(&account.local_dir);
                setting_row(
                    ui,
                    t("Sync the local folder"),
                    &tf(
                        "Off: DriveCraft downloads only what you ask for in Finder. The files \
                         in {folder} stay, but their changes do not sync.",
                        &[("folder", &folder)],
                    ),
                    |ui, _| {
                        let (rect, _) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::hover());
                        let on = account.local_sync;
                        if widgets::toggle_at(
                            ui,
                            rect,
                            Id::unique("local-sync"),
                            on,
                            true,
                            t("Sync the local folder"),
                        )
                        .clicked()
                        {
                            app.engine.send(Command::SetLocalSync {
                                account: id.clone(),
                                on: !on,
                            });
                        }
                    },
                );
                widgets::separator(ui);
            }
            setting_row(
                ui,
                t("Sync now"),
                t("Syncs only this account. The other accounts sync at the interval in Settings."),
                |ui, _| {
                    if secondary(
                        ui,
                        can_sync_now(&status),
                        &format!("{}  {}", icons::REFRESH, t("Sync now")),
                    )
                    .clicked()
                    {
                        app.sync_account(&id);
                    }
                },
            );
            widgets::separator(ui);
            setting_row(
                ui,
                t("Full resync"),
                t("Compares all synced files again. Use this after a sync problem."),
                |ui, _| {
                    if secondary(ui, !busy && account.local_sync, t("Run full resync")).clicked() {
                        app.engine.send(Command::ForceResync(id.clone()));
                    }
                },
            );
            widgets::separator(ui);
            setting_row(
                ui,
                t("Sign in again"),
                &tf(
                    "Use this when DriveCraft cannot connect to {provider}, for example after \
                     you changed your password.",
                    &[("provider", provider_label(&account.provider))],
                ),
                |ui, _| {
                    let idle = app.sign_in.is_idle()
                        && app.password_form.is_none()
                        && app.keys_form.is_none();
                    if secondary(ui, idle, t("Sign in again")).clicked() {
                        start_sign_in_again(app, account);
                    }
                },
            );
            widgets::separator(ui);
            setting_row(
                ui,
                t("Sign out"),
                t("DriveCraft stops syncing this account. You select what happens to the folder."),
                |ui, _| {
                    if secondary(ui, true, &format!("{}  {}", icons::LOG_OUT, t("Sign out…")))
                        .clicked()
                    {
                        app.sign_out = Some(SignOut {
                            account: id.clone(),
                            trash: false,
                            hidden: account.hidden_folders_with_files(),
                        });
                    }
                },
            );
        });
    });
    sign_out_dialog(app, ui, account);
}

/// Asks what happens to the folder of an account that signs out.
/// The answer of "Share Link" and "Get Local Path" in the context menu of
/// Finder. A new link goes to the clipboard at once.
pub fn item_dialog(app: &mut App, ui: &mut Ui) {
    let Some(item) = &mut app.item_dialog else {
        return;
    };
    let tk = Tokens::of(ui);
    if let ItemContent::Link { url, copied, .. } = &mut item.content
        && !std::mem::replace(copied, true)
    {
        ui.ctx().copy_text(url.clone());
    }
    let (title, note, value, copy) = match &item.content {
        ItemContent::Link { url, audience, .. } => (
            t("Link copied"),
            match audience {
                Audience::Anyone => t("Anyone with this link can view the item."),
                Audience::Organization => {
                    t("People in your organization with this link can view the item.")
                }
                Audience::Existing => t("Only people who have access already can use this link."),
            },
            url.as_str(),
            t("Copy link"),
        ),
        ItemContent::Path(path) => (
            t("Path on this computer"),
            t("This is the location of the item on this computer."),
            path.as_str(),
            t("Copy path"),
        ),
        ItemContent::Error(error) => (t("DriveCraft could not do this"), error.as_str(), "", ""),
    };
    let mut close = false;
    let frame = Frame::new()
        .fill(tk.card)
        .stroke(Stroke::new(1.0, tk.card_border))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(Margin::same(24));
    let modal = egui::Modal::new(Id::unique("finder-item"))
        .frame(frame)
        .show(ui.ctx(), |ui| {
            ui.set_width(460.0);
            ui.spacing_mut().item_spacing.y = 8.0;
            let title = ui.label(RichText::new(title).font(semibold(18.0)).color(tk.text));
            if !item.name.is_empty() {
                ui.label(RichText::new(&item.name).font(medium(13.0)).color(tk.text));
            }
            ui.label(RichText::new(note).font(regular(13.0)).color(tk.text_dim));
            if !value.is_empty() {
                ui.add_space(4.0);
                // Read-only, but the user can select the text.
                let mut text = value;
                ui.add(
                    egui::TextEdit::multiline(&mut text)
                        .font(regular(13.0))
                        .desired_rows(1)
                        .desired_width(f32::INFINITY)
                        .margin(Margin::symmetric(10, 8)),
                )
                .labelled_by(title.id);
            }
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if value.is_empty() {
                    close = primary(ui, true, t("Close")).clicked();
                    return;
                }
                let label = format!("{}  {copy}", icons::COPY);
                if primary(ui, true, &label).clicked() {
                    ui.ctx().copy_text(value.to_string());
                    close = true;
                }
                close |= secondary(ui, true, t("Close")).clicked();
            });
        });
    if close || modal.should_close() {
        app.item_dialog = None;
    }
}

fn sign_out_dialog(app: &mut App, ui: &mut Ui, account: &Account) {
    let Some(trash) = app
        .sign_out
        .as_ref()
        .filter(|s| s.account == account.id)
        .map(|s| s.trash)
    else {
        return;
    };
    let tk = Tokens::of(ui);
    let provider = provider_label(&account.provider);
    let busy = app.syncs(&account.id);
    // Folders that are not online: they go to the Trash with the rest. The
    // engine reads them again before the Trash move
    // (`Account::folders_only_here`).
    let local: Vec<String> = account
        .local_only
        .iter()
        .cloned()
        .chain(
            app.new_folders
                .get(&account.id)
                .cloned()
                .unwrap_or_default(),
        )
        .chain(
            app.sign_out
                .as_ref()
                .map(|s| s.hidden.clone())
                .unwrap_or_default(),
        )
        .collect();
    let mut choice = trash;
    let mut cancel = false;
    let mut confirm = false;
    let frame = Frame::new()
        .fill(tk.card)
        .stroke(Stroke::new(1.0, tk.card_border))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(Margin::same(24));
    let modal = egui::Modal::new(Id::unique("sign-out"))
        .frame(frame)
        .show(ui.ctx(), |ui| {
            ui.set_width(460.0);
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(
                RichText::new(tf("Sign out of {name}?", &[("name", &account.name)]))
                    .font(semibold(18.0))
                    .color(tk.text),
            );
            ui.label(
                RichText::new(tf(
                    "DriveCraft stops syncing this account. Your files stay in {provider}.",
                    &[("provider", provider)],
                ))
                .font(regular(13.0))
                .color(tk.text_dim),
            );
            ui.add_space(6.0);
            if widgets::choice(
                ui,
                !choice,
                t("Keep the folder on this computer"),
                &tf(
                    "{folder} and its files stay as they are. They do not sync any more.",
                    &[("folder", &short_path(&account.local_dir))],
                ),
            )
            .clicked()
            {
                choice = false;
            }
            if widgets::choice(
                ui,
                choice,
                t("Move the folder to the Trash"),
                t(
                    "DriveCraft syncs one last time, then moves the folder to the Trash. \
                   If the sync fails, the account and the folder stay.",
                ),
            )
            .clicked()
            {
                choice = true;
            }
            if choice && !local.is_empty() {
                ui.add_space(2.0);
                Frame::new()
                    .fill(tk.warning_soft)
                    .corner_radius(CornerRadius::same(RADIUS))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(tf(
                                "These folders are only on this computer. They go to the \
                                 Trash too: {folders}.",
                                &[("folders", &local.join(", "))],
                            ))
                            .font(regular(12.5))
                            .color(tk.text),
                        );
                    });
            }
            if busy && !choice {
                ui.label(
                    RichText::new(t(
                        "This account syncs now. Wait until the sync is complete.",
                    ))
                    .font(regular(12.5))
                    .color(tk.text_dim),
                );
            }
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = format!("{}  {}", icons::LOG_OUT, t("Sign out"));
                if widgets::danger(ui, !(busy && !choice), &label).clicked() {
                    confirm = true;
                }
                if secondary(ui, true, t("Cancel")).clicked() {
                    cancel = true;
                }
            });
        });
    if confirm {
        app.engine.send(Command::RemoveAccount {
            account: account.id.clone(),
            trash_folder: choice,
            // The engine checks them again just before the Trash move.
            only_here: local.clone(),
        });
        app.sign_out = None;
    } else if cancel || modal.should_close() {
        app.sign_out = None;
    } else if let Some(s) = &mut app.sign_out {
        s.trash = choice;
    }
}

#[allow(clippy::too_many_arguments)]
fn folder_children(
    ui: &mut Ui,
    tk: &Tokens,
    depth: usize,
    path: &str,
    tree: &Tree,
    s: &Account,
    download_blocked_files: bool,
    actions: &mut Vec<FolderAction>,
) {
    let expanded = &tree.expanded;
    let indent = 12.0 + depth as f32 * 24.0;
    match tree.nodes.get(path) {
        None | Some(DirNode::Loading) => {
            if !tree.nodes.contains_key(path) {
                actions.push(FolderAction::Load(path.to_string()));
            }
            ui.horizontal(|ui| {
                ui.set_min_height(38.0);
                ui.add_space(indent + 24.0);
                ui.add(egui::Spinner::new().size(14.0).color(tk.text_faint));
                ui.label(
                    RichText::new(t("Loading…"))
                        .font(regular(12.5))
                        .color(tk.text_faint),
                );
            });
        }
        Some(DirNode::Failed(e)) => {
            ui.horizontal(|ui| {
                ui.set_min_height(38.0);
                ui.add_space(indent + 24.0);
                ui.label(
                    RichText::new(icons::TRIANGLE_ALERT)
                        .font(icon_font(14.0))
                        .color(tk.danger),
                );
                ui.add(
                    egui::Label::new(RichText::new(e).font(regular(12.5)).color(tk.danger))
                        .truncate(),
                );
            });
        }
        Some(DirNode::Loaded(list)) if list.folders.is_empty() && list.files.is_empty() => {
            if depth == 0 {
                ui.horizontal(|ui| {
                    ui.set_min_height(38.0);
                    ui.add_space(indent);
                    ui.label(
                        RichText::new(t("This account has no folders."))
                            .font(regular(13.0))
                            .color(tk.text_faint),
                    );
                });
            }
        }
        Some(DirNode::Loaded(list)) => {
            let child_path = |name: &str| match path {
                "" => name.to_string(),
                _ => format!("{path}/{name}"),
            };
            for name in &list.folders {
                let child = child_path(name);
                folder_row(
                    ui,
                    tk,
                    depth,
                    &child,
                    name,
                    &tree.nodes,
                    s,
                    expanded.contains(&child),
                    actions,
                );
                if expanded.contains(&child) {
                    folder_children(
                        ui,
                        tk,
                        depth + 1,
                        &child,
                        tree,
                        s,
                        download_blocked_files,
                        actions,
                    );
                }
            }
            for file in &list.files {
                let (rect, resp) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
                // A folder can have thousands of files.
                if ui.is_rect_visible(rect) {
                    let child = child_path(&file.name);
                    let state = s.file_state(&child, download_blocked_files);
                    // A file in a folder follows the switch of the folder.
                    let switch = path
                        .is_empty()
                        .then(|| s.file_can_sync(&child, download_blocked_files));
                    if file_row(ui, tk, depth, rect, &resp, file, state, switch) {
                        actions.push(FolderAction::KeepFile(child, !state.is_on()));
                    }
                }
            }
        }
    }
}

/// The place of the switch in a row of the folder list.
fn toggle_rect(row: Rect) -> Rect {
    Rect::from_min_size(
        pos2(row.right() - 14.0 - 34.0, row.center().y - 10.0),
        vec2(34.0, 20.0),
    )
}

/// The text, the color, and the background of the status pill.
fn keep_label(tk: &Tokens, keep: KeepState) -> (&'static str, Color32, Color32) {
    match keep {
        KeepState::Kept => (t("Synced"), tk.success, tk.success_soft),
        KeepState::Inherited => (t("Included"), tk.text_dim, tk.field),
        KeepState::Pending { keep: true } => {
            (t("Downloads at next sync"), tk.warning, tk.warning_soft)
        }
        KeepState::Pending { keep: false } => {
            (t("Removed at next sync"), tk.warning, tk.warning_soft)
        }
        KeepState::NotKept => (t("Only online"), tk.text_faint, Color32::TRANSPARENT),
    }
}

/// One online file: its name, its size, its status, and its switch. `switch`
/// is None for a file without a switch, and false for one that cannot sync.
/// Returns true when the user clicked the switch.
#[allow(clippy::too_many_arguments)]
fn file_row(
    ui: &mut Ui,
    tk: &Tokens,
    depth: usize,
    rect: Rect,
    resp: &egui::Response,
    file: &RemoteFile,
    state: KeepState,
    switch: Option<bool>,
) -> bool {
    let cy = rect.center().y;
    let x0 = rect.left() + 12.0 + depth as f32 * 24.0;
    ui.painter().text(
        pos2(x0 + 34.0, cy),
        Align2::CENTER_CENTER,
        icons::FILE,
        icon_font(16.0),
        tk.text_faint,
    );
    // The pills are in one column with the pills of the folders.
    let pill_right = toggle_rect(rect).left() - 12.0;
    let (label, fg, bg) = keep_label(tk, state);
    let mut right = pill_right - widgets::paint_pill(ui, pill_right, cy, label, fg, bg) - 12.0;
    if let Some(size) = file.size {
        let size = ui.painter().text(
            pos2(right, cy),
            Align2::RIGHT_CENTER,
            i18n::bytes(size),
            regular(12.0),
            tk.text_faint,
        );
        right = size.left() - 12.0;
    }
    let name_rect = Rect::from_min_max(pos2(x0 + 50.0, rect.top()), pos2(right, rect.bottom()));
    ui.painter()
        .with_clip_rect(name_rect.intersect(ui.clip_rect()))
        .text(
            pos2(name_rect.left(), cy),
            Align2::LEFT_CENTER,
            &file.name,
            regular(13.5),
            tk.text,
        );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &file.name));
    let Some(enabled) = switch else {
        return false;
    };
    let toggle = widgets::toggle_at(
        ui,
        toggle_rect(rect),
        Id::unique(("file", &file.name)),
        state.is_on(),
        enabled,
        &tf("Sync {name} to this computer", &[("name", &file.name)]),
    );
    toggle.on_hover_text(t("Sync to this computer")).clicked()
}

#[allow(clippy::too_many_arguments)]
fn folder_row(
    ui: &mut Ui,
    tk: &Tokens,
    depth: usize,
    path: &str,
    name: &str,
    tree: &HashMap<String, DirNode>,
    s: &Account,
    open: bool,
    actions: &mut Vec<FolderAction>,
) {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::click());
    let id = Id::unique(("folder", path));
    let leaf = matches!(tree.get(path), Some(DirNode::Loaded(c)) if c.folders.is_empty() && c.files.is_empty());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(RADIUS), tk.hover);
    }
    let cy = rect.center().y;
    let x0 = rect.left() + 12.0 + depth as f32 * 24.0;
    let p = ui.painter();

    if !leaf {
        let chevron = if open {
            icons::CHEVRON_DOWN
        } else {
            icons::CHEVRON_RIGHT
        };
        p.text(
            pos2(x0 + 8.0, cy),
            Align2::CENTER_CENTER,
            chevron,
            icon_font(14.0),
            tk.text_faint,
        );
    }
    let keep = s.keep_state(path);
    let folder_icon = if keep.is_on() {
        icons::FOLDER_CHECK
    } else {
        icons::FOLDER
    };
    let folder_color = if keep.is_on() { tk.accent } else { tk.icon };
    p.text(
        pos2(x0 + 34.0, cy),
        Align2::CENTER_CENTER,
        folder_icon,
        icon_font(17.0),
        folder_color,
    );

    // The switch and the status pill on the right.
    let toggle_rect = toggle_rect(rect);
    let (label, fg, bg) = keep_label(tk, keep);
    let pill_w = widgets::paint_pill(ui, toggle_rect.left() - 12.0, cy, label, fg, bg);

    let name_rect = Rect::from_min_max(
        pos2(x0 + 50.0, rect.top()),
        pos2(toggle_rect.left() - 24.0 - pill_w, rect.bottom()),
    );
    ui.painter().with_clip_rect(name_rect).text(
        pos2(name_rect.left(), cy),
        Align2::LEFT_CENTER,
        name,
        medium(13.5),
        tk.text,
    );

    let toggle = widgets::toggle_at(
        ui,
        toggle_rect,
        id.with("keep"),
        keep.is_on(),
        true,
        &tf("Sync {name} to this computer", &[("name", name)]),
    );
    let toggle = if keep == KeepState::Inherited {
        toggle.on_hover_text(t("A parent folder syncs, so this folder syncs too"))
    } else {
        toggle.on_hover_text(t("Sync to this computer"))
    };
    if toggle.clicked() {
        actions.push(FolderAction::Keep(path.to_string(), !keep.is_on()));
    } else if resp.clicked() && !leaf {
        actions.push(if open {
            FolderAction::Collapse(path.into())
        } else {
            FolderAction::Expand(path.into())
        });
    }
    if !leaf {
        resp.on_hover_cursor(CursorIcon::PointingHand);
    }
}

pub fn welcome(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    egui::CentralPanel::default()
        .frame(Frame::new().fill(tk.chrome))
        .show(ui, |ui| {
            centered(ui, 480.0, |ui| {
                let icon = app.app_icon(ui.ctx());
                ui.add(egui::Image::new(&icon).fit_to_exact_size(vec2(88.0, 88.0)));
                ui.add_space(18.0);
                ui.label(
                    RichText::new(t("Welcome to DriveCraft"))
                        .font(semibold(26.0))
                        .color(tk.text),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(t(
                        "An open source client for OneDrive, Dropbox, Box, and more.\n\
                         Sign in to your first account to start.",
                    ))
                    .font(regular(14.0))
                    .color(tk.text_dim),
                );
                ui.add_space(22.0);
                ui.with_layout(Layout::top_down(Align::Min), |ui| sign_in(app, ui));
                ui.add_space(28.0);
                official_app_steps(ui);
                ui.add_space(18.0);
                if let Some((version, _)) = &app.rclone {
                    ui.label(
                        RichText::new(tf("Uses rclone {version}", &[("version", version)]))
                            .font(regular(11.5))
                            .color(tk.text_faint),
                    );
                }
            });
        });
}

/// The page to add one more account.
fn add_account(app: &mut App, ui: &mut Ui) {
    page_header(
        ui,
        t("Add account"),
        t("Each account syncs to a folder of its own in ~/DriveCraft."),
        |_| {},
    );
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        card(ui, |ui| {
            if shows_providers(app) {
                card_title(ui, icons::CLOUD, t("Select your cloud"), None);
                ui.add_space(12.0);
            }
            sign_in(app, ui);
        });
        ui.add_space(14.0);
        official_app_steps(ui);
    });
}

/// True when `sign_in` shows the provider buttons: no sign-in to a new
/// account runs, and no form of a new account is open.
fn shows_providers(app: &App) -> bool {
    let sign_in_runs = !app.sign_in.is_idle() && app.sign_in.account().is_none();
    let password = app
        .password_form
        .as_ref()
        .is_some_and(|f| f.account.is_none());
    let keys = app.keys_form.as_ref().is_some_and(|f| f.account.is_none());
    !sign_in_runs && app.add_field.is_none() && !password && !keys
}

/// One sign-in button for each provider, in one row if they fit, or the
/// form of the provider that the user selected, or the progress of a
/// sign-in. The form and the progress replace the buttons: with many
/// providers, a form under the buttons was outside the window.
fn sign_in(app: &mut App, ui: &mut Ui) {
    if !app.sign_in.is_idle() && app.sign_in.account().is_none() {
        sign_in_step(app, ui);
        return;
    }
    if !shows_providers(app) {
        // Each form shows only for a new account (`account` None).
        provider_field(app, ui);
        if app
            .password_form
            .as_ref()
            .is_some_and(|f| f.account.is_none())
        {
            password_form(app, ui);
        }
        if app.keys_form.as_ref().is_some_and(|f| f.account.is_none()) {
            keys_form(app, ui);
        }
        return;
    }
    let gap = 10.0;
    let mut providers: Vec<_> = available_providers().collect();
    providers.sort_by_key(|p| p.label.to_lowercase());
    // As many in a row as fit, in rows of the same length (4 + 3, not 6 + 1).
    let fit = ((ui.available_width() + gap) / (150.0 + gap)) as usize;
    let n = providers.len().max(1);
    let rows = n.div_ceil(fit.clamp(1, n));
    let columns = n.div_ceil(rows);
    let width = ((ui.available_width() - gap * (columns - 1) as f32) / columns as f32).floor();
    for row in providers.chunks(columns) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for p in row {
                if !widgets::provider_button(ui, width, p.label).clicked() {
                    continue;
                }
                app.add_error = None;
                app.add_field = None;
                app.password_form = None;
                app.keys_form = None;
                if matches!(
                    p.sign_in,
                    SignIn::Keys | SignIn::ApiKey { .. } | SignIn::OwnClient { .. }
                ) {
                    app.keys_form = Some(KeysForm::new(p.id, None));
                } else if matches!(p.sign_in, SignIn::Password { .. } | SignIn::SshKey { .. }) {
                    app.password_form = Some(PasswordForm {
                        provider: p.id.to_string(),
                        account: None,
                        user: String::new(),
                        password: String::new(),
                        server: String::new(),
                        folder: match p.sign_in {
                            SignIn::SshKey { .. } => drivecraft_core::sftp::DEFAULT_FOLDER.into(),
                            _ => String::new(),
                        },
                        code: String::new(),
                    });
                } else if p.field.is_some() {
                    app.add_field = Some((p.id.to_string(), String::new()));
                } else {
                    start_adding(app);
                    app.engine.send(Command::AddAccount {
                        provider: p.id.into(),
                        value: None,
                    });
                }
            }
        });
        ui.add_space(gap - ui.spacing().item_spacing.y);
    }
    add_error(app, ui);
}

/// The app sends a sign-in to a new account: the next error without an
/// account is about it (`App::adding`).
fn start_adding(app: &mut App) {
    app.adding = true;
    app.add_error = None;
}

/// The error of the last sign-in to a new account, under the provider
/// buttons. Without it, a failed sign-in only shows the buttons again.
fn add_error(app: &App, ui: &mut Ui) {
    let Some(e) = &app.add_error else {
        return;
    };
    let tk = Tokens::of(ui);
    ui.add_space(4.0);
    ui.horizontal_top(|ui| {
        ui.label(
            RichText::new(icons::TRIANGLE_ALERT)
                .font(icon_font(16.0))
                .color(tk.danger),
        );
        ui.add_space(4.0);
        ui.add(egui::Label::new(RichText::new(e).font(regular(12.5)).color(tk.danger)).wrap());
    });
}

/// Starts a new sign-in to an account. A browser provider starts at once;
/// a password provider opens the password form. The account page shows
/// the progress.
pub fn start_sign_in_again(app: &mut App, account: &Account) {
    app.page = Page::Account(account.id.clone());
    app.add_field = None;
    app.password_form = None;
    app.keys_form = None;
    match provider(&account.provider).map(|p| &p.sign_in) {
        Some(SignIn::Keys | SignIn::ApiKey { .. } | SignIn::OwnClient { .. }) => {
            app.keys_form = Some(KeysForm::new(&account.provider, Some(account.id.clone())));
        }
        Some(SignIn::Password { .. } | SignIn::SshKey { .. }) => {
            app.password_form = Some(PasswordForm {
                provider: account.provider.clone(),
                account: Some(account.id.clone()),
                user: String::new(),
                password: String::new(),
                server: String::new(),
                folder: String::new(),
                code: String::new(),
            });
        }
        _ => app.engine.send(Command::SignInAgain(account.id.clone())),
    }
}

/// On the account page: the request to sign in again, and its progress.
fn sign_in_again_card(app: &mut App, ui: &mut Ui, account: &Account) {
    let id = account.id.as_str();
    let running = !app.sign_in.is_idle() && app.sign_in.account() == Some(id);
    let form = app
        .password_form
        .as_ref()
        .is_some_and(|f| f.account.as_deref() == Some(id));
    let keys = app
        .keys_form
        .as_ref()
        .is_some_and(|f| f.account.as_deref() == Some(id));
    let form = form || keys;
    if !account.needs_sign_in && !running && !form {
        return;
    }
    let label = provider_label(&account.provider);
    let subtitle = if account.needs_sign_in {
        tf(
            "{provider} ended the sign-in. DriveCraft does not sync this account until you \
             sign in again.",
            &[("provider", label)],
        )
    } else {
        tf("Sign in to {provider} again.", &[("provider", label)])
    };
    card(ui, |ui| {
        widgets::text_and_actions(
            ui,
            Align::Center,
            |ui| card_title(ui, icons::CLOUD_ALERT, t("Sign in again"), Some(&subtitle)),
            |ui, ()| {
                if !running
                    && !form
                    && primary(ui, app.sign_in.is_idle(), t("Sign in again")).clicked()
                {
                    start_sign_in_again(app, account);
                }
            },
        );
        if running {
            ui.add_space(12.0);
            sign_in_step(app, ui);
        } else if keys {
            ui.add_space(8.0);
            keys_form(app, ui);
        } else if form {
            ui.add_space(8.0);
            password_form(app, ui);
        }
    });
    ui.add_space(14.0);
}

/// The step of the sign-in that runs: a spinner (with Cancel while it
/// waits for the browser), or the question of the provider.
fn sign_in_step(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    let text = match app.sign_in.clone() {
        SignInStep::Idle => return,
        SignInStep::Browser { url: Some(url), .. } => return login_page_step(ui, app, &url),
        SignInStep::Browser { .. } => t("Finish the sign-in in your browser…"),
        SignInStep::Working { .. } => t("DriveCraft signs in…"),
        SignInStep::Question {
            name, help, error, ..
        } => return sign_in_question(app, ui, &name, &help, &error),
        SignInStep::Choose {
            provider, drives, ..
        } => return choose_drive(app, ui, &provider, &drives),
    };
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(18.0).color(tk.accent));
        ui.label(RichText::new(text).font(medium(13.5)).color(tk.text_dim));
    });
    // The user can close the browser page, or select the wrong provider:
    // Cancel stops the sign-in, and the provider buttons come back.
    if matches!(app.sign_in, SignInStep::Browser { .. }) {
        ui.add_space(6.0);
        if secondary(ui, true, t("Cancel")).clicked() {
            app.engine.send(Command::CancelSignIn);
        }
    }
}

/// A Login Flow sign-in (Nextcloud): the page in the browser can be closed
/// by mistake, so the user can open it again, or stop the sign-in.
fn login_page_step(ui: &mut Ui, app: &mut App, url: &str) {
    let tk = Tokens::of(ui);
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(18.0).color(tk.accent));
        ui.label(
            RichText::new(t("Sign in and approve DriveCraft in your browser…"))
                .font(medium(13.5))
                .color(tk.text_dim),
        );
    });
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if secondary(ui, true, t("Open the page again")).clicked() {
            crate::open_url(url);
        }
        if secondary(ui, true, t("Cancel")).clicked() {
            app.engine.send(Command::CancelSignIn);
        }
    });
}

/// A field with a frame, for the forms of a sign-in.
fn form_frame(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let tk = Tokens::of(ui);
    ui.add_space(4.0);
    Frame::new()
        .fill(tk.field)
        .corner_radius(CornerRadius::same(RADIUS))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;
            add(ui);
        });
}

/// A text field with a label above it.
fn labelled_field(ui: &mut Ui, label: &str, text: &mut String, password: bool) -> egui::Response {
    let tk = Tokens::of(ui);
    let id = ui
        .label(RichText::new(label).font(medium(13.0)).color(tk.text))
        .id;
    let width = ui.available_width().min(320.0);
    ui.add_sized(
        vec2(width, 32.0),
        egui::TextEdit::singleline(text)
            .password(password)
            .align(Align2::LEFT_CENTER),
    )
    .labelled_by(id)
}

/// A short note with an icon in a sign-in form.
fn form_note(ui: &mut Ui, icon: &str, title: &str, text: &str) {
    let tk = Tokens::of(ui);
    ui.horizontal_top(|ui| {
        ui.label(RichText::new(icon).font(icon_font(16.0)).color(tk.accent));
        ui.add_space(4.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).font(medium(13.0)).color(tk.text));
            ui.add(
                egui::Label::new(RichText::new(text).font(regular(12.5)).color(tk.text_dim)).wrap(),
            );
        });
    });
}

/// The user name and the password of a provider with `SignIn::Password`,
/// or of an SFTP server (`SignIn::SshKey`), with its server address.
fn password_form(app: &mut App, ui: &mut Ui) {
    let Some(form) = app.password_form.as_ref() else {
        return;
    };
    let Some(p) = provider(&form.provider) else {
        return;
    };
    let (user_label, hint, code_option, ssh) = match &p.sign_in {
        SignIn::Password {
            user_label,
            hint,
            code,
            ..
        } => (*user_label, *hint, *code, false),
        SignIn::SshKey { user_label, hint } => (*user_label, *hint, None, true),
        _ => return,
    };
    // The server of an SFTP account.
    let server_field = p.field.as_ref().filter(|_| ssh);
    let label = provider_label(&form.provider).to_string();
    let computer_wins = provider(&form.provider).is_some_and(|p| p.computer_wins);
    let again = form.account.is_some();
    let tk = Tokens::of(ui);
    let mut send = false;
    let mut cancel = false;
    form_frame(ui, |ui| {
        let Some(form) = app.password_form.as_mut() else {
            return;
        };
        ui.label(
            RichText::new(tf("Sign in to {provider}", &[("provider", &label)]))
                .font(semibold(15.0))
                .color(tk.text),
        );
        ui.add(
            egui::Label::new(
                RichText::new(t(hint))
                    .font(regular(13.0))
                    .color(tk.text_dim),
            )
            .wrap(),
        );
        if computer_wins {
            form_note(
                ui,
                icons::LAPTOP,
                t("This computer has priority"),
                &tf(
                    "{provider} keeps no modification times. When a file is different on \
                     this computer and online, the copy on this computer wins.",
                    &[("provider", &label)],
                ),
            );
        }
        if ssh {
            form_note(
                ui,
                icons::KEY_ROUND,
                t("DriveCraft signs in with a key"),
                t(
                    "DriveCraft makes a key for this computer and uses your password one time \
                   to add the key to the server. Then DriveCraft deletes the password. To stop \
                   the access of this computer, remove its key from the server.",
                ),
            );
        } else {
            form_note(
                ui,
                icons::LOCK,
                t("DriveCraft does not save your password"),
                t(
                    "rclone uses your password on this computer for the sign-in only. Then DriveCraft \
                   deletes it. DriveCraft has no server, so nothing goes to DriveCraft.",
                ),
            );
        }
        ui.add_space(2.0);
        let mut enter = false;
        if !again && let Some(field) = server_field {
            let server = labelled_field(ui, t(field.label), &mut form.server, false);
            enter |= server.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add(
                egui::Label::new(
                    RichText::new(t(field.hint))
                        .font(regular(12.5))
                        .color(tk.text_dim),
                )
                .wrap(),
            );
        }
        if !again {
            let user = labelled_field(ui, t(user_label), &mut form.user, false);
            enter |= user.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        }
        // Only one folder syncs, never the whole home folder.
        if !again && ssh {
            let folder = labelled_field(ui, t("Folder on the server"), &mut form.folder, false);
            enter |= folder.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add(
                egui::Label::new(
                    RichText::new(t(
                        "DriveCraft syncs only this folder. If the folder does not exist, \
                         DriveCraft makes it. Type a folder in your home folder, for example \
                         Documents, or a full path that starts with /.",
                    ))
                    .font(regular(12.5))
                    .color(tk.text_dim),
                )
                .wrap(),
            );
        }
        let password = labelled_field(ui, t("Password"), &mut form.password, true);
        enter |= password.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if let Some((_, code_label)) = code_option {
            let code = labelled_field(ui, t(code_label), &mut form.code, false);
            enter |= code.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        }
        let server_ok = server_field.is_none_or(|f| f.accept(&form.server).is_some())
            && (!ssh || drivecraft_core::sftp::folder(&form.folder).is_some());
        let ready =
            (again || (!form.user.trim().is_empty() && server_ok)) && !form.password.is_empty();
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            send = primary(ui, ready, t("Sign in")).clicked() || (enter && ready);
            cancel = secondary(ui, true, t("Cancel")).clicked();
        });
    });
    if send && let Some(form) = app.password_form.take() {
        if form.account.is_none() {
            start_adding(app);
        }
        app.engine.send(if ssh {
            Command::SignInWithKey {
                provider: form.provider,
                account: form.account,
                server: form.server,
                user: form.user,
                password: form.password,
                folder: form.folder,
            }
        } else {
            Command::SignInWithPassword {
                provider: form.provider,
                account: form.account,
                user: form.user,
                password: form.password,
                code: form.code,
            }
        });
    } else if cancel {
        app.password_form = None;
    }
}

/// A text field of the access key form, with an example in it, and a note
/// under it when the value is not valid. Returns true when the user
/// pressed Enter in it.
fn keys_field(
    ui: &mut Ui,
    label: &str,
    text: &mut String,
    example: &str,
    password: bool,
    valid: bool,
) -> bool {
    let tk = Tokens::of(ui);
    let id = ui
        .label(RichText::new(label).font(medium(13.0)).color(tk.text))
        .id;
    let width = ui.available_width().min(320.0);
    let field = ui
        .add_sized(
            vec2(width, 32.0),
            egui::TextEdit::singleline(text)
                .password(password)
                .hint_text(example)
                .align(Align2::LEFT_CENTER),
        )
        .labelled_by(id);
    if !valid && !text.trim().is_empty() {
        ui.label(
            RichText::new(t("This value is not valid."))
                .font(regular(12.5))
                .color(tk.danger),
        );
    }
    field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
}

/// The server, the bucket, and the access key of S3 storage
/// (`SignIn::Keys`). An account that signs in again changes only the keys:
/// a different server or bucket would make bisync delete the local copies.
/// A provider with `SignIn::ApiKey` gets `api_key_form`, and a provider
/// with `SignIn::OwnClient` gets `client_form`.
fn keys_form(app: &mut App, ui: &mut Ui) {
    let Some(form) = app.keys_form.as_ref() else {
        return;
    };
    match provider(&form.provider).map(|p| &p.sign_in) {
        Some(SignIn::ApiKey { hint, page, .. }) => return api_key_form(app, ui, hint, page),
        Some(SignIn::OwnClient { hint, steps }) => return client_form(app, ui, hint, steps),
        _ => {}
    }
    let label = provider_label(&form.provider).to_string();
    let again = form.account.is_some();
    let tk = Tokens::of(ui);
    let mut send = false;
    let mut cancel = false;
    form_frame(ui, |ui| {
        let Some(form) = app.keys_form.as_mut() else {
            return;
        };
        ui.label(
            RichText::new(tf("Sign in to {provider}", &[("provider", &label)]))
                .font(semibold(15.0))
                .color(tk.text),
        );
        let hint = if again {
            t("Type a new access key. The server and the bucket stay the same.")
        } else {
            t(
                "Use storage that works with the S3 protocol, for example Amazon S3, Cloudflare \
               R2, Backblaze B2, Wasabi, Hetzner, or MinIO. The bucket must exist: DriveCraft \
               does not make buckets.",
            )
        };
        ui.add(egui::Label::new(RichText::new(hint).font(regular(13.0)).color(tk.text_dim)).wrap());
        form_note(
            ui,
            icons::LOCK,
            t("DriveCraft keeps the keys on this computer"),
            t(
                "S3 has no sign-in session, so rclone needs the keys for each sync. They stay in \
               the rclone file of DriveCraft, and only your user account can read it. DriveCraft \
               has no server, so nothing goes to DriveCraft.",
            ),
        );
        ui.add_space(2.0);
        let mut enter = false;
        let mut place_ok = true;
        if !again {
            let endpoint = drivecraft_core::s3::endpoint(&form.endpoint).is_some();
            let region = drivecraft_core::s3::region(&form.region).is_some();
            let bucket = drivecraft_core::s3::bucket_path(&form.bucket).is_some();
            place_ok = endpoint && region && bucket;
            enter |= keys_field(
                ui,
                t("Server address"),
                &mut form.endpoint,
                "s3.eu-central-1.amazonaws.com",
                false,
                endpoint,
            );
            enter |= keys_field(
                ui,
                t("Region (only if your provider needs it)"),
                &mut form.region,
                "eu-central-1",
                false,
                region,
            );
            enter |= keys_field(
                ui,
                t("Bucket, and a folder in it if you want"),
                &mut form.bucket,
                t("bucket/folder"),
                false,
                bucket,
            );
        }
        let key_ok = drivecraft_core::s3::key_id(&form.key_id);
        enter |= keys_field(ui, t("Access key ID"), &mut form.key_id, "", false, key_ok);
        enter |= keys_field(ui, t("Secret access key"), &mut form.secret, "", true, true);
        let ready = place_ok && key_ok && !form.secret.trim().is_empty();
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            send = primary(ui, ready, t("Sign in")).clicked() || (enter && ready);
            cancel = secondary(ui, true, t("Cancel")).clicked();
        });
    });
    if send && let Some(form) = app.keys_form.take() {
        if form.account.is_none() {
            start_adding(app);
        }
        app.engine.send(Command::SignInWithKeys {
            provider: form.provider,
            account: form.account,
            endpoint: form.endpoint,
            region: form.region,
            bucket: form.bucket,
            key_id: form.key_id,
            secret: form.secret,
        });
    } else if cancel {
        app.keys_form = None;
    }
}

/// The API key of a provider with `SignIn::ApiKey` (pixeldrain), in
/// `KeysForm::secret`.
fn api_key_form(app: &mut App, ui: &mut Ui, hint: &str, page: &str) {
    let Some(form) = app.keys_form.as_ref() else {
        return;
    };
    let label = provider_label(&form.provider).to_string();
    let again = form.account.is_some();
    let tk = Tokens::of(ui);
    let mut send = false;
    let mut cancel = false;
    form_frame(ui, |ui| {
        let Some(form) = app.keys_form.as_mut() else {
            return;
        };
        ui.label(
            RichText::new(tf("Sign in to {provider}", &[("provider", &label)]))
                .font(semibold(15.0))
                .color(tk.text),
        );
        let hint = if again {
            t("Type a new API key.")
        } else {
            t(hint)
        };
        ui.add(egui::Label::new(RichText::new(hint).font(regular(13.0)).color(tk.text_dim)).wrap());
        if widgets::link(ui, t("Make an API key")).clicked() {
            crate::open_url(page);
        }
        form_note(
            ui,
            icons::LOCK,
            t("DriveCraft keeps the key on this computer"),
            &tf(
                "{provider} has no sign-in session, so rclone needs the API key for each sync. \
                 It stays in the rclone file of DriveCraft, and only your user account can read \
                 it. DriveCraft has no server, so nothing goes to DriveCraft.",
                &[("provider", &label)],
            ),
        );
        ui.add_space(2.0);
        let ready = drivecraft_core::pixeldrain::api_key(&form.secret);
        let enter = keys_field(ui, t("API key"), &mut form.secret, "", true, true);
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            send = primary(ui, ready, t("Sign in")).clicked() || (enter && ready);
            cancel = secondary(ui, true, t("Cancel")).clicked();
        });
    });
    if send && let Some(form) = app.keys_form.take() {
        if form.account.is_none() {
            start_adding(app);
        }
        app.engine.send(Command::SignInWithApiKey {
            provider: form.provider,
            account: form.account,
            key: form.secret,
        });
    } else if cancel {
        app.keys_form = None;
    }
}

/// The client ID and the client secret of the OAuth app of the user
/// (`SignIn::OwnClient`, Google Drive), in `KeysForm::key_id` and
/// `KeysForm::secret`. Then the sign-in continues in the browser. An account
/// that signs in again keeps its app when both fields are empty. A new
/// account shows the steps to make the app; a sign-in again shows them only
/// when the user opens them.
fn client_form(app: &mut App, ui: &mut Ui, hint: &str, steps: &[Step]) {
    let Some(form) = app.keys_form.as_ref() else {
        return;
    };
    let label = provider_label(&form.provider).to_string();
    let again = form.account.is_some();
    let tk = Tokens::of(ui);
    let mut send = false;
    let mut cancel = false;
    form_frame(ui, |ui| {
        let Some(form) = app.keys_form.as_mut() else {
            return;
        };
        ui.label(
            RichText::new(tf("Sign in to {provider}", &[("provider", &label)]))
                .font(semibold(15.0))
                .color(tk.text),
        );
        let hint = if again {
            t(
                "To use a different Google app, type its client ID and client secret. To keep \
               your Google app, leave both fields empty.",
            )
        } else {
            t(hint)
        };
        ui.add(egui::Label::new(RichText::new(hint).font(regular(13.0)).color(tk.text_dim)).wrap());
        if again {
            egui::CollapsingHeader::new(
                RichText::new(t("How to make a Google app"))
                    .font(medium(13.0))
                    .color(tk.text),
            )
            .default_open(false)
            .show(ui, |ui| outside_steps(ui, steps));
        } else {
            outside_steps(ui, steps);
        }
        form_note(
            ui,
            icons::LOCK,
            t("DriveCraft keeps the client secret on this computer"),
            t(
                "rclone needs the client ID and the client secret each time it renews the \
                 sign-in. They stay in the rclone file of DriveCraft, and only your user account \
                 can read it. DriveCraft has no server, so nothing goes to DriveCraft.",
            ),
        );
        ui.add_space(2.0);
        let id_ok = drivecraft_core::google::client_id(&form.key_id);
        let secret_ok = drivecraft_core::google::client_secret(&form.secret);
        let empty = form.key_id.trim().is_empty() && form.secret.trim().is_empty();
        let mut enter = keys_field(
            ui,
            t("Client ID"),
            &mut form.key_id,
            "123456789012-abc.apps.googleusercontent.com",
            false,
            id_ok,
        );
        enter |= keys_field(ui, t("Client secret"), &mut form.secret, "", true, true);
        let ready = (id_ok && secret_ok) || (again && empty);
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            send = primary(ui, ready, t("Sign in")).clicked() || (enter && ready);
            cancel = secondary(ui, true, t("Cancel")).clicked();
        });
    });
    if send && let Some(form) = app.keys_form.take() {
        if form.account.is_none() {
            start_adding(app);
        }
        app.engine.send(Command::SignInWithClient {
            provider: form.provider,
            account: form.account,
            client_id: form.key_id,
            client_secret: form.secret,
        });
    } else if cancel {
        app.keys_form = None;
    }
}

/// Numbered steps that the user does outside DriveCraft, each with a link
/// to its page.
fn outside_steps(ui: &mut Ui, steps: &[Step]) {
    let tk = Tokens::of(ui);
    ui.add_space(2.0);
    for (n, step) in steps.iter().enumerate() {
        ui.horizontal_top(|ui| {
            ui.add_sized(
                vec2(18.0, 18.0),
                egui::Label::new(
                    RichText::new(format!("{}.", n + 1))
                        .font(medium(13.0))
                        .color(tk.text),
                ),
            );
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add(
                    egui::Label::new(
                        RichText::new(t(step.text))
                            .font(regular(13.0))
                            .color(tk.text),
                    )
                    .wrap(),
                );
                if let Some(page) = step.page
                    && widgets::link(ui, t("Open the page")).clicked()
                {
                    crate::open_url(page);
                }
            });
        });
        ui.add_space(4.0);
    }
}

/// A question of the provider during a sign-in, for example the code that
/// Apple shows on the devices of the user.
fn sign_in_question(app: &mut App, ui: &mut Ui, name: &str, help: &str, error: &str) {
    let tk = Tokens::of(ui);
    let (title, text) = if name == "config_2fa" {
        (
            t("Type the code"),
            t(
                "Apple shows a code on your iPhone, iPad, or Mac. Type the code here. \
               If you have no device, type sms to get the code in a text message.",
            )
            .to_string(),
        )
    } else {
        (t("Answer the question"), help.trim().to_string())
    };
    let mut send = false;
    let mut cancel = false;
    form_frame(ui, |ui| {
        widgets::setting_label(ui, title, &text);
        if !error.is_empty() {
            ui.label(RichText::new(error).font(regular(12.5)).color(tk.danger));
        }
        let field = labelled_field(ui, t("Answer"), &mut app.sign_in_answer, false);
        let ready = !app.sign_in_answer.trim().is_empty();
        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            send = primary(ui, ready, t("Continue")).clicked() || (enter && ready);
            cancel = secondary(ui, true, t("Cancel")).clicked();
        });
    });
    if send {
        let answer = std::mem::take(&mut app.sign_in_answer);
        app.engine.send(Command::SignInAnswer(answer));
    } else if cancel {
        app.sign_in_answer.clear();
        app.engine.send(Command::CancelSignIn);
    }
}

/// The account has more than one drive (kDrive, OneDrive): one button for
/// each.
fn choose_drive(
    app: &mut App,
    ui: &mut Ui,
    provider: &str,
    drives: &[drivecraft_core::signin::Drive],
) {
    let mut chosen = None;
    let mut cancel = false;
    form_frame(ui, |ui| {
        widgets::setting_label(
            ui,
            t("Choose a drive"),
            &tf(
                "Your {provider} account has more than one drive. Choose the drive that \
               syncs with this computer. To sync one more drive, add the account again.",
                &[("provider", provider_label(provider))],
            ),
        );
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            for d in drives {
                // Two drives with the same name show their IDs.
                let same = drives.iter().filter(|o| o.name == d.name).count() > 1;
                let text = if same {
                    format!("{} ({})", d.name, d.id)
                } else {
                    d.name.clone()
                };
                if secondary(ui, true, &text).clicked() {
                    chosen = Some(d.id.clone());
                }
            }
        });
        ui.add_space(2.0);
        cancel = secondary(ui, true, t("Cancel")).clicked();
    });
    if let Some(id) = chosen {
        app.engine.send(Command::SignInChoice(id));
    } else if cancel {
        app.engine.send(Command::CancelSignIn);
    }
}

/// The value that a provider needs before the sign-in, for example the
/// server address of Nextcloud.
fn provider_field(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    let Some((id, _)) = &app.add_field else {
        return;
    };
    let Some(field) = provider(id).and_then(|p| p.field.as_ref()) else {
        return;
    };
    let label = provider_label(id).to_string();
    let mut send = None;
    let mut cancel = false;
    ui.add_space(4.0);
    Frame::new()
        .fill(tk.field)
        .corner_radius(CornerRadius::same(RADIUS))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let Some((_, value)) = app.add_field.as_mut() else {
                return;
            };
            ui.label(
                RichText::new(tf("Sign in to {provider}", &[("provider", &label)]))
                    .font(semibold(15.0))
                    .color(tk.text),
            );
            ui.add_space(6.0);
            let valid = field.accept(value);
            widgets::text_and_actions(
                ui,
                Align::Center,
                |ui| widgets::setting_label(ui, t(field.label), t(field.hint)),
                |ui, title| {
                    if primary(ui, valid.is_some(), t("Sign in")).clicked() {
                        send = valid.clone();
                    }
                    if secondary(ui, true, t("Cancel")).clicked() {
                        cancel = true;
                    }
                    let edit = ui
                        .add_sized(
                            vec2(if field.key == "url" { 220.0 } else { 140.0 }, 32.0),
                            egui::TextEdit::singleline(value).align(Align2::LEFT_CENTER),
                        )
                        .labelled_by(title);
                    if edit.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                        && valid.is_some()
                    {
                        send = valid;
                    }
                },
            );
        });
    if let Some(value) = send
        && let Some((provider, _)) = app.add_field.take()
    {
        start_adding(app);
        app.engine.send(Command::AddAccount {
            provider,
            value: Some(value),
        });
    } else if cancel {
        app.add_field = None;
    }
}

/// The safe order of steps for a user who stops using the official app of
/// a provider. The README has the same steps.
fn official_app_steps(ui: &mut Ui) {
    let tk = Tokens::of(ui);
    card(ui, |ui| {
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.label(
                RichText::new(t("Do you use the official app of your cloud?"))
                    .font(semibold(13.5))
                    .color(tk.text),
            );
            for (n, step) in [
                t("Wait until the app shows that your files are up to date."),
                t("In its settings, sign out, or unlink this computer."),
                t("Uninstall the app."),
            ]
            .iter()
            .enumerate()
            {
                ui.label(
                    RichText::new(format!("{}. {step}", n + 1))
                        .font(regular(12.5))
                        .color(tk.text_dim),
                );
            }
            ui.label(
                RichText::new(t("Do not copy or move files from the folder of that app. \
                     DriveCraft downloads your files from the cloud."))
                .font(medium(12.5))
                .color(tk.text),
            );
        });
    });
}

pub fn fatal(_app: &mut App, ui: &mut Ui, err: &str) {
    let tk = Tokens::of(ui);
    egui::CentralPanel::default()
        .frame(Frame::new().fill(tk.chrome))
        .show(ui, |ui| {
            centered(ui, 460.0, |ui| {
                widgets::icon_circle(ui, icons::TRIANGLE_ALERT, 64.0, tk.danger, tk.danger_soft);
                ui.add_space(14.0);
                ui.label(
                    RichText::new(t("DriveCraft cannot start"))
                        .font(semibold(22.0))
                        .color(tk.text),
                );
                ui.add_space(6.0);
                ui.label(RichText::new(err).font(regular(13.0)).color(tk.text_dim));
                ui.add_space(6.0);
                ui.label(
                    RichText::new(t(
                        "The installation is not complete. Install DriveCraft again.",
                    ))
                    .font(regular(13.0))
                    .color(tk.text_dim),
                );
            });
        });
}

/// Puts a column of fixed width in the center of the available space.
fn centered(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    // Content that is higher than the window (a small screen, a large
    // display scale, an open sign-in form) scrolls.
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        let avail = ui.available_rect_before_wrap();
        // Measure the content height in a first pass, then center it.
        let id = ui.scope_id().with("centered-height");
        let height: f32 = ui.ctx().data(|d| d.get_temp(id)).unwrap_or(400.0);
        let top = avail.top() + ((avail.height() - height) / 2.0).max(24.0);
        let rect = Rect::from_min_size(
            pos2(avail.center().x - width / 2.0, top),
            vec2(width, avail.height()),
        );
        // `scope_builder` allocates the content in the scroll area, so the
        // scroll area knows its height.
        let used = ui
            .scope_builder(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(Layout::top_down(Align::Center)),
                |child| {
                    child.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                    add(child);
                    child.min_rect().height()
                },
            )
            .inner;
        ui.add_space(24.0);
        if (used - height).abs() > 1.0 {
            ui.ctx().data_mut(|d| d.insert_temp(id, used));
            ui.ctx().request_repaint();
        }
    });
}
