//! The DriveCraft core. It controls rclone and contains all sync logic.
//! It has no UI code, so other front ends can use it too.

pub mod browse;
pub mod cloud_link;
pub mod disk;
pub mod engine;
pub mod finder;
pub mod finder_menu;
pub mod flatpak;
pub mod free;
pub mod google;
pub mod history;
pub mod i18n;
pub mod icloud;
pub mod kdrive;
pub mod links;
pub mod listings;
pub mod nextcloud;
#[cfg(target_os = "macos")]
pub mod ondemand;
pub mod onedrive;
pub mod other_clients;
pub mod pixeldrain;
pub mod providers;
pub mod rclone;
pub mod s3;
pub mod settings;
pub mod sftp;
#[cfg(target_os = "macos")]
mod share;
pub mod signin;
pub mod snapshot;
pub mod storage;
pub mod traffic;
pub mod update;

pub use engine::{
    Command, DirList, EngineHandle, Event, FolderSize, Notify, Prefs, RemoteFile, Transfer, spawn,
};
pub use history::HistoryEntry;
pub use providers::{
    Field, PROVIDERS, Provider, SignIn, Step, available_providers, provider, provider_label,
};
pub use settings::{Account, KeepState, Perf, Settings};
pub use signin::SignInStep;
pub use snapshot::{ChangeKind, FileChange};
pub use traffic::Traffic;
