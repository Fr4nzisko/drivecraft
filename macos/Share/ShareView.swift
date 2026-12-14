// The window "Share": the same steps as on the OneDrive website. The engine
// gives the choices and all texts (crates/core/src/share.rs), and makes the
// links. This file has no rules about permissions.

import AppKit
import SwiftUI

struct ShareChoice: Decodable, Identifiable, Sendable {
    let id: String
    let title: String
    let note: String
    /// Only an audience has these.
    var password: Bool?
    var expires: Bool?
}

/// A link or a person with access (`share::Access`).
struct ShareAccess: Decodable, Identifiable, Sendable {
    let id: String
    let scope: String?
    let role: String?
    let people: [String]
    let url: String?
    let expires: String?
    let password: Bool
    let owner: Bool
    let inherited: Bool
}

struct ShareInfo: Decodable, Sendable {
    let name: String
    let personal: Bool
    let scope: String
    let scopes: [ShareChoice]
    let roles: [ShareChoice]
    let access: [ShareAccess]
    let texts: [String: String]
    /// The language of DriveCraft, which can differ from the one of macOS.
    let language: String
}

private struct Created: Decodable, Sendable {
    let link: ShareAccess
    var reused: Bool?
}

private struct Nothing: Decodable, Sendable {}

@available(macOS 13.0, *)
@MainActor
final class ShareModel: ObservableObject {
    enum Page { case main, settings, access }

    @Published var info: ShareInfo?
    @Published var page = Page.main
    @Published var error: String?
    @Published var busy = false
    @Published var people = ""
    @Published var message = ""
    @Published var link = LinkSettings()
    /// The last link, with its real settings.
    @Published var done: ShareAccess?
    @Published var sent = false
    @Published var reused = false

    let client: ShareClient
    let close: () -> Void

    init(client: ShareClient, close: @escaping () -> Void) {
        self.client = client
        self.close = close
    }

    struct LinkSettings: Equatable {
        var scope = ""
        var role = "view"
        var expires: Date?
        var password = ""
    }

    func text(_ key: String) -> String { info?.texts[key] ?? "" }

    var scope: ShareChoice? { info?.scopes.first { $0.id == link.scope } }

    func load() async {
        do {
            let new: ShareInfo = try await client.ask("share_info")
            if info == nil { link.scope = new.scope }
            info = new
        } catch { show(error) }
    }

    private func show(_ error: Error) {
        let text = error.localizedDescription
        self.error = text.isEmpty ? offlineText : text
    }

    /// `share::plan` refuses a message in the same cases.
    var hasMessage: Bool {
        guard let info else { return false }
        return info.personal
            ? link.scope != "existing"
            : link.scope == "people" && ["edit", "view"].contains(link.role) && link.expires == nil
    }

    var hasPeople: Bool { !people.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
    var canSend: Bool { !busy && hasPeople && link.scope != "existing" }

    func create(send: Bool) async {
        done = nil
        error = nil
        if link.scope == "people" && !hasPeople {
            error = text("need_people")
            return
        }
        busy = true
        defer { busy = false }
        var options: [String: Any] = [
            "scope": link.scope, "role": link.role, "send": send, "people": people,
            "password": link.password,
        ]
        if send && hasMessage { options["message"] = message }
        if let day = link.expires {
            // The link works until the end of the day.
            let end = Calendar.current.dateInterval(of: .day, for: day)?.end ?? day
            options["expires"] = ISO8601DateFormatter().string(from: end.addingTimeInterval(-1))
        }
        do {
            let new: Created = try await client.ask("share_create", ["options": options])
            if !send { copy(new.link) }
            sent = send
            reused = new.reused == true
            done = new.link
            people = send ? "" : people
            message = send ? "" : message
        } catch { show(error) }
        // Also after an error: the access can be different now.
        if let new: ShareInfo = try? await client.ask("share_info") { info = new }
    }

    func copy(_ link: ShareAccess) {
        guard let url = link.url else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(url, forType: .string)
    }

    func remove(_ access: ShareAccess) async {
        busy = true
        defer { busy = false }
        error = nil
        do {
            let _: Nothing = try await client.ask("share_remove", ["permission": access.id])
            if done?.id == access.id { done = nil }
        } catch { show(error) }
        await load()
    }

    /// "Anyone with the link · Can view · until 12/20/26 · with a password".
    func summary(scope: String?, role: String?, expires: Date?, password: Bool) -> String {
        var parts = [info?.scopes.first { $0.id == scope }?.title]
        if scope != "existing" { parts.append(info?.roles.first { $0.id == role }?.title) }
        if let expires {
            let day = day(expires, .abbreviated)
            parts.append(text("until").replacingOccurrences(of: "{date}", with: day))
        }
        if password { parts.append(text("with_password")) }
        return parts.compactMap { $0 }.joined(separator: " · ")
    }

    var locale: Locale { Locale(identifier: info?.language ?? "en") }

    func day(_ date: Date, _ style: Date.FormatStyle.DateStyle) -> String {
        date.formatted(Date.FormatStyle(date: style, time: .omitted, locale: locale))
    }

    func summary(_ access: ShareAccess) -> String {
        summary(
            scope: access.scope, role: access.role, expires: access.expires.flatMap(date),
            password: access.password)
    }

    private func date(_ text: String) -> Date? {
        let format = ISO8601DateFormatter()
        if let date = format.date(from: text) { return date }
        format.formatOptions.insert(.withFractionalSeconds)
        return format.date(from: text)
    }
}

/// The engine does not answer, so it cannot give this text.
private var offlineText: String {
    Locale.preferredLanguages.first?.hasPrefix("es") == true
        ? "DriveCraft no responde. Abre DriveCraft e inténtalo de nuevo."
        : "DriveCraft does not answer. Open DriveCraft, then try again."
}

private func symbol(_ id: String?) -> String {
    switch id {
    case "anyone": return "globe"
    case "organization": return "briefcase"
    case "existing": return "person.crop.circle.badge.checkmark"
    case "people": return "person.crop.circle.badge.plus"
    case "edit": return "pencil"
    case "review": return "text.bubble"
    case "view": return "eye"
    case "block": return "arrow.down.circle.dotted"
    default: return "person.crop.circle"
    }
}

@available(macOS 13.0, *)
struct ShareView: View {
    static let size = CGSize(width: 480, height: 520)

    @ObservedObject var model: ShareModel

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            if model.info == nil {
                loading
            } else {
                switch model.page {
                case .main: MainPage(model: model)
                case .settings: SettingsPage(model: model, draft: model.link)
                case .access: AccessPage(model: model)
                }
            }
        }
        .padding(22)
        .frame(width: Self.size.width, height: Self.size.height, alignment: .topLeading)
        .task { await model.load() }
    }

    private var loading: some View {
        VStack(spacing: 16) {
            Spacer()
            if let error = model.error {
                Image(systemName: "exclamationmark.triangle").font(.largeTitle)
                    .foregroundStyle(.secondary)
                Text(error).multilineTextAlignment(.center)
            } else {
                ProgressView()
            }
            Spacer()
            HStack {
                Spacer()
                // Without an answer, there is no text for this button.
                Button(role: .cancel, action: model.close) { Text("OK") }
                    .keyboardShortcut(.cancelAction)
            }
        }
        .frame(maxWidth: .infinity)
    }
}

@available(macOS 13.0, *)
private struct Header: View {
    @ObservedObject var model: ShareModel
    let title: String
    var back = false

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            if back {
                Button { model.page = .main } label: { Image(systemName: "arrow.left") }
                    .buttonStyle(.borderless).help(model.text("back"))
                    .accessibilityLabel(model.text("back")).padding(.top, 5)
            }
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(.title2.bold()).lineLimit(1).truncationMode(.middle)
                if back {
                    Text(model.info?.name ?? "").foregroundStyle(.secondary)
                        .lineLimit(1).truncationMode(.middle)
                }
            }
            Spacer()
            Button(action: model.close) { Image(systemName: "xmark") }
                .buttonStyle(.borderless).keyboardShortcut(.cancelAction)
                .help(model.text("close")).accessibilityLabel(model.text("close"))
                .padding(.top, 5)
        }
    }
}

/// "Can edit", "Can view", and the others, each with its explanation.
@available(macOS 13.0, *)
private struct RoleMenu: View {
    let roles: [ShareChoice]
    @Binding var role: String
    var compact = false

    var body: some View {
        Menu {
            Picker("", selection: $role) {
                ForEach(roles) { role in
                    Label("\(role.title): \(role.note)", systemImage: symbol(role.id)).tag(role.id)
                }
            }
            .pickerStyle(.inline).labelsHidden()
        } label: {
            let title = roles.first { $0.id == role }?.title ?? ""
            if compact {
                Image(systemName: symbol(role)).accessibilityLabel(title)
            } else {
                Label(title, systemImage: symbol(role)).labelStyle(.titleAndIcon)
            }
        }
        .fixedSize()
        .help(roles.first { $0.id == role }?.title ?? "")
    }
}

@available(macOS 13.0, *)
private struct Box: ViewModifier {
    func body(content: Content) -> some View {
        content
            .background(Color(nsColor: .textBackgroundColor))
            .clipShape(RoundedRectangle(cornerRadius: 8))
            .overlay(RoundedRectangle(cornerRadius: 8).stroke(Color(nsColor: .separatorColor)))
    }
}

@available(macOS 13.0, *)
private struct MainPage: View {
    @ObservedObject var model: ShareModel

    var body: some View {
        let info = model.info!
        Header(
            model: model,
            title: model.text("title").replacingOccurrences(of: "{name}", with: info.name))
        HStack(spacing: 10) {
            Image(systemName: "person").foregroundStyle(.secondary)
            TextField(model.text("people"), text: $model.people)
                .textFieldStyle(.plain)
            Divider().frame(height: 22)
            RoleMenu(roles: info.roles, role: $model.link.role, compact: true)
                .menuStyle(.borderlessButton)
                .disabled(model.link.scope == "existing")
        }
        .padding(.horizontal, 12).frame(height: 42).modifier(Box())
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "square.and.pencil").foregroundStyle(.secondary)
            TextField(
                model.text(model.hasMessage ? "message" : "no_message"), text: $model.message,
                axis: .vertical
            )
            .textFieldStyle(.plain).lineLimit(4...4).disabled(!model.hasMessage)
        }
        .padding(12).modifier(Box())
        // What the link will allow, before it exists.
        VStack(alignment: .leading, spacing: 6) {
            Label {
                Text(model.summary(
                    scope: model.link.scope, role: model.link.role, expires: model.link.expires,
                    password: !model.link.password.isEmpty))
                    .fixedSize(horizontal: false, vertical: true)
            } icon: {
                Image(systemName: symbol(model.link.scope)).foregroundStyle(Color.accentColor)
            }
            if model.link.scope == "anyone" && model.link.role == "edit" {
                Label(model.text("anyone_edits"), systemImage: "exclamationmark.triangle.fill")
                    .font(.callout).foregroundStyle(.orange)
            }
        }
        result
        Spacer(minLength: 0)
        HStack(spacing: 8) {
            faces
            Spacer()
            if model.busy { ProgressView().controlSize(.small) }
            ControlGroup {
                Button { Task { await model.create(send: false) } } label: {
                    Label(model.text("copy"), systemImage: "link").labelStyle(.titleAndIcon)
                }
                Button { model.page = .settings } label: {
                    Image(systemName: "gearshape")
                        .accessibilityLabel(model.text("settings"))
                }
                .help(model.text("settings"))
            }
            .fixedSize().disabled(model.busy)
            Button { Task { await model.create(send: true) } } label: {
                Label(model.text("send"), systemImage: "paperplane").labelStyle(.titleAndIcon)
            }
            .buttonStyle(.borderedProminent).disabled(!model.canSend)
        }
        .controlSize(.large)
    }

    @ViewBuilder private var result: some View {
        if let error = model.error {
            ScrollView {
                Label(error, systemImage: "xmark.octagon.fill").foregroundStyle(.red)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(maxHeight: 90)
        } else if let done = model.done {
            VStack(alignment: .leading, spacing: 4) {
                Label(model.text(model.sent ? "sent" : "copied"), systemImage: "checkmark.circle.fill")
                    .foregroundStyle(.green).font(.headline)
                // The real settings: OneDrive can make them stricter.
                Text(model.summary(done)).font(.callout).foregroundStyle(.secondary)
                if !model.sent {
                    Text(done.url ?? "").font(.callout.monospaced())
                        .lineLimit(1).truncationMode(.middle).textSelection(.enabled)
                }
                if model.reused {
                    Text(model.text("reused")).font(.callout).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(12).frame(maxWidth: .infinity, alignment: .leading).modifier(Box())
        }
    }

    private var faces: some View {
        Button { model.page = .access } label: {
            HStack(spacing: -6) {
                ForEach((model.info?.access ?? []).prefix(4)) { Face(access: $0) }
                Image(systemName: "ellipsis").font(.caption)
                    .frame(width: 26, height: 26)
                    .background(Circle().fill(Color(nsColor: .controlColor)))
                    .overlay(Circle().stroke(Color(nsColor: .separatorColor)))
            }
        }
        .buttonStyle(.plain).help(model.text("access"))
        .accessibilityLabel(model.text("access"))
    }
}

/// The first letters of a person, or the symbol of a link. rclone has no right
/// to read the photos of the people.
@available(macOS 13.0, *)
private struct Face: View {
    let access: ShareAccess

    var body: some View {
        let name = access.scope == nil ? access.people.first : nil
        let words = (name ?? "").split(separator: " ").prefix(2)
        let letters = String(words.compactMap(\.first)).uppercased()
        let hue = Double((name ?? "").unicodeScalars.reduce(0) { ($0 + Int($1.value) * 7) % 360 }) / 360
        ZStack {
            Circle().fill(
                name == nil
                    ? Color(nsColor: .systemGray) : Color(hue: hue, saturation: 0.45, brightness: 0.62))
            if letters.isEmpty {
                Image(systemName: access.scope == nil ? "person.fill" : "link").font(.caption)
            } else {
                Text(letters).font(.system(size: 10, weight: .semibold))
            }
        }
        .foregroundStyle(.white)
        .frame(width: 26, height: 26)
        .overlay(Circle().stroke(Color(nsColor: .windowBackgroundColor), lineWidth: 2))
    }
}

@available(macOS 13.0, *)
private struct SettingsPage: View {
    @ObservedObject var model: ShareModel
    @State var draft: ShareModel.LinkSettings
    @State private var calendar = false

    private var scope: ShareChoice? { model.info?.scopes.first { $0.id == draft.scope } }

    var body: some View {
        Header(model: model, title: model.text("settings"), back: true)
        ScrollView {
            VStack(alignment: .leading, spacing: 10) {
                Text(model.text("works_for")).font(.headline)
                ForEach(model.info?.scopes ?? []) { scope in
                    row(scope)
                    Divider()
                }
                if draft.scope != "existing" {
                    Text(model.text("more")).font(.headline).padding(.top, 6)
                    HStack(spacing: 16) {
                        RoleMenu(roles: model.info?.roles ?? [], role: $draft.role)
                        if scope?.expires == true { expiration }
                    }
                    if scope?.password == true {
                        HStack {
                            Image(systemName: "lock").frame(width: 22)
                            SecureField(model.text("password"), text: $draft.password)
                                .textFieldStyle(.roundedBorder)
                        }
                    }
                }
            }
            .padding(.trailing, 4)
        }
        HStack {
            Spacer()
            Button(model.text("apply")) {
                // An audience without these settings must not keep them.
                if scope?.expires != true { draft.expires = nil }
                if scope?.password != true { draft.password = "" }
                if draft != model.link { model.done = nil }
                model.link = draft
                model.error = nil
                model.page = .main
            }
            .buttonStyle(.borderedProminent).controlSize(.large).keyboardShortcut(.defaultAction)
        }
    }

    private func row(_ scope: ShareChoice) -> some View {
        let on = draft.scope == scope.id
        return Button { draft.scope = scope.id } label: {
            HStack(spacing: 12) {
                Image(systemName: symbol(scope.id)).font(.title3)
                    .foregroundStyle(on ? Color.accentColor : .secondary).frame(width: 26)
                VStack(alignment: .leading, spacing: 1) {
                    Text(scope.title).fontWeight(on ? .semibold : .regular)
                    Text(scope.note).font(.callout).foregroundStyle(.secondary)
                }
                Spacer()
                Image(systemName: on ? "largecircle.fill.circle" : "circle").font(.title3)
                    .foregroundStyle(on ? Color.accentColor : .secondary)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(on ? .isSelected : [])
    }

    private var expiration: some View {
        // The link works until the end of the day, so today is possible.
        let first = Calendar.current.startOfDay(for: Date())
        let date = Binding(get: { draft.expires ?? first }, set: { draft.expires = $0 })
        return HStack {
            Image(systemName: "calendar").frame(width: 22)
            Button { calendar = true } label: {
                Text(draft.expires.map { model.day($0, .long) } ?? model.text("expires"))
            }
            .popover(isPresented: $calendar, arrowEdge: .trailing) {
                DatePicker("", selection: date, in: first..., displayedComponents: .date)
                    .datePickerStyle(.graphical).labelsHidden().padding(12)
                    .environment(\.locale, model.locale)
            }
            if draft.expires != nil {
                Button { draft.expires = nil } label: { Image(systemName: "xmark") }
                    .buttonStyle(.borderless).help(model.text("cancel"))
                    .accessibilityLabel(model.text("cancel"))
            }
        }
    }
}

@available(macOS 13.0, *)
private struct AccessPage: View {
    @ObservedObject var model: ShareModel
    /// The access that the user wants to remove.
    @State private var asks: String?

    var body: some View {
        Header(model: model, title: model.text("access"), back: true)
        if let error = model.error {
            Text(error).foregroundStyle(.red).textSelection(.enabled)
        }
        ScrollView {
            VStack(alignment: .leading, spacing: 10) {
                let list = model.info?.access ?? []
                if list.allSatisfy(\.owner) {
                    Text(model.text("nobody")).foregroundStyle(.secondary)
                }
                ForEach(list) { access in
                    row(access)
                    Divider()
                }
            }
            .padding(.trailing, 4)
        }
        .disabled(model.busy)
    }

    @ViewBuilder private func row(_ access: ShareAccess) -> some View {
        HStack(spacing: 12) {
            Face(access: access)
            VStack(alignment: .leading, spacing: 1) {
                let names = access.people.joined(separator: ", ")
                // A personal account can give the owner without a name.
                let person = names.isEmpty ? (access.owner ? model.text("owner") : access.id) : names
                Text(access.scope == nil ? person : model.summary(access))
                let detail = detail(access, names)
                if !detail.isEmpty {
                    Text(detail).font(.callout).foregroundStyle(.secondary).lineLimit(2)
                }
            }
            Spacer()
            if access.scope != nil && access.url != nil {
                Button { model.copy(access) } label: { Image(systemName: "doc.on.doc") }
                    .help(model.text("copy")).accessibilityLabel(model.text("copy"))
            }
            if !access.owner && !access.inherited {
                Button { asks = access.id } label: { Image(systemName: "trash") }
                    .help(model.text("remove")).accessibilityLabel(model.text("remove"))
            }
        }
        .buttonStyle(.borderless)
        if asks == access.id {
            VStack(alignment: .leading, spacing: 8) {
                Text(model.text("remove_ask")).fixedSize(horizontal: false, vertical: true)
                HStack {
                    Spacer()
                    Button(model.text("cancel")) { asks = nil }
                    Button(model.text("remove"), role: .destructive) {
                        asks = nil
                        Task { await model.remove(access) }
                    }
                }
            }
            .padding(10).modifier(Box())
        }
    }

    private func detail(_ access: ShareAccess, _ names: String) -> String {
        if access.owner { return names.isEmpty ? "" : model.text("owner") }
        let what = access.scope == nil ? model.summary(access) : names
        let from = access.inherited ? model.text("inherited") : ""
        return [what, from].filter { !$0.isEmpty }.joined(separator: " · ")
    }
}
