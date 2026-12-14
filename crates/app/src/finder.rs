//! The locations of the accounts in Finder (macOS File Provider). The app
//! tells macOS which accounts have a location; the Finder extension in the
//! app bundle (`macos/FinderExtension`) shows their files, with the answers
//! of the engine (`drivecraft_core::ondemand`).

#[cfg(target_os = "macos")]
pub use mac::*;
/// What the user must know about the locations.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum Notice {
    Error(String),
    /// The path of an item in Finder (`local_path`).
    LocalPath(Result<std::path::PathBuf, String>),
    /// A location is gone, but changes that were not online yet are here.
    Kept(std::path::PathBuf),
    /// The copies of unused files that are gone: the account, their number,
    /// and their space.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Freed(String, usize, u64),
    /// A local copy stays.
    NotFree(String),
    /// The folder with the files on demand of an account.
    Location(String, std::path::PathBuf),
    /// macOS shows the files only after the user enables the location: the
    /// account, and true when it is enabled.
    Enabled(String, bool),
}

#[cfg(not(target_os = "macos"))]
pub use other::*;

#[cfg(target_os = "macos")]
mod mac {
    use super::Notice;
    use std::path::PathBuf;
    use std::ptr::NonNull;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;

    use block2::RcBlock;
    use drivecraft_core::Account;
    use objc2::AllocAnyThread;
    use objc2::rc::Retained;
    use objc2_file_provider::{
        NSFileProviderDomain, NSFileProviderDomainRemovalMode, NSFileProviderErrorCode,
        NSFileProviderErrorDomain, NSFileProviderManager,
        NSFileProviderRootContainerItemIdentifier, NSFileProviderWorkingSetContainerItemIdentifier,
    };
    use objc2_foundation::{NSArray, NSBundle, NSError, NSFileManager, NSString, NSURL, ns_string};

    /// The space that macOS frees by itself when a program needs it. System
    /// Settings and Finder count it as available. `free` is without it.
    pub fn purgeable(free: u64) -> u64 {
        use objc2_foundation::{NSNumber, NSURLVolumeAvailableCapacityForImportantUsageKey};
        let home = NSURL::fileURLWithPath(&objc2_foundation::NSHomeDirectory());
        let mut value = None;
        // SAFETY: the value of this key is a number.
        let available = unsafe {
            home.getResourceValue_forKey_error(
                &mut value,
                NSURLVolumeAvailableCapacityForImportantUsageKey,
            )
            .ok()
            .and(value)
            .and_then(|v| v.downcast::<NSNumber>().ok())
        };
        available.map_or(0, |n| n.as_u64().saturating_sub(free))
    }

    /// The shared folder in the Info.plist, from the home folder.
    /// `scripts/package.sh` writes it, so `cargo run` has none.
    fn folder() -> Option<Retained<NSString>> {
        if !objc2::available!(macos = 13.0) {
            return None;
        }
        NSBundle::mainBundle()
            .objectForInfoDictionaryKey(ns_string!("DriveCraftFinderFolder"))?
            .downcast::<NSString>()
            .ok()
    }

    /// True when this build can show files in Finder.
    pub fn supported() -> bool {
        folder().is_some()
    }

    /// The folder that the app shares with the extension.
    pub fn shared_folder() -> Option<PathBuf> {
        // Not $HOME: the extension uses the home folder of the account.
        let home = NSFileManager::defaultManager().homeDirectoryForCurrentUser();
        Some(PathBuf::from(home.path()?.to_string()).join(folder()?.to_string()))
    }

    /// What macOS must know about an account: its id and its name. A
    /// finished sign-in again is a change too: macOS then tries again.
    /// The last part is the local folder that shows the files on demand
    /// (`Command::LinkFolder`), if it does not sync.
    type Location = (String, String, bool, Option<PathBuf>);

    pub struct Finder {
        /// True when the engine accepts the questions of the extension.
        ready: bool,
        shown: Option<Vec<Location>>,
        notices: (Sender<Notice>, Receiver<Notice>),
        /// Wakes the app when a path comes.
        pub wake: Option<eframe::egui::Context>,
    }

    impl Default for Finder {
        fn default() -> Self {
            Finder {
                ready: false,
                shown: None,
                notices: channel(),
                wake: None,
            }
        }
    }

    impl Finder {
        pub fn ready(&mut self) {
            self.ready = true;
            self.shown = None;
        }

        /// The messages of macOS since the last call.
        pub fn notices(&self) -> Vec<Notice> {
            self.notices.1.try_iter().collect()
        }

        /// Gives each account with `in_finder` a location, and removes the
        /// other locations of DriveCraft. The files stay online.
        pub fn show(&mut self, accounts: &[Account]) {
            if !self.ready {
                return;
            }
            let wanted: Vec<Location> = accounts
                .iter()
                .filter(|a| a.in_finder)
                .map(|a| {
                    let folder = (!a.local_sync).then(|| a.local_dir.clone());
                    (a.id.clone(), a.name.clone(), a.needs_sign_in, folder)
                })
                .collect();
            if self.shown.as_ref() == Some(&wanted) {
                return;
            }
            self.shown = Some(wanted.clone());
            for (id, name, ..) in &wanted {
                let wake = self.wake.clone();
                let domain = domain(id, name);
                let notices = self.notices.0.clone();
                let id = id.clone();
                let done = RcBlock::new(move |e: *mut NSError| match error(e) {
                    Some(e) => {
                        let _ = notices.send(Notice::Error(e));
                    }
                    None => {
                        try_again(&id);
                        check_enabled(&id, notices.clone(), wake.clone());
                        // Also for an account whose local folder syncs: the
                        // Storage page reads the location.
                        find_location(&id, notices.clone(), wake.clone());
                    }
                });
                unsafe { NSFileProviderManager::addDomain_completionHandler(&domain, &done) };
            }
            let notices = self.notices.0.clone();
            let found = RcBlock::new(
                move |domains: NonNull<NSArray<NSFileProviderDomain>>, e: *mut NSError| {
                    if let Some(e) = error(e) {
                        let _ = notices.send(Notice::Error(e));
                        return;
                    }
                    for domain in unsafe { domains.as_ref() } {
                        let id = unsafe { domain.identifier() }.to_string();
                        if wanted.iter().any(|(w, ..)| *w == id) {
                            continue;
                        }
                        let notices = notices.clone();
                        let done = RcBlock::new(move |kept: *mut NSURL, e: *mut NSError| {
                            if let Some(e) = error(e) {
                                let _ = notices.send(Notice::Error(e));
                            }
                            // SAFETY: the address is valid during the call.
                            let kept = unsafe { kept.as_ref() }.and_then(|u| u.path());
                            if let Some(kept) = kept {
                                let _ = notices.send(Notice::Kept(kept.to_string().into()));
                            }
                        });
                        // macOS keeps the changes that are not online yet.
                        unsafe {
                            NSFileProviderManager::removeDomain_mode_completionHandler(
                                &domain,
                                NSFileProviderDomainRemovalMode::PreserveDirtyUserData,
                                &done,
                            );
                        }
                    }
                },
            );
            unsafe { NSFileProviderManager::getDomainsWithCompletionHandler(&found) };
        }

        /// Removes the local copy of an item. It stays in Finder. macOS
        /// refuses while it still knows an old mode ("always keep") or while a
        /// program uses the file, so this tries for some seconds.
        pub fn free(&self, account: &str, item: &str, quiet: bool) {
            let notices = self.notices.0.clone();
            let (account, item) = (account.to_string(), item.to_string());
            std::thread::spawn(move || {
                let mut last = String::new();
                for _ in 0..20 {
                    let Some(manager) = manager(&account) else {
                        return;
                    };
                    match evict(&manager, &item) {
                        Ok(()) => return,
                        Err(e) => last = e,
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
                if !quiet {
                    let _ = notices.send(Notice::NotFree(last));
                }
            });
        }

        /// Removes the copies of unused files, one after the other. Each one
        /// gets one try: a copy that macOS keeps (a change that is not online
        /// yet, a program that uses it) waits for the next day.
        pub fn free_unused(&self, account: String, items: Vec<(String, u64)>) {
            let (notices, wake) = (self.notices.0.clone(), self.wake.clone());
            std::thread::spawn(move || {
                let Some(manager) = manager(&account) else {
                    return;
                };
                let freed: Vec<u64> = items
                    .iter()
                    .filter(|(id, _)| evict(&manager, id).is_ok())
                    .map(|(_, bytes)| *bytes)
                    .collect();
                if !freed.is_empty() {
                    let bytes = freed.iter().sum();
                    let _ = notices.send(Notice::Freed(account, freed.len(), bytes));
                    if let Some(ctx) = &wake {
                        ctx.request_repaint();
                    }
                }
            });
        }

        /// Asks macOS for the path of an item. It downloads nothing.
        pub fn local_path(&self, account: &str, item: &str) {
            let Some(manager) = manager(account) else {
                return;
            };
            let (notices, wake) = (self.notices.0.clone(), self.wake.clone());
            let found = RcBlock::new(move |url: *mut NSURL, e: *mut NSError| {
                // SAFETY: the address is valid during the call.
                let path = unsafe { url.as_ref() }.and_then(|u| u.path());
                let _ = notices.send(Notice::LocalPath(match path {
                    Some(path) => Ok(path.to_string().into()),
                    None => Err(error(e).unwrap_or_default()),
                }));
                // The window can be hidden.
                if let Some(ctx) = &wake {
                    ctx.request_repaint();
                }
            });
            // SAFETY: the constant of the framework lives as long as the app.
            let root = unsafe { NSFileProviderRootContainerItemIdentifier };
            let item = NSString::from_str(item);
            // The engine and the extension call the top folder "root".
            let item = if item.to_string() == "root" {
                root
            } else {
                &item
            };
            unsafe {
                manager.getUserVisibleURLForItemIdentifier_completionHandler(item, &found);
            }
        }

        /// Opens the location of an account in Finder. There, the user can
        /// also enable it.
        pub fn open(&self, account: &str) {
            let Some(manager) = manager(account) else {
                return;
            };
            let notices = self.notices.0.clone();
            let found = RcBlock::new(move |url: *mut NSURL, e: *mut NSError| {
                // SAFETY: the address is valid during the call.
                let path = unsafe { url.as_ref() }.and_then(|u| u.path());
                let opened = match path {
                    Some(path) => std::process::Command::new("/usr/bin/open")
                        .arg(path.to_string())
                        .spawn()
                        .map(|_| ())
                        .map_err(|e| e.to_string()),
                    None => Err(error(e).unwrap_or_default()),
                };
                if let Err(e) = opened {
                    let _ = notices.send(Notice::Error(e));
                }
            });
            unsafe {
                manager.getUserVisibleURLForItemIdentifier_completionHandler(
                    NSFileProviderRootContainerItemIdentifier,
                    &found,
                );
            }
        }

        /// Asks for the location of an account again (`Notice::Location`).
        pub fn location(&self, account: &str) {
            find_location(account, self.notices.0.clone(), self.wake.clone());
        }

        /// Asks if the user enabled the location (`Notice::Enabled`).
        pub fn check(&self, account: &str) {
            if self.ready {
                check_enabled(account, self.notices.0.clone(), self.wake.clone());
            }
        }

        /// A change did not go online: macOS tries again.
        pub fn retry(&self, account: &str) {
            try_again(account);
        }

        /// Files of an account changed online: macOS asks for the changes.
        pub fn changed(&self, account: &str) {
            if let Some(manager) = manager(account) {
                signal(&manager);
            }
        }
    }

    fn domain(id: &str, name: &str) -> Retained<NSFileProviderDomain> {
        unsafe {
            let domain = NSFileProviderDomain::initWithIdentifier_displayName(
                NSFileProviderDomain::alloc(),
                &NSString::from_str(id),
                &NSString::from_str(name),
            );
            // A delete goes to the recycle bin of the provider.
            domain.setSupportsSyncingTrash(false);
            domain
        }
    }

    /// The name of the domain has no effect here: macOS uses the identifier.
    fn manager(id: &str) -> Option<Retained<NSFileProviderManager>> {
        unsafe { NSFileProviderManager::managerForDomain(&domain(id, id)) }
    }

    /// Asks macOS to remove the local copy of an item, and waits for the
    /// answer. macOS never removes a copy with changes that are not online.
    fn evict(manager: &NSFileProviderManager, item: &str) -> Result<(), String> {
        let (tx, rx) = channel();
        let done = RcBlock::new(move |e: *mut NSError| {
            let _ = tx.send(error(e));
        });
        unsafe {
            manager.evictItemWithIdentifier_completionHandler(&NSString::from_str(item), &done);
        }
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(None) => Ok(()),
            Ok(Some(e)) => Err(e),
            Err(e) => Err(e.to_string()),
        }
    }

    fn signal(manager: &NSFileProviderManager) {
        // An error here needs no message: macOS also asks at the next use.
        let done = RcBlock::new(|_: *mut NSError| {});
        unsafe {
            manager.signalEnumeratorForContainerItemIdentifier_completionHandler(
                NSFileProviderWorkingSetContainerItemIdentifier,
                &done,
            );
        }
    }

    /// DriveCraft runs, the account has a sign-in, or its server answers
    /// again: macOS repeats the requests that failed before.
    fn try_again(id: &str) {
        let Some(manager) = manager(id) else { return };
        for code in [
            NSFileProviderErrorCode::ServerUnreachable,
            NSFileProviderErrorCode::NotAuthenticated,
            NSFileProviderErrorCode::InsufficientQuota,
        ] {
            let done = RcBlock::new(|_: *mut NSError| {});
            unsafe {
                let error =
                    NSError::errorWithDomain_code_userInfo(NSFileProviderErrorDomain, code.0, None);
                manager.signalErrorResolved_completionHandler(&error, &done);
            }
        }
        signal(&manager);
    }

    fn find_location(id: &str, notices: Sender<Notice>, wake: Option<eframe::egui::Context>) {
        let Some(manager) = manager(id) else { return };
        let id = id.to_string();
        // An error needs no message: the local folder then stays as it is.
        let found = RcBlock::new(move |url: *mut NSURL, _: *mut NSError| {
            // SAFETY: the address is valid during the call.
            if let Some(path) = unsafe { url.as_ref() }.and_then(|u| u.path()) {
                let _ = notices.send(Notice::Location(id.clone(), path.to_string().into()));
                if let Some(ctx) = &wake {
                    ctx.request_repaint();
                }
            }
        });
        unsafe {
            manager.getUserVisibleURLForItemIdentifier_completionHandler(
                NSFileProviderRootContainerItemIdentifier,
                &found,
            );
        }
    }

    /// Tells if the user enabled the location. No notice without a location.
    fn check_enabled(id: &str, notices: Sender<Notice>, wake: Option<eframe::egui::Context>) {
        let id = id.to_string();
        let found = RcBlock::new(
            move |domains: NonNull<NSArray<NSFileProviderDomain>>, _: *mut NSError| {
                let enabled = unsafe { domains.as_ref() }
                    .iter()
                    .find(|d| unsafe { d.identifier() }.to_string() == id)
                    .map(|d| unsafe { d.userEnabled() });
                if let Some(enabled) = enabled {
                    let _ = notices.send(Notice::Enabled(id.clone(), enabled));
                    if let Some(ctx) = &wake {
                        ctx.request_repaint();
                    }
                }
            },
        );
        unsafe { NSFileProviderManager::getDomainsWithCompletionHandler(&found) };
    }

    fn error(e: *mut NSError) -> Option<String> {
        unsafe { e.as_ref() }.map(|e| e.localizedDescription().to_string())
    }
}

#[cfg(not(target_os = "macos"))]
mod other {
    use drivecraft_core::Account;

    pub fn purgeable(_free: u64) -> u64 {
        0
    }

    pub fn supported() -> bool {
        false
    }

    pub fn shared_folder() -> Option<std::path::PathBuf> {
        None
    }

    #[derive(Default)]
    pub struct Finder {}

    impl Finder {
        pub fn ready(&mut self) {}

        pub fn notices(&self) -> Vec<super::Notice> {
            Vec::new()
        }

        pub fn show(&mut self, _accounts: &[Account]) {}

        pub fn changed(&self, _account: &str) {}

        pub fn retry(&self, _account: &str) {}

        pub fn location(&self, _account: &str) {}

        pub fn check(&self, _account: &str) {}

        pub fn open(&self, _account: &str) {}

        pub fn local_path(&self, _account: &str, _item: &str) {}

        pub fn free(&self, _account: &str, _item: &str, _quiet: bool) {}

        pub fn free_unused(&self, _account: String, _items: Vec<(String, u64)>) {}
    }
}
