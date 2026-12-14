//! The panel of the macOS menu bar: the status of the sync, the accounts, the
//! last files, the running and waiting tasks, and the speed limits.
//!
//! This file draws the panel from a copy of the state (`View`) and returns
//! what the user clicked (`Action`). It has no sync logic. The window of the
//! panel is in panel_window.rs.

use std::collections::HashMap;
use std::sync::Arc;

use drivecraft_core::i18n::{bytes, t, tf, tn};
use drivecraft_core::{Account, ChangeKind, Command, FolderSize, HistoryEntry, Traffic};
use eframe::egui::{
    self, Align, Align2, CornerRadius, CursorIcon, Frame, Key, Layout, Margin, Rect, RichText,
    ScrollArea, Sense, Stroke, Ui, vec2,
};

use crate::pages::{self, StatusWords};
use crate::theme::{RADIUS, RADIUS_LG, Tokens, icon_font, medium, regular, semibold};
use crate::widgets::{self, primary, secondary};
use crate::{App, Page, Status, Syncing, icons};

/// The size of the panel, in points.
pub const SIZE: egui::Vec2 = vec2(360.0, 620.0);

const KB: u64 = 1024;
/// A lower limit would also block the requests that list the folders.
const LOWEST_LIMIT: u64 = 16;
const HIGHEST_LIMIT: u64 = 10 * KB * KB;

/// The state of the engine that only the panel shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    /// The ids of the accounts that wait for their sync.
    pub queue: Vec<String>,
    pub traffic: Traffic,
    pub history: Arc<[HistoryEntry]>,
}

/// The row of one account.
#[derive(Clone, PartialEq)]
struct AccountRow {
    id: String,
    name: String,
    status: Status,
    /// A few words for the status, and the full text for the hover.
    words: String,
    details: String,
    /// The space online: used, total.
    storage: Option<(u64, u64)>,
}

impl AccountRow {
    fn new(app: &App, account: &Account) -> AccountRow {
        let id = &account.id;
        let status = app.account_status(id);
        let details = pages::status_text(app, id, &status);
        let words = match &status {
            Status::Syncing { .. } => t("Syncing…"),
            Status::Error(_) => t("Sync problem"),
            Status::SignIn => t("Sign in again"),
            Status::ChooseFolders => t("Choose your folders"),
            Status::OnDemand => t("On demand"),
            Status::Stopped => t("Not synced"),
            Status::UpToDate if app.facts.queue.contains(id) => t("Waiting"),
            Status::UpToDate if app.last_sync.contains_key(id) => t("Up to date"),
            Status::Starting | Status::Paused | Status::UpToDate => &details,
        };
        AccountRow {
            id: id.clone(),
            name: account.name.clone(),
            words: words.to_string(),
            details,
            status,
            storage: app.storage.get(id).copied(),
        }
    }
}

/// All that the panel shows.
#[derive(Clone, PartialEq)]
pub struct View {
    status: Status,
    words: StatusWords,
    syncing: Vec<Syncing>,
    paused: bool,
    facts: Facts,
    accounts: Vec<Account>,
    rows: Vec<AccountRow>,
    /// The folders that sync, by account, with their files on this computer.
    folders: HashMap<String, Arc<[FolderSize]>>,
    /// The account names by id.
    names: HashMap<String, String>,
    /// The limits in bytes per second: upload, download. 0 is no limit.
    limits: (u64, u64),
}

impl View {
    pub fn new(app: &App) -> View {
        let (status, words) = match &app.fatal {
            Some(error) => (
                Status::Error(error.clone()),
                StatusWords {
                    about: None,
                    title: t("DriveCraft cannot start").into(),
                    subtitle: error.clone(),
                },
            ),
            None => {
                let status = app.status();
                let words = pages::status_words(app, &status);
                (status, words)
            }
        };
        View {
            status,
            words,
            syncing: app.syncing.clone(),
            paused: app.paused,
            facts: app.facts.clone(),
            accounts: app.accounts().to_vec(),
            rows: app
                .accounts()
                .iter()
                .map(|a| AccountRow::new(app, a))
                .collect(),
            folders: app.sync_folders.clone(),
            names: pages::account_names(app),
            limits: app
                .settings
                .as_ref()
                .map_or((0, 0), |s| (s.upload_limit, s.download_limit)),
        }
    }

    fn name(&self, account: &str) -> String {
        self.names
            .get(account)
            .cloned()
            .unwrap_or_else(|| account.to_string())
    }

    /// No account, and the engine is ready: the user must sign in.
    fn needs_account(&self) -> bool {
        self.names.is_empty() && self.status == Status::UpToDate
    }
}

/// What the user wants.
#[derive(Debug)]
pub enum Action {
    Send(Command),
    /// Opens the window of DriveCraft, on a page or where it was.
    Window(Option<Page>),
    /// Opens the window on an account.
    Account(String),
    /// Opens the folder of an account in Finder.
    AccountFolder(String),
    ChooseFolders(String),
    SignInAgain(String),
    OpenFolder,
    Close,
    Quit,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Files,
    Folders,
    Limits,
}

/// One speed limit in the form. `kb` stays when the limit is off.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Limit {
    on: bool,
    kb: u64,
}

impl Limit {
    fn new(bytes: u64) -> Limit {
        Limit {
            on: bytes > 0,
            kb: if bytes > 0 { bytes.div_ceil(KB) } else { KB },
        }
    }

    fn bytes(self) -> u64 {
        if self.on { self.kb * KB } else { 0 }
    }
}

/// The limits in the form. The engine answers a change with new settings, so
/// for a moment the form is ahead of them.
struct LimitsForm {
    /// Upload, download.
    limits: [Limit; 2],
    /// The change that the engine did not save yet.
    sent: Option<(u64, u64)>,
}

impl LimitsForm {
    fn new(saved: (u64, u64)) -> LimitsForm {
        LimitsForm {
            limits: [Limit::new(saved.0), Limit::new(saved.1)],
            sent: None,
        }
    }

    /// The engine saved the change. Only this form changes the limits, so the
    /// form needs no other update.
    fn follow(&mut self, saved: (u64, u64)) {
        if self.sent == Some(saved) {
            self.sent = None;
        }
    }

    /// The change to send, if the form differs from the saved limits.
    fn change(&mut self, saved: (u64, u64)) -> Option<(u64, u64)> {
        let wanted = (self.limits[0].bytes(), self.limits[1].bytes());
        if wanted == saved || self.sent == Some(wanted) {
            return None;
        }
        self.sent = Some(wanted);
        Some(wanted)
    }
}

/// The state of the panel itself. It stays while the panel is closed.
#[derive(Default)]
pub struct Local {
    pub tab: Tab,
    folders: pages::FolderRows,
    limits: Option<LimitsForm>,
}

/// Draws the panel in the whole area of `ui`.
pub fn show(ui: &mut Ui, view: &View, local: &mut Local) -> Vec<Action> {
    let tk = Tokens::of(ui);
    let mut actions = Vec::new();
    let menu_open = egui::Popup::is_any_open(ui.ctx());
    let rect = ui.max_rect();
    // The window is transparent: this frame makes its rounded corners.
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_LG),
        tk.chrome,
        Stroke::new(1.0, tk.card_border),
        egui::StrokeKind::Inside,
    );
    let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink(14.0)));
    let ui = &mut ui;
    header(ui, view, &mut actions);
    ui.add_space(6.0);
    status_card(ui, view, &mut actions);
    if !view.needs_account() {
        // The status card tells all about an account that is alone.
        if view.rows.len() > 1 {
            accounts(ui, view, &mut actions);
        }
        ui.add_space(2.0);
        speeds(ui, &view.facts.traffic);
        ui.add_space(2.0);
        tabs(ui, &mut local.tab);
    }
    let footer = 36.0;
    let body = Rect::from_min_max(
        ui.cursor().min,
        egui::pos2(rect.right() - 14.0, rect.bottom() - 14.0 - footer),
    );
    if !view.needs_account() {
        ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
            ui.set_clip_rect(body.expand2(vec2(2.0, 0.0)));
            ScrollArea::vertical()
                .id_salt(local.tab as u8)
                .auto_shrink(false)
                .show(ui, |ui| match local.tab {
                    Tab::Files => files(ui, view),
                    Tab::Folders => folders(ui, view, local, &mut actions),
                    Tab::Limits => limits(ui, view, local, &mut actions),
                });
        });
    }
    let line = body.bottom() + 1.0;
    ui.painter()
        .hline(rect.x_range(), line, Stroke::new(1.0, tk.card_border));
    let bottom = Rect::from_min_max(
        egui::pos2(body.left(), body.bottom() + 9.0),
        rect.shrink(14.0).max,
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(bottom), |ui| {
        bottom_row(ui, view, &mut actions);
    });
    // Escape closes an open menu first.
    if !menu_open && ui.input(|i| i.key_pressed(Key::Escape)) {
        actions.push(Action::Close);
    }
    actions
}

fn header(ui: &mut Ui, view: &View, actions: &mut Vec<Action>) {
    let tk = Tokens::of(ui);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(icons::CLOUD)
                .font(icon_font(20.0))
                .color(tk.accent),
        );
        ui.label(
            RichText::new("DriveCraft")
                .font(semibold(15.0))
                .color(tk.text),
        );
        if !view.needs_account() {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if widgets::icon_button(ui, icons::FOLDER_OPEN, t("Open DriveCraft folder"))
                    .clicked()
                {
                    actions.push(Action::OpenFolder);
                }
            });
        }
    });
}

/// A card with less padding than the cards of the window.
fn small_card(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let tk = Tokens::of(ui);
    Frame::new()
        .fill(tk.card)
        .stroke(Stroke::new(1.0, tk.card_border))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

/// The status, with the buttons for it.
fn status_card(ui: &mut Ui, view: &View, actions: &mut Vec<Action>) {
    let tk = Tokens::of(ui);
    if view.needs_account() {
        small_card(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(70.0);
                widgets::icon_circle(ui, icons::CLOUD, 72.0, tk.accent, tk.accent_soft);
                ui.add_space(10.0);
                ui.label(
                    RichText::new(t("Sign in to start"))
                        .font(semibold(17.0))
                        .color(tk.text),
                );
                ui.label(
                    RichText::new(t(
                        "Sign in to your cloud storage to sync its files with this computer.",
                    ))
                    .font(regular(13.0))
                    .color(tk.text_dim),
                );
                ui.add_space(10.0);
                if primary(ui, true, t("Sign in")).clicked() {
                    actions.push(Action::Window(None));
                }
                ui.add_space(70.0);
            });
        });
        return;
    }
    let (icon, fg, bg) = pages::status_look(tk, &view.status);
    small_card(ui, |ui| {
        ui.horizontal_top(|ui| {
            if view.syncing.is_empty() {
                widgets::icon_circle(ui, icon, 38.0, fg, bg);
            } else {
                let circle = widgets::icon_circle(ui, "", 38.0, fg, bg).rect;
                let spinner = Rect::from_center_size(circle.center(), vec2(18.0, 18.0));
                egui::Spinner::new()
                    .size(18.0)
                    .color(fg)
                    .paint_at(ui, spinner);
            }
            ui.add_space(2.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let line = |ui: &mut Ui, text: RichText| {
                    ui.add(egui::Label::new(text).truncate());
                };
                line(
                    ui,
                    RichText::new(&view.words.title)
                        .font(semibold(14.0))
                        .color(tk.text),
                );
                // An error is long. Two lines, and the full text on hover.
                let mut job = egui::text::LayoutJob::simple(
                    view.words.subtitle.clone(),
                    regular(12.0),
                    tk.text_dim,
                    ui.available_width(),
                );
                job.wrap.max_rows = 2;
                ui.label(job).on_hover_text(&view.words.subtitle);
            });
        });
        if let Some(s) = view.syncing.first() {
            ui.add_space(4.0);
            // One bar cannot show the progress of more than one sync.
            widgets::progress(ui, s.fraction.filter(|_| view.syncing.len() == 1));
            if let Some(folder) = view.syncing.iter().find_map(pages::reading_folder) {
                ui.horizontal(|ui| {
                    ui.set_min_height(18.0);
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let icon = RichText::new(icons::FOLDER).font(icon_font(13.0));
                    ui.label(icon.color(tk.accent));
                    widgets::path_label(ui, folder, regular(12.0), tk.text_dim);
                });
            }
        }
        // On demand, nothing syncs, so the card has no button.
        let idle = matches!(view.status, Status::Starting | Status::OnDemand);
        if !idle || view.paused {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| buttons(ui, view, actions));
        }
    });
}

/// The accounts, with the status and the space online of each one. A click
/// opens the account in the window. The list scrolls after some rows, so that
/// the tabs keep their space.
fn accounts(ui: &mut Ui, view: &View, actions: &mut Vec<Action>) {
    const ROW: f32 = 42.0;
    /// Half a row shows that there are more.
    const VISIBLE: f32 = 3.5;
    ui.add_space(2.0);
    ScrollArea::vertical()
        .id_salt("accounts")
        .max_height(ROW * VISIBLE)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for row in &view.rows {
                account_row(ui, row, ROW, actions);
            }
        });
}

fn account_row(ui: &mut Ui, row: &AccountRow, height: f32, actions: &mut Vec<Action>) {
    let tk = Tokens::of(ui);
    let size = vec2(ui.available_width(), height);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let label = format!("{}: {}", t("Open the account"), row.name);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));
    let folder = Rect::from_center_size(
        egui::pos2(rect.right() - 18.0, rect.center().y),
        vec2(28.0, 28.0),
    );
    let button = ui.interact(folder, resp.id.with("folder"), Sense::click());
    let label = format!("{}: {}", t("Open folder"), row.name);
    button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));

    let p = ui.painter();
    let corners = CornerRadius::same(RADIUS);
    if resp.hovered() || button.hovered() {
        p.rect_filled(rect, corners, tk.hover);
    }
    if button.hovered() {
        p.rect_filled(folder, corners, tk.pressed);
    }
    p.text(
        folder.center(),
        Align2::CENTER_CENTER,
        icons::FOLDER_OPEN,
        icon_font(15.0),
        tk.icon,
    );
    let dot = egui::pos2(rect.left() + 12.0, rect.center().y);
    p.circle_filled(dot, 4.0, pages::status_color(tk, &row.status));

    let mut line = row.words.clone();
    if let Some((used, total)) = row.storage {
        let used = bytes(used);
        let total = bytes(total);
        let space = tf("{used} of {total}", &[("used", &used), ("total", &total)]);
        line = format!("{line} · {space}");
    }
    let left = rect.left() + 28.0;
    let width = folder.left() - 6.0 - left;
    for (y, text, font, color) in [
        (-8.0, &row.name, medium(12.5), tk.text),
        (8.5, &line, regular(11.5), tk.text_dim),
    ] {
        let mut job = egui::text::LayoutJob::simple_singleline(text.clone(), font, color);
        job.wrap = egui::text::TextWrapping::truncate_at_width(width);
        let galley = p.layout_job(job);
        let top = rect.center().y + y - galley.size().y / 2.0;
        p.galley(egui::pos2(left, top), galley, color);
    }

    let button = button
        .on_hover_text(t("Open folder"))
        .on_hover_cursor(CursorIcon::PointingHand);
    let resp = resp
        .on_hover_text(&row.details)
        .on_hover_cursor(CursorIcon::PointingHand);
    if button.clicked() {
        actions.push(Action::AccountFolder(row.id.clone()));
    } else if resp.clicked() {
        actions.push(Action::Account(row.id.clone()));
    }
}

fn buttons(ui: &mut Ui, view: &View, actions: &mut Vec<Action>) {
    let with_icon = |icon: &str, text: &str| format!("{icon}  {text}");
    if !view.syncing.is_empty() {
        let stopping = view.syncing.iter().all(|s| s.stopping);
        let on = !stopping;
        // rclone can need some seconds to stop. The user does not wait.
        if stopping && view.paused {
            if primary(ui, true, &with_icon(icons::PLAY, t("Resume"))).clicked() {
                actions.push(Action::Send(Command::Resume));
            }
            return;
        }
        if secondary(ui, on, &with_icon(icons::PAUSE, t("Pause"))).clicked() {
            actions.push(Action::Send(Command::Pause));
        }
        if secondary(ui, on, &with_icon(icons::SQUARE, t("Stop"))).clicked() {
            actions.push(Action::Send(Command::StopSync));
        }
        return;
    }
    match (&view.status, &view.words.about) {
        (Status::SignIn, Some(id)) => {
            if primary(ui, true, t("Sign in again")).clicked() {
                actions.push(Action::SignInAgain(id.clone()));
            }
        }
        (Status::ChooseFolders, Some(id)) => {
            let text = with_icon(icons::FOLDER, t("Choose folders"));
            if primary(ui, true, &text).clicked() {
                actions.push(Action::ChooseFolders(id.clone()));
            }
        }
        (Status::Starting | Status::OnDemand, _) => {}
        (Status::Error(_), None) => {
            if primary(ui, true, t("Open DriveCraft")).clicked() {
                actions.push(Action::Window(None));
            }
        }
        _ if !view.paused => {
            let text = with_icon(icons::REFRESH, t("Sync now"));
            if primary(ui, true, &text).clicked() {
                actions.push(Action::Send(Command::SyncNow));
            }
        }
        _ => {}
    }
    if view.paused {
        if primary(ui, true, &with_icon(icons::PLAY, t("Resume"))).clicked() {
            actions.push(Action::Send(Command::Resume));
        }
    } else if !matches!(view.status, Status::Starting)
        && view.words.about.is_none()
        && matches!(view.status, Status::UpToDate | Status::Stopped)
        && secondary(ui, true, &with_icon(icons::PAUSE, t("Pause"))).clicked()
    {
        actions.push(Action::Send(Command::Pause));
    }
}

/// A speed, for example "1.5 MB/s".
fn speed(bytes_per_second: u64) -> String {
    tf("{size}/s", &[("size", &bytes(bytes_per_second))])
}

/// The speed of each direction. The volume shows on hover.
fn speeds(ui: &mut Ui, traffic: &Traffic) {
    let tk = Tokens::of(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
    let directions = [
        (
            icons::ARROW_UP,
            t("Upload"),
            traffic.upload_speed,
            traffic.uploaded,
            traffic.total_uploaded,
        ),
        (
            icons::ARROW_DOWN,
            t("Download"),
            traffic.download_speed,
            traffic.downloaded,
            traffic.total_downloaded,
        ),
    ];
    let half = vec2(rect.width() / 2.0, rect.height());
    for (i, (icon, label, now, sync, total)) in directions.into_iter().enumerate() {
        let cell = Rect::from_min_size(rect.min + vec2(half.x * i as f32, 0.0), half);
        let text = format!("{icon}  {}", speed(now));
        let color = if now > 0 { tk.accent_text } else { tk.text_dim };
        let volume = tf(
            "{size} · {total} in total",
            &[("size", &bytes(sync)), ("total", &bytes(total))],
        );
        ui.put(
            cell,
            egui::Label::new(widgets::mixed(&text, medium(12.0), color)).truncate(),
        )
        .on_hover_text(format!(
            "{label}: {volume}\n{}",
            t("The last sync, and all syncs since DriveCraft started.")
        ));
    }
}

/// The tabs, with the same width for each one.
fn tabs(ui: &mut Ui, selected: &mut Tab) {
    let tk = Tokens::of(ui);
    let items = [
        (Tab::Files, t("Files")),
        (Tab::Folders, t("Folders")),
        (Tab::Limits, t("Limits")),
    ];
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(RADIUS), tk.field);
    let width = rect.width() / items.len() as f32;
    for (i, (tab, label)) in items.into_iter().enumerate() {
        let cell = Rect::from_min_size(
            rect.min + vec2(width * i as f32, 0.0),
            vec2(width, rect.height()),
        )
        .shrink(3.0);
        let on = *selected == tab;
        let resp = ui.interact(cell, ui.scope_id().with(("tab", i)), Sense::click());
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, on, label));
        let p = ui.painter().with_clip_rect(cell);
        if on || resp.hovered() {
            let fill = if on { tk.card } else { tk.hover };
            p.rect_filled(cell, CornerRadius::same(RADIUS - 2), fill);
        }
        p.text(
            cell.center(),
            Align2::CENTER_CENTER,
            label,
            medium(12.5),
            if on { tk.text } else { tk.text_dim },
        );
        if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            *selected = tab;
        }
    }
}

fn note(ui: &mut Ui, text: &str) {
    let tk = Tokens::of(ui);
    ui.add_space(8.0);
    ui.label(RichText::new(text).font(regular(12.5)).color(tk.text_faint));
}

fn heading(ui: &mut Ui, text: &str) {
    let tk = Tokens::of(ui);
    ui.add_space(6.0);
    ui.label(RichText::new(text).font(medium(12.0)).color(tk.text_dim));
}

// ---------------------------------------------------------------- files

/// The time of a history entry: only the hour for today, else the date too.
fn when(time: i64, now: &jiff::ZonedDateTime) -> String {
    let Ok(at) = jiff::Timestamp::from_second(time) else {
        return String::new();
    };
    let at = jiff::ZonedDateTime::new(at, now.time_zone().clone());
    let format = if at.date() == now.date() {
        "%H:%M"
    } else {
        "%Y-%m-%d %H:%M"
    };
    at.strftime(format).to_string()
}

fn files(ui: &mut Ui, view: &View) {
    running(ui, view);
    if view.facts.history.is_empty() {
        note(ui, t("DriveCraft did not sync a file yet."));
        return;
    }
    if !view.syncing.is_empty() || !view.facts.queue.is_empty() {
        heading(ui, t("Recent activity"));
        ui.add_space(2.0);
    }
    let now = jiff::ZonedDateTime::now();
    // Only the rows on screen: the list has up to 200 files.
    let row = 46.0;
    ui.spacing_mut().item_spacing.y = 0.0;
    let top = ui.cursor().top();
    let clip = ui.clip_rect();
    let count = view.facts.history.len();
    let first = (((clip.top() - top) / row).floor().max(0.0) as usize).min(count);
    let last = (((clip.bottom() - top) / row).ceil().max(0.0) as usize).min(count);
    ui.add_space(first as f32 * row);
    for entry in &view.facts.history[first..last] {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), row), Sense::hover());
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
            file_row(ui, view, entry, &now);
        });
    }
    ui.add_space((count - last) as f32 * row);
}

fn file_row(ui: &mut Ui, view: &View, entry: &HistoryEntry, now: &jiff::ZonedDateTime) {
    let tk = Tokens::of(ui);
    let (icon, color, done) = pages::change_look(tk, entry.kind);
    let (folder, name) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
    let account = view.name(&entry.account);
    let account = (view.names.len() > 1).then_some(account.as_str());
    let (line, line_color, mark, mark_color, state) = match &entry.error {
        None => (
            pages::place(done, account, folder),
            tk.text_faint,
            icons::CIRCLE_CHECK,
            tk.success,
            t("Synced"),
        ),
        Some(error) => {
            let what = match entry.kind {
                ChangeKind::Downloaded => t("Download failed"),
                _ => t("Upload failed"),
            };
            (
                tf("{action}: {error}", &[("action", what), ("error", error)]),
                tk.danger,
                icons::TRIANGLE_ALERT,
                tk.danger,
                t("Not synced"),
            )
        }
    };
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(RichText::new(mark).font(icon_font(13.0)).color(mark_color))
            .on_hover_text(state);
        ui.label(
            RichText::new(when(entry.time, now))
                .font(regular(11.5))
                .color(tk.text_faint),
        );
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(RichText::new(icon).font(icon_font(15.0)).color(color));
            ui.vertical(|ui| {
                ui.add_space(6.0);
                ui.spacing_mut().item_spacing.y = 1.0;
                let font = medium(12.5);
                ui.add(egui::Label::new(RichText::new(name).font(font).color(tk.text)).truncate())
                    .on_hover_text(&entry.path);
                let text = RichText::new(&line).font(regular(11.5)).color(line_color);
                ui.add(egui::Label::new(text).truncate())
                    .on_hover_text(&line);
            });
        });
    });
}

/// The files that DriveCraft compares or copies now, and what waits.
fn running(ui: &mut Ui, view: &View) {
    let tk = Tokens::of(ui);
    let busy = |s: &&Syncing| !s.current.is_empty() || !s.reading.is_empty();
    if view.syncing.iter().any(|s| busy(&s)) {
        heading(ui, t("Running"));
    }
    for s in view.syncing.iter().filter(busy) {
        if view.syncing.len() > 1 {
            let name = view.name(&s.account);
            note(ui, &tf("The sync of {name}", &[("name", &name)]));
        }
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            if s.current.is_empty() {
                for path in &s.reading {
                    pages::reading_row(ui, path);
                }
            }
            for transfer in &s.current {
                pages::transfer_row(ui, transfer);
            }
        });
    }
    let waiting: u64 = view.syncing.iter().map(|s| s.waiting).sum();
    if waiting > 0 || !view.facts.queue.is_empty() {
        heading(ui, t("Waiting"));
        let mut line = |icon: &str, text: String| {
            ui.horizontal(|ui| {
                ui.set_min_height(22.0);
                ui.label(RichText::new(icon).font(icon_font(14.0)).color(tk.icon));
                let text = RichText::new(text).font(regular(12.5)).color(tk.text);
                ui.add(egui::Label::new(text).truncate());
            });
        };
        if waiting > 0 {
            let text = tn(waiting as usize, "{n} file waits", "{n} files wait");
            line(icons::LIST, text);
        }
        for id in &view.facts.queue {
            let name = view.name(id);
            line(icons::CLOUD, tf("The sync of {name}", &[("name", &name)]));
        }
    }
}

// ---------------------------------------------------------------- folders

/// The folders that sync. The user can switch off each one.
fn folders(ui: &mut Ui, view: &View, local: &mut Local, actions: &mut Vec<Action>) {
    let known = |a: &&Account| view.folders.get(&a.id).is_some_and(|f| !f.is_empty());
    if !view.accounts.iter().any(|a| known(&a)) {
        note(ui, t("The folders show here when a sync starts."));
        return;
    }
    for account in view.accounts.iter().filter(known) {
        if view.accounts.len() > 1 {
            heading(ui, &view.name(&account.id));
        }
        let sync = view.syncing.iter().find(|s| s.account == account.id);
        let list = pages::FolderList {
            account,
            folders: &view.folders[&account.id],
            reading: sync.and_then(pages::reading_folder),
            small: true,
        };
        ui.spacing_mut().item_spacing.y = 3.0;
        let commands = list.show(ui, &mut local.folders);
        actions.extend(commands.into_iter().map(Action::Send));
    }
}

// ---------------------------------------------------------------- limits

fn limits(ui: &mut Ui, view: &View, local: &mut Local, actions: &mut Vec<Action>) {
    let tk = Tokens::of(ui);
    let form = local
        .limits
        .get_or_insert_with(|| LimitsForm::new(view.limits));
    form.follow(view.limits);
    let mut editing = false;
    for (i, (limit, label)) in form
        .limits
        .iter_mut()
        .zip([t("Limit the upload speed"), t("Limit the download speed")])
        .enumerate()
    {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.set_min_height(30.0);
            let (rect, _) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::hover());
            let id = ui.scope_id().with(("limit", i));
            if widgets::toggle_at(ui, rect, id, limit.on, true, label).clicked() {
                limit.on = !limit.on;
            }
            // The value takes its space first; a long label wraps.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let value = limit.on.then(|| {
                    ui.label(
                        RichText::new(t("KB/s"))
                            .font(regular(12.0))
                            .color(tk.text_dim),
                    );
                    let value = egui::DragValue::new(&mut limit.kb)
                        .range(LOWEST_LIMIT..=HIGHEST_LIMIT)
                        .speed(16.0)
                        .update_while_editing(false);
                    ui.add(value)
                });
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let text = RichText::new(label).font(medium(12.5)).color(tk.text);
                    let label = ui.add(egui::Label::new(text).wrap()).id;
                    if let Some(value) = value {
                        let value = value.labelled_by(label);
                        editing |= value.dragged() || value.has_focus();
                    }
                });
            });
        });
    }
    note(
        ui,
        t("A change applies at once, also to the sync that runs. It applies to all accounts."),
    );
    if !editing && let Some((upload, download)) = form.change(view.limits) {
        actions.push(Action::Send(Command::SetLimits { upload, download }));
    }
}

// ---------------------------------------------------------------- footer

fn bottom_row(ui: &mut Ui, view: &View, actions: &mut Vec<Action>) {
    ui.horizontal(|ui| {
        if widgets::link(ui, t("Open DriveCraft")).clicked() {
            actions.push(Action::Window(None));
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let more = widgets::icon_button(ui, icons::ELLIPSIS, t("More"));
            egui::Popup::menu(&more)
                .align(egui::RectAlign::TOP_END)
                .show(|ui| {
                    let mut item = |label: &str, action: Action| {
                        if ui.button(label).clicked() {
                            actions.push(action);
                        }
                    };
                    if !view.needs_account() {
                        if view.paused {
                            item(t("Resume"), Action::Send(Command::Resume));
                        } else {
                            item(t("Pause"), Action::Send(Command::Pause));
                        }
                        item(t("Sync now"), Action::Send(Command::SyncNow));
                        item(t("Activity"), Action::Window(Some(Page::Activity)));
                        item(t("Settings"), Action::Window(Some(Page::Settings)));
                    }
                    item(t("Quit DriveCraft"), Action::Quit);
                });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_goes_to_the_engine_once() {
        let mut form = LimitsForm::new((0, 0));
        assert_eq!(form.change((0, 0)), None);
        form.limits[0].on = true;
        let first = (KB * KB, 0);
        assert_eq!(form.change((0, 0)), Some(first));
        // The engine did not answer yet.
        form.follow((0, 0));
        assert_eq!(form.change((0, 0)), None);
        // A second change before the first answer.
        form.limits[0].kb = 500;
        let second = (500 * KB, 0);
        assert_eq!(form.change((0, 0)), Some(second));
        form.follow(first);
        assert_eq!(form.change(first), None);
        form.follow(second);
        assert_eq!(form.change(second), None);
        // Off: no limit, and the value stays for the next time.
        form.limits[0].on = false;
        assert_eq!(form.change(second), Some((0, 0)));
        assert_eq!(form.limits[0].kb, 500);
    }

    #[test]
    fn a_saved_limit_is_at_least_one_kilobyte() {
        assert_eq!(Limit::new(300 * KB).bytes(), 300 * KB);
        assert_eq!(Limit::new(1).kb, 1);
        assert_eq!(Limit::new(0).bytes(), 0);
    }

    #[test]
    fn an_entry_of_today_shows_only_the_hour() {
        let now: jiff::ZonedDateTime = "2026-12-12T18:30:00[UTC]".parse().unwrap();
        let at = |text: &str| text.parse::<jiff::Timestamp>().unwrap().as_second();
        assert_eq!(when(at("2026-12-12T08:05:00Z"), &now), "08:05");
        assert_eq!(when(at("2026-12-11T23:59:00Z"), &now), "2026-12-11 23:59");
    }
}
