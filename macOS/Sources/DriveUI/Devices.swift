import DriveKit
import SwiftUI

struct RequestRow: View {
    let request: PairingRequest
    let answer: (Bool) -> Void
    @State private var compared = false

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Label(request.deviceLabel ?? request.clientId, systemImage: "laptopcomputer.and.iphone")
                .font(.headline).lineLimit(2)
            if request.drive {
                Text("Only approve a device you’re setting up. It will get your primary key, including access to your files and device settings.")
                HStack(spacing: 32) {
                    value("Pairing code", request.code)
                    value("Fingerprint", request.fingerprint)
                }
                Toggle("Both values match my other device", isOn: $compared)
                HStack {
                    Button("Decline", role: .destructive) { answer(false) }
                    Spacer()
                    Button("Approve device") { answer(true) }
                        .buttonStyle(.borderedProminent).disabled(!compared)
                }
            } else {
                Text("Use Drive on the web to review access for this app.")
                Text(request.namespace + " · " + request.clientId).font(.caption).textSelection(.enabled)
            }
        }.padding(.vertical, 8)
    }

    private func value(_ title: String, _ text: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(.caption).foregroundStyle(.secondary)
            Text(text).font(.system(.title2, design: .monospaced).weight(.semibold))
                .textSelection(.enabled)
        }
    }
}

struct DevicesView: View {
    @EnvironmentObject private var model: DriveModel
    @State private var devices: DeviceList?
    @State private var loading = false
    @State private var removing: ConnectedDevice?
    @State private var confirmRemoval = false
    @State private var notice: String?

    private var inactive: Bool { model.status?.paused != false || model.status?.online != true }
    private var busy: Bool { loading || model.blocked || inactive }

    private func reload() async {
        guard !loading, !inactive else { return }
        loading = true
        defer { loading = false }
        devices = await model.run("devices", quiet: true)?.devices
    }

    private func answer(_ request: PairingRequest, approve: Bool) {
        Task {
            do {
                let reply = approve
                    ? await model.run("approveDevice", try request.approvedFields())
                    : await model.run("declineDevice", ["enrollment": request.id])
                if reply != nil { notice = approve ? "Device approved." : "Request declined." }
            } catch { model.error = error.localizedDescription }
            await reload()
        }
    }

    private func remove(_ device: ConnectedDevice) {
        Task {
            if let result = await model.run("removeDevice", ["device": device.id, "warned": device.removalWarning != nil]) {
                notice = result.recoveryWarning ?? "Device removed."
            }
            await reload()
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text("Devices").font(.title2.bold())
                Spacer()
                if loading { ProgressView().controlSize(.small) }
                Button("Reload") { Task { await reload() } }.disabled(busy)
            }.padding(.horizontal, 20).padding(.vertical, 14)
            if inactive {
                ContentUnavailableView("Connect to manage devices", systemImage: "wifi.slash",
                                       description: Text("Resume sync and check your connection."))
            } else if let devices {
                List {
                    if let notice {
                        Text(notice).foregroundStyle(.secondary)
                    }
                    if let deadline = model.status?.resetDate {
                        Section("Account reset") {
                            Text("You’ll lose access to your files on \(deadline.formatted(date: .abbreviated, time: .shortened)).")
                            if devices.canCancelReset == true {
                                Button("Cancel account reset") {
                                    Task {
                                        if await model.run("cancelReset") != nil { notice = "Account reset cancelled." }
                                    }
                                }.disabled(busy)
                            } else {
                                Text("Open Drive on a device with the primary account key to cancel the reset.")
                            }
                        }
                    }
                    if devices.revoking {
                        Label("Device removal is pending. Sync will retry key updates.", systemImage: "exclamationmark.triangle")
                            .foregroundStyle(.orange)
                    }
                    Section("Pairing requests") {
                        if devices.requests.isEmpty {
                            Text("Choose Pair with another device when signing in on your other device.")
                                .foregroundStyle(.secondary).padding(.vertical, 8)
                        }
                        // Reset the comparison checkbox if any request detail changes.
                        ForEach(devices.requests, id: \.self) { request in
                            RequestRow(request: request) { answer(request, approve: $0) }.disabled(busy)
                        }
                        if devices.requests.contains(where: { !$0.drive }) {
                            Button("Open Drive on the web") { model.openWeb() }
                        }
                    }
                    Section("Connected devices") {
                        ForEach(devices.known) { device in
                            HStack(spacing: 12) {
                                Image(systemName: device.current ? "laptopcomputer" : "display")
                                    .font(.title2).foregroundStyle(.secondary).frame(width: 32)
                                VStack(alignment: .leading, spacing: 4) {
                                    Text(device.title).lineLimit(1).truncationMode(.middle)
                                    Text(device.subtitle).font(.caption)
                                        .foregroundStyle(.secondary).textSelection(.enabled)
                                }
                                Spacer()
                                if device.current {
                                    Text("This Mac").fontWeight(.medium).foregroundStyle(.secondary)
                                } else {
                                    Button("Remove…", role: .destructive) {
                                        removing = device
                                        confirmRemoval = true
                                    }.disabled(busy || devices.revoking)
                                }
                            }.padding(.vertical, 6)
                        }
                    }
                }.listStyle(.inset)
            } else if !loading {
                ContentUnavailableView("Couldn’t load devices", systemImage: "exclamationmark.triangle")
            }
        }
        .alert("Remove device?", isPresented: $confirmRemoval, presenting: removing) { device in
            Button("Cancel", role: .cancel) {}
            Button("Remove device", role: .destructive) { remove(device) }.disabled(busy)
        } message: { device in
            let explanation = "“\(device.title)” (\(device.id.prefix(12))) will lose access to future updates. Copies already on the device may remain there."
            Text(device.removalWarning.map { explanation + "\n\n" + $0 } ?? explanation)
        }
        .task(id: model.status?.enrollmentRevision) { await reload() }
        .onChange(of: inactive) { if !inactive { Task { await reload() } } }
    }
}
