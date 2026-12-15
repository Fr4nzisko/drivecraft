//! What the engine and the app say about the on-demand files in Finder
//! (`ondemand`, only on macOS). Each system compiles these types.

use serde::{Deserialize, Serialize};

/// Where the content of a file or a folder is. An item without a mode has the
/// mode of the folder above it. The top folder has `Demand`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// "Always Keep on This Device": macOS downloads it and never removes it.
    Keep,
    /// "Download on Demand": macOS downloads it when a program opens it, and
    /// can remove the copy when the disk is full.
    Demand,
    /// "Online Only": as `Demand`, but the copy goes away soon after the use.
    Online,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Keep, Mode::Demand, Mode::Online];

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Keep => "keep",
            Mode::Demand => "demand",
            Mode::Online => "online",
        }
    }

    pub fn parse(text: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.as_str() == text)
    }
}

/// The permission of the user in an item of a different person, as OneDrive
/// gives it. DriveCraft changes no such item: this only selects the text that
/// tells the user what to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// The user can change the item online.
    Edit,
    /// The user can only open the item.
    View,
    /// OneDrive did not tell, for example for a permission through a group.
    Unknown,
}

impl Access {
    pub fn as_str(self) -> &'static str {
        match self {
            Access::Edit => "edit",
            Access::View => "view",
            Access::Unknown => "",
        }
    }

    pub fn parse(text: &str) -> Access {
        match text {
            "edit" => Access::Edit,
            "view" => Access::View,
            _ => Access::Unknown,
        }
    }
}

/// A top-level folder, or an item with a mode of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub id: String,
    pub path: String,
    pub mode: Mode,
}

#[derive(Clone, Debug)]
pub enum Report {
    /// Files or modes changed. Finder must ask for the changes.
    Changed { account: String, places: Vec<Place> },
    /// Remove the local copy of an item. It stays online and in Finder.
    /// `quiet`: the user did not ask for it now, so an error needs no message.
    Free {
        account: String,
        id: String,
        quiet: bool,
    },
    /// Remove the local copies of files that the user did not use for a long
    /// time (`ondemand::idle`): the identifiers, with the space of each one.
    FreeUnused {
        account: String,
        items: Vec<(String, u64)>,
    },
    /// The user selected "Share Link", "View Online", or "Get Local Path".
    Link {
        account: String,
        id: String,
        action: crate::links::Action,
    },
    /// This Mac and the cloud changed the same file, or two files have the same
    /// name. Both stay; `name` is the name of the version from this Mac.
    Conflict { account: String, name: String },
    /// The user changed an item that a different person shares. The change
    /// stays on this Mac.
    NotYours {
        account: String,
        name: String,
        access: Access,
    },
    /// A change did not go online. macOS must try again.
    Retry(String),
    /// The files of an account on this Mac changed: a download or a change
    /// ended. The space that they use is different now.
    LocalSize,
    /// The user selected "Selective Sync" in Finder.
    Open(String),
    /// "Open in DriveCraft" for a section of the location in Finder.
    Section {
        account: String,
        section: crate::browse::Section,
    },
}
