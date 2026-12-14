//! The pages with the files online, in the order of the OneDrive website:
//! Home, My files, Shared, Recycle bin, People, and Photos.
//!
//! A page asks the engine for its list only while it is on screen
//! (`Drive::want`), and the lists go when the window hides. So these pages use
//! no CPU time, no network, and almost no memory in the background. They never
//! download a file: macOS does that when the user opens one.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivecraft_core::browse::{CloudItem, Kind, View, supports};
use drivecraft_core::i18n::{self, t, tn};
use drivecraft_core::links::{Action, Target};
use drivecraft_core::settings::HiddenFile;
use drivecraft_core::{Account, Command};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Id, Layout, Rect, Response, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};

use crate::file_icons::{self, FileIcons};
use crate::theme::{RADIUS, Tokens, icon_font, medium, regular, semibold};
use crate::widgets::{self, card, list_card, secondary};
use crate::{App, ItemContent, Page, Status, icons, pages};

/// A list older than this is read again when its page shows.
const OLD: Duration = Duration::from_secs(5 * 60);
/// The shortest time between two reads after changes of the files.
const GAP: Duration = Duration::from_secs(15);
/// The recent files on Home before "Show more".
const FIRST: usize = 12;
const ROW: f32 = 52.0;
const PHOTO: f32 = 132.0;
/// The most pictures in memory, some screens of them.
const PICTURES: usize = 400;

/// The filters of Home. The last one is for all other types.
const KINDS: [Kind; 4] = [Kind::Word, Kind::Excel, Kind::PowerPoint, Kind::OneNote];

type Items = Arc<[CloudItem]>;

#[derive(Default)]
struct List {
    items: Option<Result<Items, String>>,
    loading: bool,
    read: Option<Instant>,
    /// Files changed since the last read.
    stale: bool,
    /// Read it again at once.
    again: bool,
}

enum Picture {
    Asked,
    Missing,
    Ready(egui::TextureHandle),
}

#[derive(Default)]
pub struct Drive {
    /// The account on the pages. None: the first one.
    account: Option<String>,
    lists: HashMap<(String, View), List>,
    /// The folder on My files. "" is the top folder.
    pub folder: String,
    /// The file that "Open folder" looks for on My files, by its path.
    marked: Option<String>,
    /// The list must still scroll to it.
    find_marked: bool,
    pub filter: String,
    /// The filter of Home: None, an index of `KINDS`, or its length for the
    /// other files.
    pub kind: Option<usize>,
    more: bool,
    /// Home shows the files that the user hid from "Recent".
    pub hidden: bool,
    pub shared_by_me: bool,
    /// The person whose items show on People.
    pub person: Option<String>,
    pictures: HashMap<String, Picture>,
    /// The items that go out of the recycle bin now.
    restoring: Vec<String>,
    icons: FileIcons,
    /// The files on demand of each account, from macOS.
    pub locations: HashMap<String, PathBuf>,
}

impl Drive {
    /// The pages show this account, without a filter.
    pub fn open(&mut self, account: String) {
        self.account = Some(account);
        self.folder.clear();
        self.filter.clear();
        self.kind = None;
        self.person = None;
        self.hidden = false;
    }

    /// The pages show this account. The places of the account before go.
    pub fn choose(&mut self, account: &str) {
        if self.account.as_deref() != Some(account) {
            self.open(account.into());
            self.marked = None;
        }
    }

    /// The answer of the engine.
    pub fn set(&mut self, account: String, view: View, result: Result<Vec<CloudItem>, String>) {
        let list = self.lists.entry((account, view)).or_default();
        list.loading = false;
        list.read = Some(Instant::now());
        // After an error, the last good list is still useful.
        if result.is_ok() || !matches!(list.items, Some(Ok(_))) {
            list.items = Some(result.map(Into::into));
        }
    }

    /// Files of an account changed. The pages on screen read them again.
    pub fn changed(&mut self, account: &str) {
        for ((a, _), list) in &mut self.lists {
            list.stale |= a == account;
        }
    }

    /// The lists are not correct any more.
    pub fn read_again(&mut self) {
        self.lists.values_mut().for_each(|l| l.again = true);
    }

    /// Gives the memory back while nobody sees the pages.
    pub fn forget(&mut self) {
        self.lists.clear();
        self.pictures.clear();
        // Their names must not show to the next person at this computer.
        self.hidden = false;
    }

    pub fn retain(&mut self, known: impl Fn(&str) -> bool) {
        self.lists.retain(|(a, _), _| known(a));
        self.locations.retain(|a, _| known(a));
        if self.account.as_deref().is_some_and(|a| !known(a)) {
            self.account = None;
            self.folder.clear();
            self.person = None;
        }
    }

    pub fn set_picture(&mut self, ctx: &egui::Context, id: String, data: Option<Vec<u8>>) {
        // The user left the page before the answer.
        if !self.pictures.contains_key(&id) {
            return;
        }
        let image = data.and_then(|d| image::load_from_memory(&d).ok());
        let picture = match image {
            Some(image) => {
                // Two pixels for each point of a tile are enough.
                let side = (PHOTO * 2.0) as u32;
                let image = match image.width().max(image.height()) > side * 2 {
                    true => image.thumbnail(side, side),
                    false => image,
                }
                .to_rgba8();
                let size = [image.width() as usize, image.height() as usize];
                let image = egui::ColorImage::from_rgba_unmultiplied(size, &image);
                Picture::Ready(ctx.load_texture("photo", image, egui::TextureOptions::LINEAR))
            }
            None => Picture::Missing,
        };
        self.pictures.insert(id, picture);
    }

    pub fn restored(&mut self, account: &str, id: &str, ok: bool) {
        self.restoring.retain(|r| r != id);
        if !ok {
            return;
        }
        if let Some(list) = self.lists.get_mut(&(account.to_string(), View::Bin))
            && let Some(Ok(items)) = &mut list.items
        {
            *items = items.iter().filter(|i| i.id != id).cloned().collect();
        }
        self.changed(account);
    }

    /// The list of a page on screen. It asks the engine when it has no list,
    /// or an old one.
    fn want(&mut self, ui: &Ui, account: &str, view: View, send: &dyn Fn(Command)) -> &List {
        let key = (account.to_string(), view);
        let list = self.lists.entry(key.clone()).or_default();
        let age = list.read.map(|r| r.elapsed());
        let due = match age {
            None => true,
            Some(age) => list.again || age >= OLD || (list.stale && age >= GAP),
        };
        if due && !list.loading {
            list.loading = true;
            list.stale = false;
            list.again = false;
            send(Command::ReadView {
                account: key.0,
                view: key.1,
            });
        } else if let Some(age) = age.filter(|age| list.stale && *age < GAP) {
            ui.ctx().request_repaint_after(GAP - age);
        }
        list
    }
}

/// What the user did with a row.
enum Act {
    Open(CloudItem),
    Web(CloudItem),
    /// Shows the file in its folder, in Finder.
    Folder(CloudItem),
    Restore(CloudItem),
    /// Hides the file from "Recent", or shows it there again.
    Hide(CloudItem),
    Unhide(CloudItem),
}

/// The text of the columns at the right of a list.
#[derive(Clone, Copy, PartialEq)]
enum Columns {
    /// The last change, and the size.
    Files,
    /// The time of the delete, the size, and a button.
    Bin { restore: bool },
}

/// The small buttons at the right of a row.
#[derive(Clone, Copy)]
struct Buttons {
    web: bool,
    folder: bool,
    /// Only on Recent: the file can hide, or show again.
    recent: Option<Recent>,
}

#[derive(Clone, Copy, PartialEq)]
enum Recent {
    Hide,
    Unhide,
}

/// The account that the sidebar selects.
pub fn current(app: &App) -> Option<Account> {
    let chosen = app.drive.account.as_deref();
    let accounts = app.accounts();
    accounts
        .iter()
        .find(|a| Some(a.id.as_str()) == chosen)
        // The first page is more useful with the files on demand.
        .or_else(|| accounts.iter().find(|a| a.in_finder))
        .or(accounts.first())
        .cloned()
}

fn list(
    app: &mut App,
    ui: &Ui,
    account: &str,
    view: View,
) -> (Option<Result<Items, String>>, bool) {
    let engine = &app.engine;
    let list = app.drive.want(ui, account, view, &|c| engine.send(c));
    (list.items.clone(), list.loading)
}

pub fn page(app: &mut App, ui: &mut Ui) {
    let Some(account) = current(app) else {
        return;
    };
    if app.page != Page::Photos {
        app.drive.pictures.clear();
    }
    top_bar(app, ui);
    ui.add_space(16.0);
    match app.page {
        Page::MyFiles => my_files(app, ui, &account),
        Page::Shared => shared(app, ui, &account),
        Page::Bin => bin(app, ui, &account),
        Page::People => people(app, ui, &account),
        Page::Photos => photos(app, ui, &account),
        _ => home(app, ui, &account),
    }
}

/// Opens a page, without the filter of the page before.
pub fn go(app: &mut App, page: Page) {
    app.drive.filter.clear();
    app.drive.folder.clear();
    app.drive.person = None;
    app.drive.marked = None;
    app.drive.hidden = false;
    app.page = page;
}

/// A click on an account in the sidebar: the page stays, with the files of
/// this account. An account without files on demand has no such pages, so its
/// own page opens.
pub fn select(app: &mut App, account: &Account) {
    app.drive.choose(&account.id);
    let page = match app.page {
        _ if !account.in_finder => Page::Account(account.id.clone()),
        Page::MyFiles | Page::Shared | Page::Bin | Page::People | Page::Photos => app.page.clone(),
        _ => Page::Home,
    };
    go(app, page);
}

// ---------------------------------------------------------------- parts

/// Photos or Files, the filter, and a new read.
fn top_bar(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    ui.horizontal(|ui| {
        let photos = app.page == Page::Photos;
        let tabs = [(icons::IMAGES, t("Photos")), (icons::FOLDER, t("Files"))];
        if let Some(i) = widgets::segmented(ui, &tabs, usize::from(!photos))
            && (i == 0) != photos
        {
            go(app, if i == 0 { Page::Photos } else { Page::Home });
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::icon_button(ui, icons::REFRESH, t("Read again")).clicked() {
                app.drive.read_again();
            }
            let width = ui.available_width().min(260.0);
            let hint = t("Filter by name or person");
            let field = egui::TextEdit::singleline(&mut app.drive.filter)
                .hint_text(RichText::new(hint).color(tk.text_faint))
                .desired_width(width - 16.0)
                .margin(vec2(8.0, 7.0));
            ui.add(field)
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, hint));
        });
    });
}

fn title(ui: &mut Ui, text: &str) {
    let tk = Tokens::of(ui);
    ui.label(RichText::new(text).font(semibold(22.0)).color(tk.text));
}

fn note(ui: &mut Ui, text: &str) {
    let tk = Tokens::of(ui);
    ui.label(RichText::new(text).font(regular(12.5)).color(tk.text_dim));
}

/// True when the name or a person has the text of the filter.
fn matches(item: &CloudItem, filter: &str) -> bool {
    let has = |text: &String| text.to_lowercase().contains(filter);
    filter.is_empty() || has(&item.name) || item.people.iter().any(has)
}

fn filtered(app: &App, items: &Items) -> Vec<CloudItem> {
    let filter = app.drive.filter.trim().to_lowercase();
    let found = items.iter().filter(|i| matches(i, &filter));
    found.cloned().collect()
}

/// The date of a row, as short as possible.
fn date(ms: i64) -> String {
    use jiff::ToSpan;
    let Ok(time) = jiff::Timestamp::from_millisecond(ms) else {
        return String::new();
    };
    if ms == 0 {
        return String::new();
    }
    let now = jiff::ZonedDateTime::now();
    let time = time.to_zoned_datetime(now.time_zone().clone());
    if time.date() == now.date() {
        return time.strftime("%H:%M").to_string();
    }
    if now.date().checked_sub(1.day()).ok() == Some(time.date()) {
        return t("Yesterday").into();
    }
    time.strftime("%Y-%m-%d").to_string()
}

fn size(item: &CloudItem) -> String {
    item.size.map(i18n::bytes).unwrap_or_default()
}

/// The folder of an item, for the second line of its row.
fn folder_of(item: &CloudItem) -> String {
    match item.path.rsplit_once('/') {
        None if item.path.is_empty() => item.people.join(", "),
        Some((folder, _)) => folder.replace('/', " › "),
        None => t("My files").into(),
    }
}

fn people_of(item: &CloudItem) -> String {
    match item.people.as_slice() {
        [] if item.by_link => t("Anyone with the link").into(),
        [] => String::new(),
        [one] => one.clone(),
        [one, rest @ ..] => format!("{one} +{}", rest.len()),
    }
}

/// One file or folder. The second line shows only when it has a text.
fn row(
    icons_of: &mut FileIcons,
    ui: &mut Ui,
    item: &CloudItem,
    second: &str,
    columns: Columns,
    buttons: Buttons,
    marked: bool,
) -> Option<Act> {
    let tk = Tokens::of(ui);
    let width = ui.available_width();
    let opens = !matches!(columns, Columns::Bin { .. });
    let sense = match opens {
        true => Sense::click(),
        false => Sense::hover(),
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, ROW), sense);
    if opens {
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &item.name));
    }
    let hovered = ui.rect_contains_pointer(rect);
    if hovered || marked {
        let radius = CornerRadius::same(RADIUS);
        let fill = if marked { tk.accent_soft } else { tk.hover };
        ui.painter().rect_filled(rect, radius, fill);
    }
    let icon = Rect::from_center_size(rect.left_center() + vec2(26.0, 0.0), vec2(32.0, 32.0));
    match item.is_dir {
        true => file_icons::folder(ui, icon),
        false => icons_of.file(ui, icon, &item.name),
    }

    let mut act = None;
    let mut right = rect.right() - 8.0;
    if let Columns::Bin { restore } = columns
        && restore
    {
        let area = Rect::from_min_max(pos2(right - 110.0, rect.top()), pos2(right, rect.bottom()));
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(&item.id)
                .max_rect(area)
                .layout(Layout::right_to_left(Align::Center)),
        );
        let label = format!("{}  {}", icons::ROTATE_CCW, t("Restore"));
        if secondary(&mut child, true, &label).clicked() {
            act = Some(Act::Restore(item.clone()));
        }
        right = child.min_rect().left() - 12.0;
    }
    let (icon, name, does) = match buttons.recent {
        Some(Recent::Unhide) => (icons::EYE, t("Show in Recent"), Act::Unhide as fn(_) -> _),
        _ => (
            icons::EYE_OFF,
            t("Hide from Recent"),
            Act::Hide as fn(_) -> _,
        ),
    };
    let small = [
        (buttons.recent.is_some(), icon, name, does),
        (
            buttons.web,
            icons::GLOBE,
            t("View online"),
            Act::Web as fn(_) -> _,
        ),
        (
            buttons.folder,
            icons::FOLDER_OPEN,
            t("Open folder"),
            Act::Folder,
        ),
    ];
    if buttons.recent.is_some() {
        resp.context_menu(|ui| {
            let open = (true, "", t("Open"), Act::Open as fn(_) -> _);
            for (shown, icon, name, does) in [open].into_iter().chain(small) {
                let works = icon != icons::FOLDER_OPEN || !item.path.is_empty();
                if shown && works && ui.button(name).clicked() {
                    act = Some(does(item.clone()));
                }
            }
        });
    }
    for (_, icon, name, does) in small.into_iter().filter(|(shown, ..)| *shown) {
        let button = Rect::from_center_size(pos2(right - 14.0, rect.center().y), vec2(28.0, 28.0));
        right = button.left() - 2.0;
        // A file of a different drive has no folder here. Its place stays
        // empty, so that the columns of all rows are in line.
        if icon == icons::FOLDER_OPEN && item.path.is_empty() {
            continue;
        }
        let id = Id::unique((icon, &item.id, &item.path));
        let resp = ui.interact(button, id, Sense::click());
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
        let hides = matches!(icon, icons::EYE | icons::EYE_OFF);
        if hovered || hides || resp.has_focus() {
            let color = match (resp.hovered(), hovered) {
                (true, _) => tk.accent,
                (_, true) => tk.icon,
                _ => tk.text_faint,
            };
            let font = icon_font(15.0);
            let p = ui.painter();
            p.text(button.center(), Align2::CENTER_CENTER, icon, font, color);
        }
        let resp = resp.on_hover_text(name);
        if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            act = Some(does(item.clone()));
        }
    }
    // A hidden file that is not in the list any more has no time and no state.
    let known = buttons.recent != Some(Recent::Unhide) || item.time > 0;
    if opens && !item.is_dir && known {
        let (icon, color) = match item.here {
            true => (icons::CIRCLE_CHECK, tk.success),
            false => (icons::CLOUD, tk.text_faint),
        };
        let center = pos2(right - 8.0, rect.center().y);
        let p = ui.painter();
        p.text(center, Align2::CENTER_CENTER, icon, icon_font(14.0), color);
    }
    if opens {
        right -= 28.0;
    }

    let time = date(item.time);
    // A small window has no room for the last column.
    let shown = [(size(item), 76.0, width > 560.0), (time, 84.0, true)];
    for (text, column, _) in shown.iter().filter(|(.., fits)| *fits) {
        let area = Rect::from_min_max(pos2(right - column, rect.top()), pos2(right, rect.bottom()));
        line(ui, area, rect.center().y, text, regular(12.5), tk.text_dim);
        right -= column + 10.0;
    }
    let left = rect.left() + 54.0;
    let area = Rect::from_min_max(pos2(left, rect.top()), pos2(right, rect.bottom()));
    let y = rect.center().y;
    if second.is_empty() {
        line(ui, area, y, &item.name, medium(13.5), tk.text);
    } else {
        line(ui, area, y - 9.0, &item.name, medium(13.5), tk.text);
        line(ui, area, y + 10.0, second, regular(11.5), tk.text_faint);
    }
    if opens {
        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
        if act.is_none() && resp.clicked() {
            act = Some(Act::Open(item.clone()));
        }
    }
    act
}

/// One line of text in `area`, centered on `y`, with "…" when it is too long.
fn line(ui: &Ui, area: Rect, y: f32, text: &str, font: egui::FontId, color: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(area.width().max(10.0));
    let galley = ui.painter().layout_job(job);
    let pos = pos2(area.left(), y - galley.size().y / 2.0);
    ui.painter().galley(pos, galley, color);
}

/// All rows of a page. Only the rows on screen cost time.
fn table(
    app: &mut App,
    ui: &mut Ui,
    account: &Account,
    items: &[CloudItem],
    columns: Columns,
    second: impl Fn(&CloudItem) -> String,
) {
    let mut act = None;
    let in_bin = matches!(columns, Columns::Bin { .. });
    let in_folder = app.page == Page::MyFiles;
    let buttons = Buttons {
        web: account.provider == "onedrive" && !in_bin,
        // On My files, only Finder shows something new.
        folder: !in_bin && (!in_folder || account.in_finder),
        recent: None,
    };
    let marked = app.drive.marked.clone().filter(|_| in_folder);
    let place = marked
        .as_ref()
        .filter(|_| std::mem::take(&mut app.drive.find_marked))
        .and_then(|path| items.iter().position(|i| i.path == *path));
    list_card(ui, |ui| {
        let mut area = ScrollArea::vertical().auto_shrink([false, true]);
        if let Some(place) = place {
            // Two rows above it stay on screen.
            let step = ROW + ui.spacing().item_spacing.y;
            area = area.vertical_scroll_offset(place.saturating_sub(2) as f32 * step);
        }
        area.show_rows(ui, ROW, items.len(), |ui, range| {
            for item in &items[range] {
                let columns = match columns {
                    // It goes back now.
                    Columns::Bin { .. } if app.drive.restoring.contains(&item.id) => {
                        Columns::Bin { restore: false }
                    }
                    other => other,
                };
                let second = second(item);
                let marked = marked.as_ref() == Some(&item.path);
                let icons = &mut app.drive.icons;
                let did = row(icons, ui, item, &second, columns, buttons, marked);
                act = did.or(act.take());
            }
        });
    });
    if let Some(act) = act {
        perform(app, account, act);
    }
}

fn perform(app: &mut App, account: &Account, act: Act) {
    match act {
        Act::Open(item) if item.is_dir => {
            go(app, Page::MyFiles);
            app.drive.folder = item.path;
        }
        // A file of a different drive has no place on this computer.
        Act::Open(item) | Act::Folder(item) if item.path.is_empty() => {
            view_online(app, account, &item);
        }
        Act::Open(item) => open_file(app, account, &item),
        Act::Web(item) => view_online(app, account, &item),
        Act::Folder(item) => {
            let location = app.drive.locations.get(&account.id);
            if let Some(path) = path_here(account, location, &item) {
                return crate::reveal(&path);
            }
            // This computer has no such folder.
            go(app, Page::MyFiles);
            let folder = item.path.rsplit_once('/').map_or("", |(folder, _)| folder);
            app.drive.folder = folder.into();
            app.drive.marked = Some(item.path);
            app.drive.find_marked = true;
        }
        Act::Hide(item) => hide_recent(app, account, &item, true),
        Act::Unhide(item) => hide_recent(app, account, &item, false),
        Act::Restore(item) => {
            app.drive.restoring.push(item.id.clone());
            app.engine.send(Command::Restore {
                account: account.id.clone(),
                id: item.id,
            });
        }
    }
}

fn hide_recent(app: &mut App, account: &Account, item: &CloudItem, hide: bool) {
    let file = HiddenFile::of(item);
    // The list changes at once, also when the engine is busy.
    let accounts = app.settings.iter_mut().flat_map(|s| &mut s.accounts);
    for a in accounts.filter(|a| a.id == account.id) {
        a.hide_recent(file.clone(), hide);
    }
    app.engine.send(Command::HideRecent {
        account: account.id.clone(),
        file,
        hide,
    });
}

fn view_online(app: &App, account: &Account, item: &CloudItem) {
    app.engine.send(Command::Link {
        target: Target::Item {
            account: account.id.clone(),
            id: item.id.clone(),
        },
        action: Action::View,
    });
}

/// The path of an item on this computer. In the location in Finder, each item
/// has one, also when it is only online. No look at the disk there: macOS
/// could ask the engine first, and the window would wait.
fn path_here(account: &Account, location: Option<&PathBuf>, item: &CloudItem) -> Option<PathBuf> {
    if let Some(root) = location.filter(|_| account.in_finder) {
        return Some(root.join(&item.path));
    }
    let local = account.local_dir.join(&item.path);
    local.exists().then_some(local)
}

/// Opens a file with its normal app. With files on demand, macOS downloads it
/// first when it is only online.
fn open_file(app: &mut App, account: &Account, item: &CloudItem) {
    let location = app.drive.locations.get(&account.id);
    if let Some(root) = location.filter(|_| account.in_finder) {
        crate::open_in_file_manager(&root.join(&item.path));
        return;
    }
    let local = account.local_dir.join(&item.path);
    if local.is_file() {
        crate::open_in_file_manager(&local);
    } else if account.provider == "onedrive" && !item.id.is_empty() {
        view_online(app, account, item);
    } else {
        let text =
            t("This file is only online. To open it, switch on its folder for this computer.");
        app.show_item(item.name.clone(), ItemContent::Error(text.into()));
    }
}

/// The list of a page, or what the user must know when there is none.
fn loaded(app: &mut App, ui: &mut Ui, account: &Account, view: View, empty: &str) -> Option<Items> {
    let (items, loading) = list(app, ui, &account.id, view);
    match items {
        Some(Ok(items)) if !items.is_empty() => return Some(items),
        Some(Ok(_)) => message(ui, icons::CLOUD, empty),
        Some(Err(_)) if loading => wait(ui),
        Some(Err(e)) => {
            message(ui, icons::CLOUD_ALERT, &e);
            ui.vertical_centered(|ui| {
                if secondary(ui, true, t("Try again")).clicked() {
                    app.drive.read_again();
                }
            });
        }
        None => wait(ui),
    }
    None
}

fn wait(ui: &mut Ui) {
    ui.add_space(40.0);
    ui.vertical_centered(|ui| {
        ui.add(egui::Spinner::new().size(22.0));
        ui.add_space(8.0);
        note(ui, t("Reading the list…"));
    });
}

fn message(ui: &mut Ui, icon: &str, text: &str) {
    let tk = Tokens::of(ui);
    ui.add_space(36.0);
    ui.vertical_centered(|ui| {
        widgets::icon_circle(ui, icon, 52.0, tk.accent, tk.accent_soft);
        ui.add_space(10.0);
        ui.set_max_width(420.0);
        note(ui, text);
        ui.add_space(10.0);
    });
}

/// For an account without files on demand: how to get this page.
fn needs_on_demand(app: &mut App, ui: &mut Ui, account: &Account) {
    if account.provider != "onedrive" || !cfg!(target_os = "macos") {
        let text = t("Only OneDrive accounts with files on demand have this page.");
        return message(ui, icons::CLOUD, text);
    }
    message(
        ui,
        icons::CLOUD,
        t(
            "This page needs files on demand. Switch on \"Show all files in Finder\" for the account.",
        ),
    );
    ui.vertical_centered(|ui| {
        if secondary(ui, true, t("Open the account")).clicked() {
            app.page = Page::Account(account.id.clone());
            app.account_tab = crate::AccountTab::Account;
        }
    });
}

/// A link to the website, for what Microsoft does not give to other apps.
fn website(app: &App, ui: &mut Ui, account: &Account, page: &str) {
    if account.provider != "onedrive" {
        return;
    }
    let label = format!("{}  {}", icons::GLOBE, t("Open on the website"));
    if secondary(ui, true, &label).clicked() {
        match account.drive_type.as_str() {
            "personal" => crate::open_url(&format!("https://onedrive.live.com/{page}")),
            _ => app.engine.send(Command::Link {
                target: Target::Item {
                    account: account.id.clone(),
                    id: "root".into(),
                },
                action: Action::View,
            }),
        }
    }
}

// ---------------------------------------------------------------- home

fn home(app: &mut App, ui: &mut Ui, account: &Account) {
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        title(ui, t("Home"));
        ui.add_space(12.0);
        pages::enable_card(app, ui, account);
        let status = app.status();
        let fine = matches!(
            status,
            Status::UpToDate | Status::OnDemand | Status::Starting
        );
        if !fine {
            pages::status_card(app, ui, &status);
            ui.add_space(14.0);
        }
        if app.update.is_some() {
            pages::update_card(app, ui);
            ui.add_space(14.0);
        }
        pages::new_folders(app, ui);

        quick_access(app, ui, account);
        recent(app, ui, account);
        ui.add_space(18.0);
        pages::recent_activity(app, ui, Some(&account.id));
    });
}

fn heading(ui: &mut Ui, text: &str) {
    let tk = Tokens::of(ui);
    ui.label(RichText::new(text).font(semibold(15.0)).color(tk.text));
    ui.add_space(6.0);
}

/// The folders that changed last, and shortcuts.
fn quick_access(app: &mut App, ui: &mut Ui, account: &Account) {
    let (items, _) = list(app, ui, &account.id, View::Folder(String::new()));
    let Some(Ok(items)) = items else { return };
    let mut folders: Vec<_> = items.iter().filter(|i| i.is_dir).collect();
    folders.sort_by_key(|i| std::cmp::Reverse(i.time));
    if folders.is_empty() {
        return;
    }
    heading(ui, t("Quick access"));
    let gap = 10.0;
    let columns = if ui.available_width() > 640.0 { 4 } else { 3 };
    let width = (ui.available_width() - gap * (columns - 1) as f32) / columns as f32;
    let mut open = None;
    let shown: Vec<_> = folders.into_iter().take(columns).collect();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for folder in shown {
            let detail = match date(folder.time) {
                d if d.is_empty() => size(folder),
                d => d,
            };
            let icon = |ui: &Ui, rect: Rect| file_icons::folder(ui, rect);
            if tile(ui, width, &folder.name, &detail, icon).clicked() {
                open = Some(folder.clone());
            }
        }
    });
    ui.add_space(18.0);
    if let Some(folder) = open {
        perform(app, account, Act::Open(folder));
    }
}

fn tile(
    ui: &mut Ui,
    width: f32,
    name: &str,
    detail: &str,
    icon: impl FnOnce(&Ui, Rect),
) -> Response {
    let tk = Tokens::of(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 60.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
    let radius = CornerRadius::same(RADIUS);
    let fill = if resp.hovered() { tk.hover } else { tk.card };
    let p = ui.painter();
    p.rect_filled(rect, radius, fill);
    let border = Stroke::new(1.0, tk.card_border);
    p.rect_stroke(rect, radius, border, StrokeKind::Inside);
    let middle = rect.left_center() + vec2(28.0, 0.0);
    icon(ui, Rect::from_center_size(middle, vec2(32.0, 32.0)));
    let area = Rect::from_min_max(
        pos2(rect.left() + 54.0, rect.top()),
        pos2(rect.right() - 8.0, rect.bottom()),
    );
    let y = rect.center().y;
    line(ui, area, y - 9.0, name, medium(13.0), tk.text);
    line(ui, area, y + 10.0, detail, regular(11.5), tk.text_faint);
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// The place of a file in the filters of Home.
fn filter_of(name: &str) -> usize {
    let kind = Kind::of(name);
    let place = KINDS.iter().position(|k| *k == kind);
    place.unwrap_or(KINDS.len())
}

fn recent(app: &mut App, ui: &mut Ui, account: &Account) {
    let hidden = account.hidden_recent.len();
    app.drive.hidden &= hidden > 0;
    ui.horizontal(|ui| {
        let text = match app.drive.hidden {
            true => t("Hidden from Recent"),
            false => t("Recent"),
        };
        heading(ui, text);
        if hidden == 0 {
            return;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let label = match app.drive.hidden {
                true => t("Back to Recent").to_string(),
                false => tn(hidden, "{n} hidden file", "{n} hidden files"),
            };
            if widgets::link(ui, &label).clicked() {
                app.drive.hidden = !app.drive.hidden;
            }
        });
    });
    if app.drive.hidden {
        return hidden_files(app, ui, account);
    }
    kind_filters(app, ui);
    ui.add_space(8.0);
    let empty = t("DriveCraft does not know a recent file of this account yet.");
    let Some(items) = loaded(app, ui, account, View::Recent, empty) else {
        return;
    };
    let mut items = filtered(app, &items);
    items.retain(|i| !account.is_hidden_recent(i));
    if let Some(kind) = app.drive.kind {
        items.retain(|i| filter_of(&i.name) == kind);
    }
    if items.is_empty() {
        let one_note = app.drive.kind == Some(KINDS.len() - 1);
        return message(
            ui,
            icons::SEARCH,
            match one_note {
                // rclone and Finder do not get them: a notebook is no file.
                true => t("DriveCraft does not show OneNote notebooks. Open them in OneNote."),
                false => t("No recent file matches the filter."),
            },
        );
    }
    let all = items.len();
    if !app.drive.more {
        items.truncate(FIRST);
    }
    let buttons = Buttons {
        web: account.provider == "onedrive" && account.in_finder,
        folder: true,
        recent: Some(Recent::Hide),
    };
    let mut act = None;
    list_card(ui, |ui| {
        for item in &items {
            let second = folder_of(item);
            let icons = &mut app.drive.icons;
            let did = row(icons, ui, item, &second, Columns::Files, buttons, false);
            act = did.or(act.take());
        }
    });
    if all > FIRST {
        ui.add_space(8.0);
        let label = match app.drive.more {
            true => t("Show less"),
            false => t("Show more"),
        };
        if widgets::link(ui, label).clicked() {
            app.drive.more = !app.drive.more;
        }
    }
    if let Some(act) = act {
        perform(app, account, act);
    }
}

/// The files that the user hid from "Recent", the last one first.
fn hidden_files(app: &mut App, ui: &mut Ui, account: &Account) {
    note(
        ui,
        t("These files do not show in Recent. They did not move, and they stay online."),
    );
    ui.add_space(8.0);
    let (read, _) = list(app, ui, &account.id, View::Recent);
    let known = read.and_then(Result::ok);
    let known = known.as_deref().unwrap_or_default();
    let files = account.hidden_recent.iter().rev().map(|h| {
        let item = known.iter().find(|i| h.is(&i.id, &i.path));
        item.cloned().unwrap_or_else(|| CloudItem {
            id: h.id.clone(),
            name: h.name.clone(),
            path: h.path.clone(),
            ..CloudItem::default()
        })
    });
    let buttons = Buttons {
        web: account.provider == "onedrive" && account.in_finder,
        folder: true,
        recent: Some(Recent::Unhide),
    };
    let mut act = None;
    list_card(ui, |ui| {
        for item in files {
            let second = folder_of(&item);
            let icons = &mut app.drive.icons;
            let did = row(icons, ui, &item, &second, Columns::Files, buttons, false);
            act = did.or(act.take());
        }
    });
    if let Some(act) = act {
        perform(app, account, act);
    }
}

fn kind_filters(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    let names = ["Word", "Excel", "PowerPoint", "OneNote", t("Other files")];
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
        for (i, name) in names.into_iter().enumerate() {
            let on = app.drive.kind == Some(i);
            let color = if on { tk.accent_text } else { tk.text };
            let text = ui
                .painter()
                .layout_no_wrap(name.into(), medium(12.5), color);
            let size = vec2(text.size().x + 48.0, 34.0);
            let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
            resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, on, name));
            let fill = match (on, resp.hovered()) {
                (true, _) => tk.accent_soft,
                (_, true) => tk.hover,
                _ => tk.card,
            };
            let border = if on { tk.accent_border } else { tk.card_border };
            let radius = CornerRadius::same(17);
            let p = ui.painter();
            p.rect_filled(rect, radius, fill);
            p.rect_stroke(rect, radius, Stroke::new(1.0, border), StrokeKind::Inside);
            let center = rect.left_center() + vec2(21.0, 0.0);
            match KINDS.get(i) {
                Some(kind) => {
                    let icon = Rect::from_center_size(center, vec2(22.0, 22.0));
                    app.drive.icons.app(ui, icon, *kind);
                }
                None => {
                    let font = icon_font(15.0);
                    let p = ui.painter();
                    p.text(center, Align2::CENTER_CENTER, icons::FILE, font, tk.icon);
                }
            }
            let pos = pos2(rect.left() + 36.0, rect.center().y - text.size().y / 2.0);
            ui.painter().galley(pos, text, color);
            if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                app.drive.kind = (!on).then_some(i);
            }
        }
    });
}

// ---------------------------------------------------------------- pages

fn my_files(app: &mut App, ui: &mut Ui, account: &Account) {
    crumbs(app, ui);
    ui.add_space(12.0);
    pages::enable_card(app, ui, account);
    let view = View::Folder(app.drive.folder.clone());
    let empty = t("This folder is empty.");
    let Some(items) = loaded(app, ui, account, view, empty) else {
        return;
    };
    let items = filtered(app, &items);
    if items.is_empty() {
        return message(ui, icons::SEARCH, t("Nothing here matches the filter."));
    }
    table(app, ui, account, &items, Columns::Files, |_| String::new());
}

/// The path of the folder. A click on a part opens it.
fn crumbs(app: &mut App, ui: &mut Ui) {
    let tk = Tokens::of(ui);
    let folder = app.drive.folder.clone();
    let parts: Vec<&str> = folder.split('/').filter(|p| !p.is_empty()).collect();
    let mut open = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if parts.is_empty() {
            return title(ui, t("My files"));
        }
        let mut part = |ui: &mut Ui, text: &str, path: String, last: bool| {
            let color = if last { tk.text } else { tk.text_dim };
            let text = RichText::new(text).font(semibold(17.0)).color(color);
            if last {
                ui.add(egui::Label::new(text).truncate());
                return;
            }
            let label = ui.add(egui::Label::new(text).sense(Sense::click()));
            if label.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                open = Some(path);
            }
            let arrow = RichText::new(icons::CHEVRON_RIGHT);
            ui.label(arrow.font(icon_font(14.0)).color(tk.text_faint));
        };
        part(ui, t("My files"), String::new(), false);
        // The last folders tell more.
        let first = parts.len().saturating_sub(3);
        if first > 0 {
            part(ui, "…", parts[..first].join("/"), false);
        }
        for i in first..parts.len() {
            let last = i + 1 == parts.len();
            part(ui, parts[i], parts[..=i].join("/"), last);
        }
    });
    if let Some(path) = open {
        go(app, Page::MyFiles);
        app.drive.folder = path;
    }
}

fn shared(app: &mut App, ui: &mut Ui, account: &Account) {
    widgets::text_and_actions(
        ui,
        Align::Center,
        |ui| title(ui, t("Shared")),
        |ui, ()| website(app, ui, account, "shared"),
    );
    ui.add_space(10.0);
    if !supports(account, &View::SharedWithMe) {
        return needs_on_demand(app, ui, account);
    }
    let tabs = [(icons::USER, t("With you")), (icons::USERS, t("By you"))];
    if let Some(i) = widgets::segmented(ui, &tabs, usize::from(app.drive.shared_by_me)) {
        app.drive.shared_by_me = i == 1;
    }
    ui.add_space(8.0);
    let (view, about, empty) = match app.drive.shared_by_me {
        false => (
            View::SharedWithMe,
            t(
                "Microsoft no longer gives other apps the full list. Some items can be only on the website.",
            ),
            t(
                "Microsoft gives no shared items for this account. Open the website to see all of them.",
            ),
        ),
        true => (
            View::SharedByMe,
            t("The items in the top folder and in the folders there."),
            t("You share no item in the top folder or in the folders there."),
        ),
    };
    note(ui, about);
    ui.add_space(8.0);
    let Some(items) = loaded(app, ui, account, view, empty) else {
        return;
    };
    let items = filtered(app, &items);
    if items.is_empty() {
        return message(ui, icons::SEARCH, t("Nothing here matches the filter."));
    }
    let second = |i: &CloudItem| match people_of(i) {
        p if p.is_empty() => folder_of(i),
        p => p,
    };
    table(app, ui, account, &items, Columns::Files, second);
}

fn bin(app: &mut App, ui: &mut Ui, account: &Account) {
    widgets::text_and_actions(
        ui,
        Align::Center,
        |ui| title(ui, t("Recycle bin")),
        |ui, ()| website(app, ui, account, ""),
    );
    ui.add_space(8.0);
    if !supports(account, &View::Bin) {
        return needs_on_demand(app, ui, account);
    }
    let personal = account.drive_type == "personal";
    note(
        ui,
        match personal {
            true => t(
                "The items that DriveCraft saw before their delete. The website shows all of them.",
            ),
            false => t(
                "The items that DriveCraft saw before their delete. For a work or school account, restore them on the website.",
            ),
        },
    );
    ui.add_space(8.0);
    let empty = t("DriveCraft knows no deleted item of this account.");
    let Some(items) = loaded(app, ui, account, View::Bin, empty) else {
        return;
    };
    let items = filtered(app, &items);
    if items.is_empty() {
        return message(ui, icons::SEARCH, t("Nothing here matches the filter."));
    }
    let columns = Columns::Bin { restore: personal };
    table(app, ui, account, &items, columns, folder_of);
}

/// Each person, with the items between them and the user.
fn by_person<'a>(
    lists: impl Iterator<Item = &'a CloudItem>,
) -> BTreeMap<String, Vec<&'a CloudItem>> {
    let mut people: BTreeMap<String, Vec<&CloudItem>> = BTreeMap::new();
    for item in lists {
        for person in &item.people {
            people.entry(person.clone()).or_default().push(item);
        }
    }
    people
}

fn people(app: &mut App, ui: &mut Ui, account: &Account) {
    let tk = Tokens::of(ui);
    let person = app.drive.person.clone();
    ui.horizontal(|ui| {
        if person.is_some() && widgets::icon_button(ui, icons::ARROW_LEFT, t("Back")).clicked() {
            app.drive.person = None;
        }
        title(ui, person.as_deref().unwrap_or(t("People")));
    });
    ui.add_space(10.0);
    if !supports(account, &View::SharedWithMe) {
        return needs_on_demand(app, ui, account);
    }
    let (with, a) = list(app, ui, &account.id, View::SharedWithMe);
    let (by, b) = list(app, ui, &account.id, View::SharedByMe);
    let lists: Vec<Items> = [&with, &by]
        .into_iter()
        .filter_map(|l| l.as_ref()?.as_ref().ok().cloned())
        .collect();
    let people = by_person(lists.iter().flat_map(|l| l.iter()));
    if people.is_empty() {
        if a || b {
            return wait(ui);
        }
        let failed = [with, by].into_iter().flatten().find_map(Result::err);
        let text = failed.unwrap_or_else(|| {
            t("DriveCraft found no person who shares a file with you, or who can open your files.")
                .into()
        });
        return message(ui, icons::USERS, &text);
    }
    if let Some(items) = person.as_ref().and_then(|p| people.get(p)) {
        let mut items: Vec<CloudItem> = items.iter().map(|i| (*i).clone()).collect();
        items.sort_by_key(|i| std::cmp::Reverse(i.time));
        let filter = app.drive.filter.trim().to_lowercase();
        items.retain(|i| matches(i, &filter));
        return table(app, ui, account, &items, Columns::Files, folder_of);
    }
    let filter = app.drive.filter.trim().to_lowercase();
    let mut open = None;
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        list_card(ui, |ui| {
            let shown = people
                .iter()
                .filter(|(p, _)| p.to_lowercase().contains(&filter));
            for (person, items) in shown {
                let size = vec2(ui.available_width(), ROW);
                let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, person));
                let p = ui.painter();
                if resp.hovered() {
                    p.rect_filled(rect, CornerRadius::same(RADIUS), tk.hover);
                }
                let center = rect.left_center() + vec2(28.0, 0.0);
                p.circle_filled(center, 17.0, tk.accent_soft);
                let first: String = person
                    .split_whitespace()
                    .take(2)
                    .filter_map(initial)
                    .collect();
                let font = semibold(13.0);
                p.text(center, Align2::CENTER_CENTER, first, font, tk.accent_text);
                let area = Rect::from_min_max(
                    pos2(rect.left() + 58.0, rect.top()),
                    rect.max - vec2(10.0, 0.0),
                );
                let y = rect.center().y;
                line(ui, area, y - 9.0, person, medium(13.5), tk.text);
                let count = tn(items.len(), "{n} item", "{n} items");
                line(ui, area, y + 10.0, &count, regular(11.5), tk.text_faint);
                if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                    open = Some(person.clone());
                }
            }
        });
    });
    if open.is_some() {
        app.drive.filter.clear();
        app.drive.person = open;
    }
}

fn initial(word: &str) -> Option<String> {
    let letter = word.chars().find(|c| c.is_alphanumeric())?;
    Some(letter.to_uppercase().to_string())
}

fn photos(app: &mut App, ui: &mut Ui, account: &Account) {
    title(ui, t("Photos"));
    ui.add_space(10.0);
    if !supports(account, &View::Photos) {
        return needs_on_demand(app, ui, account);
    }
    let empty = t("DriveCraft found no pictures in this account.");
    let Some(items) = loaded(app, ui, account, View::Photos, empty) else {
        return;
    };
    let items = filtered(app, &items);
    if items.is_empty() {
        return message(ui, icons::SEARCH, t("Nothing here matches the filter."));
    }
    let gap = 8.0;
    let width = ui.available_width() - ui.spacing().scroll.allocated_width();
    let columns = ((width + gap) / (PHOTO + gap)).floor().max(1.0);
    let side = ((width - gap * (columns - 1.0)) / columns).floor();
    let columns = columns as usize;
    let mut ask = Vec::new();
    let mut open = None;
    ui.spacing_mut().item_spacing = vec2(gap, gap);
    ScrollArea::vertical().auto_shrink(false).show_rows(
        ui,
        side,
        items.len().div_ceil(columns),
        |ui, range| {
            for number in range {
                ui.horizontal(|ui| {
                    for item in items.iter().skip(number * columns).take(columns) {
                        if photo(app, ui, item, side).clicked() {
                            open = Some(item.clone());
                        }
                        if !app.drive.pictures.contains_key(&item.id) {
                            ask.push(item.id.clone());
                        }
                    }
                });
            }
        },
    );
    if !ask.is_empty() {
        if app.drive.pictures.len() > PICTURES {
            app.drive.pictures.clear();
        }
        for id in &ask {
            app.drive.pictures.insert(id.clone(), Picture::Asked);
        }
        app.engine.send(Command::ReadThumbnails {
            account: account.id.clone(),
            ids: ask,
        });
    }
    if let Some(item) = open {
        open_file(app, account, &item);
    }
}

fn photo(app: &mut App, ui: &mut Ui, item: &CloudItem, side: f32) -> Response {
    let tk = Tokens::of(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(side, side), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &item.name));
    let radius = CornerRadius::same(RADIUS);
    ui.painter().rect_filled(rect, radius, tk.field);
    match app.drive.pictures.get(&item.id) {
        Some(Picture::Ready(texture)) => {
            // The middle of the picture fills the square.
            let size = texture.resolution_vec2();
            let part = vec2(size.y / size.x, size.x / size.y).min(vec2(1.0, 1.0));
            let uv = Rect::from_center_size(pos2(0.5, 0.5), part);
            egui::Image::new(texture)
                .uv(uv)
                .corner_radius(radius)
                .paint_at(ui, rect);
        }
        _ => {
            let icon = Rect::from_center_size(rect.center(), vec2(36.0, 36.0));
            app.drive.icons.file(ui, icon, &item.name);
        }
    }
    if resp.hovered() {
        let border = Stroke::new(2.0, tk.accent);
        ui.painter()
            .rect_stroke(rect, radius, border, StrokeKind::Inside);
    }
    let text = match date(item.time) {
        d if d.is_empty() => item.name.clone(),
        d => format!("{}\n{d}", item.name),
    };
    resp.on_hover_text(text)
        .on_hover_cursor(CursorIcon::PointingHand)
}

/// The row of the settings: frees unused files.
pub fn unused_files(app: &App, ui: &mut Ui) {
    use drivecraft_core::Prefs;
    /// The days that the user can select.
    const DAYS: [u32; 4] = [30, 45, 60, 90];
    let Some(s) = &app.settings else { return };
    let send = |f: &dyn Fn(&mut Prefs)| {
        let mut prefs = Prefs::from_settings(s);
        f(&mut prefs);
        app.engine.send(Command::UpdatePrefs(prefs));
    };
    card(ui, |ui| {
        widgets::card_title(ui, icons::HARD_DRIVE, t("Space on this Mac"), None);
        ui.add_space(6.0);
        let title = t("Free up space automatically");
        pages::setting_row(
            ui,
            title,
            t(
                "Once a day, DriveCraft removes the local copies of files on demand that you did not use for some time. First it compares each copy with the file online. The files stay online and in Finder, and macOS downloads a file again when you open it. Folders with \"Always keep\" do not change.",
            ),
            |ui, _| {
                let (rect, _) = ui.allocate_exact_size(vec2(34.0, 20.0), Sense::hover());
                let id = Id::unique("free-unused");
                let on = s.free_unused;
                if widgets::toggle_at(ui, rect, id, on, true, title).clicked() {
                    send(&|p| p.free_unused = !on);
                }
            },
        );
        if !s.free_unused {
            return;
        }
        widgets::separator(ui);
        let labels = DAYS.map(|d| d.to_string());
        let items: Vec<_> = labels.iter().map(|l| ("", l.as_str())).collect();
        let selected = DAYS.iter().position(|d| *d == s.free_unused_days);
        pages::setting_row(
            ui,
            t("Days without use"),
            t("The time starts at the last opening, change, or download that macOS knows."),
            |ui, _| {
                let place = selected.unwrap_or(usize::MAX);
                if let Some(i) = widgets::segmented(ui, &items, place) {
                    send(&|p| p.free_unused_days = DAYS[i]);
                }
            },
        );
    });
    ui.add_space(14.0);
}

#[cfg(test)]
impl Drive {
    /// A list without a read, for the screenshots.
    pub fn demo(&mut self, account: &str, view: View, items: Vec<CloudItem>) {
        self.set(account.into(), view, Ok(items));
    }

    /// Gives a picture for each question, as the engine does.
    pub fn demo_answers(&mut self, ctx: &egui::Context) {
        let asked = |(id, p): (&String, &Picture)| matches!(p, Picture::Asked).then(|| id.clone());
        let ids: Vec<String> = self.pictures.iter().filter_map(asked).collect();
        for id in ids {
            let shade = id.bytes().map(u32::from).sum::<u32>() * 37 % 200;
            let image = image::RgbImage::from_fn(160, 100, |x, y| {
                let sun = (x as i32 - 80).pow(2) + (y as i32 - 40).pow(2) < 400;
                match (sun, y > 70) {
                    (true, _) => image::Rgb([255, 220, 90]),
                    (_, true) => image::Rgb([30, 110, 70]),
                    _ => image::Rgb([60, 90 + (shade / 2) as u8, 55 + shade as u8]),
                }
            });
            let mut data = std::io::Cursor::new(Vec::new());
            image.write_to(&mut data, image::ImageFormat::Jpeg).unwrap();
            self.set_picture(ctx, id, Some(data.into_inner()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivecraft_core::EngineHandle;
    use std::cell::Cell;

    fn item(name: &str, people: &[&str]) -> CloudItem {
        CloudItem {
            id: name.into(),
            name: name.into(),
            path: name.into(),
            people: people.iter().map(|p| p.to_string()).collect(),
            ..CloudItem::default()
        }
    }

    #[test]
    fn the_filter_finds_names_and_people() {
        let i = item("Budget.xlsx", &["Ana Ruiz"]);
        assert!(matches(&i, "") && matches(&i, "budg") && matches(&i, "ruiz"));
        assert!(!matches(&i, "luis"));
    }

    #[test]
    fn each_file_has_one_filter() {
        assert_eq!(filter_of("a.docx"), 0);
        assert_eq!(filter_of("a.pptx"), 2);
        assert_eq!(filter_of("a.pdf"), KINDS.len());
    }

    #[test]
    fn a_person_has_the_items_of_both_lists() {
        let items = [item("a", &["Ana"]), item("b", &["Ana", "Luis"])];
        let people = by_person(items.iter());
        assert_eq!((people["Ana"].len(), people["Luis"].len()), (2, 1));
    }

    #[test]
    fn open_folder_prefers_the_location_in_finder() {
        let root = PathBuf::from("/Users/alice/Library/CloudStorage/DriveCraft-OneDrive");
        let mut account = Account {
            local_dir: "/nowhere/OneDrive".into(),
            in_finder: true,
            ..Account::default()
        };
        let mut item = item("Budget.xlsx", &[]);
        item.path = "Documents/Budget.xlsx".into();
        let path = path_here(&account, Some(&root), &item);
        assert_eq!(path, Some(root.join("Documents/Budget.xlsx")));
        account.in_finder = false;
        assert_eq!(path_here(&account, Some(&root), &item), None);
        assert_eq!(path_here(&account, None, &item), None);
    }

    /// A page reads its list once, and again only after a reason.
    #[test]
    fn a_page_does_not_read_again_without_a_reason() {
        // The engine of the demo does nothing.
        let (_engine, _events) = EngineHandle::detached();
        let mut drive = Drive::default();
        let count = Cell::new(0);
        egui::__run_test_ui(|ui| {
            let want = |drive: &mut Drive| {
                drive.want(ui, "one", View::Recent, &|_| count.set(count.get() + 1));
                count.get()
            };
            let first = want(&mut drive);
            assert_eq!(want(&mut drive), first, "the first read runs");
            drive.set("one".into(), View::Recent, Ok(Vec::new()));
            assert_eq!(want(&mut drive), first);
            // A change waits for `GAP`.
            drive.changed("one");
            assert_eq!(want(&mut drive), first);
            drive.read_again();
            assert_eq!(want(&mut drive), first + 1);
            // An error keeps the last good list.
            drive.set("one".into(), View::Recent, Err("no connection".into()));
            let list = &drive.lists[&("one".to_string(), View::Recent)];
            assert!(matches!(list.items, Some(Ok(_))));
        });
    }
}
