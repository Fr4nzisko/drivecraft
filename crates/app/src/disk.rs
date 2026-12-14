//! The Storage page: the whole disk by category, as System Settings shows it,
//! with a list of the folders and files of each category, and the OneDrive
//! accounts (`storage.rs`). The numbers come from `drivecraft_core::disk`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use drivecraft_core::Command;
use drivecraft_core::disk::{Entry, Kind, Report, Sum};
use drivecraft_core::finder::Mode;
use drivecraft_core::i18n::{disk_bytes, integer, t, tf, tn};
use drivecraft_core::snapshot::is_junk;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Label, Layout, Rect, RichText,
    ScrollArea, Sense, Stroke, Ui, pos2, vec2,
};

use crate::storage::{self, Key, text};
use crate::theme::{RADIUS, Tokens, icon_font, medium, regular, semibold};
use crate::widgets::{self, card, card_title, page_header, primary, secondary};
use crate::{App, icons, open_in_file_manager, open_url, reveal};

/// What the Storage page shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    Disk,
    Category(Kind),
    /// A folder of a category.
    Folder(Kind, PathBuf),
    Largest,
}

/// The column, and true for the smallest first.
#[derive(Clone, Copy)]
pub struct Sort(Column, bool);

impl Default for Sort {
    fn default() -> Self {
        Sort(Column::Space, false)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Name,
    Space,
    Length,
    Modified,
}

#[derive(Default)]
pub struct DiskView {
    /// The user switched the analysis on. Off, DriveCraft reads no sizes and
    /// keeps none.
    pub on: bool,
    pub report: Option<Arc<Report>>,
    /// The files that the running analysis read.
    pub progress: Option<u64>,
    /// The space that macOS frees by itself when a program needs it.
    pub purgeable: u64,
    pub view: View,
    /// The folder on screen. None while the engine reads it.
    pub list: Option<(PathBuf, Result<Vec<Entry>, String>)>,
    asked: Option<PathBuf>,
    pub sort: Sort,
}

/// A smaller part is not worth a recommendation.
const WORTH: u64 = 100_000_000;

const KINDS: [Kind; 10] = [
    Kind::Applications,
    Kind::Documents,
    Kind::Downloads,
    Kind::Photos,
    Kind::OneDrive,
    Kind::Developer,
    Kind::Trash,
    Kind::Other,
    Kind::System,
    Kind::MacOs,
];

struct Look<'a> {
    name: &'a str,
    icon: &'static str,
    color: Color32,
    about: &'static str,
}

fn look(kind: Kind) -> Look<'static> {
    let (name, icon, color, about) = match kind {
        Kind::Applications => (
            t("Applications"),
            icons::LAYOUT_GRID,
            0xff9230,
            t("The apps of this computer."),
        ),
        Kind::Documents => (
            t("Documents"),
            icons::FILE_TEXT,
            0xff4245,
            t("The Desktop and Documents folders, and the files of iCloud Drive."),
        ),
        Kind::Downloads => (
            t("Downloads"),
            icons::DOWNLOAD,
            0x00c0e8,
            t("The Downloads folder."),
        ),
        Kind::Photos => (
            t("Photos"),
            icons::IMAGE,
            0xff375f,
            t("The Pictures folder, with the library of Photos."),
        ),
        Kind::OneDrive => (
            "OneDrive",
            icons::CLOUD,
            0x3c91ff,
            t("The files of your OneDrive accounts that are on this computer."),
        ),
        Kind::Developer => (
            t("Developer"),
            icons::HAMMER,
            0x30d158,
            t("Xcode, Homebrew, and the packages of developer tools."),
        ),
        Kind::Trash => (
            t("Trash"),
            icons::TRASH,
            0xffd600,
            t("Deleted files. They use space until you empty the Trash."),
        ),
        Kind::Other => (
            t("Other files"),
            icons::FOLDER,
            0xbf5af2,
            t("Your other folders, for example Movies, Music, and projects."),
        ),
        Kind::System => (
            t("System Data"),
            icons::ELLIPSIS,
            0x9a9aa2,
            t("Caches, logs, settings, and the data of apps and of macOS."),
        ),
        Kind::MacOs => (
            "macOS",
            icons::LAPTOP,
            0x6c6c74,
            t("The operating system. You cannot remove it."),
        ),
    };
    let [_, r, g, b] = u32::to_be_bytes(color);
    Look {
        name,
        icon,
        color: Color32::from_rgb(r, g, b),
        about,
    }
}

impl DiskView {
    /// A new report: the folder on screen needs its new sizes.
    pub fn set_report(&mut self, report: Arc<Report>) {
        self.report = Some(report);
        self.progress = None;
        self.reload();
    }

    pub fn reload(&mut self) {
        self.asked = None;
    }

    /// Asks for the folder on screen.
    pub fn poll(&mut self, send: impl Fn(Command)) {
        if let View::Folder(_, path) = &self.view
            && self.asked.as_ref() != Some(path)
        {
            self.asked = Some(path.clone());
            send(Command::ListFolder(path.clone()));
        }
    }

    fn start(&mut self, send: &impl Fn(Command)) {
        self.on = true;
        self.progress = Some(0);
        send(Command::AnalyzeDisk);
    }
}

/// Stops all work of the analysis and forgets its numbers.
pub fn hide(app: &mut App) {
    // The numbers go first: the engine then gives the memory back. The space
    // of the accounts stays: it does not come from the analysis.
    app.disk = DiskView::default();
    app.local.confirm = None;
    app.engine.send(Command::CloseAnalysis);
}

/// The disk as macOS shows it: total, used, and available. The available
/// space has the files that macOS removes when a program needs space.
fn numbers(app: &App) -> Option<(u64, u64, u64)> {
    let disk = app.local.disk.filter(|d| d.total > 0)?;
    let free = (disk.free + app.disk.purgeable).min(disk.total);
    Some((disk.total, disk.total - free, free))
}

/// The space of the account folders now. The report can be older.
fn accounts_now(app: &App) -> Option<u64> {
    let accounts = app.accounts().iter().filter(|a| a.provider == "onedrive");
    accounts.map(|a| app.local.of(a).map(|u| u.bytes)).sum()
}

/// The folders of the accounts in the report.
fn accounts_then(app: &App, report: &Report) -> Sum {
    let mut sum = Sum::default();
    for r in &report.roots {
        if r.kind == Kind::OneDrive && app.local.area_of(&r.path).is_some() {
            sum.add(r.sum);
        }
    }
    sum
}

/// The space of each category, the largest first. System Data also has what
/// no analysis can see: snapshots, and the folders that macOS protects.
fn sizes(app: &App, report: &Report) -> Vec<(Kind, u64)> {
    let used = numbers(app).map_or(0, |(_, used, _)| used);
    let mut sizes: Vec<(Kind, u64)> = KINDS
        .iter()
        .map(|k| (*k, report.kinds.get(k).map_or(0, |s| s.bytes)))
        .collect();
    if let Some(now) = accounts_now(app) {
        let then = accounts_then(app, report).bytes;
        for (kind, size) in &mut sizes {
            if *kind == Kind::OneDrive {
                *size = size.saturating_sub(then) + now;
            }
        }
    }
    let rest: u64 = sizes
        .iter()
        .filter(|(k, _)| *k != Kind::System)
        .map(|(_, s)| s)
        .sum();
    for (kind, size) in &mut sizes {
        if *kind == Kind::System {
            *size = (*size).max(used.saturating_sub(rest));
        }
    }
    sizes.retain(|(_, s)| *s > 0);
    sizes.sort_by_key(|a| std::cmp::Reverse(a.1));
    sizes
}

/// Opens a category. One with a single folder shows the folder at once.
fn category(app: &App, kind: Kind) -> View {
    let Some(report) = &app.disk.report else {
        return View::Disk;
    };
    let mut roots = report.roots.iter().filter(|r| r.kind == kind);
    match (roots.next(), roots.next()) {
        (Some(root), None) if kind != Kind::OneDrive && kind != Kind::System => {
            View::Folder(kind, root.path.clone())
        }
        _ => View::Category(kind),
    }
}

pub fn page(app: &mut App, ui: &mut Ui) {
    let engine = app.engine.tx.clone();
    let send = move |c| {
        let _ = engine.send(c);
    };
    app.disk.poll(&send);
    let name;
    let (title, about) = match &app.disk.view {
        View::Disk => (
            t("Storage"),
            t("What uses the disk of this computer.").to_string(),
        ),
        View::Category(kind) => (look(*kind).name, look(*kind).about.to_string()),
        View::Folder(_, path) => {
            name = name_of(path);
            (name.as_str(), path.to_string_lossy().into_owned())
        }
        View::Largest => (
            t("Largest files"),
            t("The files that use most space on the disk.").to_string(),
        ),
    };
    let busy = app.disk.progress.is_some();
    let (mut refresh, mut open, mut close) = (false, false, false);
    if app.disk.view != View::Disk {
        back_row(app, ui);
    }
    page_header(ui, title, &about, |ui| {
        if app.disk.on {
            close = secondary(ui, true, t("Hide analysis")).clicked();
        } else {
            open = primary(ui, true, t("Analyze disk space")).clicked();
        }
        if app.disk.report.is_some() && !busy {
            refresh = widgets::icon_button(ui, icons::REFRESH, t("Analyze again")).clicked();
        }
    });
    if refresh {
        app.disk.start(&send);
        app.local.refresh();
        send(Command::RefreshAbout);
    }
    if open {
        app.disk.start(&send);
    }
    if close {
        return hide(app);
    }
    if !app.disk.on {
        ScrollArea::vertical()
            .id_salt("accounts")
            .auto_shrink(false)
            .show(ui, |ui| {
                for account in app.accounts().to_vec() {
                    storage::account_card(app, ui, &account);
                    ui.add_space(14.0);
                }
                first_card(ui);
            });
        return;
    }
    match app.disk.view.clone() {
        View::Disk => {
            ScrollArea::vertical()
                .id_salt("disk")
                .auto_shrink(false)
                .show(ui, |ui| overview(app, ui));
        }
        View::Category(Kind::OneDrive) => {
            ScrollArea::vertical()
                .id_salt("onedrive")
                .auto_shrink(false)
                .show(ui, |ui| onedrive(app, ui));
        }
        View::Category(kind) => {
            ScrollArea::vertical()
                .id_salt("category")
                .auto_shrink(false)
                .show(ui, |ui| parts(app, ui, kind));
        }
        View::Folder(_, path) => folder(app, ui, &path),
        View::Largest => {
            let files = app.disk.report.as_ref().map(|r| r.largest.clone());
            table(app, ui, files.unwrap_or_default(), true);
        }
    }
}

/// The way back: each folder above, up to the category.
fn back_row(app: &mut App, ui: &mut Ui) {
    let mut next = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let faint = Tokens::of(ui).text_faint;
        let mut step = |ui: &mut Ui, label: &str, view: View| {
            if widgets::link(ui, label).clicked() {
                next = Some(view);
            }
            ui.label(
                RichText::new(icons::CHEVRON_RIGHT)
                    .font(icon_font(12.0))
                    .color(faint),
            );
        };
        step(ui, t("Storage"), View::Disk);
        if let View::Folder(kind, path) = &app.disk.view {
            let view = category(app, *kind);
            if view != app.disk.view {
                step(ui, look(*kind).name, view.clone());
            }
            let roots = app.disk.report.iter().flat_map(|r| &r.roots);
            let root = roots
                .filter(|r| r.kind == *kind && path.starts_with(&r.path))
                .max_by_key(|r| r.path.components().count());
            let above: Vec<&Path> = path
                .ancestors()
                .skip(1)
                .take_while(|p| root.is_some_and(|r| p.starts_with(&r.path)))
                .collect();
            for p in above.into_iter().rev() {
                let here = View::Folder(*kind, p.to_path_buf());
                if here != view {
                    step(ui, &name_of(p), here);
                }
            }
        }
    });
    ui.add_space(4.0);
    if let Some(view) = next {
        app.disk.view = view;
    }
}

fn name_of(path: &Path) -> String {
    match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => path.to_string_lossy().into_owned(),
    }
}

// ---------------------------------------------------------------- the disk

fn overview(app: &mut App, ui: &mut Ui) {
    if disk_card(app, ui) {
        // Without an earlier result, there is nothing to show.
        if app.disk.report.is_none() {
            return hide(app);
        }
        app.engine.send(Command::StopAnalysis);
    }
    ui.add_space(14.0);
    let Some(report) = app.disk.report.clone() else {
        return;
    };
    recommendations(app, ui, &report);
    let mut next = None;
    card(ui, |ui| {
        for (i, (kind, size)) in sizes(app, &report).into_iter().enumerate() {
            if i > 0 {
                widgets::separator(ui);
            }
            let look = look(kind);
            let files = report.kinds.get(&kind).map_or(0, |s| s.files);
            let about = match files {
                0 => look.about.to_string(),
                n => format!("{} · {}", files_text(n), look.about),
            };
            let opens = kind != Kind::MacOs;
            if row(ui, &look, &about, &disk_bytes(size), opens) {
                next = Some(category(app, kind));
            }
        }
    });
    if !report.unreadable.is_empty() && cfg!(target_os = "macos") {
        ui.add_space(14.0);
        access_card(ui, &report);
    }
    // The other providers have no category of their own.
    for account in app.accounts().to_vec() {
        if account.provider != "onedrive" {
            ui.add_space(14.0);
            storage::account_card(app, ui, &account);
        }
    }
    if let Some(view) = next {
        app.disk.view = view;
    }
}

fn files_text(n: u64) -> String {
    drivecraft_core::i18n::tnf(
        n as usize,
        "{count} file",
        "{count} files",
        &[("count", &integer(n))],
    )
}

/// Returns true when the user cancels the analysis that runs.
fn disk_card(app: &App, ui: &mut Ui) -> bool {
    let mut stop = false;
    let tk = Tokens::of(ui);
    card(ui, |ui| {
        let Some((total, used, free)) = numbers(app) else {
            card_title(ui, icons::HARD_DRIVE, t("Disk of this computer"), None);
            text(ui, t("Reading the disk…"), regular(12.5), tk.text_dim);
            return;
        };
        widgets::text_and_actions(
            ui,
            Align::Center,
            |ui| card_title(ui, icons::HARD_DRIVE, t("Disk of this computer"), None),
            |ui, ()| {
                let line = tf(
                    "{used} of {total} used",
                    &[("used", &disk_bytes(used)), ("total", &disk_bytes(total))],
                );
                ui.label(RichText::new(line).font(regular(13.0)).color(tk.text_dim));
            },
        );
        ui.add_space(8.0);
        let parts: Vec<(Color32, &str, u64)> = match &app.disk.report {
            Some(report) => sizes(app, report)
                .into_iter()
                .map(|(k, size)| (look(k).color, look(k).name, size))
                .collect(),
            None => vec![(look(Kind::System).color, t("Used"), used)],
        };
        bar(ui, &parts, total, free);
        ui.add_space(8.0);
        legends(ui, &parts);
        if app.disk.purgeable > WORTH {
            ui.add_space(4.0);
            let line = tf(
                "{size} of the available space has files that macOS removes when a program needs space.",
                &[("size", &disk_bytes(app.disk.purgeable))],
            );
            ui.label(RichText::new(line).font(regular(11.5)).color(tk.text_faint));
        }
        if let Some(files) = app.disk.progress {
            ui.add_space(8.0);
            widgets::text_and_actions(
                ui,
                Align::Center,
                |ui| {
                    let line = tn(
                        files as usize,
                        "Reading the sizes… {n} file",
                        "Reading the sizes… {n} files",
                    );
                    ui.label(RichText::new(line).font(regular(12.5)).color(tk.text_dim));
                    widgets::progress(ui, None);
                },
                |ui, ()| {
                    if secondary(ui, true, t("Cancel")).clicked() {
                        stop = true;
                    }
                },
            );
        } else if let Some(report) = &app.disk.report {
            ui.add_space(4.0);
            let line = tf("Last analysis: {time}", &[("time", &date(report.at, true))]);
            ui.label(RichText::new(line).font(regular(11.5)).color(tk.text_faint));
        }
    });
    stop
}

/// The bar of macOS: one color for each category, then the available space
/// with its size in the bar.
fn bar(ui: &mut Ui, parts: &[(Color32, &str, u64)], total: u64, free: u64) {
    let tk = Tokens::of(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let round = CornerRadius::same(5);
    let empty = if tk.dark { tk.field_border } else { tk.pressed };
    ui.painter().rect_filled(rect, round, empty);
    // The parts can be a little larger than the used space: macOS counts
    // the files that it can remove as available.
    let used: u64 = parts.iter().map(|p| p.2).sum();
    let space = rect.width() * (1.0 - free as f32 / total as f32);
    let mut x = rect.left();
    for (color, name, size) in parts {
        let width = space * (*size as f32 / used.max(1) as f32);
        // A thinner part would only be a line.
        if width < 1.5 {
            continue;
        }
        let end = (x + width).min(rect.right());
        let part = Rect::from_min_max(pos2(x, rect.top()), pos2(end - 1.0, rect.bottom()));
        let round = if x == rect.left() {
            CornerRadius {
                nw: 5,
                sw: 5,
                ne: 0,
                se: 0,
            }
        } else {
            CornerRadius::ZERO
        };
        ui.painter().rect_filled(part, round, *color);
        ui.interact(part, ui.scope_id().with(("part", name)), Sense::hover())
            .on_hover_text(format!("{name}: {}", disk_bytes(*size)));
        x = end;
    }
    let rest = Rect::from_min_max(pos2(x, rect.top()), rect.max);
    let label = ui
        .painter()
        .layout_no_wrap(disk_bytes(free), medium(12.5), tk.text);
    if rest.width() > label.size().x + 12.0 {
        let at = rest.center() - label.size() / 2.0;
        ui.painter().galley(at, label, tk.text);
    }
}

/// The names of the colors. Each one stays in one line.
fn legends(ui: &mut Ui, parts: &[(Color32, &str, u64)]) {
    let tk = Tokens::of(ui);
    let width = ui.available_width();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(14.0, 6.0);
        for (color, name, _) in parts {
            let label = ui
                .painter()
                .layout_no_wrap(name.to_string(), regular(12.0), tk.text_dim);
            let size = vec2((label.size().x + 16.0).min(width), 16.0);
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            let dot = pos2(rect.left() + 5.0, rect.center().y);
            ui.painter().circle_filled(dot, 5.0, *color);
            let at = pos2(rect.left() + 16.0, rect.center().y - label.size().y / 2.0);
            ui.painter().galley(at, label, tk.text_dim);
        }
    });
}

/// Before the first analysis: what it does, because macOS can ask questions.
fn first_card(ui: &mut Ui) {
    let tk = Tokens::of(ui);
    card(ui, |ui| {
        card_title(ui, icons::SEARCH, t("See what uses the space"), None);
        ui.label(
            RichText::new(t(
                "DriveCraft reads the names and sizes of the files on this computer. It opens no \
                 file, downloads nothing, and sends nothing. macOS can ask if DriveCraft can read \
                 some folders, for example Documents or Photos. You can refuse: the size of such \
                 a folder is then in System Data.",
            ))
            .font(regular(12.5))
            .color(tk.text_dim),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(t(
                "The analysis runs only when you start it. Hide it to stop all its work and to \
                 free its memory. The sync does not need it.",
            ))
            .font(regular(12.5))
            .color(tk.text_dim),
        );
    });
}

/// A row that opens something: a colored icon, two lines, and a size.
fn row(ui: &mut Ui, look: &Look<'_>, about: &str, value: &str, opens: bool) -> bool {
    let tk = Tokens::of(ui);
    let sense = if opens {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), sense);
    resp.widget_info(|| {
        let label = format!("{}: {value}", look.name);
        egui::WidgetInfo::labeled(egui::Role::Button, opens, label)
    });
    if opens && resp.hovered() {
        ui.painter().rect_filled(
            rect.expand2(vec2(8.0, 2.0)),
            CornerRadius::same(RADIUS),
            tk.hover,
        );
    }
    let tile = Rect::from_center_size(pos2(rect.left() + 16.0, rect.center().y), vec2(30.0, 30.0));
    ui.painter()
        .rect_filled(tile, CornerRadius::same(7), look.color);
    ui.painter().text(
        tile.center(),
        Align2::CENTER_CENTER,
        look.icon,
        icon_font(16.0),
        Color32::WHITE,
    );
    let mut right = rect.right();
    if opens {
        ui.painter().text(
            pos2(right, rect.center().y),
            Align2::RIGHT_CENTER,
            icons::CHEVRON_RIGHT,
            icon_font(14.0),
            tk.text_faint,
        );
    }
    right -= 24.0;
    let value = ui
        .painter()
        .text(
            pos2(right, rect.center().y),
            Align2::RIGHT_CENTER,
            value,
            semibold(13.5),
            tk.text,
        )
        .left();
    let lines = Rect::from_min_max(
        pos2(rect.left() + 44.0, rect.top() + 5.0),
        pos2(value - 12.0, rect.bottom()),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(lines)
            .layout(Layout::top_down(Align::Min)),
    );
    child.spacing_mut().item_spacing.y = 1.0;
    for (line, font, color) in [
        (look.name, medium(13.5), tk.text),
        (about, regular(11.5), tk.text_faint),
    ] {
        child.add(
            Label::new(RichText::new(line).font(font).color(color))
                .selectable(false)
                .truncate(),
        );
    }
    if opens {
        resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
    } else {
        false
    }
}

/// What the button of a recommendation does.
enum Action {
    View(View),
    OpenFolder(PathBuf),
}

/// What the user can do for more space, with a button for each.
fn recommendations(app: &mut App, ui: &mut Ui, report: &Report) {
    let free = storage::free_now(app);
    let trash = report.kinds.get(&Kind::Trash).map_or(0, |s| s.bytes);
    let trash_path = report.roots.iter().find(|r| r.kind == Kind::Trash);
    let data = report.related.iter().find(|r| is_microsoft(&r.path));
    let mut next = None;
    let mut rows: Vec<(String, &str, &str, Action)> = Vec::new();
    if free > 0 {
        rows.push((
            tf("OneDrive copies: {size}", &[("size", &disk_bytes(free))]),
            t("You can remove these copies from this computer. The files stay in OneDrive."),
            t("Select"),
            Action::View(View::Category(Kind::OneDrive)),
        ));
    }
    if trash > WORTH
        && let Some(root) = trash_path
    {
        let path = root.path.clone();
        rows.push((
            tf("Trash: {size}", &[("size", &disk_bytes(trash))]),
            t("Look at the files first. Then empty the Trash in Finder."),
            t("Open"),
            Action::OpenFolder(path),
        ));
    }
    if let Some(data) = data.filter(|d| d.sum.bytes > WORTH) {
        let path = data.path.clone();
        rows.push((
            tf(
                "Data of the Microsoft OneDrive app: {size}",
                &[("size", &disk_bytes(data.sum.bytes))],
            ),
            t("macOS counts it in System Data. It is not your files."),
            t("View"),
            Action::View(View::Folder(Kind::System, path)),
        ));
    }
    rows.push((
        t("Largest files").to_string(),
        t("The files that use most space on the disk."),
        t("View"),
        Action::View(View::Largest),
    ));
    let tk = Tokens::of(ui);
    card(ui, |ui| {
        card_title(ui, icons::INFO, t("Recommendations"), None);
        for (title, about, button, action) in rows {
            widgets::separator(ui);
            widgets::text_and_actions(
                ui,
                Align::Center,
                |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(RichText::new(&title).font(medium(13.0)).color(tk.text));
                    ui.label(RichText::new(about).font(regular(12.0)).color(tk.text_dim));
                },
                |ui, ()| {
                    let button = secondary(ui, true, button);
                    button.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, true, &title)
                    });
                    if button.clicked() {
                        match action {
                            Action::View(view) => next = Some(view),
                            Action::OpenFolder(path) => open_in_file_manager(&path),
                        }
                    }
                },
            );
        }
    });
    ui.add_space(14.0);
    if let Some(view) = next {
        app.disk.view = view;
    }
}

fn is_microsoft(path: &Path) -> bool {
    let name = name_of(path).to_lowercase();
    name.contains("microsoft") || name.starts_with("ubf8t346g9") || name == "onedrive"
}

/// The folders that macOS protects. Only the user can allow them.
fn access_card(ui: &mut Ui, report: &Report) {
    let tk = Tokens::of(ui);
    card(ui, |ui| {
        widgets::text_and_actions(
            ui,
            Align::Center,
            |ui| {
                let n = report.unreadable.len();
                let title = tn(n, "macOS protects {n} folder", "macOS protects {n} folders");
                ui.label(RichText::new(title).font(medium(13.0)).color(tk.text))
                    .on_hover_text(paths(&report.unreadable));
                if report.unreadable.iter().any(|p| p.ends_with(".Trash")) {
                    let line = t("The Trash is one of them, so its size is not in the list.");
                    ui.label(RichText::new(line).font(regular(12.0)).color(tk.text));
                }
                ui.label(
                    RichText::new(t(
                        "Their size is in System Data. To see what is in them, switch on \
                         DriveCraft in Full Disk Access, then analyze again.",
                    ))
                    .font(regular(12.0))
                    .color(tk.text_dim),
                );
            },
            |ui, ()| {
                if secondary(ui, true, t("Open System Settings")).clicked() {
                    open_url(
                        "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles",
                    );
                }
            },
        );
    });
}

fn paths(paths: &[PathBuf]) -> String {
    let lines: Vec<_> = paths.iter().take(20).map(|p| p.to_string_lossy()).collect();
    lines.join("\n")
}

// ---------------------------------------------------------------- categories

/// The folders of a category that has more than one.
fn parts(app: &mut App, ui: &mut Ui, kind: Kind) {
    let Some(report) = app.disk.report.clone() else {
        return;
    };
    let mut next = None;
    let size = sizes(app, &report)
        .into_iter()
        .find(|(k, _)| *k == kind)
        .map_or(0, |(_, s)| s);
    let known = report.kinds.get(&kind).map_or(0, |s| s.bytes);
    let related: u64 = report.related.iter().map(|r| r.sum.bytes).sum();
    if kind == Kind::System && related > 0 {
        related_card(app, ui, &report, &mut next);
        ui.add_space(14.0);
    }
    card(ui, |ui| {
        let roots = report.roots.iter().filter(|r| r.kind == kind);
        for (i, root) in roots.filter(|r| r.sum.bytes > 0).enumerate() {
            if i > 0 {
                widgets::separator(ui);
            }
            // A volume of macOS has only a name.
            let folder = root.path.is_absolute();
            let name = match folder {
                true => name_of(&root.path),
                false => t("Memory on the disk (swap)").to_string(),
            };
            let about = match folder {
                true => root.path.to_string_lossy().into_owned(),
                false => t("macOS manages it.").to_string(),
            };
            let look = Look {
                name: &name,
                icon: if folder {
                    icons::FOLDER
                } else {
                    icons::HARD_DRIVE
                },
                ..look(kind)
            };
            if row(ui, &look, &about, &disk_bytes(root.sum.bytes), folder) {
                next = Some(View::Folder(kind, root.path.clone()));
            }
        }
        if size > known + WORTH / 10 {
            widgets::separator(ui);
            let look = Look {
                name: t("Not identified"),
                icon: icons::INFO,
                ..look(kind)
            };
            let about = t("Snapshots of Time Machine, and folders that DriveCraft cannot read.");
            row(ui, &look, about, &disk_bytes(size - known), false);
        }
    });
    if let Some(view) = next {
        app.disk.view = view;
    }
}

/// The app data of the OneDrive apps, and their caches, logs, and temporary
/// files.
fn related_sizes(report: &Report) -> (u64, u64) {
    let all: u64 = report.related.iter().map(|r| r.sum.bytes).sum();
    let cache = report.related.iter().map(|r| r.cache).sum();
    (all.saturating_sub(cache), cache)
}

/// The data of the OneDrive apps that macOS counts in System Data.
fn related_card(app: &App, ui: &mut Ui, report: &Report, next: &mut Option<View>) {
    let tk = Tokens::of(ui);
    let (data, cache) = related_sizes(report);
    let system = sizes(app, report)
        .into_iter()
        .find(|(k, _)| *k == Kind::System)
        .map_or(0, |(_, s)| s);
    card(ui, |ui| {
        card_title(ui, icons::DATABASE, t("OneDrive in System Data"), None);
        ui.label(
            RichText::new(tf(
                "{size} of the {system} in System Data belongs to OneDrive apps: {data} of app \
                 data, and {cache} of caches and logs. The other data is not from OneDrive, or \
                 DriveCraft cannot identify it.",
                &[
                    ("size", &disk_bytes(data + cache)),
                    ("system", &disk_bytes(system)),
                    ("data", &disk_bytes(data)),
                    ("cache", &disk_bytes(cache)),
                ],
            ))
            .font(regular(12.5))
            .color(tk.text_dim),
        );
        // Most of the folders are empty containers of macOS.
        for r in report.related.iter().filter(|r| r.sum.bytes >= 1_000_000) {
            widgets::separator(ui);
            let name = name_of(&r.path);
            let look = Look {
                name: &name,
                icon: if r.cache == r.sum.bytes {
                    icons::REFRESH
                } else {
                    icons::DATABASE
                },
                ..look(Kind::System)
            };
            let what = match (r.cache == r.sum.bytes, is_microsoft(&r.path)) {
                (true, _) => t("Cache or logs"),
                (_, true) => t("Data of the Microsoft OneDrive app"),
                _ => t("Data of DriveCraft"),
            };
            let about = format!("{what} · {}", r.path.to_string_lossy());
            if row(ui, &look, &about, &disk_bytes(r.sum.bytes), true) {
                *next = Some(View::Folder(Kind::System, r.path.clone()));
            }
        }
    });
}

fn onedrive(app: &mut App, ui: &mut Ui) {
    let Some(report) = app.disk.report.clone() else {
        return;
    };
    let tk = Tokens::of(ui);
    let mut next = None;
    let then = accounts_then(app, &report);
    let here = accounts_now(app).unwrap_or(then.bytes);
    let mut old = Sum::default();
    let others: Vec<_> = report
        .roots
        .iter()
        .filter(|r| r.kind == Kind::OneDrive && app.local.area_of(&r.path).is_none())
        .filter(|r| r.sum.bytes > 0)
        .collect();
    others.iter().for_each(|r| old.add(r.sum));
    let (data, cache) = related_sizes(&report);
    card(ui, |ui| {
        card_title(ui, icons::CLOUD, t("OneDrive on this computer"), None);
        ui.add_space(4.0);
        let more = if then.online_folders > 0 { "+" } else { "" };
        let online = tf(
            "{count} files, {size} online. They use no space here.",
            &[
                ("count", &format!("{}{more}", integer(then.online))),
                ("size", &format!("{}{more}", disk_bytes(then.online_length))),
            ],
        );
        for (name, about, size) in [
            (
                t("Downloaded files"),
                t("You can remove these copies. The files stay in OneDrive."),
                here,
            ),
            (t("Files on demand"), online.as_str(), 0),
            (
                t("Old OneDrive folders"),
                t("Folders of an earlier OneDrive app. DriveCraft does not sync them."),
                old.bytes,
            ),
            (
                t("App data"),
                t("Databases and settings. macOS counts them in System Data."),
                data,
            ),
            (
                t("Caches and logs"),
                t("Temporary data. macOS counts it in System Data."),
                cache,
            ),
        ] {
            widgets::separator(ui);
            widgets::text_and_actions(
                ui,
                Align::Center,
                |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(RichText::new(name).font(medium(13.0)).color(tk.text));
                    ui.label(RichText::new(about).font(regular(12.0)).color(tk.text_dim));
                },
                |ui, ()| {
                    ui.label(
                        RichText::new(disk_bytes(size))
                            .font(semibold(13.5))
                            .color(tk.text),
                    );
                },
            );
        }
    });
    for account in app.accounts().to_vec() {
        if account.provider == "onedrive" {
            ui.add_space(14.0);
            storage::account_card(app, ui, &account);
        }
    }
    if !others.is_empty() {
        ui.add_space(14.0);
        card(ui, |ui| {
            card_title(ui, icons::FOLDER, t("Old OneDrive folders"), None);
            for r in others {
                widgets::separator(ui);
                let name = name_of(&r.path);
                let look = Look {
                    name: &name,
                    icon: icons::FOLDER,
                    ..look(Kind::OneDrive)
                };
                let about = format!("{} · {}", files_text(r.sum.files), r.path.to_string_lossy());
                if row(ui, &look, &about, &disk_bytes(r.sum.bytes), true) {
                    next = Some(View::Folder(Kind::OneDrive, r.path.clone()));
                }
            }
        });
    }
    if report.related.iter().any(|r| r.sum.bytes >= 1_000_000) {
        ui.add_space(14.0);
        related_card(app, ui, &report, &mut next);
    }
    if let Some(view) = next {
        app.disk.view = view;
    }
}

// ---------------------------------------------------------------- the explorer

fn folder(app: &mut App, ui: &mut Ui, path: &Path) {
    let tk = Tokens::of(ui);
    match &app.disk.list {
        Some((shown, Ok(list))) if shown == path => {
            let list = list.clone();
            table(app, ui, list, false);
        }
        Some((shown, Err(e))) if shown == path => {
            let error = tf(
                "DriveCraft cannot read this folder: {error}",
                &[("error", e)],
            );
            ui.label(RichText::new(error).font(regular(13.0)).color(tk.danger));
        }
        _ => {
            ui.add(egui::Spinner::new());
        }
    }
}

/// An entry with what DriveCraft knows about its account.
struct Line {
    entry: Entry,
    /// The account and the path in it, for a file on demand.
    item: Option<(String, String)>,
    status: &'static str,
    can_free: bool,
}

fn line(app: &App, mut entry: Entry) -> Line {
    let item = app
        .local
        .area_of(&entry.path)
        .filter(|(_, p)| !p.is_empty());
    let Some((account, path)) = item else {
        let status = match entry.online {
            true => t("Online only"),
            false => t("On this computer"),
        };
        return Line {
            entry,
            item: None,
            status,
            can_free: false,
        };
    };
    // The local use is newer than the report.
    if entry.is_dir && !entry.online {
        let used = app.local.folder(&account, &path);
        entry.bytes = Some(used.map_or(0, |u| u.bytes));
    }
    // A system file is never online, so its copy must stay.
    if is_junk(&name_of(&entry.path)) {
        return Line {
            entry,
            item: None,
            status: t("On this computer"),
            can_free: false,
        };
    }
    let here = entry.bytes.unwrap_or(0) > 0;
    let keep = app.local.mode(app, &account, &path) == Mode::Keep;
    let status = match (here, keep) {
        (true, true) => t("Always keep"),
        (true, false) if entry.online_files > 0 => t("Partly downloaded"),
        (true, false) => t("Downloaded"),
        (false, _) => t("Online only"),
    };
    Line {
        entry,
        item: Some((account, path)),
        status,
        can_free: here,
    }
}

fn date(seconds: i64, time: bool) -> String {
    let format = if time { "%Y-%m-%d %H:%M" } else { "%Y-%m-%d" };
    jiff::Timestamp::from_second(seconds).map_or_else(
        |_| String::new(),
        |at| {
            at.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime(format)
                .to_string()
        },
    )
}

const ROW: f32 = 44.0;
/// The widths of the columns after the name: the space, the length, the
/// date, the status, and the buttons.
const WIDTHS: [f32; 5] = [86.0, 86.0, 88.0, 116.0, 72.0];

/// The files and folders, with a click on a column to sort.
fn table(app: &mut App, ui: &mut Ui, entries: Vec<Entry>, with_path: bool) {
    let tk = Tokens::of(ui);
    let mut lines: Vec<Line> = entries.into_iter().map(|e| line(app, e)).collect();
    let Sort(column, up) = app.disk.sort;
    lines.sort_by(|a, b| {
        let (a, b) = (&a.entry, &b.entry);
        let name = || {
            name_of(&a.path)
                .to_lowercase()
                .cmp(&name_of(&b.path).to_lowercase())
        };
        let order = match column {
            Column::Name => name(),
            Column::Space => a.bytes.cmp(&b.bytes),
            Column::Length => a.length.cmp(&b.length),
            Column::Modified => a.modified.cmp(&b.modified),
        };
        if up { order } else { order.reverse() }.then_with(name)
    });
    // A small window has no space for all columns.
    let wide = ui.available_width() > 640.0;
    let shown = [true, wide, wide, true, true];

    if let Some((account, true, path)) = app.local.confirm.clone()
        && lines
            .iter()
            .any(|l| l.item.as_ref() == Some(&(account.clone(), path.clone())))
    {
        card(ui, |ui| storage::confirm_item(app, ui, &account, &path));
        ui.add_space(10.0);
    }
    if lines.is_empty() {
        ui.label(
            RichText::new(t("This folder is empty, or its files are only online."))
                .font(regular(13.0))
                .color(tk.text_dim),
        );
        return;
    }

    let cells = |rect: Rect| -> (Rect, [Rect; 5]) {
        let mut right = rect.right() - 6.0;
        let mut cells = [Rect::NOTHING; 5];
        for i in (0..5).rev().filter(|i| shown[*i]) {
            let left = right - WIDTHS[i];
            cells[i] = Rect::from_min_max(pos2(left, rect.top()), pos2(right, rect.bottom()));
            right = left;
        }
        let name = Rect::from_min_max(
            pos2(rect.left() + 10.0, rect.top()),
            pos2(right - 8.0, rect.bottom()),
        );
        (name, cells)
    };

    let (header, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let (name, columns) = cells(header);
    for (rect, label, this) in [
        (name, t("Name"), Some(Column::Name)),
        (columns[0], t("On disk"), Some(Column::Space)),
        (columns[1], t("File size"), Some(Column::Length)),
        (columns[2], t("Modified"), Some(Column::Modified)),
        (columns[3], t("Status"), None),
    ] {
        if rect.width() <= 0.0 || rect == Rect::NOTHING {
            continue;
        }
        let active = this == Some(column);
        let arrow = match (active, up) {
            (true, true) => " ↑",
            (true, false) => " ↓",
            _ => "",
        };
        let color = if active { tk.text } else { tk.text_dim };
        let (at, align) = if this == Some(Column::Name) {
            (rect.left_center(), Align2::LEFT_CENTER)
        } else if this.is_none() {
            (rect.left_center() + vec2(14.0, 0.0), Align2::LEFT_CENTER)
        } else {
            (rect.right_center(), Align2::RIGHT_CENTER)
        };
        ui.painter()
            .text(at, align, format!("{label}{arrow}"), medium(11.5), color);
        let Some(this) = this else { continue };
        let resp = ui.interact(rect, ui.scope_id().with(("sort", label)), Sense::click());
        resp.widget_info(|| {
            let label = tf("Sort by: {column}", &[("column", label)]);
            egui::WidgetInfo::labeled(egui::Role::Button, true, label)
        });
        if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            // The largest, the newest, and the letter A come first.
            app.disk.sort = match active {
                true => Sort(this, !up),
                false => Sort(this, this == Column::Name),
            };
        }
    }
    ui.painter().hline(
        header.x_range(),
        header.bottom(),
        Stroke::new(1.0, tk.separator),
    );

    let mut next = None;
    ScrollArea::vertical()
        .id_salt(("files", app.disk.view == View::Largest))
        .auto_shrink(false)
        .show_rows(ui, ROW, lines.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for l in &lines[range] {
                let e = &l.entry;
                let opens = e.is_dir && !e.online;
                let sense = if opens {
                    Sense::click()
                } else {
                    Sense::hover()
                };
                let size = vec2(ui.available_width(), ROW);
                let (rect, resp) = ui.allocate_exact_size(size, sense);
                let file = name_of(&e.path);
                resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, opens, &file));
                if resp.hovered() || resp.contains_pointer() {
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(RADIUS), tk.hover);
                }
                let (name, columns) = cells(rect);
                ui.painter().text(
                    pos2(name.left(), name.center().y),
                    Align2::LEFT_CENTER,
                    if e.is_dir { icons::FOLDER } else { icons::FILE },
                    icon_font(16.0),
                    if e.online { tk.text_faint } else { tk.icon },
                );
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(name.with_min_x(name.left() + 26.0).shrink2(vec2(0.0, 5.0)))
                        .layout(Layout::top_down(Align::Min)),
                );
                child.spacing_mut().item_spacing.y = 0.0;
                let path = e.path.to_string_lossy();
                let line = |text: &str, font, color| {
                    Label::new(RichText::new(text).font(font).color(color))
                        .selectable(false)
                        .truncate()
                };
                let number = |n: Option<u64>| match n {
                    Some(n) => disk_bytes(n),
                    None if e.online => "–".into(),
                    None => t("< 1 MB").to_string(),
                };
                child.add(line(&file, medium(13.0), tk.text));
                let faint = (regular(11.0), tk.text_faint);
                if wide {
                    let second = match with_path {
                        true => e.path.parent().unwrap_or(&e.path).to_string_lossy(),
                        false => path.clone(),
                    };
                    widgets::path_label(&mut child, &second, faint.0, faint.1);
                } else {
                    // The columns that have no space.
                    let second = format!("{} · {}", number(e.length), date(e.modified, false));
                    child
                        .add(line(&second, faint.0, faint.1))
                        .on_hover_text(&*path);
                }

                let cell = |i: usize, value: String, font, color| {
                    if shown[i] {
                        ui.painter().text(
                            columns[i].right_center(),
                            Align2::RIGHT_CENTER,
                            value,
                            font,
                            color,
                        );
                    }
                };
                cell(0, number(e.bytes), semibold(12.5), tk.text);
                cell(1, number(e.length), regular(12.0), tk.text_dim);
                cell(2, date(e.modified, false), regular(12.0), tk.text_dim);
                ui.painter().text(
                    columns[3].left_center() + vec2(14.0, 0.0),
                    Align2::LEFT_CENTER,
                    l.status,
                    regular(12.0),
                    if l.can_free { tk.accent } else { tk.text_dim },
                );
                let mut buttons = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(columns[4])
                        .layout(Layout::right_to_left(Align::Center)),
                );
                buttons.spacing_mut().item_spacing.x = 2.0;
                let tip = tf("Show {name} in Finder", &[("name", &file)]);
                if widgets::icon_button(&mut buttons, icons::FOLDER_OPEN, &tip).clicked() {
                    reveal(&e.path);
                }
                if let Some((account, path)) = l.item.as_ref().filter(|_| l.can_free) {
                    let key: Key = (account.clone(), true, path.clone());
                    if app.local.is_freeing(&key) {
                        buttons.add(egui::Spinner::new().size(16.0));
                    } else {
                        let tip = tf("Free up the space of {name}", &[("name", &file)]);
                        if widgets::icon_button(&mut buttons, icons::CLOUD, &tip).clicked() {
                            app.local.confirm = Some(key);
                        }
                    }
                }
                if opens && resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    next = Some(e.path.clone());
                }
            }
        });
    if let Some(path) = next
        && let View::Folder(kind, _) = app.disk.view
    {
        app.disk.view = View::Folder(kind, path);
    }
}
