import FileProvider
import Foundation

/// The Finder extension of DriveCraft. It shows the files of one account (one
/// "domain"). It has no sync logic: the engine answers each question of macOS,
/// and makes each change online.
@objc(DriveCraftFinder)
final class Extension: NSObject, NSFileProviderReplicatedExtension, NSFileProviderCustomAction,
    NSFileProviderThumbnailing
{
    private let engine: Engine
    private let manager: NSFileProviderManager?

    required init(domain: NSFileProviderDomain) {
        engine = Engine(account: domain.identifier.rawValue)
        manager = NSFileProviderManager(for: domain)
        super.init()
    }

    func invalidate() {}

    func item(
        for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest,
        completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void
    ) -> Progress {
        switch identifier {
        case .rootContainer:
            completionHandler(Item.root, nil)
        case .trashContainer, .workingSet:
            completionHandler(nil, NSFileProviderError(.noSuchItem))
        default:
            engine.ask("item", ["id": engineID(identifier)]) { result in
                switch result {
                case .success(let answer): completionHandler(answer.item.map(Item.make), nil)
                case .failure(let error): completionHandler(nil, error)
                }
            }
        }
        return Progress()
    }

    func fetchContents(
        for identifier: NSFileProviderItemIdentifier, version: NSFileProviderItemVersion?,
        request: NSFileProviderRequest,
        completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void
    ) -> Progress {
        let progress = Progress(totalUnitCount: -1)
        let manager = manager
        let target = Result {
            guard let manager else { throw NSFileProviderError(.serverUnreachable) }
            // macOS takes the file only from its own temporary folder.
            return try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
        }
        let connection = engine.ask(
            "fetch", ["id": engineID(identifier)],
            progress: { progress.completedUnitCount = $0 },
            file: try? target.get()
        ) { result in
            do {
                guard let entry = try result.get().item
                else { throw NSFileProviderError(.serverUnreachable) }
                completionHandler(try target.get(), Item.make(entry), nil)
            } catch {
                if let target = try? target.get() { try? FileManager.default.removeItem(at: target) }
                completionHandler(nil, nil, error)
            }
        }
        progress.cancellationHandler = { connection.cancel() }
        return progress
    }

    /// The pictures of photos and documents come from OneDrive: no download of
    /// the files. macOS asks only for the files that it shows, and keeps the
    /// pictures until the content changes.
    func fetchThumbnails(
        for identifiers: [NSFileProviderItemIdentifier], requestedSize size: CGSize,
        perThumbnailCompletionHandler found: @escaping (NSFileProviderItemIdentifier, Data?, Error?) -> Void,
        completionHandler: @escaping (Error?) -> Void
    ) -> Progress {
        let progress = Progress(totalUnitCount: Int64(identifiers.count))
        let values: [String: Any] = [
            "ids": identifiers.map(engineID), "large": max(size.width, size.height) > 176,
        ]
        let connection = engine.ask("thumbnails", values) { result in
            switch result {
            case .success(let answer):
                for id in identifiers {
                    let picture = answer.pictures?[engineID(id)]
                    found(id, picture.flatMap { Data(base64Encoded: $0) }, nil)
                    progress.completedUnitCount += 1
                }
                completionHandler(nil)
            case .failure(let error): completionHandler(error)
            }
        }
        progress.cancellationHandler = { connection.cancel() }
        return progress
    }

    // MARK: - The context menu (the actions are in build.sh)

    func performAction(
        identifier: NSFileProviderExtensionActionIdentifier,
        onItemsWithIdentifiers items: [NSFileProviderItemIdentifier],
        completionHandler: @escaping (Error?) -> Void
    ) -> Progress {
        let action = identifier.rawValue.split(separator: ".").last.map(String.init) ?? ""
        let requests: [(String, [String: String])]
        switch action {
        case "select": requests = [("open", [:])]
        // `links::Action` in the core has the same names.
        case "view", "path":
            requests = items.map { ("link", ["id": engineID($0), "action": action]) }
        case "page": requests = items.map { ("section", ["id": engineID($0)]) }
        case "restore": requests = items.map { ("restore", ["id": engineID($0)]) }
        case "free": requests = items.map { ("free", ["id": engineID($0)]) }
        default: requests = items.map { ("mode", ["id": engineID($0), "mode": action]) }
        }
        send(requests[...], completionHandler)
        return Progress()
    }

    /// Sends the requests one after the other, and stops at an error.
    private func send(
        _ requests: ArraySlice<(String, [String: String])>, _ done: @escaping (Error?) -> Void
    ) {
        guard let (op, values) = requests.first else { return done(nil) }
        engine.ask(op, values) { result in
            switch result {
            case .success: self.send(requests.dropFirst(), done)
            case .failure(let error): done(error)
            }
        }
    }

    // MARK: - The changes of the user (crates/core/src/ondemand/write.rs)

    func createItem(
        basedOn template: NSFileProviderItem, fields: NSFileProviderItemFields, contents url: URL?,
        options: NSFileProviderCreateItemOptions, request: NSFileProviderRequest,
        completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void
    ) -> Progress {
        let type = template.contentType ?? .data
        // The cloud has no links. The link stays on this Mac.
        if type == .symbolicLink || type == .aliasFile {
            completionHandler(nil, [], false, NSFileProviderError(.excludedFromSync))
            return Progress()
        }
        let folder = type.conforms(to: .directory)
        var values: [String: Any] = [
            "parent": engineID(template.parentItemIdentifier), "name": template.filename,
            "is_dir": folder,
        ]
        if !folder && url == nil && !options.contains(.mayAlreadyExist) {
            // The answer "no item" would delete the file on this Mac.
            guard (template.documentSize??.int64Value ?? 0) == 0 else {
                completionHandler(nil, [], false, NSFileProviderError(.cannotSynchronize))
                return Progress()
            }
            values["size"] = 0
        }
        return write("create", values, folder ? nil : url, template, completionHandler)
    }

    func modifyItem(
        _ item: NSFileProviderItem, baseVersion version: NSFileProviderItemVersion,
        changedFields: NSFileProviderItemFields, contents newContents: URL?,
        options: NSFileProviderModifyItemOptions, request: NSFileProviderRequest,
        completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void
    ) -> Progress {
        let real: NSFileProviderItemFields = [.contents, .filename, .parentItemIdentifier]
        if changedFields.isDisjoint(with: real) {
            // Only local details, such as the last use: the item of the cloud stays.
            return self.item(for: item.itemIdentifier, request: request) { item, error in
                completionHandler(item, [], false, error)
            }
        }
        if changedFields.contains(.contents) && newContents == nil {
            completionHandler(nil, [], false, NSFileProviderError(.cannotSynchronize))
            return Progress()
        }
        var values: [String: Any] = [
            "id": engineID(item.itemIdentifier),
            "base": String(decoding: version.contentVersion, as: UTF8.self),
            "here_parent": engineID(item.parentItemIdentifier), "here_name": item.filename,
        ]
        if changedFields.contains(.filename) { values["name"] = item.filename }
        if changedFields.contains(.parentItemIdentifier) {
            values["parent"] = engineID(item.parentItemIdentifier)
        }
        let contents = changedFields.contains(.contents) ? newContents : nil
        return write("modify", values, contents, item, completionHandler)
    }

    private func write(
        _ op: String, _ values: [String: Any], _ contents: URL?, _ item: NSFileProviderItem,
        _ done: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void
    ) -> Progress {
        let progress = Progress(totalUnitCount: -1)
        var values = values
        if contents != nil, let date = item.contentModificationDate ?? nil {
            values["mtime"] = Int64(date.timeIntervalSince1970 * 1000)
        }
        let connection = engine.ask(
            op, values, progress: { progress.completedUnitCount = $0 }, upload: contents
        ) { result in
            switch result {
            case .success(let answer):
                done(answer.item.map(Item.make), [], answer.refetch == true, nil)
            case .failure(let error):
                done(nil, [], false, error)
            }
        }
        progress.cancellationHandler = { connection.cancel() }
        return progress
    }

    func deleteItem(
        identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion,
        options: NSFileProviderDeleteItemOptions, request: NSFileProviderRequest,
        completionHandler: @escaping (Error?) -> Void
    ) -> Progress {
        let progress = Progress(totalUnitCount: -1)
        let values: [String: Any] = [
            "id": engineID(identifier),
            "base": String(decoding: version.contentVersion, as: UTF8.self),
            "recursive": options.contains(.recursive),
        ]
        let connection = engine.ask("delete", values) { result in
            switch result {
            case .success: completionHandler(nil)
            case .failure(let error): completionHandler(error)
            }
        }
        progress.cancellationHandler = { connection.cancel() }
        return progress
    }

    func enumerator(
        for containerItemIdentifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest
    ) throws -> NSFileProviderEnumerator {
        if containerItemIdentifier == .trashContainer {
            throw CocoaError(.featureUnsupported)
        }
        return Enumerator(engine: engine, container: containerItemIdentifier)
    }
}

final class Enumerator: NSObject, NSFileProviderEnumerator {
    private let engine: Engine
    private let container: NSFileProviderItemIdentifier

    init(engine: Engine, container: NSFileProviderItemIdentifier) {
        self.engine = engine
        self.container = container
    }

    func invalidate() {}

    func enumerateItems(
        for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage
    ) {
        // macOS lists each folder when the user opens it. The working set
        // only gives the changes.
        if container == .workingSet {
            observer.finishEnumerating(upTo: nil)
            return
        }
        let first =
            page == NSFileProviderPage.initialPageSortedByDate as NSFileProviderPage
            || page == NSFileProviderPage.initialPageSortedByName as NSFileProviderPage
        let after = first ? "" : String(decoding: page.rawValue, as: UTF8.self)
        engine.ask("list", ["id": engineID(container), "after": after]) { result in
            switch result {
            case .success(let answer):
                let items = answer.items ?? []
                observer.didEnumerate(items.map(Item.make))
                let next = answer.more == true ? items.last.map { Data($0.id.utf8) } : nil
                observer.finishEnumerating(upTo: next.map(NSFileProviderPage.init(rawValue:)))
            case .failure(let error):
                observer.finishEnumeratingWithError(error)
            }
        }
    }

    func enumerateChanges(
        for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor
    ) {
        let since = String(decoding: anchor.rawValue, as: UTF8.self)
        // The engine looks at the sections only when Finder shows them.
        var values = ["anchor": since]
        if container != .workingSet { values["folder"] = engineID(container) }
        engine.ask("changes", values) { result in
            switch result {
            case .success(let answer):
                observer.didUpdate((answer.items ?? []).map(Item.make))
                observer.didDeleteItems(
                    withIdentifiers: (answer.deleted ?? []).map { NSFileProviderItemIdentifier($0) })
                observer.finishEnumeratingChanges(
                    upTo: NSFileProviderSyncAnchor(Data((answer.anchor ?? since).utf8)),
                    moreComing: answer.more == true)
            case .failure(let error):
                observer.finishEnumeratingWithError(error)
            }
        }
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        engine.ask("anchor") { result in
            let anchor = (try? result.get())?.anchor
            completionHandler(anchor.map { NSFileProviderSyncAnchor(Data($0.utf8)) })
        }
    }
}
