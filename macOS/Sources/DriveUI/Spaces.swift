import AppKit
import DriveKit
import SwiftUI
import UniformTypeIdentifiers

struct PrivacyBadge: View {
    let mode: SpacePrivacy
    private var color: Color { mode == .plaintext ? .orange : .teal }
    var body: some View {
        ViewThatFits(in: .horizontal) {
            Label(mode.name, systemImage: mode.icon).fixedSize()
            Label(mode.shortName, systemImage: mode.icon).fixedSize()
            Image(systemName: mode.icon).accessibilityLabel(mode.name)
        }
        .font(.caption.weight(.medium))
        .foregroundStyle(.primary)
        .padding(.horizontal, 9).padding(.vertical, 5)
        .background(color.opacity(0.13), in: Capsule())
        .help(mode.detail)
    }
}

struct NewSpace: View {
    @EnvironmentObject private var model: DriveModel
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @State private var selection: SpacePrivacy?
    private var modes: [SpacePrivacy] { model.status?.storage?.choices ?? [] }
    private var privacy: SpacePrivacy? { selection ?? modes.first }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            SectionTitle(title: "New space", detail: "A space has its own files, sharing and history. It appears in Drive and Finder.")
            TextField("Space name", text: $name).controlSize(.large)
            ForEach(modes, id: \.self) { mode in
                Button {
                    selection = mode
                } label: {
                    HStack(alignment: .top, spacing: 12) {
                        Image(systemName: mode.icon).font(.title2).foregroundStyle(.tint).frame(width: 24)
                        VStack(alignment: .leading, spacing: 5) {
                            Text(mode.name).font(.headline)
                            Text(mode.detail).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                        }
                        Spacer()
                        Image(systemName: mode == privacy ? "checkmark.circle.fill" : "circle")
                            .font(.title3).foregroundStyle(mode == privacy ? Color.accentColor : .secondary)
                    }.padding(14).contentShape(Rectangle())
                        .background(Color.accentColor.opacity(mode == privacy ? 0.09 : 0.0), in: RoundedRectangle(cornerRadius: 12))
                        .overlay(RoundedRectangle(cornerRadius: 12).strokeBorder(mode == privacy ? Color.accentColor : .secondary.opacity(0.3)))
                }.buttonStyle(.plain)
                .accessibilityAddTraits(mode == privacy ? .isSelected : [])
            }
            Text("To change who can read a file later, make a copy in another space.").font(.callout).foregroundStyle(.secondary)
            ErrorBanner()
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button(privacy == .plaintext ? "Create server-readable space" : "Create encrypted space") {
                    guard let privacy, modes.contains(privacy) else { return }
                    Task {
                        guard await model.run("createSpace", ["name": name, "confidentiality": privacy.rawValue]) != nil else { return }
                        model.go(.drive)
                        dismiss()
                    }
                }.keyboardShortcut(.defaultAction).disabled(name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || privacy == nil)
            }
        }.padding(24).frame(width: 475).disabled(model.blocked).interactiveDismissDisabled(model.blocked)
    }
}

struct CopyEntry: View {
    let item: Item
    @EnvironmentObject private var model: DriveModel
    @Environment(\.dismiss) private var dismiss
    @State private var name: String
    @State private var destination = Item.root
    @State private var copying = false

    init(item: Item) {
        self.item = item
        _name = State(initialValue: "Copy of " + item.name)
        _destination = State(initialValue: item.share ?? Item.root)
    }
    private var spaces: [Item] { model.library.folders(in: Item.root).filter { $0.ownedSpace && $0.writable } }
    private var mode: SpacePrivacy? {
        if destination == Item.root { return model.status?.storage?.confidentiality }
        return spaces.first { $0.id == destination }?.confidentiality
    }
    private var readableCopy: Bool { mode == .plaintext && item.confidentiality != .plaintext }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            SectionTitle(title: "Make a copy", detail: "The original stays in place with its sharing permissions and version history.")
            Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 12) {
                GridRow {
                    Text("Name")
                    TextField("Copy name", text: $name)
                }
                GridRow {
                    Text("Destination")
                    Picker("Destination", selection: $destination) {
                        if let home = model.status?.storage?.confidentiality {
                            Text("My Drive · \(home.name)").tag(Item.root)
                        }
                        ForEach(spaces) { space in
                            if let mode = space.confidentiality {
                                Text("\(space.name) · \(mode.name)").tag(space.id)
                            }
                        }
                    }.labelsHidden()
                }
            }.controlSize(.large).disabled(copying)
            if let mode {
                Label(readableCopy ? "The host can read this copy, including its name and contents. The original stays encrypted." : mode.detail,
                      systemImage: readableCopy ? "exclamationmark.triangle.fill" : mode.icon)
                    .foregroundStyle(.primary).fixedSize(horizontal: false, vertical: true)
                    .padding(12).frame(maxWidth: .infinity, alignment: .leading)
                    .background((readableCopy ? Color.orange : .secondary).opacity(0.1), in: RoundedRectangle(cornerRadius: 10))
            }
            ErrorBanner()
            HStack {
                if copying { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel") {
                    if copying { model.send("cancelTransfer") } else { dismiss() }
                }.keyboardShortcut(.cancelAction)
                Button(readableCopy ? "Create server-readable copy" : "Copy here") { copy() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(copying || mode == nil || item.version == nil || name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(24).frame(width: 475).interactiveDismissDisabled(copying)
        .onAppear { if mode == nil { destination = Item.root } }
    }

    private func copy() {
        guard let mode, let version = item.version else { return }
        copying = true
        Task {
            defer { copying = false }
            if await model.run("copyEntry", ["node": item.id, "version": version, "parent": destination,
                                              "name": name, "confidentiality": mode.rawValue]) != nil {
                model.go(.drive, folder: destination)
                dismiss()
            }
        }
    }
}

struct UnlockSpaces: View {
    @EnvironmentObject private var model: DriveModel
    @Environment(\.dismiss) private var dismiss
    @State private var backup: RecoverySheet?
    @State private var answers: [Int: String] = [:]
    @State private var saved = false
    @State private var code = ""
    @State private var fingerprint = ""
    @State private var loading = false

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            if let backup {
                if saved { verify(backup) } else { save(backup) }
            } else if !code.isEmpty {
                SectionTitle(title: "Approve this Mac", detail: "Open Devices in an approved copy of Drive. Only approve this request if both values match.")
                VStack(alignment: .leading, spacing: 7) {
                    Text("Code").foregroundStyle(.secondary)
                    Text(verbatim: code).font(.title.monospaced().bold())
                    Text("Fingerprint").foregroundStyle(.secondary)
                    Text(verbatim: fingerprint).font(.body.monospaced()).textSelection(.enabled)
                }.padding(16).frame(maxWidth: .infinity, alignment: .leading)
                    .background(.quaternary, in: RoundedRectangle(cornerRadius: 12))
                if model.status?.storage?.unlocking == true {
                    HStack {
                        ProgressView().controlSize(.small)
                        Text("Waiting for approval…")
                    }
                } else {
                    Text("Approval ended. Your server-readable files are still available.").foregroundStyle(.secondary)
                }
            } else {
                SectionTitle(title: "Unlock encrypted spaces", detail: "Keep using My Drive while you set up encrypted spaces. Your existing files stay where they are.")
            }
            ErrorBanner()
            HStack {
                Spacer()
                Button("Cancel") {
                    Task {
                        if model.status?.storage?.unlocking == true,
                           await model.run("cancelUnlock") == nil { return }
                        dismiss()
                    }
                }.keyboardShortcut(.cancelAction)
                if let backup {
                    if saved {
                        Button("Show key") { saved = false; answers = [:] }
                        Button("Finish setup") { confirm(backup) }
                            .keyboardShortcut(.defaultAction)
                            .disabled(!backup.challenge.allSatisfy { answers[$0]?.count == 4 })
                    } else {
                        Button("Save recovery file…") { saveFile(backup) }.keyboardShortcut(.defaultAction)
                    }
                } else if code.isEmpty || model.status?.storage?.unlocking != true {
                    Button(code.isEmpty ? "Continue" : "Try again") { request() }.keyboardShortcut(.defaultAction)
                }
            }
        }
        .padding(24).frame(width: 480).disabled(loading || model.blocked)
        .interactiveDismissDisabled(model.status?.storage?.unlocking == true || loading)
        .onChange(of: model.status?.storage?.plaintextOnly) { _, restricted in
            if restricted == false { dismiss() }
        }
    }

    @ViewBuilder private func save(_ sheet: RecoverySheet) -> some View {
        SectionTitle(title: "Save your recovery key", detail: "Keep this key private, somewhere outside Drive. It restores access if you lose all approved devices.")
        LazyVGrid(columns: Array(repeating: GridItem(.flexible(), alignment: .leading), count: 4), spacing: 12) {
            ForEach(sheet.values.indices, id: \.self) { i in
                HStack(spacing: 6) {
                    Text("\(i + 1)").font(.caption.monospacedDigit()).foregroundStyle(.secondary).frame(width: 17, alignment: .trailing)
                    Text(verbatim: sheet.values[i]).font(.body.monospaced().bold())
                }
            }
        }.padding(14).background(.quaternary, in: RoundedRectangle(cornerRadius: 12))
    }

    @ViewBuilder private func verify(_ sheet: RecoverySheet) -> some View {
        SectionTitle(title: "Check your recovery file", detail: "Open the file you just saved and enter these two numbered groups.")
        HStack(spacing: 16) {
            ForEach(sheet.challenge, id: \.self) { n in
                VStack(alignment: .leading) {
                    Text("Group \(n)").font(.headline)
                    SecureField("Group \(n)", text: Binding(
                        get: { answers[n, default: ""] },
                        set: { answers[n] = $0.trimmingCharacters(in: .whitespacesAndNewlines).uppercased() }
                    )).font(.body.monospaced()).controlSize(.large)
                }
            }
        }
    }

    private func saveFile(_ sheet: RecoverySheet) {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = "Drive recovery key.txt"
        panel.allowedContentTypes = [.plainText]
        guard panel.runModal() == .OK, let url = panel.url else { return }
        let finder = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/CloudStorage")
        let locations = model.status?.locations?.map(\.url) ?? []
        let roots = [model.status?.root, finder].compactMap { $0 } + locations
        if roots.contains(where: { inside(url, $0) }) {
            model.error = "Save your recovery key outside your synced folders."
            return
        }
        do {
            try sheet.save(to: url)
            model.error = nil
            saved = true
        } catch { model.error = "Couldn’t save the recovery file. Choose another location." }
    }

    private func inside(_ url: URL, _ root: URL) -> Bool {
        let base = root.resolvingSymlinksInPath().standardizedFileURL.pathComponents
        let candidate = url.resolvingSymlinksInPath().standardizedFileURL.pathComponents
        return candidate.starts(with: base) { $0.caseInsensitiveCompare($1) == .orderedSame }
    }

    private func request() {
        model.error = nil
        loading = true
        Task {
            defer { loading = false }
            guard let reply = await model.run("unlockSpaces") else { return }
            apply(reply)
        }
    }

    private func apply(_ reply: Reply) {
        if reply.unlocked == true {
            dismiss()
        } else if let text = reply.backup, let indices = reply.groups,
           let recovery = RecoverySheet(text: text, challenge: indices) {
            backup = recovery
        } else if let value = reply.code, let proof = reply.fingerprint {
            code = value
            fingerprint = proof
        } else { model.error = "Drive couldn’t begin setup. Try again." }
    }

    private func confirm(_ sheet: RecoverySheet) {
        model.error = nil
        let fields: [[Any]] = sheet.challenge.map { [$0, answers[$0, default: ""]] }
        answers = [:]
        loading = true
        Task {
            defer { loading = false }
            if await model.run("confirmBackup", ["answers": fields]) != nil {
                dismiss()
            } else if let next = await model.run("unlockSpaces") {
                apply(next)
            }
        }
    }
}
