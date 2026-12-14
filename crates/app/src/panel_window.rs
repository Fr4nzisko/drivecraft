//! The window of the panel of the macOS menu bar (panel.rs draws it).
//!
//! It is a second egui viewport without a title bar, under the tray icon. It
//! is a deferred viewport, so it repaints on its own: eframe slows down the
//! main window while that window is hidden. The window exists only while the
//! panel is open, so a closed panel uses no GPU memory and draws nothing.
//!
//! AppKit does what winit cannot: the position under the icon, the panel over
//! a full-screen app, and the clicks in other apps, which close the panel.
//! It also gives the panel the keyboard without the activation of DriveCraft:
//! when an app becomes active, macOS goes to the Space of its window, away
//! from the work of the user.

use std::ptr::NonNull;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use block2::RcBlock;
use eframe::egui::{self, Pos2, Rect, Vec2, ViewportBuilder, ViewportCommand, ViewportId};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{ClassType, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventMask, NSPanel, NSPopUpMenuWindowLevel, NSScreen, NSStatusItem,
    NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::NSString;

use crate::panel::{self, Action, Local, View};
use crate::tray::TrayAction;

/// The title finds the window in AppKit. No one sees it.
const TITLE: &str = "DriveCraft panel";
/// The space between the menu bar and the panel, and at the screen edges.
const GAP: f32 = 6.0;
/// A click on the icon takes the focus from the panel, and that closes it.
/// The same click must not open it again.
const SAME_CLICK: Duration = Duration::from_millis(400);

/// The tray icon and the usable area of its screen, in points from the top
/// left corner of the main screen.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    icon: Rect,
    screen: Rect,
}

/// A screen, and its area without the menu bar and the Dock.
struct Screen {
    frame: Rect,
    usable: Rect,
}

impl Place {
    pub fn under(item: &NSStatusItem) -> Option<Place> {
        let mtm = MainThreadMarker::new()?;
        let window = item.button(mtm)?.window()?;
        let screens = NSScreen::screens(mtm);
        // AppKit counts from the bottom left corner of the main screen, which
        // is the first one in the list.
        let height = screens.firstObject()?.frame().size.height;
        let rect = |r: objc2_foundation::NSRect| {
            Rect::from_min_size(
                Pos2::new(
                    r.origin.x as f32,
                    (height - r.origin.y - r.size.height) as f32,
                ),
                Vec2::new(r.size.width as f32, r.size.height as f32),
            )
        };
        let screens: Vec<Screen> = screens
            .iter()
            .map(|s| Screen {
                frame: rect(s.frame()),
                usable: rect(s.visibleFrame()),
            })
            .collect();
        let mouse = NSEvent::mouseLocation();
        let mouse = Pos2::new(mouse.x as f32, (height - mouse.y) as f32);
        Place::find(rect(window.frame()), mouse, &screens)
    }

    /// Each screen can have a menu bar with the icon, but AppKit gives the
    /// window of only one icon, and that window has no `screen`. So the mouse
    /// tells which icon the user clicked.
    fn find(icon: Rect, mouse: Pos2, screens: &[Screen]) -> Option<Place> {
        let on = |p: Pos2| screens.iter().find(|s| s.frame.contains(p));
        if let Some(s) = on(mouse)
            && !s.frame.contains(icon.center())
            && mouse.y <= s.frame.top() + icon.height()
        {
            let top = Pos2::new(mouse.x, s.frame.top() + icon.height() / 2.0);
            return Some(Place {
                icon: Rect::from_center_size(top, icon.size()),
                screen: s.usable,
            });
        }
        // While a menu bar is hidden, its icons are above the screen.
        let far = |s: &Screen| s.frame.distance_sq_to_pos(icon.center());
        let s = screens.iter().min_by(|a, b| far(a).total_cmp(&far(b)))?;
        Some(Place {
            icon,
            screen: s.usable,
        })
    }

    /// The panel is centered under the icon, and stays on the screen.
    fn panel(&self, size: Vec2) -> Pos2 {
        let left = self.screen.left() + GAP;
        let right = (self.screen.right() - GAP - size.x).max(left);
        Pos2::new(
            (self.icon.center().x - size.x / 2.0).clamp(left, right),
            self.icon.bottom().max(self.screen.top()) + GAP,
        )
    }
}

struct Shared {
    view: View,
    local: Local,
    actions: Vec<Action>,
    had_focus: bool,
}

#[derive(Default)]
pub struct PanelWindow {
    open: Option<Open>,
    closed: Option<Instant>,
    /// The tab and the form stay for the next time.
    local: Local,
    /// Where the click monitor sends `TrayAction::ClickOutside`.
    clicks: Option<Sender<TrayAction>>,
}

struct Open {
    shared: Arc<Mutex<Shared>>,
    position: Pos2,
    /// The passes of the main window since the panel opened.
    passes: u32,
    /// Some after AppKit showed the window.
    shown: Option<Shown>,
    _monitor: Option<Monitor>,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn id() -> ViewportId {
    ViewportId::from_hash_of("panel")
}

impl PanelWindow {
    pub fn send_clicks_to(&mut self, clicks: Sender<TrayAction>) {
        self.clicks = Some(clicks);
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// True for the first passes of the main window after the panel opened.
    pub fn is_new(&self) -> bool {
        self.open.as_ref().is_some_and(|o| o.passes <= 3)
    }

    pub fn open(&mut self, ctx: &egui::Context, place: &Place, view: View) {
        if self.closed.is_some_and(|t| t.elapsed() < SAME_CLICK) {
            return;
        }
        self.open = Some(Open {
            shared: Arc::new(Mutex::new(Shared {
                view,
                local: std::mem::take(&mut self.local),
                actions: Vec::new(),
                had_focus: false,
            })),
            position: place.panel(panel::SIZE),
            passes: 0,
            shown: None,
            _monitor: self
                .clicks
                .clone()
                .and_then(|tx| Monitor::start(tx, ctx.clone())),
        });
        // A hidden main window runs no UI pass, and the panel needs one.
        ctx.send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
    }

    pub fn close(&mut self, ctx: &egui::Context) {
        let Some(open) = self.open.take() else {
            return;
        };
        self.local = std::mem::take(&mut lock(&open.shared).local);
        self.closed = Some(Instant::now());
        // Before the title changes, and before winit closes the window.
        drop(open.shown);
        if let Some(window) = find() {
            window.orderOut(None);
            // AppKit can keep a closed window for some time. `find` must not
            // give it to the next panel.
            window.setTitle(&NSString::new());
        }
        // The next pass of the main window has no panel: egui removes it.
        ctx.send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
    }

    pub fn take_actions(&mut self) -> Vec<Action> {
        self.open
            .as_ref()
            .map(|o| std::mem::take(&mut lock(&o.shared).actions))
            .unwrap_or_default()
    }

    /// Gives the panel a new state. It repaints only after a change.
    pub fn update(&mut self, ctx: &egui::Context, view: View) {
        let Some(open) = &mut self.open else {
            return;
        };
        if open.shown.is_none()
            && let Some(window) = find()
        {
            open.shown = Some(present(&window));
            ctx.request_repaint_of(id());
        }
        let mut shared = lock(&open.shared);
        if shared.view != view {
            shared.view = view;
            ctx.request_repaint_of(id());
        }
    }

    /// Declares the viewport in a UI pass of the main window. Each pass needs
    /// it while the panel is open.
    pub fn show(&mut self, ctx: &egui::Context) {
        let Some(open) = &mut self.open else {
            return;
        };
        open.passes += 1;
        if open.shown.is_none() {
            // `update` shows the window after this pass made it.
            ctx.request_repaint();
        }
        let builder = ViewportBuilder::default()
            .with_title(TITLE)
            .with_inner_size(panel::SIZE)
            .with_position(open.position)
            .with_resizable(false)
            .with_decorations(false)
            .with_transparent(true)
            .with_has_shadow(true)
            .with_visible(false);
        let shared = open.shared.clone();
        ctx.show_viewport_deferred(id(), builder, move |ui, _| {
            let shared = &mut *lock(&shared);
            let mut actions = panel::show(ui, &shared.view, &mut shared.local);
            let (focused, close) = ui.input(|i| {
                let v = i.viewport();
                (v.focused == Some(true), v.close_requested())
            });
            if close || (shared.had_focus && !focused) {
                actions.push(Action::Close);
            }
            shared.had_focus |= focused;
            if !actions.is_empty() {
                shared.actions.append(&mut actions);
                ui.ctx().request_repaint_of(ViewportId::ROOT);
            }
        });
    }
}

fn find() -> Option<Retained<NSWindow>> {
    let app = NSApplication::sharedApplication(MainThreadMarker::new()?);
    app.windows()
        .iter()
        .find(|w| w.title().to_string() == TITLE)
        .map(|w| w.retain())
}

define_class!(
    /// The class of the window while it is on screen. Only an `NSPanel` can
    /// have the keyboard while a different app is active, and winit 0.30
    /// makes only an `NSWindow`.
    // SAFETY: NSPanel has no subclassing requirements. The class has no
    // instance variables and no `Drop`.
    #[unsafe(super(NSPanel))]
    #[thread_kind = MainThreadOnly]
    #[name = "DriveCraftMenuBarPanel"]
    struct MenuBarPanel;

    impl MenuBarPanel {
        // A window without a title bar refuses the keyboard by default.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }
    }
);

/// The window while it is on screen. At the end, the window gets its own
/// class again: winit observes the window, and AppKit can keep that in the
/// class. So winit closes the same window that it made.
struct Shown(Option<(Retained<NSWindow>, &'static AnyClass)>);

impl Drop for Shown {
    fn drop(&mut self) {
        if let Some((window, class)) = self.0.take() {
            window.orderOut(None);
            // SAFETY: the window had this class when winit made it.
            unsafe { AnyObject::set_class(&window, class) };
        }
    }
}

/// Makes the window a panel that does not activate DriveCraft.
fn make_panel(window: &Retained<NSWindow>) -> Shown {
    let object: &AnyObject = window;
    let before = object.class();
    let panel = MenuBarPanel::class();
    // The panel uses the memory of the window, so it must not need more.
    if panel.instance_size() > before.instance_size() {
        return Shown(None);
    }
    // SAFETY: `MenuBarPanel` is an NSWindow with other methods only, and the
    // check above proves that its instance variables fit. `Shown` sets the
    // class back. This runs on the main thread (`present`).
    unsafe { AnyObject::set_class(object, panel) };
    window.setStyleMask(window.styleMask() | NSWindowStyleMask::NonactivatingPanel);
    window.setHidesOnDeactivate(false);
    // AppKit tells the window server about the style only when it makes a
    // window, so a click in the panel would still activate DriveCraft.
    // SAFETY: the method takes a BOOL, and the check proves that it exists.
    unsafe {
        let prevents = sel!(_setPreventsActivation:);
        let known: bool = msg_send![&**window, respondsToSelector: prevents];
        if known {
            let _: () = msg_send![&**window, _setPreventsActivation: true];
        }
        // A new style takes the keyboard from the view of winit.
        let view: Option<Retained<AnyObject>> = msg_send![&**window, contentView];
        let _: bool = msg_send![&**window, makeFirstResponder: view.as_deref()];
    }
    Shown(Some((window.clone(), before)))
}

/// Shows the window over the other windows, also over a full-screen app, and
/// gives it the keyboard. The active app stays active, so macOS does not
/// change the Space.
fn present(window: &Retained<NSWindow>) -> Shown {
    window.setLevel(NSPopUpMenuWindowLevel);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::MoveToActiveSpace
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::Transient
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    round_corners(window);
    let shown = make_panel(window);
    // `makeKeyAndOrderFront` can leave the window of an inactive app behind
    // the windows of the active one.
    window.orderFrontRegardless();
    window.makeKeyWindow();
    shown
}

/// eframe gives the surface of this window no alpha, because the main window
/// is opaque. So the corners outside the frame of the panel were black. The
/// layer of the window cuts them off.
fn round_corners(window: &NSWindow) {
    let radius = f64::from(crate::theme::RADIUS_LG);
    // SAFETY: the selectors are of NSWindow, NSView, and CALayer, with their
    // documented types. `present` runs on the main thread.
    unsafe {
        let view: Option<Retained<AnyObject>> = msg_send![window, contentView];
        let Some(view) = view else { return };
        let _: () = msg_send![&*view, setWantsLayer: true];
        let layer: Option<Retained<AnyObject>> = msg_send![&*view, layer];
        if let Some(layer) = layer {
            let _: () = msg_send![&*layer, setCornerRadius: radius];
            let _: () = msg_send![&*layer, setMasksToBounds: true];
        }
        let _: () = msg_send![window, invalidateShadow];
    }
}

/// Sees the mouse clicks in other apps. It needs no permission, because it
/// does not see the keyboard. It runs only while the panel is open.
struct Monitor(Retained<AnyObject>);

impl Monitor {
    fn start(clicks: Sender<TrayAction>, ctx: egui::Context) -> Option<Monitor> {
        let block = RcBlock::new(move |_: NonNull<NSEvent>| {
            let _ = clicks.send(TrayAction::ClickOutside);
            ctx.request_repaint();
        });
        let mask =
            NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown | NSEventMask::OtherMouseDown;
        NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &block).map(Monitor)
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        // SAFETY: the object comes from `addGlobalMonitor…`, and this is the
        // only call that removes it.
        unsafe { NSEvent::removeMonitor(&self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(icon_x: f32, screen: Rect) -> Place {
        Place {
            icon: Rect::from_min_size(
                Pos2::new(icon_x, screen.top() - 24.0),
                Vec2::new(30.0, 24.0),
            ),
            screen,
        }
    }

    #[test]
    fn the_panel_is_under_the_icon_and_on_the_screen() {
        let size = Vec2::new(360.0, 560.0);
        let main = Rect::from_min_max(Pos2::new(0.0, 24.0), Pos2::new(1440.0, 900.0));
        assert_eq!(
            place(1000.0, main).panel(size),
            Pos2::new(1015.0 - 180.0, 30.0)
        );
        // Near the right edge and the left edge.
        assert_eq!(place(1400.0, main).panel(size).x, 1440.0 - 6.0 - 360.0);
        assert_eq!(place(10.0, main).panel(size).x, 6.0);
        // A second screen to the left of the main one.
        let left = Rect::from_min_max(Pos2::new(-1920.0, -100.0), Pos2::new(0.0, 900.0));
        let pos = place(-40.0, left).panel(size);
        assert_eq!(pos, Pos2::new(-366.0, -94.0));
    }

    #[test]
    fn the_mouse_tells_which_icon_the_user_clicked() {
        let screen = |x: f32, y: f32| Screen {
            frame: Rect::from_min_size(Pos2::new(x, y), Vec2::new(1500.0, 900.0)),
            usable: Rect::from_min_size(Pos2::new(x, y + 30.0), Vec2::new(1500.0, 870.0)),
        };
        let screens = [screen(0.0, 0.0), screen(-1500.0, 180.0)];
        let icon = Rect::from_min_size(Pos2::new(-600.0, 180.0), Vec2::new(40.0, 30.0));
        let at = |x: f32, y: f32| Place::find(icon, Pos2::new(x, y), &screens).unwrap();
        // The icon that AppKit knows.
        assert_eq!(at(-580.0, 190.0).icon, icon);
        assert_eq!(at(-580.0, 190.0).screen, screens[1].usable);
        // The icon on the other screen.
        let other = at(900.0, 10.0);
        assert_eq!(other.icon.center(), Pos2::new(900.0, 15.0));
        assert_eq!(other.screen, screens[0].usable);
        // VoiceOver presses the icon without the mouse.
        assert_eq!(at(700.0, 400.0).icon, icon);
        // A hidden menu bar: the icon is above its screen.
        let above = icon.translate(Vec2::new(0.0, -60.0));
        let hidden = Place::find(above, Pos2::new(700.0, 400.0), &screens).unwrap();
        assert_eq!(hidden.screen, screens[1].usable);
        assert_eq!(hidden.panel(Vec2::new(300.0, 500.0)).y, 210.0 + GAP);
        assert!(Place::find(icon, Pos2::ZERO, &[]).is_none());
    }
}
