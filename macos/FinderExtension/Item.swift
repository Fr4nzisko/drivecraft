import FileProvider
import UniformTypeIdentifiers

/// An item in an answer of the engine (`ondemand::store::Item`).
struct Entry: Decodable {
    let id: String
    let parent: String
    let name: String
    let is_dir: Bool
    let size: Int64
    let mtime: Int64
    let version: String
    /// The mode that the item has itself ("" without one), and the mode that
    /// applies (`finder::Mode`).
    var own = ""
    var mode = "demand"
    /// The item belongs to a different person (`ondemand::shared`).
    var read_only: Bool? = nil
    /// The permission of the user in an item of a different person: "edit",
    /// "view", or "" when OneDrive does not tell (`finder::Access`).
    var access: String? = nil
    /// A part of the sections, such as "Recent" (`ondemand::nav`).
    var nav: Bool? = nil
    /// The path that a link gives. Only the sections have links.
    var target: String? = nil
}

/// The top folder has a fixed name in the engine.
func engineID(_ id: NSFileProviderItemIdentifier) -> String {
    id == .rootContainer ? "root" : id.rawValue
}

private func finderID(_ id: String) -> NSFileProviderItemIdentifier {
    id == "root" ? .rootContainer : NSFileProviderItemIdentifier(id)
}

/// An item. Finder shows the cloud icon and "Download Now" by itself.
class Item: NSObject, NSFileProviderItem, NSFileProviderItemDecorating {
    fileprivate let entry: Entry

    fileprivate init(_ entry: Entry) { self.entry = entry }

    static func make(_ entry: Entry) -> Item {
        if entry.mode == "photo" { return Photo(entry) }
        return symbol(entry).map { Section(entry, $0) } ?? Item(entry)
    }

    // macOS stops the extension when an item has no name, also for the top
    // folder. Finder shows the name of the domain, not this one.
    static let root = Item(
        Entry(id: "root", parent: "root", name: "DriveCraft", is_dir: true, size: 0, mtime: 0, version: ""))

    var itemIdentifier: NSFileProviderItemIdentifier { finderID(entry.id) }
    var parentItemIdentifier: NSFileProviderItemIdentifier { finderID(entry.parent) }
    var filename: String { entry.name }
    // Not `.allowsTrashing`: macOS could download a folder to move it to the
    // Trash of this Mac. A deleted item goes to the recycle bin of OneDrive.
    var capabilities: NSFileProviderItemCapabilities {
        // For a folder, "reading" lists it, and "writing" adds items to it.
        // Finder sets no tag (color) on an item that this Mac cannot write. The
        // engine refuses each change (`Request::refused`), so the files of
        // other people stay as they are. Without "writing", Finder also shows
        // a lock on the icon.
        if entry.read_only == true || entry.nav == true { return [.allowsReading, .allowsWriting] }
        if entry.id == "root" { return [.allowsReading, .allowsWriting] }
        return [
            .allowsReading, .allowsWriting, .allowsRenaming, .allowsReparenting, .allowsDeleting,
        ]
    }
    // macOS gives the policy of a folder to the items in it.
    var contentPolicy: NSFileProviderContentPolicy {
        switch entry.own {
        case "keep": return .downloadEagerlyAndKeepDownloaded
        case "online": return .downloadLazilyAndEvictOnRemoteUpdate
        case "demand": return .downloadLazily
        default: return entry.id == "root" ? .downloadLazily : .inherited
        }
    }
    // The rules of the context menu (build.sh) read it.
    var userInfo: [AnyHashable: Any]? {
        [
            "mode": entry.mode, "shared": entry.read_only == true, "nav": entry.nav == true,
            "access": entry.access ?? "",
            "section": entry.id == "shared" || (entry.nav == true && !entry.id.contains("|")),
        ]
    }
    // Finder shows the cloud icon for an item without a local copy, and no
    // icon for a copy. The badge (build.sh) marks "Always Keep on This Device".
    var decorations: [NSFileProviderItemDecorationIdentifier]? {
        guard entry.mode == "keep", entry.id != "root",
            let id = Bundle.main.bundleIdentifier
        else { return [] }
        return [NSFileProviderItemDecorationIdentifier("\(id).keep")]
    }
    // Also for a folder: the size of all files in it, without a download.
    var documentSize: NSNumber? { entry.size < 0 || entry.id == "root" ? nil : NSNumber(value: entry.size) }
    var contentModificationDate: Date? {
        entry.mtime == 0 ? nil : Date(timeIntervalSince1970: Double(entry.mtime) / 1000)
    }
    var symlinkTargetPath: String? { entry.target }
    var contentType: UTType {
        if entry.target != nil { return .symbolicLink }
        if entry.is_dir { return .folder }
        return UTType(
            filenameExtension: (entry.name as NSString).pathExtension, conformingTo: .data) ?? .data
    }
    /// What is different from an item without its own icon.
    fileprivate var look: String { entry.nav == true ? "/2" : "" }
    var itemVersion: NSFileProviderItemVersion {
        let metadata = "\(entry.parent)/\(entry.name)/\(entry.mtime)/\(entry.size)/\(entry.own)/\(entry.mode)/\(entry.read_only == true)/\(entry.access ?? "")\(look)"
        return NSFileProviderItemVersion(
            // A version has a limit of 128 bytes, and a path can be longer.
            contentVersion: Data((entry.target.map { String(stableHash($0), radix: 16) } ?? entry.version).utf8),
            metadataVersion: Data(String(stableHash(metadata), radix: 16).utf8))
    }
}

/// A section ("Recent" and the others), with a symbol on its folder icon. From
/// macOS 26 on, Finder reads the symbol from an extended attribute; an older
/// macOS shows a normal folder. Only these folders have `extendedAttributes`:
/// for any other item, macOS would replace the attributes that the user set.
/// Also not "Shared with me": its tag (color) went away with them.
private final class Section: Item {
    private let symbol: String

    init(_ entry: Entry, _ symbol: String) {
        self.symbol = symbol
        super.init(entry)
    }

    override var look: String { super.look + "/" + symbol }
    @objc var extendedAttributes: [String: Data] {
        ["com.apple.icon.folder#S": Data("{\"sym\":\"\(symbol)\"}".utf8)]
    }
}

/// A photo in the section "Photos", only to look at it. The file mode 0400
/// tells the apps that they cannot change it, without the lock that Finder
/// shows for an item without the right to write.
private final class Photo: Item {
    @objc var fileSystemFlags: NSFileProviderFileSystemFlags { .userReadable }
}

/// The symbol of a section (`ondemand::nav`), or nil for any other item.
private func symbol(_ entry: Entry) -> String? {
    guard entry.is_dir else { return nil }
    switch entry.id {
    case "nav": return "cloud.fill"
    case "nav/recent": return "clock.fill"
    case "nav/recent/word": return "w.square.fill"
    case "nav/recent/excel": return "x.square.fill"
    case "nav/recent/powerpoint": return "p.square.fill"
    case "nav/recent/other": return "doc.fill"
    case "nav/photos": return "photo.fill"
    case "nav/by": return "arrowshape.turn.up.right.fill"
    case "nav/people": return "person.crop.circle.fill"
    case "nav/bin": return "trash.fill"
    default: return entry.id.hasPrefix("nav/people/") ? "person.fill" : nil
    }
}

/// FNV-1a: `Hasher` gives a different value in each process.
private func stableHash(_ text: String) -> UInt64 {
    text.utf8.reduce(0xcbf2_9ce4_8422_2325) { ($0 ^ UInt64($1)) &* 0x100_0000_01b3 }
}
