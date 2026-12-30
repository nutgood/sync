import SwiftUI

struct RecoveredFilesLink: View {
    var body: some View {
        NavigationLink(value: BrowserRoute.recovered([])) {
            Label("Recovered Files", systemImage: "arrow.uturn.backward.circle")
        }
    }
}

/// Copies that left the offline folder or a cancelled upload. They live in
/// the app's private storage, so this is the only way to get them out.
struct RecoveredFilesView: View {
    let path: [String]
    @Environment(DriveStore.self) private var drive
    @State private var files: [RecoveredFile] = []
    @State private var loading = true
    @State private var failure: String?
    @State private var opened: RecoveredFile?
    @State private var removal: RecoveredFile?

    private var folder: URL? {
        drive.profile.map { path.reduce($0.recovered) { $0.appendingPathComponent($1, isDirectory: true) } }
    }

    var body: some View {
        List {
            // Rows from an earlier load may be outdated, but still open.
            if let failure, !files.isEmpty {
                Label(failure, systemImage: "exclamationmark.triangle").font(.subheadline).foregroundStyle(.orange)
            }
            Section {
                ForEach(files) { file in row(file) }
            } footer: {
                if !files.isEmpty {
                    Text("Only this device has these copies. Open one to share it or save it to Files. Drive deletes them when you disconnect.")
                }
            }
        }
        .overlay {
            if loading { ProgressView() }
            else if let failure, files.isEmpty {
                ContentUnavailableView {
                    Label("Can’t open Recovered Files", systemImage: "exclamationmark.triangle")
                } description: {
                    Text("Copies may still be there. " + failure)
                } actions: {
                    Button("Try again") { Task { await load() } }
                }
            } else if files.isEmpty {
                ContentUnavailableView("No recovered files", systemImage: "arrow.uturn.backward.circle",
                    description: Text("Drive keeps a copy here when you cancel an upload or when a file leaves the offline folder."))
            }
        }
        .navigationTitle(path.isEmpty ? "Recovered Files" : "Recovered folder")
        .toolbarTitleDisplayMode(.inline)
        .task { await load() }
        .refreshable { await load() }
        .sheet(item: $opened) { file in
            NavigationStack {
                RecoveredPreview(file: file).toolbar {
                    ToolbarItem(placement: .cancellationAction) { Button("Close") { opened = nil } }
                }
            }
        }
        .confirmationDialog("Delete “\(removal?.name ?? "")”?", isPresented: Binding(
            get: { removal != nil }, set: { if !$0 { removal = nil } }
        ), titleVisibility: .visible) {
            if let removal {
                Button("Delete", role: .destructive) { Task { await delete(removal) } }
            }
        } message: { Text("This can’t be undone. Drive may not have another copy.") }
    }

    @ViewBuilder
    private func row(_ file: RecoveredFile) -> some View {
        Group {
            if file.folder {
                NavigationLink(value: BrowserRoute.recovered(path + [file.url.lastPathComponent])) { label(file) }
            } else {
                Button { opened = file } label: { label(file) }.foregroundStyle(.primary)
            }
        }
        .contextMenu {
            Button("Open and share", systemImage: "square.and.arrow.up") { opened = file }
            Button("Delete", systemImage: "trash", role: .destructive) { removal = file }
        }
        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
            Button("Delete", systemImage: "trash") { removal = file }.tint(.red)
            Button("Share", systemImage: "square.and.arrow.up") { opened = file }
        }
    }

    private func label(_ file: RecoveredFile) -> some View {
        Label {
            VStack(alignment: .leading, spacing: 3) {
                Text(file.name).lineLimit(2).truncationMode(.middle)
                HStack(spacing: 5) {
                    if let date = file.modified { Text(date.formatted(date: .abbreviated, time: .shortened)) }
                    if !file.folder, let size = file.size { Text("· " + fileSize(size)) }
                }.font(.caption).foregroundStyle(.secondary)
            }
        } icon: {
            Image(systemName: file.folder ? "folder" : "doc")
        }
    }

    private func load() async {
        defer { loading = false }
        guard let folder else { files = []; failure = nil; return }
        let top = path.isEmpty
        do {
            files = try await Task.detached(priority: .userInitiated) {
                try RecoveredFile.list(in: folder, top: top)
            }.value
            failure = nil
        } catch { failure = error.localizedDescription }
        #if DRIVE_TEST && targetEnvironment(simulator)
        Simulation.recovered = failure == nil ? files.map(\.name) : nil
        #endif
    }

    private func delete(_ file: RecoveredFile) async {
        do {
            try await Task.detached(priority: .userInitiated) {
                try FileManager.default.removeItem(at: file.url)
            }.value
        } catch { drive.error = error.localizedDescription }
        await load()
    }
}

private struct RecoveredPreview: View {
    let file: RecoveredFile
    @State private var copy: PreparedFile?
    @State private var text: String?
    @State private var failure: String?

    var body: some View {
        Group {
            if let copy {
                if file.folder {
                    ContentUnavailableView("Recovered folder", systemImage: "folder",
                        description: Text("Use Share to save the whole folder to Files."))
                } else {
                    PreparedPreview(copy: copy, text: text, document: false)
                }
            } else if let failure {
                ContentUnavailableView("Can’t open file", systemImage: "doc.badge.ellipsis", description: Text(failure))
            } else { ProgressView() }
        }
        .navigationTitle(file.name).navigationBarTitleDisplayMode(.inline)
        .toolbar {
            if let copy {
                ShareLink(item: copy.url) { Label("Share", systemImage: "square.and.arrow.up") }
            }
        }
        .task {
            do {
                let (prepared, contents) = try await Task.detached(priority: .userInitiated) {
                    let prepared = try PreparedFile.recoveredCopy(file)
                    return (prepared, prepared.textPreview())
                }.value
                text = contents
                copy = prepared
            } catch { failure = error.localizedDescription }
        }
    }
}
