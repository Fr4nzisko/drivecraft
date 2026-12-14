// "Always Keep on This Device" and "Free Up Space" for folders, and "Share
// Link", "View Online", and "Get Local Path" for one file or folder, in the
// context menu of Finder.
//
// The extension only shows the items and sends the paths. DriveCraft checks
// them, syncs, and downloads the files or removes the local copies
// (crates/core/src/finder_menu.rs). The sandbox lets it send a notification
// with a name and a text, and write in one private folder. Any program can send
// a notification, so a request for a link goes through that folder.

import Cocoa
import FinderSync
import SwiftUI

// crates/app/src/finder_menu.rs has the same names.
private let prefix = (Bundle.main.bundleIdentifier ?? "io.github.fballiano.drivecraft.menu") + "."
private let hello = Notification.Name(prefix + "hello")
private let state = Notification.Name(prefix + "state")
private let keep = Notification.Name(prefix + "keep")
private let free = Notification.Name(prefix + "free")
private let item = Notification.Name(prefix + "item")

/// The private folder of the requests. DriveCraft makes it, and gives it the
/// bundle ID of this extension as its name. In a sandbox, the home folder of
/// Foundation is the container.
private let requests: URL? = {
    guard let name = Bundle.main.bundleIdentifier, let home = getpwuid(getuid())?.pointee.pw_dir
    else { return nil }
    return URL(fileURLWithPath: String(cString: home))
        .appendingPathComponent("Library/Application Support/\(name)")
}()

/// `ItemRequest` in crates/core/src/finder_menu.rs.
private struct ItemRequest: Encodable {
    let action: String
    let path: String
}

/// The paths are full paths. `on` and `off` are the switches of the folders,
/// `going` the folders that the next sync removes from this Mac, `onedrive` the
/// folders of the OneDrive accounts.
private struct State: Decodable {
    var keep: String?
    var free: String?
    var share: String?
    var online: String?
    var path: String?
    var onedrive: [String]?
    var roots: [String]?
    var on: [String]?
    var off: [String]?
    var going: [String]?
}

private func isInside(_ path: String, _ folder: String) -> Bool {
    path.hasPrefix(folder + "/")
}

@objc(DriveCraftMenu)
final class DriveCraftMenu: FIFinderSync {
    private var keepTitle = "Always Keep on This Device"
    private var freeTitle = "Free Up Space"
    private var shareTitle = "Share Link"
    private var onlineTitle = "View Online"
    private var pathTitle = "Get Local Path"
    private var roots: [String] = []
    private var onedrive: [String] = []
    private var switches: [String: Bool] = [:]
    private var going: [String] = []

    override init() {
        super.init()
        DistributedNotificationCenter.default().addObserver(
            self, selector: #selector(update(_:)), name: state, object: nil,
            suspensionBehavior: .deliverImmediately)
        send(hello, "")
    }

    @objc private func update(_ notification: Notification) {
        guard let text = notification.object as? String,
            let new = try? JSONDecoder().decode(State.self, from: Data(text.utf8))
        else { return }
        keepTitle = new.keep ?? keepTitle
        freeTitle = new.free ?? freeTitle
        shareTitle = new.share ?? shareTitle
        onlineTitle = new.online ?? onlineTitle
        pathTitle = new.path ?? pathTitle
        roots = (new.roots ?? []).map(\.precomposedStringWithCanonicalMapping)
        onedrive = (new.onedrive ?? []).map(\.precomposedStringWithCanonicalMapping)
        switches = [:]
        for path in new.on ?? [] { switches[path.precomposedStringWithCanonicalMapping] = true }
        for path in new.off ?? [] { switches[path.precomposedStringWithCanonicalMapping] = false }
        going = (new.going ?? []).map(\.precomposedStringWithCanonicalMapping)
        FIFinderSyncController.default().directoryURLs = Set(
            (new.roots ?? []).map { URL(fileURLWithPath: $0, isDirectory: true) })
    }

    /// What the menu offers for a folder. `choices` in
    /// crates/core/src/finder_menu.rs has the same rules.
    private func choices(_ path: String) -> (keep: Bool, free: Bool) {
        let around = switches.filter { $0.key == path || isInside(path, $0.key) }
        let on = around.max { $0.key.utf8.count < $1.key.utf8.count }?.value ?? false
        let inside = switches.filter { isInside($0.key, path) }.values
        let free = on || inside.contains(true)
        if free { return (!on || inside.contains(false), true) }
        let leaves = going.contains { $0 == path || isInside($0, path) || isInside(path, $0) }
        return (leaves, false)
    }

    /// The selected folders, and what each one offers. Empty when one of the
    /// selected items has no menu.
    private func selection() -> [(path: String, keep: Bool, free: Bool)] {
        let urls = FIFinderSyncController.default().selectedItemURLs() ?? []
        let items = urls.map { url -> (path: String, keep: Bool, free: Bool) in
            let values = try? url.resourceValues(forKeys: [.isDirectoryKey])
            guard values?.isDirectory ?? url.hasDirectoryPath else { return (url.path, false, false) }
            let choices = choices(url.path.precomposedStringWithCanonicalMapping)
            return (url.path, choices.keep, choices.free)
        }
        return items.allSatisfy { $0.keep || $0.free } ? items : []
    }

    override func menu(for kind: FIMenuKind) -> NSMenu? {
        guard kind == .contextualMenuForItems else { return nil }
        let menu = NSMenu(title: "")
        menu.autoenablesItems = false
        if let path = single()?.precomposedStringWithCanonicalMapping {
            // OneDrive cannot share the top folder.
            if onedrive.contains(where: { isInside(path, $0) }) {
                add(to: menu, shareTitle, "link", #selector(shareLink(_:)), true)
            }
            if onedrive.contains(where: { path == $0 || isInside(path, $0) }) {
                add(to: menu, onlineTitle, "globe", #selector(viewOnline(_:)), true)
            }
            if roots.contains(where: { path == $0 || isInside(path, $0) }) {
                add(to: menu, pathTitle, "doc.on.doc", #selector(localPath(_:)), true)
            }
        }
        let items = selection()
        if !items.isEmpty {
            // A full folder has a check mark: there is nothing more to keep.
            let canKeep = items.contains { $0.keep }
            add(to: menu, keepTitle, canKeep ? "arrow.down.circle" : "checkmark.circle.fill",
                #selector(alwaysKeep(_:)), canKeep)
            add(to: menu, freeTitle, "cloud", #selector(freeUpSpace(_:)),
                items.contains { $0.free })
        }
        return menu.items.isEmpty ? nil : menu
    }

    /// The path of the selected item, when there is only one.
    private func single() -> String? {
        let urls = FIFinderSyncController.default().selectedItemURLs() ?? []
        return urls.count == 1 ? urls[0].path : nil
    }

    private func add(
        to menu: NSMenu, _ title: String, _ symbol: String, _ action: Selector, _ enabled: Bool
    ) {
        let item = NSMenuItem(title: title, action: action, keyEquivalent: "")
        item.image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
        item.isEnabled = enabled
        menu.addItem(item)
    }

    @objc func alwaysKeep(_ sender: AnyObject?) {
        request(keep, selection().filter(\.keep).map(\.path))
    }

    @objc func freeUpSpace(_ sender: AnyObject?) {
        request(free, selection().filter(\.free).map(\.path))
    }

    /// The window belongs to this extension, so DriveCraft does not open. An
    /// older macOS has no files on demand, and no server for this window:
    /// there, DriveCraft makes the link.
    @objc func shareLink(_ sender: AnyObject?) {
        guard #available(macOS 13.0, *), let path = single(), let file = ShareClient.endpoint,
            (try? file.checkResourceIsReachable()) == true
        else { return request("share") }
        DispatchQueue.main.async { ShareWindow.show(path) }
    }

    @objc func viewOnline(_ sender: AnyObject?) { request("view") }
    @objc func localPath(_ sender: AnyObject?) { request("path") }

    private func request(_ action: String) {
        guard let path = single(), let requests,
            let data = try? JSONEncoder().encode(ItemRequest(action: action, path: path))
        else { return }
        let name = UUID().uuidString
        do {
            try data.write(to: requests.appendingPathComponent(name))
            send(item, name)
        } catch {
            NSLog("DriveCraft: cannot write the request: \(error)")
        }
    }

    private func request(_ name: Notification.Name, _ paths: [String]) {
        guard !paths.isEmpty, let data = try? JSONEncoder().encode(paths),
            let text = String(data: data, encoding: .utf8)
        else { return }
        send(name, text)
    }

    private func send(_ name: Notification.Name, _ text: String) {
        DistributedNotificationCenter.default().postNotificationName(
            name, object: text, userInfo: nil, deliverImmediately: true)
    }
}

/// "Share Link" for the files in a local folder. The files on demand have a
/// sheet of Finder (macos/FinderShare).
@available(macOS 13.0, *)
@MainActor
private enum ShareWindow {
    private static var window: NSWindow?

    static func show(_ path: String) {
        window?.close()
        let model = ShareModel(client: ShareClient(item: ["path": path])) { window?.close() }
        let new = NSWindow(
            contentRect: NSRect(origin: .zero, size: ShareView.size),
            styleMask: [.titled, .fullSizeContentView], backing: .buffered, defer: false)
        new.titleVisibility = .hidden
        new.titlebarAppearsTransparent = true
        new.isMovableByWindowBackground = true
        new.isReleasedWhenClosed = false
        new.level = .floating
        let host = NSHostingView(rootView: ShareView(model: model).ignoresSafeArea())
        new.contentView = host
        new.setContentSize(ShareView.size)
        new.center()
        window = new
        NSApplication.shared.activate(ignoringOtherApps: true)
        new.makeKeyAndOrderFront(nil)
    }
}
