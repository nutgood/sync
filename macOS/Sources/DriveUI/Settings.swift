import AppKit
import DriveKit
import ServiceManagement
import SwiftUI

struct FinderSettings: View {
    @EnvironmentObject private var model: DriveModel
    let state: FinderDomain.State
    @Binding var removeFinder: Bool

    var body: some View {
        Section("Finder Locations") {
            Toggle("Add Drive to Finder Locations", isOn: Binding(
                get: { state.registered },
                set: { enable in
                    if enable { model.enableFinder(); return }
                    Task {
                        await model.checkUnsentChanges()
                        removeFinder = true
                    }
                }
            )).disabled(state.busy)
            if state.needsApproval {
                Label("Enable Drive in System Settings", systemImage: "switch.2")
                Text("Under Extensions, open File Providers and turn on Drive. Drive will connect automatically. You can use the offline folder in the meantime.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                Button("Open Login Items & Extensions…") { SMAppService.openSystemSettingsLoginItems() }
            } else if let problem = state.problem {
                Label(problem, systemImage: "exclamationmark.triangle")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                Button("Try connecting again") { model.enableFinder() }
            } else if state.busy {
                ProgressView("Connecting Finder…").controlSize(.small)
            } else if state.connected {
                Button("Open Drive in Finder") { model.showInFinder() }
                Text("Files download when you open them. Use Download Now or Keep Downloaded in Finder to prepare for offline work.")
                    .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}

struct Preferences: View {
    @EnvironmentObject var model: DriveModel
    @State private var login = SMAppService.mainApp.status
    @State private var choose = false
    @State private var disconnect = false
    @State private var removeFinder = false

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
                    if let privacy = status.storage?.confidentiality {
                        LabeledContent("My Drive") { PrivacyBadge(mode: privacy) }
                    }
                    Capacity(status: status)
                }
                FinderSettings(state: model.finder, removeFinder: $removeFinder)
                Section("Offline folder") {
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
                    Toggle("Ask before syncing deletions from the offline folder", isOn: Binding(
                        get: { status.askBeforeDelete }, set: { model.send("askBeforeDelete", ["on": $0]) }
                    ))
                    Text("Drive always asks before removing a folder or a large group of files from this folder. Deleting from Finder Locations moves the item straight to Drive Trash.")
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
                        Button("Disconnect…", role: .destructive) {
                            Task {
                                await model.checkUnsentChanges()
                                disconnect = true
                            }
                        }.disabled(model.disconnecting)
                    }
                    if !status.ready { RecoveredFilesButton() }
                }
            }
            if model.error != nil { Section { ErrorBanner() } }
        }
        .formStyle(.grouped)
        .alert("Remove Drive from Finder Locations?", isPresented: $removeFinder) {
            Button("Cancel", role: .cancel) {}
            Button("Remove Location") { model.disableFinder() }
        } message: {
            Text(model.finderRemovalMessage)
        }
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

/// For every screen that offers to disconnect without showing all settings.
struct RecoveredFilesButton: View {
    @EnvironmentObject private var model: DriveModel
    var body: some View {
        if model.status?.binding != nil {
            Button("Show Recovered Files") { model.showFolder(recovered: true) }
        }
    }
}

private struct DisconnectAlert: ViewModifier {
    @ObservedObject var model: DriveModel
    @Binding var shown: Bool
    /// The window that asked also shows the answer. Settings and the main
    /// window share one model.
    @State private var held: HeldChanges?

    func body(content: Content) -> some View {
        content
            .alert("Disconnect this Mac?", isPresented: $shown) {
                Button("Cancel", role: .cancel) {}
                Button("Disconnect", role: .destructive) { leave() }
            } message: {
                Text(model.disconnectMessage)
            }
            .alert(held?.title ?? "", isPresented: Binding(get: { held != nil }, set: { if !$0 { held = nil } }),
                   presenting: held) { result in
                if result.saved > 0 { Button("Show Recovered Files") { model.showFolder(recovered: true) } }
                if result.incomplete { Button("Disconnect anyway", role: .destructive) { leave(discard: true) } }
                Button("Not now", role: .cancel) {}
            } message: { result in
                Text(result.message)
            }
    }

    private func leave(discard: Bool = false) {
        Task { held = await model.disconnect(discard: discard) }
    }
}

extension View {
    @MainActor
    func disconnectAlert(_ shown: Binding<Bool>, model: DriveModel) -> some View {
        modifier(DisconnectAlert(model: model, shown: shown))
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
