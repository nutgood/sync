import AppKit
import DriveKit
import ServiceManagement
import SwiftUI

struct Preferences: View {
    @EnvironmentObject var model: DriveModel
    @State private var login = SMAppService.mainApp.status
    @State private var choose = false
    @State private var disconnect = false

    var body: some View {
        Form {
            if let status = model.status, status.ready {
                Section {
                    AccountBadge(status: status)
                    LabeledContent("Sync API", value: status.api ?? "—").textSelection(.enabled)
                    if let name = status.device {
                        LabeledContent("Device ID", value: name).textSelection(.enabled)
                    }
                    if status.unverified {
                        Label("Email not verified by provider", systemImage: "exclamationmark.triangle")
                    }
                    Capacity(status: status)
                }
                Section("Finder") {
                    LabeledContent("Location") {
                        Button(Format.shortPath(status.folder ?? "")) { model.showFolder() }
                            .buttonStyle(.link).lineLimit(1).truncationMode(.middle)
                    }
                    Button("Locate moved folder…") {
                        let dialog = NSOpenPanel()
                        dialog.message = "Select the original Drive folder you moved or renamed on this disk."
                        dialog.canChooseFiles = false
                        dialog.canChooseDirectories = true
                        dialog.canCreateDirectories = false
                        dialog.prompt = "Reconnect"
                        if dialog.runModal() == .OK, let folder = dialog.url {
                            model.send("locate", ["path": folder.path])
                        }
                    }
                    Button("Choose files and folders…") { choose = true }
                    Toggle("Ask before moving Finder deletions to Drive Trash", isOn: Binding(
                        get: { status.askBeforeDelete }, set: { model.send("askBeforeDelete", ["on": $0]) }
                    ))
                    Text("Drive always asks before removing a folder or a large group of files.")
                        .font(.caption).foregroundStyle(.secondary)
                    Button("Show Recovered Files") { model.showFolder(recovered: true) }
                }
                LocationSettings(status: status)
            }
            Section("General") {
                Toggle("Open Drive at login", isOn: Binding(
                    get: { login == .enabled || login == .requiresApproval },
                    set: { enabled in
                        Task {
                            do {
                                if enabled { try SMAppService.mainApp.register() }
                                else { try await SMAppService.mainApp.unregister() }
                            } catch {
                                model.error = "Couldn’t change login items. Move Drive to Applications and check System Settings."
                            }
                            login = SMAppService.mainApp.status
                        }
                    }
                ))
                if login == .requiresApproval {
                    Button("Allow in Login Items…") { SMAppService.openSystemSettingsLoginItems() }
                }
                Text("Closing the window keeps Drive running in the menu bar. Quit Drive to stop syncing.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            if let status = model.status, status.hasProfile {
                Section {
                    HStack {
                        Button("Open Drive on the web") { model.openWeb() }
                        Spacer()
                        Button("Disconnect…", role: .destructive) { disconnect = true }
                    }
                }
            }
            if model.error != nil { Section { ErrorBanner() } }
        }
        .formStyle(.grouped)
        .sheet(isPresented: $choose) {
            ChooseFiles(initial: model.status?.selection ?? Selection(all: false)) { next in
                await model.run("select", ["selection": next]) != nil
            }
        }
        .disconnectAlert($disconnect, model: model)
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            login = SMAppService.mainApp.status
        }
    }
}

extension View {
    @MainActor
    func disconnectAlert(_ shown: Binding<Bool>, model: DriveModel) -> some View {
        alert("Disconnect this Mac?", isPresented: shown) {
            Button("Cancel", role: .cancel) {}
            Button("Disconnect", role: .destructive) { Task { await model.disconnect() } }
        } message: {
            Text("Your Finder files will stay on this Mac and stop syncing. Drive will remove this account’s local sync data. Reconnecting requires approval and a new empty folder.")
        }
    }
}

struct AccountPane: View {
    @Environment(\.dismiss) private var dismiss
    var body: some View {
        VStack(spacing: 0) {
            Preferences()
            Divider()
            HStack { Spacer(); Button("Done") { dismiss() }.keyboardShortcut(.defaultAction) }.padding(16)
        }.frame(width: 520, height: 530)
    }
}

package struct SettingsView: View {
    package init() {}
    package var body: some View {
        Preferences().frame(width: 500, height: 525)
    }
}
