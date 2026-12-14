//! The tray icon (the menu bar icon on macOS).
//!
//! - A left click opens the DriveCraft window, or hides it when it is in front.
//!   On macOS, it opens the panel under the icon instead (panel_window.rs).
//! - A right click shows a menu: status, Sync now, Open DriveCraft folder, Quit.
//!
//! On macOS, the icon is a cloud in the color of the menu bar, with a badge for
//! the state: green (done), blue (sync), red (problem), gray (no activity).
//!
//! macOS and Windows use the `tray-icon` crate. Linux uses `ksni`: a
//! StatusNotifierItem on D-Bus, without GTK. KDE Plasma, Cinnamon, XFCE,
//! MATE, Budgie, LXQt, and Ubuntu show it. Plain GNOME shows it only with
//! the AppIndicator extension. Without a tray, `create` returns an error,
//! and DriveCraft works without a tray.

use std::sync::mpsc::Sender;

use eframe::egui;

// On other systems, nothing sends these actions, because there is no tray.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows", target_os = "linux")),
    allow(dead_code)
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// The left click: show the window, or hide it when it is in front. On
    /// macOS, open or close the panel (panel_window.rs).
    Toggle,
    /// A click in a different app, while the panel is open.
    #[cfg(target_os = "macos")]
    ClickOutside,
    Open,
    SyncNow,
    OpenDrive,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    UpToDate,
    Syncing,
    Error,
    Idle,
}

/// True when DriveCraft can hide its window and show it again from the
/// tray. On Linux, winit cannot hide a window on Wayland, so there the
/// window stays open, and closing it stops DriveCraft.
pub fn hides_window() -> bool {
    #[cfg(target_os = "linux")]
    {
        // winit selects Wayland when one of these variables has a value.
        let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
        !set("WAYLAND_DISPLAY") && !set("WAYLAND_SOCKET")
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// The Lucide icon for a state.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn svg_for(state: TrayState) -> &'static str {
    use crate::art;
    match state {
        TrayState::UpToDate => art::TRAY_DONE,
        TrayState::Syncing => art::TRAY_SYNCING,
        TrayState::Error => art::TRAY_ERROR,
        TrayState::Idle => art::TRAY_IDLE,
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod imp {
    use super::*;
    use crate::art;
    use drivecraft_core::i18n::{self, later, t};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    pub struct Tray {
        icon: TrayIcon,
        status: MenuItem,
        /// The other items, with their English text, to translate them
        /// again when the language changes.
        items: Vec<(MenuItem, &'static str)>,
        shown: Option<(TrayState, String)>,
        language: i18n::Lang,
    }

    /// Windows shows the icon as it is, so use the accent color.
    #[cfg(not(target_os = "macos"))]
    fn icon_for(state: TrayState) -> Icon {
        let rgba = art::render(&art::lucide(svg_for(state), "#8B7CF6"), 32);
        Icon::from_rgba(rgba.pixels, rgba.size, rgba.size).expect("valid tray icon")
    }

    /// The size of the icon in the menu bar, in points.
    #[cfg(target_os = "macos")]
    const SIZE: u32 = 22;

    /// The icon of a state, for a dark or a light menu bar. The sign in the
    /// badge tells the state also without the color.
    #[cfg(target_os = "macos")]
    pub(super) fn svg(state: TrayState, dark: bool) -> String {
        let (badge, glyph) = match state {
            TrayState::UpToDate => ("#28A745", "m-2.6.2 1.8 1.8 3.4-3.7"),
            TrayState::Syncing => (
                "#0A7AFF",
                "M-1.7 2.5v-4.8m-1.5 1.5 1.5-1.5 1.2 1.2M1.7-2.5v4.8m1.5-1.5-1.5 1.5L.5 1.1",
            ),
            TrayState::Error => ("#F0383B", "M0-2.9v3.2m0 2.6v.01"),
            TrayState::Idle => ("#8E8E93", "M-2.5 0h5"),
        };
        art::cloud_with_badge(if dark { "#FFFFFF" } else { "#1C1C1E" }, badge, glyph)
    }

    /// macOS colors only an icon of one color (a template) for the menu bar.
    /// So this image selects the color of the cloud when AppKit draws it:
    /// each screen can have a menu bar of a different brightness.
    #[cfg(target_os = "macos")]
    fn image_for(state: TrayState) -> Option<objc2::rc::Retained<objc2_app_kit::NSImage>> {
        use objc2::AnyThread;
        use objc2_app_kit::{NSAppearance, NSImage, NSImageCacheMode};
        use objc2_foundation::{NSData, NSRect, NSSize};

        let image = |dark| {
            let png = NSData::with_bytes(&art::png(&svg(state, dark), SIZE * 4));
            NSImage::initWithData(NSImage::alloc(), &png)
        };
        let (light, dark) = (image(false)?, image(true)?);
        let draw = block2::RcBlock::new(move |rect: NSRect| {
            let name = NSAppearance::currentDrawingAppearance().name();
            let is_dark = name.to_string().contains("Dark");
            (if is_dark { &dark } else { &light }).drawInRect(rect);
            true.into()
        });
        let size = NSSize::new(f64::from(SIZE), f64::from(SIZE));
        let image = NSImage::imageWithSize_flipped_drawingHandler(size, false, &draw);
        image.setCacheMode(NSImageCacheMode::Never);
        Some(image)
    }

    #[cfg(target_os = "macos")]
    fn show(icon: &TrayIcon, state: TrayState) {
        let button = objc2::MainThreadMarker::new()
            .and_then(|mtm| icon.ns_status_item().and_then(|item| item.button(mtm)));
        if let (Some(button), Some(image)) = (button, image_for(state)) {
            button.setImage(Some(&image));
        }
    }

    pub fn create(ctx: egui::Context, tx: Sender<TrayAction>) -> Result<Tray, String> {
        let item = |id: &str, english: &'static str| {
            (MenuItem::with_id(id, t(english), true, None), english)
        };
        let open = item("open", later("Open DriveCraft"));
        let status = MenuItem::with_id("status", t("Starting…"), false, None);
        let sync = item("sync", later("Sync now"));
        let drive = item("drive", later("Open DriveCraft folder"));
        let quit = item("quit", later("Quit DriveCraft"));
        let menu = Menu::new();
        menu.append_items(&[
            &open.0,
            &PredefinedMenuItem::separator(),
            &status,
            &sync.0,
            &drive.0,
            &PredefinedMenuItem::separator(),
            &quit.0,
        ])
        .map_err(|e| e.to_string())?;

        let builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("DriveCraft");
        // `TrayIcon` sets the size of its click area from this icon. On
        // macOS, `show` then changes the image to one of the same size.
        #[cfg(target_os = "macos")]
        let builder = {
            let rgba = art::render(&svg(TrayState::Idle, false), SIZE * 2);
            let icon = Icon::from_rgba(rgba.pixels, rgba.size, rgba.size);
            builder.with_icon(icon.expect("valid tray icon"))
        };
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(icon_for(TrayState::Idle));
        let icon = builder.build().map_err(|e| e.to_string())?;
        #[cfg(target_os = "macos")]
        show(&icon, TrayState::Idle);

        let (tx1, ctx1) = (tx.clone(), ctx.clone());
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = tx1.send(TrayAction::Toggle);
                ctx1.request_repaint();
            }
        }));
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
            let action = match event.id.0.as_str() {
                "open" => TrayAction::Open,
                "sync" => TrayAction::SyncNow,
                "drive" => TrayAction::OpenDrive,
                "quit" => TrayAction::Quit,
                _ => return,
            };
            let _ = tx.send(action);
            ctx.request_repaint();
        })));

        Ok(Tray {
            icon,
            status,
            items: vec![open, sync, drive, quit],
            shown: None,
            language: i18n::language(),
        })
    }

    impl Tray {
        /// Where the panel opens: under the icon.
        #[cfg(target_os = "macos")]
        pub fn place(&self) -> Option<crate::panel_window::Place> {
            crate::panel_window::Place::under(&*self.icon.ns_status_item()?)
        }

        pub fn set_state(&mut self, state: TrayState, text: &str) {
            if self.language != i18n::language() {
                self.language = i18n::language();
                for (item, english) in &self.items {
                    item.set_text(t(english));
                }
            }
            if self
                .shown
                .as_ref()
                .is_some_and(|(s, t)| *s == state && t == text)
            {
                return;
            }
            if self.shown.as_ref().is_none_or(|(s, _)| *s != state) {
                #[cfg(target_os = "macos")]
                show(&self.icon, state);
                #[cfg(not(target_os = "macos"))]
                let _ = self.icon.set_icon(Some(icon_for(state)));
            }
            self.status.set_text(text);
            let _ = self.icon.set_tooltip(Some(format!("DriveCraft – {text}")));
            self.shown = Some((state, text.to_string()));
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use crate::art;
    use drivecraft_core::i18n::{self, t};
    use ksni::blocking::{Handle, TrayMethods};
    use ksni::menu::StandardItem;
    use ksni::{Icon, MenuItem, ToolTip};

    pub struct Tray {
        handle: Handle<Item>,
        shown: Option<(TrayState, String)>,
        language: i18n::Lang,
    }

    /// The data of the tray item. ksni reads it on its own thread.
    struct Item {
        tx: Sender<TrayAction>,
        ctx: egui::Context,
        icon: Vec<Icon>,
        status: String,
    }

    impl Item {
        fn send(&self, action: TrayAction) {
            let _ = self.tx.send(action);
            self.ctx.request_repaint();
        }
    }

    /// The icon in two sizes. The panel selects the size. Linux panels can
    /// be light or dark, so use the accent color, as on Windows.
    fn icon_for(state: TrayState) -> Vec<Icon> {
        let svg = art::lucide(svg_for(state), "#8B7CF6");
        [32, 64]
            .into_iter()
            .map(|size| {
                let rgba = art::render(&svg, size);
                let mut data = rgba.pixels;
                // RGBA to ARGB32 in network byte order.
                for pixel in data.as_chunks_mut::<4>().0 {
                    pixel.rotate_right(1);
                }
                Icon {
                    width: rgba.size as i32,
                    height: rgba.size as i32,
                    data,
                }
            })
            .collect()
    }

    impl ksni::Tray for Item {
        fn id(&self) -> String {
            "io.github.fballiano.drivecraft".into()
        }

        fn title(&self) -> String {
            "DriveCraft".into()
        }

        /// The left click: show the window, or hide it when it is in front.
        fn activate(&mut self, _x: i32, _y: i32) {
            self.send(TrayAction::Toggle);
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            self.icon.clone()
        }

        fn tool_tip(&self) -> ToolTip {
            ToolTip {
                title: "DriveCraft".into(),
                description: self.status.clone(),
                ..Default::default()
            }
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            let item = |label: &str, action: TrayAction| -> MenuItem<Self> {
                StandardItem {
                    label: label.into(),
                    activate: Box::new(move |item: &mut Self| item.send(action)),
                    ..Default::default()
                }
                .into()
            };
            vec![
                item(t("Open DriveCraft"), TrayAction::Open),
                MenuItem::Separator,
                StandardItem {
                    label: self.status.clone(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
                item(t("Sync now"), TrayAction::SyncNow),
                item(t("Open DriveCraft folder"), TrayAction::OpenDrive),
                MenuItem::Separator,
                item(t("Quit DriveCraft"), TrayAction::Quit),
            ]
        }
    }

    pub fn create(ctx: egui::Context, tx: Sender<TrayAction>) -> Result<Tray, String> {
        let item = Item {
            tx,
            ctx,
            icon: icon_for(TrayState::Idle),
            status: t("Starting…").into(),
        };
        // A Flatpak cannot own the D-Bus name `org.kde.StatusNotifierItem-*`.
        // Without a StatusNotifierWatcher, spawn returns an error.
        let handle = item
            .disable_dbus_name(drivecraft_core::flatpak::is_sandboxed())
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(Tray {
            handle,
            shown: None,
            language: i18n::language(),
        })
    }

    impl Tray {
        pub fn set_state(&mut self, state: TrayState, text: &str) {
            // ksni reads the menu again after an update, in the new language.
            let language = i18n::language();
            if self.language != language {
                self.language = language;
                self.handle.update(|_| {});
            }
            if self
                .shown
                .as_ref()
                .is_some_and(|(s, t)| *s == state && t == text)
            {
                return;
            }
            let icon = self
                .shown
                .as_ref()
                .is_none_or(|(s, _)| *s != state)
                .then(|| icon_for(state));
            let status = text.to_string();
            // ksni compares the properties after the update and tells the panel.
            self.handle.update(move |item| {
                if let Some(icon) = icon {
                    item.icon = icon;
                }
                item.status = status;
            });
            self.shown = Some((state, text.to_string()));
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod imp {
    use super::*;

    pub struct Tray;

    pub fn create(_ctx: egui::Context, _tx: Sender<TrayAction>) -> Result<Tray, String> {
        Err("the tray icon is not available on this platform yet".into())
    }

    impl Tray {
        pub fn set_state(&mut self, _state: TrayState, _text: &str) {}
    }
}

pub use imp::{Tray, create};

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::art;

    /// Each state has its color, on a light and on a dark menu bar. Writes
    /// the icons to `target/screenshots/tray-*.png`.
    #[test]
    fn each_state_has_a_badge_of_its_color() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/screenshots");
        std::fs::create_dir_all(&dir).unwrap();
        for (state, name, strongest) in [
            (TrayState::UpToDate, "done", Some(1)),
            (TrayState::Syncing, "sync", Some(2)),
            (TrayState::Error, "error", Some(0)),
            (TrayState::Idle, "idle", None),
        ] {
            for dark in [false, true] {
                let svg = imp::svg(state, dark);
                let mode = if dark { "dark" } else { "light" };
                std::fs::write(
                    dir.join(format!("tray-{name}-{mode}.png")),
                    art::png(&svg, 176),
                )
                .unwrap();
                // A point in the badge, below its sign.
                let icon = art::render(&svg, 240);
                let at = ((213 * icon.size + 175) * 4) as usize;
                let color = &icon.pixels[at..at + 4];
                assert_eq!(color[3], 255, "{name}");
                let max = (0..3).max_by_key(|i| color[*i]).unwrap();
                match strongest {
                    Some(i) => assert_eq!(max, i, "{name}: {color:?}"),
                    None => assert!(color[2] - color[0] < 10, "{name}: {color:?}"),
                }
            }
        }
    }
}
