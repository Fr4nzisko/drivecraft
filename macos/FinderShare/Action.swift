import FileProviderUI
import SwiftUI

/// "Share Link" for the files on demand. Finder shows this view as a sheet of
/// its own window, so DriveCraft does not open.
@objc(DriveCraftShare)
final class ShareAction: FPUIActionExtensionViewController {
    override func loadView() {
        view = NSView(frame: NSRect(origin: .zero, size: ShareView.size))
        preferredContentSize = ShareView.size
    }

    override func prepare(
        forAction action: String, itemIdentifiers items: [NSFileProviderItemIdentifier]
    ) {
        guard let item = items.first, let domain = extensionContext.domainIdentifier
        else { return cancel() }
        Self.engineID(item, domain) { id in
            DispatchQueue.main.async {
                guard let id else { return self.cancel() }
                self.show(["account": domain.rawValue, "id": id])
            }
        }
    }

    /// macOS gives this extension a number of its own for an item
    /// ("__fp/fs/fileID(…)"), not the identifier of the engine. The path of the
    /// item leads to it. Nothing downloads.
    private static func engineID(
        _ item: NSFileProviderItemIdentifier, _ domain: NSFileProviderDomainIdentifier,
        _ done: @escaping (String?) -> Void
    ) {
        // The engine calls the top folder "root".
        if item == .rootContainer { return done("root") }
        guard item.rawValue.hasPrefix("__fp/") else { return done(item.rawValue) }
        let place = NSFileProviderDomain(identifier: domain, displayName: "")
        guard let manager = NSFileProviderManager(for: place) else { return done(nil) }
        manager.getUserVisibleURL(for: item) { url, _ in
            guard let url else { return done(nil) }
            NSFileProviderManager.getIdentifierForUserVisibleFile(at: url) { id, found, _ in
                guard let id, found == domain else { return done(nil) }
                done(id == .rootContainer ? "root" : id.rawValue)
            }
        }
    }

    private func show(_ item: [String: String]) {
        let model = ShareModel(client: ShareClient(item: item)) { [weak self] in
            self?.extensionContext.completeRequest()
        }
        let host = NSHostingView(rootView: ShareView(model: model))
        host.frame = view.bounds
        host.autoresizingMask = [.width, .height]
        view.addSubview(host)
    }

    /// The other extension never asks for a sign-in here.
    override func prepare(forError error: Error) { cancel() }

    private func cancel() {
        extensionContext.cancelRequest(
            withError: NSError(
                domain: FPUIErrorDomain, code: Int(FPUIExtensionErrorCode.userCancelled.rawValue)))
    }
}
