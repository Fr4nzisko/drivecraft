//! The accounts on the Storage page (`disk.rs`): the space that each one uses
//! on this computer, and the folders that use most of it. Files that are only
//! online never count as local space.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use drivecraft_core::disk::Kind;
use drivecraft_core::finder::{Mode, Place};
use drivecraft_core::i18n::{bytes, disk_bytes, integer, t, tf, tn, tnf};
use drivecraft_core::settings::nfc;
use drivecraft_core::storage::{AccountUse, Area, Disk, FolderUse, Use};
use drivecraft_core::{Account, Command, KeepState, provider_label};
use eframe::egui::{self, Align, Color32, CornerRadius, Rect, RichText, Sense, Ui, pos2, vec2};

use crate::disk::View;
use crate::theme::{Tokens, icon_font, medium, regular, semibold};
use crate::widgets::{self, card, secondary};
use crate::{AccountTab, App, Page, icons, open_in_file_manager};

/// A folder in the page: the account, `Area::on_demand`, and the path.
pub type Key = (String, bool, String);

/// The folders in one folder, the largest first, by the path of the parent.
type Children = HashMap<String, Vec<FolderUse>>;

type Areas = Rc<Vec<(Area, Children)>>;

/// What DriveCraft knows about the local space, and the state of the page.
#[derive(Default)]
pub struct Local {
    pub disk: Option<Disk>,
    used: HashMap<String, (Use, Areas)>,
    /// Since when a reading runs.
    reading: Option<Instant>,
    read_at: Option<Instant>,
    /// The time of the last reading: a large account needs some seconds.
    cost: Duration,
    /// When to read again after a change. There is no timer: without a
    /// change, nothing reads.
    due: Option<Instant>,
    /// The folder that loses its copies now, and since when.
    pub freeing: Option<(Key, Instant)>,
    /// The local bytes before that, and at the last reading.
    freeing_bytes: (u64, u64),
    pub open: HashSet<Key>,
    pub confirm: Option<Key>,
}

/// macOS needs some seconds to remove the copies.
const FREE_TIME: Duration = Duration::from_secs(40);

/// The time from a change to the reading. More changes can come, and macOS
/// needs time to write or remove the copies.
const SETTLE_TIME: Duration = Duration::from_secs(5);

/// The readings use at most this part of the time, also with many changes.
const REST: u32 = 20;

/// macOS can remove copies without a message, so the numbers get old.
const OLD_AFTER: Duration = Duration::from_secs(5 * 60);

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

impl Local {
    pub fn set_used(&mut self, accounts: Vec<AccountUse>) {
        self.used = accounts
            .into_iter()
            .map(|a| {
                let used = a.used();
                let areas = a.areas.into_iter().map(|mut area| {
                    let mut children = Children::new();
                    for f in std::mem::take(&mut area.folders) {
                        let parent = parent_of(&f.path).to_string();
                        children.entry(parent).or_default().push(f);
                    }
                    for folders in children.values_mut() {
                        folders.sort_by(|a, b| {
                            b.used.bytes.cmp(&a.used.bytes).then(a.path.cmp(&b.path))
                        });
                    }
                    (area, children)
                });
                (a.account, (used, Rc::new(areas.collect())))
            })
            .collect();
        // The copies are gone when the number went down and then stays.
        let (before, last) = self.freeing_bytes;
        let now = self.bytes();
        if now < before && now == last {
            self.freeing = None;
        }
        self.freeing_bytes.1 = now;
        if let Some(start) = self.reading.take() {
            self.cost = start.elapsed();
        }
        self.read_at = Some(Instant::now());
    }

    /// The files on this computer changed: read the numbers again soon.
    pub fn refresh(&mut self) {
        self.due.get_or_insert(Instant::now() + SETTLE_TIME);
    }

    /// The window opens.
    pub fn refresh_old(&mut self) {
        if self.read_at.is_some_and(|at| at.elapsed() > OLD_AFTER) {
            self.due = Some(Instant::now());
        }
    }

    pub fn is_reading(&self) -> bool {
        self.reading.is_some()
    }

    fn bytes(&self) -> u64 {
        self.used.values().map(|(used, _)| used.bytes).sum()
    }

    pub fn start_freeing(&mut self, key: Key) {
        self.freeing = Some((key, Instant::now()));
        self.freeing_bytes = (self.bytes(), self.bytes());
        self.read_at = Some(Instant::now());
    }

    /// The account and the path in it of a file or folder on demand.
    pub fn area_of(&self, path: &Path) -> Option<(String, String)> {
        self.used.iter().find_map(|(account, (_, areas))| {
            let mut areas = areas.iter().filter(|(a, _)| a.on_demand);
            let inside = areas.find_map(|(a, _)| path.strip_prefix(&a.root).ok())?;
            Some((account.clone(), inside.to_str()?.to_string()))
        })
    }

    /// The local use of a folder on demand. None without files here.
    pub fn folder(&self, account: &str, path: &str) -> Option<Use> {
        let (_, areas) = self.used.get(account)?;
        let (_, children) = areas.iter().find(|(a, _)| a.on_demand)?;
        let folders = children.get(parent_of(path))?;
        Some(folders.iter().find(|f| f.path == path)?.used)
    }

    pub fn mode(&self, app: &App, account: &str, path: &str) -> Mode {
        app.places
            .get(account)
            .map_or(Mode::Demand, |places| mode_of(places, path))
    }

    pub fn is_freeing(&self, key: &Key) -> bool {
        self.freeing.as_ref().is_some_and(|(k, _)| k == key)
    }

    pub fn retain(&mut self, ids: &HashSet<String>) {
        self.used.retain(|k, _| ids.contains(k));
    }

    /// The local use of an account. None while it is not known.
    pub fn of(&self, account: &Account) -> Option<Use> {
        let (used, areas) = self.used.get(&account.id)?;
        // macOS did not say yet where the files on demand are.
        if account.in_finder && !areas.iter().any(|(a, _)| a.on_demand) {
            return None;
        }
        Some(*used)
    }

    /// Reads the accounts again after a change that the user made. There is no
    /// other repetition: the user starts each analysis.
    pub fn poll(&mut self, ctx: &egui::Context, send: impl Fn(Command)) {
        if self
            .freeing
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > FREE_TIME)
        {
            self.freeing = None;
        }
        // Only one reading at a time. Its answer draws the window again.
        if self.reading.is_some() {
            return;
        }
        let now = Instant::now();
        let after = |at: Option<Instant>, wait| at.map_or(now, |at| at + wait);
        let next = if self.read_at.is_none() {
            Some(now)
        } else if self.freeing.is_some() {
            Some(after(self.read_at, Duration::from_secs(3)))
        } else {
            let rest = after(self.read_at, self.cost * REST);
            self.due.map(|due| due.max(rest))
        };
        match next {
            Some(next) if next <= now => {
                self.due = None;
                self.reading = Some(now);
                send(Command::ReadLocalUse);
            }
            Some(next) => ctx.request_repaint_after(next - now),
            None => {}
        }
    }
}

/// The mode of a folder in Finder: its own, or the one of the nearest folder
/// above it.
fn mode_of(places: &[Place], path: &str) -> Mode {
    let path = nfc(path);
    places
        .iter()
        .filter(|p| {
            let place = nfc(&p.path);
            path == place || path.starts_with(&format!("{place}/"))
        })
        .max_by_key(|p| p.path.len())
        .map_or(Mode::Demand, |p| p.mode)
}

/// The space of the folders that this Mac always keeps.
fn kept_bytes(places: &[Place], children: &Children) -> u64 {
    places
        .iter()
        .filter(|p| p.mode == Mode::Keep)
        .filter(|p| {
            let parent = parent_of(&p.path);
            parent.is_empty() || mode_of(places, parent) != Mode::Keep
        })
        .filter_map(|p| {
            let path = nfc(&p.path);
            let folders = children.get(parent_of(&p.path))?;
            Some(folders.iter().find(|f| nfc(&f.path) == path)?.used.bytes)
        })
        .sum()
}

/// "12 files here · 340 only online".
fn files_text(used: Use) -> String {
    let here = tnf(
        used.files as usize,
        "{count} file here",
        "{count} files here",
        &[("count", &integer(used.files))],
    );
    let rest = match (used.online, used.online_folders) {
        (0, 0) => return here,
        (0, _) => t("more only online").to_string(),
        (n, 0) => tn(n as usize, "{n} only online", "{n} only online"),
        // Some folders never showed their content: the number is larger.
        (n, _) => tn(
            n as usize,
            "more than {n} only online",
            "more than {n} only online",
        ),
    };
    format!("{here} · {rest}")
}

pub fn text(ui: &mut Ui, text: impl Into<String>, font: egui::FontId, color: Color32) {
    ui.add(egui::Label::new(RichText::new(text).font(font).color(color)).truncate());
}

/// A bar with parts of different colors. Each part is a fraction of the bar.
fn bar(ui: &mut Ui, parts: &[(f32, Color32)]) {
    let tk = Tokens::of(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 10.0), Sense::hover());
    let p = ui.painter();
    let round = CornerRadius::same(3);
    p.rect_filled(
        rect,
        round,
        if tk.dark { tk.field_border } else { tk.pressed },
    );
    let mut x = rect.left();
    for (part, color) in parts {
        if *part <= 0.0 {
            continue;
        }
        // A small part stays visible.
        let end = (x + (rect.width() * part).max(3.0)).min(rect.right());
        let part = Rect::from_min_max(pos2(x, rect.top()), pos2(end, rect.bottom()));
        p.rect_filled(part, round, *color);
        x = end + 2.0;
    }
}

/// A label, a number, and a bar under them.
fn meter(ui: &mut Ui, icon: &str, label: &str, value: &str, note: &str, part: f32) {
    let tk = Tokens::of(ui);
    ui.spacing_mut().item_spacing.y = 4.0;
    ui.horizontal(|ui| {
        ui.label(RichText::new(icon).font(icon_font(13.0)).color(tk.icon));
        text(ui, label, regular(12.0), tk.text_dim);
    });
    text(ui, value, semibold(16.0), tk.text);
    bar(ui, &[(part, tk.accent)]);
    // A column justifies the lines of a text.
    ui.with_layout(egui::Layout::top_down(Align::Min), |ui| {
        ui.label(RichText::new(note).font(regular(11.5)).color(tk.text_faint));
    });
}

/// The copies on demand of an account that can go: not the ones that this Mac
/// always keeps.
fn free_of(app: &App, account: &str) -> u64 {
    let Some((_, areas)) = app.local.used.get(account) else {
        return 0;
    };
    let places = app.places.get(account).map_or(&[][..], Vec::as_slice);
    areas
        .iter()
        .filter(|(area, _)| area.on_demand)
        .map(|(area, children)| area.used.bytes.saturating_sub(kept_bytes(places, children)))
        .sum()
}

pub fn free_now(app: &App) -> u64 {
    app.accounts().iter().map(|a| free_of(app, &a.id)).sum()
}

pub fn account_card(app: &mut App, ui: &mut Ui, account: &Account) {
    let tk = Tokens::of(ui);
    let provider = provider_label(&account.provider);
    let used = app.local.of(account);
    let areas = app
        .local
        .used
        .get(&account.id)
        .map(|(_, a)| a.clone())
        .unwrap_or_default();
    let places = app.places.get(&account.id).cloned().unwrap_or_default();
    let free = free_of(app, &account.id);
    let all: Key = (account.id.clone(), true, String::new());
    card(ui, |ui| {
        let name = format!("{} · {provider}", account.name);
        let mut actions = |ui: &mut Ui| {
            if secondary(ui, true, t("Manage folders")).clicked() {
                app.page = Page::Account(account.id.clone());
                app.account_tab = AccountTab::Folders;
            }
            let root = areas
                .iter()
                .find(|(a, _)| a.on_demand)
                .map(|(a, _)| &a.root);
            // The list of the files needs the analysis.
            if let Some(root) = root.filter(|_| app.disk.on && account.provider == "onedrive")
                && secondary(ui, true, t("View files")).clicked()
            {
                app.disk.view = View::Folder(Kind::OneDrive, root.clone());
            }
            if free > 0 {
                let label = tf("Free up {size}", &[("size", &disk_bytes(free))]);
                if secondary(ui, true, &label).clicked() {
                    app.local.confirm = Some(all.clone());
                }
            }
        };
        // A small window has no space for the name and the buttons in one row.
        if ui.available_width() < 560.0 {
            text(ui, name, semibold(14.0), tk.text);
            ui.add_space(4.0);
            ui.horizontal_wrapped(actions);
        } else {
            widgets::text_and_actions(
                ui,
                Align::Center,
                |ui| {
                    ui.set_min_height(30.0);
                    text(ui, name, semibold(14.0), tk.text);
                },
                |ui, ()| actions(ui),
            );
        }
        ui.add_space(8.0);
        ui.columns(2, |columns| {
            let (value, note, part) = match app.storage.get(&account.id) {
                Some((used, total)) => (
                    bytes(*used),
                    tf("of {total}", &[("total", &bytes(*total))]),
                    *used as f32 / (*total).max(1) as f32,
                ),
                None => ("–".into(), String::new(), 0.0),
            };
            let label = tf("In {provider}", &[("provider", provider)]);
            meter(&mut columns[0], icons::CLOUD, &label, &value, &note, part);
            let label = t("On this computer");
            let (value, note, part) = match used {
                Some(u) => {
                    let disk = app.local.disk.filter(|d| d.total > 0);
                    let part = disk.map_or(0.0, |d| u.bytes as f32 / d.total as f32);
                    (disk_bytes(u.bytes), files_text(u), part)
                }
                None => ("–".into(), t("Reading the folders…").to_string(), 0.0),
            };
            meter(
                &mut columns[1],
                icons::HARD_DRIVE,
                label,
                &value,
                &note,
                part,
            );
        });
        if app.local.confirm.as_ref() == Some(&all) {
            ui.add_space(8.0);
            let question = tf(
                "DriveCraft removes the copies on this computer. All files stay in {provider}, \
                 and a file downloads again when you open it. Folders with \"Always keep\" stay.",
                &[("provider", provider)],
            );
            confirm(app, ui, &all, &question, t("Free up space"));
        }
        for (area, children) in areas.iter() {
            if area.used.files == 0 {
                continue;
            }
            ui.add_space(6.0);
            if !area.on_demand {
                // `Account::local_sync` is off: the sync does not use them.
                let title = match account.local_sync {
                    true => t("Local folder that syncs"),
                    false => t("Old files that do not sync"),
                };
                ui.add_space(6.0);
                text(ui, title, medium(12.5), tk.text_dim);
            }
            let list = List {
                account,
                area,
                children,
                places: &places,
            };
            list.rows(app, ui, "", 0);
            if area.loose.files > 0 {
                widgets::separator(ui);
                list.loose(ui);
            }
        }
    });
}

fn question(provider: &str, path: &str, keep: bool) -> String {
    let args = [("provider", provider), ("folder", path)];
    match keep {
        true => tf(
            "\"{folder}\" has \"Always keep\". DriveCraft changes it to \"On demand\" and \
             removes the copies on this computer. The files stay in {provider}, and a file \
             downloads again when you open it.",
            &args,
        ),
        false => tf(
            "\"{folder}\" stays in {provider}. It downloads again when you open it.",
            &args,
        ),
    }
}

/// The question for a file or folder of the explorer.
pub fn confirm_item(app: &mut App, ui: &mut Ui, account: &str, path: &str) {
    let provider = app
        .account(account)
        .map_or("", |a| provider_label(&a.provider));
    let keep = app.local.mode(app, account, path) == Mode::Keep;
    let key: Key = (account.into(), true, path.into());
    confirm(
        app,
        ui,
        &key,
        &question(provider, path, keep),
        t("Free up space"),
    );
}

/// The question before the copies of a folder go.
fn confirm(app: &mut App, ui: &mut Ui, key: &Key, question: &str, action: &str) {
    let tk = Tokens::of(ui);
    ui.label(
        RichText::new(question)
            .font(regular(12.5))
            .color(tk.text_dim),
    );
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        if widgets::primary(ui, true, action).clicked() {
            let (account, on_demand, path) = key.clone();
            app.engine.send(match on_demand {
                true => Command::FreeInFinder { account, path },
                false => Command::SetKeep {
                    account,
                    path,
                    keep: false,
                },
            });
            app.local.start_freeing(key.clone());
            app.local.confirm = None;
        }
        if secondary(ui, true, t("Cancel")).clicked() {
            app.local.confirm = None;
        }
    });
    ui.add_space(6.0);
}

struct List<'a> {
    account: &'a Account,
    area: &'a Area,
    children: &'a Children,
    places: &'a [Place],
}

impl List<'_> {
    fn rows(&self, app: &mut App, ui: &mut Ui, parent: &str, depth: usize) {
        for folder in self.children.get(parent).into_iter().flatten() {
            widgets::separator(ui);
            if self.row(app, ui, folder, depth) {
                self.rows(app, ui, &folder.path, depth + 1);
            }
        }
    }

    /// The files that are in no folder.
    fn loose(&self, ui: &mut Ui) {
        let tk = Tokens::of(ui);
        ui.horizontal(|ui| {
            ui.set_min_height(40.0);
            ui.add_space(32.0 + ui.spacing().item_spacing.x);
            ui.label(
                RichText::new(icons::FILE)
                    .font(icon_font(16.0))
                    .color(tk.icon),
            );
            ui.vertical(|ui| {
                ui.add_space(4.0);
                ui.spacing_mut().item_spacing.y = 1.0;
                text(ui, t("Files that are in no folder"), medium(13.5), tk.text);
                let size = disk_bytes(self.area.loose.bytes);
                let line = format!("{size} · {}", files_text(self.area.loose));
                text(ui, line, regular(11.5), tk.text_faint);
            });
        });
    }

    /// Where the content of the folder is, in words. The second value is
    /// the button that removes the local copy, if there is one.
    fn status(&self, path: &str) -> (&'static str, Option<&'static str>) {
        if self.area.on_demand {
            let mode = match mode_of(self.places, path) {
                Mode::Keep => t("Always keep"),
                Mode::Demand => t("On demand"),
                Mode::Online => t("Online only"),
            };
            return (mode, Some(t("Free up space")));
        }
        if !self.account.local_sync {
            return (t("Does not sync"), None);
        }
        match self.account.keep_state(path) {
            KeepState::Pending { keep: false } => (t("Removed at next sync"), None),
            keep if keep.is_on() => (t("Syncs"), Some(t("Do not sync"))),
            _ => (t("Does not sync"), None),
        }
    }

    /// Returns true when the folder is open.
    fn row(&self, app: &mut App, ui: &mut Ui, folder: &FolderUse, depth: usize) -> bool {
        let tk = Tokens::of(ui);
        let path = &folder.path;
        let name = path.rsplit('/').next().unwrap_or(path);
        let key: Key = (self.account.id.clone(), self.area.on_demand, path.clone());
        let open = app.local.open.contains(&key);
        let (status, action) = self.status(path);
        let freeing = app
            .local
            .freeing
            .as_ref()
            .is_some_and(|((account, demand, p), _)| {
                *account == key.0
                    && *demand == key.1
                    && (p.is_empty() || p == path || path.starts_with(&format!("{p}/")))
            })
            && (self.area.on_demand && mode_of(self.places, path) != Mode::Keep);
        let mut toggle = false;
        widgets::text_and_actions(
            ui,
            Align::Center,
            |ui| {
                ui.horizontal(|ui| {
                    ui.set_min_height(44.0);
                    ui.add_space(depth as f32 * 20.0);
                    if self.children.contains_key(path) {
                        let (icon, tip) = match open {
                            true => (icons::CHEVRON_DOWN, tf("Close {name}", &[("name", path)])),
                            false => (icons::CHEVRON_RIGHT, tf("Open {name}", &[("name", path)])),
                        };
                        toggle = widgets::icon_button(ui, icon, &tip).clicked();
                    } else {
                        ui.add_space(32.0 + ui.spacing().item_spacing.x);
                    }
                    ui.label(
                        RichText::new(icons::FOLDER)
                            .font(icon_font(16.0))
                            .color(tk.icon),
                    );
                    ui.vertical(|ui| {
                        ui.add_space(5.0);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        text(ui, name, medium(13.5), tk.text);
                        let line = match freeing {
                            true => t("DriveCraft frees the space…").to_string(),
                            false => format!("{status} · {}", files_text(folder.used)),
                        };
                        ui.label(RichText::new(line).font(regular(11.5)).color(tk.text_faint));
                    });
                });
            },
            |ui, ()| {
                if let Some(action) = action {
                    let button = secondary(ui, !freeing, action);
                    let label = format!("{action}: {path}");
                    button.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, !freeing, &label)
                    });
                    if button.clicked() {
                        app.local.confirm = Some(key.clone());
                    }
                }
                let tip = tf("Open {name}", &[("name", path)]);
                if widgets::icon_button(ui, icons::FOLDER_OPEN, &tip).clicked() {
                    open_in_file_manager(&self.area.root.join(path));
                }
                ui.label(
                    RichText::new(disk_bytes(folder.used.bytes))
                        .font(semibold(13.5))
                        .color(tk.text),
                );
            },
        );
        if app.local.confirm.as_ref() == Some(&key)
            && let Some(action) = action
        {
            let provider = provider_label(&self.account.provider);
            let question = if self.area.on_demand {
                question(provider, path, mode_of(self.places, path) == Mode::Keep)
            } else {
                tf(
                    "The files stay in {provider}. DriveCraft stops the downloads of \"{folder}\" now, \
                     and removes its copy from this computer.",
                    &[("provider", provider), ("folder", path)],
                )
            };
            confirm(app, ui, &key, &question, action);
        }
        if toggle && !app.local.open.remove(&key) {
            app.local.open.insert(key);
        }
        open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(path: &str, mode: Mode) -> Place {
        Place {
            id: path.into(),
            path: path.into(),
            mode,
        }
    }

    #[test]
    fn a_folder_has_the_mode_of_the_nearest_folder_above_it() {
        let places = [
            place("Docs", Mode::Keep),
            place("Docs/Old", Mode::Online),
            place("Docs 2", Mode::Demand),
        ];
        assert_eq!(mode_of(&places, "Docs/Work"), Mode::Keep);
        assert_eq!(mode_of(&places, "Docs/Old/2019"), Mode::Online);
        assert_eq!(mode_of(&places, "Docs 2/Work"), Mode::Demand);
        assert_eq!(mode_of(&places, "Shared with me"), Mode::Demand);
    }

    #[test]
    fn the_kept_folders_do_not_count_as_free_space() {
        let mut local = Local::default();
        let folder = |path: &str, bytes| FolderUse {
            path: path.into(),
            used: Use {
                files: 1,
                bytes,
                ..Use::default()
            },
        };
        local.set_used(vec![AccountUse {
            account: "a".into(),
            areas: vec![Area {
                on_demand: true,
                root: "/".into(),
                used: Use {
                    files: 4,
                    bytes: 100,
                    ..Use::default()
                },
                loose: Use::default(),
                folders: vec![
                    folder("Docs", 70),
                    folder("Docs/Inside", 30),
                    folder("Photos", 30),
                    folder("Photos/2026", 10),
                ],
            }],
        }]);
        let children = &local.used["a"].1[0].1;
        assert_eq!(children[""][0].path, "Docs");
        let places = [
            place("Docs", Mode::Keep),
            place("Docs/Inside", Mode::Keep),
            place("Photos", Mode::Demand),
            place("Photos/2026", Mode::Keep),
        ];
        assert_eq!(kept_bytes(&places, children), 80);
    }

    fn asks(local: &mut Local) -> bool {
        let asked = std::cell::Cell::new(false);
        local.poll(&egui::Context::default(), |_| asked.set(true));
        asked.get()
    }

    #[test]
    fn only_a_change_reads_again() {
        let mut local = Local::default();
        assert!(asks(&mut local), "the first reading");
        assert!(!asks(&mut local), "one at a time");
        local.set_used(Vec::new());
        assert!(!asks(&mut local), "no change");
        local.refresh();
        assert!(!asks(&mut local), "more changes can come");
        local.due = Some(Instant::now());
        local.cost = Duration::from_secs(4);
        assert!(!asks(&mut local), "a rest after an expensive reading");
        local.cost = Duration::ZERO;
        assert!(asks(&mut local));
        assert!(local.due.is_none());
    }
}
