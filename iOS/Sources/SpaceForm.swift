import SwiftUI

struct SpaceForm: View {
    var source: Item?
    @Binding var saving: Bool
    @Environment(DriveStore.self) private var drive
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @State private var privacy: SpacePrivacy = .e2ee
    @State private var destination = Item.root
    @State private var consent = false

    private var choices: [SpacePrivacy] { drive.status?.storage?.choices ?? [] }
    private var spaces: [Item] { drive.library.folders(in: Item.root).filter { $0.ownedSpace && $0.writable } }
    private var mode: SpacePrivacy? {
        if source == nil { return choices.contains(privacy) ? privacy : nil }
        if destination == Item.root { return drive.privacy }
        return spaces.first(where: { $0.id == destination })?.confidentiality
    }
    private var clean: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }

    var body: some View {
        Form {
            if let source {
                Section("Original") {
                    FileLabel(item: source)
                    if let privacy = drive.privacy(of: source.id) {
                        Label(privacy.name, systemImage: privacy.icon)
                    }
                }
                Section("Destination") {
                    Picker("Space", selection: $destination) {
                        if let home = drive.privacy {
                            Text("My Drive · \(home.shortName)").tag(Item.root)
                        }
                        ForEach(spaces) { space in
                            if let access = space.confidentiality {
                                Text("\(space.name) · \(access.shortName)").tag(space.id)
                            }
                        }
                    }
                    TextField("Copy name", text: $name)
                }
            } else {
                Section("New space") {
                    TextField("Space name", text: $name)
                    Picker("Access", selection: $privacy) {
                        ForEach(choices, id: \.self) { privacy in Text(privacy.name).tag(privacy) }
                    }
                }
            }
            if let mode {
                Section(source == nil ? "Who can read this space" : "Who can read the copy") {
                    PrivacyBox(mode: mode)
                    if mode == .plaintext {
                        Toggle("I understand who can read this data", isOn: $consent)
                    }
                }
                if source != nil {
                    Text("The original stays in place. The copy has its own history and uses the destination’s access rules.")
                }
            }
        }
        .disabled(saving)
        .navigationTitle(source == nil ? "New space" : "Copy to space")
        .navigationBarTitleDisplayMode(.inline)
        .onAppear {
            if let source {
                name = "Copy of " + source.name
                if let id = source.share, spaces.contains(where: { $0.id == id }) { destination = id }
            }
            privacy = choices.first ?? .e2ee
        }
        .onChange(of: destination) { consent = false }
        .onChange(of: mode) { consent = false }
        .toolbar {
            ToolbarItem(placement: .confirmationAction) {
                Button(source == nil ? "Create" : "Copy") { submit() }
                    .disabled(clean.isEmpty || saving || mode == nil || (mode == .plaintext && !consent))
            }
        }
    }

    private func submit() {
        guard let mode, !saving, !clean.isEmpty, mode != .plaintext || consent else { return }
        if source != nil && drive.transferring {
            drive.error = "Wait for the current transfer to finish."
            return
        }
        let action = source == nil ? "createSpace" : "copyEntry"
        var fields: [String: Any] = ["name": clean, "confidentiality": mode.rawValue]
        if let source {
            guard let version = source.version else { return }
            fields["node"] = source.id
            fields["version"] = version
            fields["parent"] = destination
        }
        saving = true
        Task {
            if source != nil { drive.transferring = true }
            defer {
                saving = false
                if source != nil { drive.transferring = false }
            }
            if let result = await drive.run(action, fields), result.cancelled != true { dismiss() }
        }
    }
}

struct StorageView: View {
    let node: String
    @Environment(DriveStore.self) private var drive
    @State private var publication: NativePublication?
    @State private var plan: NativeImport?
    @State private var busy = false
    @State private var consent = false
    @State private var failure: String?

    var body: some View {
        List {
            if let value = publication {
                Section {
                    PrivacyBox(mode: value.confidentiality)
                    LabeledContent("Layout", value: value.layout == .managed ? "Managed" : "Native")
                    LabeledContent("Drive revision", value: String(value.head))
                    if value.layout == .native {
                        LabeledContent("Publication", value: value.label)
                        if let published = value.published {
                            LabeledContent("Published revision", value: String(published))
                        }
                        if let checked = value.checked { LabeledContent("Last checked", value: checked.formatted()) }
                        if let reason = value.reason { Text(reason).foregroundStyle(.secondary) }
                    }
                }
                if value.canApprove {
                    Section("External access") {
                        if let plan {
                            LabeledContent("Existing source", value: plan.name)
                            LabeledContent("Files", value: String(plan.files))
                            LabeledContent("Folders", value: String(plan.folders))
                            LabeledContent("Total", value: fileSize(plan.bytes))
                        }
                        Text("Anyone with access to the folder or bucket can read your files. External writers can change and delete them in Drive.")
                        Text("You can revoke the publishing service on the web. Files already published stay on the server.")
                        Toggle("Allow the server to publish this space", isOn: $consent)
                        Button(value.source == nil ? "Allow external access" : "Connect existing files") {
                            Task { await approve(value) }
                        }
                        .disabled(!consent || busy || failure != nil || value.source != plan?.name)
                    }
                }
            }
            if let failure { Text(failure).foregroundStyle(.secondary) }
            if busy { ProgressView("Checking storage…") }
            else { Button("Refresh", systemImage: "arrow.clockwise") { Task { await load() } } }
        }
        .navigationTitle("Storage")
        .toolbarTitleDisplayMode(.inline)
        .task { await load() }
        .refreshable { await load() }
    }

    private func load() async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        consent = false
        failure = nil
        plan = nil
        publication = nil
        do {
            guard let status = try await drive.request("storageStatus", ["node": node]).publication else {
                throw DriveError.protocolError
            }
            publication = status
            if status.canApprove, let source = status.source {
                let fields = ["node": node, "space": status.spaceID]
                guard let result = try await drive.request("reviewNative", fields).plan,
                      result.spaceID == status.spaceID && result.name == source else { throw DriveError.protocolError }
                plan = result
            }
        } catch { failure = error.localizedDescription }
    }

    private func approve(_ value: NativePublication) async {
        guard !busy, consent, failure == nil else { return }
        busy = true
        defer { busy = false; consent = false }
        do {
            let fields = try value.approvalFields(root: node, plan: plan)
            guard let fresh = try await drive.request("enableNative", fields).publication,
                  fresh.spaceID == value.spaceID else { throw DriveError.protocolError }
            plan = nil
            publication = fresh
        } catch { failure = error.localizedDescription }
    }
}
