import AppKit
import DriveKit
import SwiftUI

struct LocationsView: View {
    let status: Status
    var body: some View {
        Form {
            Section {
                HStack(spacing: 16) {
                    Image(systemName: "folder.badge.gearshape")
                        .font(.system(size: 32)).foregroundStyle(.tint)
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Synced locations").font(.title2.bold())
                        Text("Edit files where they are. Changes on this Mac and in My Drive stay in sync.")
                            .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    }
                }.padding(.vertical, 6)
            }
            LocationSettings(status: status)
            ErrorBanner()
        }.formStyle(.grouped)
    }
}

struct LocationSettings: View {
    @EnvironmentObject private var model: DriveModel
    @State private var preview: Reply?
    @State private var checking: URL?
    @State private var stopping: SyncLocation?
    let status: Status

    private func choose() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = true
        panel.canCreateDirectories = false
        panel.resolvesAliases = false
        panel.prompt = "Review"
        panel.message = "Choose a file or folder to sync in its current location."
        guard panel.runModal() == .OK, let url = panel.url else { return }
        checking = url
        model.error = nil
        Task {
            defer { checking = nil }
            preview = await model.run("previewLocation", ["path": url.path])
        }
    }

    var body: some View {
        Section {
            ForEach(status.locations ?? []) { location in
                LocationRow(location: location, issue: status.locationIssues?[location.id] ?? model.watchIssues[location.id]) {
                    stopping = location
                }
            }
            HStack {
                Button(action: choose) { Label("Add file or folder…", systemImage: "plus") }
                    .disabled(checking != nil || model.blocked || status.paused || model.transferring)
                if let checking {
                    ProgressView().controlSize(.small)
                    Text("Checking \(checking.lastPathComponent)…").lineLimit(1)
                }
            }
        } header: {
            Text("Sync in place")
        } footer: {
            Text("Drive leaves originals where they are. It asks before moving local deletions to Drive Trash. Stopping sync keeps both copies.")
                .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
        .sheet(isPresented: Binding(get: { preview != nil }, set: { if !$0 { preview = nil } })) {
            if let selection = preview?.selection, let name = preview?.name, let token = preview?.token {
                LocationSheet(selection: selection, token: token, name: name)
            }
        }
        .alert("Stop syncing this location?", isPresented: Binding(get: { stopping != nil }, set: { if !$0 { stopping = nil } }), presenting: stopping) { location in
            Button("Cancel", role: .cancel) {}
            Button("Stop Syncing") { model.send("stopLocation", ["node": location.id]) }
        } message: { location in
            Text("“\(location.url.lastPathComponent)” stays on this Mac. The copy in My Drive stays online. Future edits will be separate.")
        }
    }
}

private struct LocationRow: View {
    @EnvironmentObject private var model: DriveModel
    let location: SyncLocation
    let issue: String?
    let stop: () -> Void

    private func reveal(_ recovered: Bool = false) {
        do {
            if recovered { NSWorkspace.shared.open(try location.binding.checkedRoot(recovered: true)) }
            else { NSWorkspace.shared.activateFileViewerSelecting([try location.existing()]) }
        } catch { model.error = error.localizedDescription }
    }

    var body: some View {
        let name = model.library.byID[location.id]?.path ?? location.name
        HStack(spacing: 12) {
            ItemIcon(name: location.url.lastPathComponent, kind: location.folder ? "folder" : "file", size: 30)
            VStack(alignment: .leading, spacing: 4) {
                Text(location.url.lastPathComponent).font(.headline).lineLimit(1).truncationMode(.middle)
                Text(Format.shortPath(location.url.path)).lineLimit(1).truncationMode(.middle)
                    .foregroundStyle(.secondary).help(location.url.path).textSelection(.enabled)
                Label("My Drive / \(name)", systemImage: "arrow.left.arrow.right")
                    .font(.callout).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                if let issue {
                    Label(issue, systemImage: "exclamationmark.triangle").foregroundStyle(.orange)
                        .font(.callout).fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer()
            if location.paused || model.status?.paused == true {
                Label("Paused", systemImage: "pause.circle").foregroundStyle(.secondary)
            }
            Button { reveal() } label: { Image(systemName: "folder") }
                .buttonStyle(.borderless).help("Show original in Finder").accessibilityLabel("Show original in Finder")
            Menu {
                Button("Show in Finder") { reveal() }
                Button("Show Recovered Files") { reveal(true) }
                if model.watchIssues[location.id] != nil {
                    Button("Retry notifications") { model.retryWatches() }
                }
                Divider()
                Button(location.paused ? "Resume syncing" : "Pause syncing") {
                    model.send("pauseLocation", ["node": location.id, "on": !location.paused])
                }
                Button("Stop syncing…", role: .destructive, action: stop)
            } label: {
                Image(systemName: "ellipsis.circle")
            }.menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize().accessibilityLabel("Location options")
        }.padding(.vertical, 5)
    }
}

struct LocationSheet: View {
    @EnvironmentObject private var model: DriveModel
    @Environment(\.dismiss) private var dismiss
    let selection: LocationPreview
    let token: String
    @State var name: String
    @State private var adding = false
    private var duplicate: Bool {
        model.library.contents().contains { $0.name.caseInsensitiveCompare(name) == .orderedSame }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            SectionTitle(title: selection.folder ? "Sync this folder in place?" : "Sync this file in place?",
                         detail: selection.folder ? "New files added in either location will sync automatically." : "Only this file will sync. Other files in its folder stay on this Mac.")
            VStack(alignment: .leading, spacing: 10) {
                Label("On this Mac", systemImage: "laptopcomputer").font(.headline).labelStyle(.titleAndIcon)
                Text(Format.shortPath(selection.path)).lineLimit(2).truncationMode(.middle).textSelection(.enabled)
                HStack {
                    Text(Format.count(selection.files, singular: "file"))
                    if selection.folders > 0 { Text(Format.count(selection.folders, singular: "folder")) }
                    Text(Format.bytes(selection.bytes))
                }.font(.callout).foregroundStyle(.secondary)
                if selection.skipped > 0 {
                    Text("\(selection.skipped) hidden or unsupported items will be skipped.")
                        .font(.callout).foregroundStyle(.secondary)
                }
                Divider().padding(.vertical, 4)
                Label("In My Drive", systemImage: "externaldrive").font(.headline).labelStyle(.titleAndIcon)
                TextField("Name in My Drive", text: $name).textFieldStyle(.roundedBorder).disabled(adding)
                if duplicate { Text("This name is taken. Choose another name.").foregroundStyle(.orange) }
            }
            Text("Edits sync both ways. Drive asks before moving local deletions to Trash.")
                .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            ErrorBanner()
            HStack {
                if adding { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel") {
                    if adding { model.send("cancelTransfer") } else { dismiss() }
                }.keyboardShortcut(.cancelAction)
                Button("Start Syncing") {
                    model.error = nil
                    adding = true
                    Task {
                        let result = await model.run("addLocation", ["token": token, "name": name])
                        adding = false
                        if result != nil { dismiss() }
                    }
                }
                .keyboardShortcut(.defaultAction).disabled(adding || duplicate || name.isEmpty || model.status?.paused != false)
            }
        }.padding(24).frame(width: 460).interactiveDismissDisabled(adding)
    }
}
