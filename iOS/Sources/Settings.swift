import SwiftUI

struct SettingsView: View {
    @Environment(DriveStore.self) private var drive
    @State private var disconnect = false
    @State private var unlocking = false
    var body: some View {
        List {
            if let status = drive.status {
                Section {
                    HStack(spacing: 15) {
                        Image("Mark").resizable().scaledToFit().frame(width: 46)
                        VStack(alignment: .leading, spacing: 4) {
                            Text(status.name ?? "Drive").font(.headline)
                            Text(status.host ?? "").font(.subheadline).foregroundStyle(.secondary)
                            if status.unverified { Text("Unverified email").font(.caption).foregroundStyle(.orange) }
                        }
                    }.padding(.vertical, 6)
                    if let used = status.used {
                        VStack(alignment: .leading, spacing: 8) {
                            if let quota = status.quota, quota > 0 {
                                ProgressView(value: Double(min(used, quota)), total: Double(quota))
                                Text("\(fileSize(used)) of \(fileSize(quota)) used")
                            } else { Text("\(fileSize(used)) used") }
                        }.font(.subheadline)
                    }
                    NavigationLink(value: BrowserRoute.devices) { Label("Devices", systemImage: "iphone.and.arrow.forward") }
                    NavigationLink(value: BrowserRoute.trash) { Label("Trash", systemImage: "trash") }
                }
                if let mode = status.storage?.confidentiality {
                    Section("My Drive") {
                        PrivacyBox(mode: mode)
                        NavigationLink("Storage and publication", value: BrowserRoute.storage)
                        if status.storage?.canUnlock == true {
                            Button("Unlock encrypted spaces", systemImage: "lock.open") { unlocking = true }
                        }
                        if let url = status.drive.flatMap(URL.init(string:)) {
                            Link(destination: url) { Label("Open Drive on the web", systemImage: "safari") }
                        }
                    }
                }
                Section {
                    Button("Disconnect this device", role: .destructive) { disconnect = true }
                        .disabled(drive.transferring)
                } footer: {
                    Text("Drive removes downloaded copies from this device when you disconnect. Export any files you want to keep separately first.")
                }
            }
        }
        .navigationTitle("Settings")
        .browserTitle()
        .confirmDisconnect($disconnect)
        .sheet(isPresented: $unlocking) { UnlockSpaces().driveErrors() }
    }
}

struct DevicesView: View {
    @Environment(DriveStore.self) private var drive
    @State private var devices: DeviceList?
    @State private var selection: PairingRequest?
    @State private var checked = false
    @State private var removal: ConnectedDevice?

    var body: some View {
        List {
            if let devices {
                if !devices.requests.isEmpty {
                    Section("Waiting for approval") {
                        ForEach(devices.requests) { request in
                            Button(request.deviceLabel ?? request.clientId) { checked = false; selection = request }
                        }
                    }
                }
                Section("Connected devices") {
                    ForEach(devices.known) { device in
                        HStack {
                            VStack(alignment: .leading, spacing: 4) {
                                Text(device.title)
                                Text(device.current ? "This device" : device.subtitle).font(.caption).foregroundStyle(.secondary)
                            }
                            Spacer()
                            if !device.current && !devices.revoking {
                                Button("Remove", systemImage: "minus.circle", role: .destructive) { removal = device }
                                    .labelStyle(.iconOnly).buttonStyle(.borderless)
                            }
                        }
                    }
                }
            }
        }
        .navigationTitle("Devices")
        .toolbarTitleDisplayMode(.inline)
        .task(id: drive.status?.enrollmentRevision) { await load() }
        .refreshable { await load() }
        .sheet(item: $selection) { request in
            NavigationStack {
                Form {
                    Text(request.deviceLabel ?? request.clientId).font(.headline)
                    LabeledContent("App", value: request.clientId)
                    LabeledContent("Namespace", value: request.namespace)
                    LabeledContent("Requested key", value: request.requestedKey)
                    if request.drive {
                        Text("Approve only if both values match the device you’re connecting.")
                        Text(request.code).font(.title.bold().monospaced())
                        Text(request.fingerprint).font(.body.monospaced())
                        Toggle("Both values match", isOn: $checked)
                        Button("Approve device") {
                            Task {
                                do {
                                    let fields = try request.approvedFields()
                                    if await drive.run("approveDevice", fields) != nil {
                                        selection = nil
                                        await load()
                                    }
                                } catch { drive.error = error.localizedDescription }
                            }
                        }.disabled(!checked)
                    } else {
                        Text("Review this request from the original app.")
                    }
                    Button("Decline request", role: .destructive) {
                        Task {
                            if await drive.run("declineDevice", ["enrollment": request.enrollmentId]) != nil {
                                selection = nil
                                await load()
                            }
                        }
                    }
                }
                .navigationTitle("Review device")
                .toolbar { Button("Close") { selection = nil } }
            }.driveErrors()
        }
        .confirmationDialog("Remove “\(removal?.title ?? "")”?", isPresented: Binding(
            get: { removal != nil }, set: { if !$0 { removal = nil } }
        ), titleVisibility: .visible) {
            if let removal {
                Button("Remove device", role: .destructive) {
                    Task { await remove(removal) }
                }
            }
        } message: {
            if let removal {
                Text(removal.lossWarning
                     ?? "“\(removal.title)” will lose access to future updates. It may keep local copies.")
            }
        }
    }

    private func load() async {
        if let list = await drive.run("devices")?.devices { devices = list }
    }

    /// A device can need the warning after this list was loaded. Check again,
    /// and don't remove a device whose warning the user hasn't seen.
    private func remove(_ device: ConnectedDevice) async {
        guard let list = await drive.run("devices")?.devices else { return }
        devices = list
        guard let current = list.known.first(where: { $0.id == device.id }) else { return }
        if let warning = current.lossWarning, device.lossWarning == nil {
            drive.error = "Drive didn’t remove “\(device.title)”. " + warning
            return
        }
        guard let reply = await drive.run("removeDevice", ["device": device.id]) else { return }
        var notes = [reply.recoveryWarning].compactMap { $0 }
        if (reply.unrotated ?? 0) > 0 || (reply.incomplete ?? 0) > 0 {
            if notes.isEmpty { notes.append("Device removed.") }
            notes.append("Some spaces still need key rotation. Review them on the web.")
        }
        if !notes.isEmpty { drive.error = notes.joined(separator: " ") }
        await load()
    }
}

private extension ConnectedDevice {
    /// Name the device. The list already calls the one in hand “This device”.
    var lossWarning: String? {
        guard recoveryUnavailable == true else { return nil }
        return "“\(title)” may be the only device that can open some app data. Your recovery key could not open it. Save a copy of that data before you remove “\(title)”."
    }
}

struct TrashView: View {
    @Environment(DriveStore.self) private var drive
    @State private var rows: [Trashed] = []
    @State private var snapshot: String?
    @State private var deletion: TrashDeletion?
    @State private var loading = true

    var body: some View {
        List {
            ForEach(rows) { item in
                HStack {
                    Label(item.name, systemImage: item.folder ? "folder" : "doc")
                    Spacer()
                    Menu {
                        Button("Restore", systemImage: "arrow.uturn.backward") {
                            Task {
                                if await drive.run("restore", ["node": item.id]) != nil { await load() }
                            }
                        }
                        Button("Delete permanently", systemImage: "trash", role: .destructive) {
                            Task { await preview(item.id) }
                        }
                    } label: {
                        Image(systemName: "ellipsis").frame(width: 44, height: 44)
                    }.accessibilityLabel("More actions for \(item.name)")
                }
            }
        }
        .overlay {
            if loading { ProgressView() }
            else if rows.isEmpty { ContentUnavailableView("Trash is empty", systemImage: "trash") }
        }
        .navigationTitle("Trash")
        .toolbarTitleDisplayMode(.inline)
        .task { await load() }
        .refreshable { await load() }
        .toolbar {
            if !rows.isEmpty {
                Button("Empty Trash", role: .destructive) { Task { await preview(nil) } }
            }
        }
        .confirmationDialog("Permanently delete \(deletion?.count ?? 0) items?", isPresented: Binding(
            get: { deletion != nil }, set: { if !$0 { deletion = nil } }
        ), titleVisibility: .visible) {
            if let ticket = deletion {
                Button("Delete permanently", role: .destructive) {
                    Task {
                        await drive.run("discardTrash", ["confirmation": ticket.confirmation])
                        await load()
                    }
                }
            }
        } message: { Text("This can’t be undone. Only the reviewed contents will be removed.") }
    }

    private func load() async {
        defer { loading = false }
        guard let reply = await drive.run("trash") else { return }
        rows = reply.items ?? []
        snapshot = reply.snapshot
    }

    private func preview(_ node: String?) async {
        guard let snapshot else { return }
        var fields: [String: Any] = ["snapshot": snapshot]
        if let node { fields["node"] = node }
        deletion = await drive.run("previewTrash", fields)?.deletion
    }
}
