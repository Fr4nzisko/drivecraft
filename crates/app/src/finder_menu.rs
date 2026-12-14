//! Talks to the Finder extension (`macos/FinderMenu`: "Always Keep on
//! This Device", "Free Up Space", "Share Link", "View Online", and "Get Local
//! Path").
//!
//! The extension runs in a sandbox, so it cannot read the settings. Both sides
//! use distributed notifications: a sandboxed program can send only a name and
//! a text. Any program can send them too, so the engine checks each path
//! (`drivecraft_core::finder_menu::resolve`). "Share Link" and the others must
//! come from the extension, so they come in a file of a private folder.

use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex, PoisonError};

use block2::RcBlock;
use drivecraft_core::finder_menu::{ItemRequest, take_request};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2_foundation::{
    NSBundle, NSDistributedNotificationCenter, NSFileManager, NSNotification, NSString,
};

// macos/FinderMenu/Menu.swift has the same names.
const HELLO: &str = "hello";
const STATE: &str = "state";
const KEEP: &str = "keep";
const FREE: &str = "free";
/// One file or folder: the text is the name of the request file.
const ITEM: &str = "item";

/// A click in the menu.
pub enum Request {
    Keep(Vec<PathBuf>),
    Free(Vec<PathBuf>),
    Item(ItemRequest),
}

/// The private folder of the requests. `scripts/package.sh` lets the sandbox of
/// the extension write in it.
fn request_folder() -> Option<PathBuf> {
    let app = NSBundle::mainBundle().bundleIdentifier()?;
    let home = NSFileManager::defaultManager().homeDirectoryForCurrentUser();
    let home = PathBuf::from(home.path()?.to_string());
    Some(home.join(format!("Library/Application Support/{app}.menu")))
}

/// The full name of a notification: the bundle ID of the extension first. So
/// a test copy with a different bundle ID does not talk to the installed one.
fn full_name(name: &str) -> Retained<NSString> {
    let app = NSBundle::mainBundle().bundleIdentifier();
    let app = app.map_or("io.github.fballiano.drivecraft".into(), |id| id.to_string());
    NSString::from_str(&format!("{app}.menu.{name}"))
}

pub struct FinderMenu {
    /// The last state, for an extension that starts later.
    state: Arc<Mutex<String>>,
    requests: Receiver<Request>,
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

impl FinderMenu {
    /// `wake` runs when a request comes.
    pub fn new(wake: impl Fn() + Clone + 'static) -> FinderMenu {
        let state = Arc::new(Mutex::new(String::new()));
        let answer = state.clone();
        let (tx, requests) = channel();
        let clicks = |make: fn(Vec<PathBuf>) -> Request| {
            let (tx, wake) = (tx.clone(), wake.clone());
            move |text: String| {
                let paths = drivecraft_core::finder_menu::request(&text);
                if !paths.is_empty() && tx.send(make(paths)).is_ok() {
                    wake();
                }
            }
        };
        // Requests that no DriveCraft took are old: they must not run now.
        let folder = request_folder().filter(|folder| {
            let _ = std::fs::remove_dir_all(folder);
            drivecraft_core::settings::create_private_dir(folder).is_ok()
        });
        let (item_tx, item_wake) = (tx.clone(), wake.clone());
        let observers = vec![
            observe(ITEM, move |name| {
                let request = folder.as_deref().and_then(|f| take_request(f, &name));
                if request.is_some_and(|r| item_tx.send(Request::Item(r)).is_ok()) {
                    item_wake();
                }
            }),
            observe(HELLO, move |_| {
                let state = answer.lock().unwrap_or_else(PoisonError::into_inner);
                if !state.is_empty() {
                    post(&state);
                }
            }),
            observe(KEEP, clicks(Request::Keep)),
            observe(FREE, clicks(Request::Free)),
        ];
        FinderMenu {
            state,
            requests,
            observers,
        }
    }

    pub fn update(&self, state: String) {
        let mut last = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if *last != state {
            post(&state);
            *last = state;
        }
    }

    pub fn requests(&self) -> impl Iterator<Item = Request> + '_ {
        self.requests.try_iter()
    }
}

impl Drop for FinderMenu {
    fn drop(&mut self) {
        // Without DriveCraft, the menu has no items.
        post("{}");
        let center = NSDistributedNotificationCenter::defaultCenter();
        for observer in &self.observers {
            let observer: &AnyObject = observer.as_ref();
            // SAFETY: `addObserverForName…` gave this observer.
            unsafe { center.removeObserver(observer) };
        }
    }
}

fn observe(
    name: &str,
    run: impl Fn(String) + 'static,
) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    let block = RcBlock::new(move |n: NonNull<NSNotification>| {
        // SAFETY: the notification is valid during the call.
        let object = unsafe { n.as_ref() }.object();
        let text = object.and_then(|o| o.downcast::<NSString>().ok());
        run(text.map(|t| t.to_string()).unwrap_or_default());
    });
    // SAFETY: the main thread calls the block: the center delivers on the
    // thread that uses it, and the app uses it only on the main thread.
    unsafe {
        NSDistributedNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(&full_name(name)),
            None,
            None,
            &block,
        )
    }
}

/// Sends the state. "Immediately": else it waits while Finder is in front.
fn post(state: &str) {
    // SAFETY: a notification with a text and no user info.
    unsafe {
        NSDistributedNotificationCenter::defaultCenter()
            .postNotificationName_object_userInfo_deliverImmediately(
                &full_name(STATE),
                Some(&NSString::from_str(state)),
                None,
                true,
            );
    }
}
