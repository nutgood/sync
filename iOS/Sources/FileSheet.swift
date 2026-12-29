import SwiftUI
import QuickLook

/// Keep the selected item, revision and parent attached to a single sheet
/// while the phone expands or collapses its navigation hierarchy.
struct FilePresentation: Identifiable {
    let id = UUID()
    let panel: FilePanel
    let parent: String
}

enum FilePanel {
    case folder, document, space, copy(Item)
    case preview(Item), edit(Item), details(Item), rename(Item, UInt64)
    case move(Item, UInt64)
}

struct FileSheet: View {
    let panel: FilePanel
    let parent: String
    @Environment(DriveStore.self) private var drive
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @State private var saving = false
    @State private var discard = false
    @FocusState private var focus: Bool

    private var signedIn: Bool { drive.status?.ready == true }
    private var edited: Bool {
        guard case .edit = panel else { return false }
        return drive.draft?.edited == true
    }

    var body: some View {
        NavigationStack {
            Group {
                switch panel {
                case .folder: prompt("New folder", field: "Folder name")
                case .document: prompt("New document", field: "Document name")
                case .rename(let item, _):
                    prompt("Rename", field: "Name").onAppear { name = item.name }
                case .move(let item, let revision):
                    MoveFile(item: item, revision: revision, saving: $saving)
                case .details(let item): ItemDetails(item: item)
                case .preview(let item): Preview(item: item)
                case .edit(let item): DocumentEditor(item: item, saving: $saving)
                case .space: SpaceForm(saving: $saving)
                case .copy(let item): SpaceForm(source: item, saving: $saving)
                }
            }
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close", systemImage: "xmark") {
                        if edited { discard = true } else { dismiss() }
                    }.disabled(saving)
                }
            }
        }
        .interactiveDismissDisabled(saving || edited)
        .confirmationDialog("Discard your edits?", isPresented: $discard, titleVisibility: .visible) {
            // The sign-in screen is behind this sheet.
            if !signedIn { Button("Keep for now") { dismiss() } }
            Button("Discard", role: .destructive) {
                drive.draft = nil
                dismiss()
            }
        }
        .onDisappear {
            // Unchanged text is only a copy of the file. Don't hold on to it.
            if case .edit = panel, drive.draft?.edited != true { drive.draft = nil }
        }
        .driveErrors()
    }

    private var clean: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }
    private func prompt(_ title: String, field: String) -> some View {
        Form {
            TextField(field, text: $name).focused($focus).submitLabel(.done)
                .onSubmit { save() }
            if let mode = drive.privacy(of: parent) { PrivacyBox(mode: mode) }
        }
        .navigationTitle(title)
        .navigationBarTitleDisplayMode(.inline)
        .onAppear { focus = true }
        .toolbar {
            ToolbarItem(placement: .confirmationAction) {
                Button("Save") { save() }.disabled(clean.isEmpty || saving)
            }
        }
    }

    private func save() {
        guard !clean.isEmpty, !saving else { return }
        let action: String
        var args: [String: Any] = ["parent": parent, "name": clean]
        switch panel {
        case .folder: action = "createFolder"
        case .document: action = "createDocument"
        case .rename(let item, let revision):
            action = "relocate"
            args["node"] = item.id
            args["parent"] = item.parent
            args["revision"] = revision
        default: return
        }
        saving = true
        Task {
            defer { saving = false }
            if await drive.run(action, args) != nil { dismiss() }
        }
    }
}

struct ItemDetails: View {
    let item: Item
    @Environment(DriveStore.self) private var drive
    var body: some View {
        List {
            Section {
                FileLabel(item: item)
                LabeledContent("Path", value: item.path)
                if let date = item.date { LabeledContent("Modified", value: date.formatted()) }
                if item.knownSize { LabeledContent("Size", value: fileSize(item.size)) }
                LabeledContent("Access", value: item.writable ? "Can edit" : "Read only")
                if let mode = drive.privacy(of: item.id) { PrivacyBox(mode: mode) }
            }
            if item.ownedSpace {
                NavigationLink("Storage and publication") { StorageView(node: item.id) }
            }
            if item.file && !item.document {
                NavigationLink("Version history") { Versions(item: item) }
            }
        }.navigationTitle("Details").navigationBarTitleDisplayMode(.inline)
    }
}

struct Preview: View {
    let item: Item
    var version: String?

    var body: some View {
        if version == nil && item.mediaType != nil { MediaPreview(item: item) }
        else { DownloadPreview(item: item, version: version) }
    }
}

struct DownloadPreview: View {
    let item: Item
    var version: String?
    @Environment(DriveStore.self) private var drive
    @Environment(\.dismiss) private var dismiss
    @State private var copy: PreparedFile?
    @State private var preview: String?
    @State private var failure: String?
    @State private var attempt = 0

    var body: some View {
        Group {
            if let copy {
                if let preview {
                    if preview.isEmpty {
                        ContentUnavailableView("Empty file", systemImage: "doc")
                    } else {
                        ScrollView {
                            Text(verbatim: preview)
                                .textSelection(.enabled)
                                .font(item.document ? .body : .body.monospaced())
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding()
                                #if DRIVE_TEST && targetEnvironment(simulator)
                                .onAppear { Simulation.displayedText = preview }
                                #endif
                        }
                    }
                } else if QLPreviewController.canPreview(copy.url as NSURL) {
                    QuickLookFile(file: copy)
                } else {
                    ContentUnavailableView("No preview available", systemImage: "doc",
                        description: Text("Use Share to open the file in another app or save it to Files."))
                }
            } else if let failure {
                ContentUnavailableView {
                    Label("Can’t open file", systemImage: "doc.badge.ellipsis")
                } description: {
                    Text(failure)
                } actions: {
                    Button("Try again") { attempt += 1 }
                }
            } else {
                VStack(spacing: 18) {
                    FileIcon(item: item)
                    Text(item.name).font(.headline).multilineTextAlignment(.center)
                    if let progress = drive.status?.progress, !progress.uploading {
                        ProgressView(value: progress.fraction)
                        Text("\(fileSize(progress.bytes)) of \(fileSize(progress.total))").font(.caption)
                    } else { ProgressView("Opening file…") }
                    Button("Cancel", role: .cancel) { dismiss() }
                }.padding(30)
            }
        }
        .navigationTitle(item.name).navigationBarTitleDisplayMode(.inline)
        .toolbar {
            if let copy {
                ShareLink(item: copy.url) { Label("Share", systemImage: "square.and.arrow.up") }
            }
        }
        .task(id: attempt) {
            failure = nil
            do {
                let file = try await drive.fetch(item, version: version)
                let text = await Task.detached(priority: .userInitiated) { file.textPreview() }.value
                try Task.checkCancellation()
                preview = text
                copy = file
            } catch is CancellationError {
                // Cancelled from elsewhere, not by closing this preview.
                if !Task.isCancelled { dismiss() }
            }
            catch { failure = error.localizedDescription }
        }
    }
}

private struct QuickLookFile: UIViewControllerRepresentable {
    let file: PreparedFile
    func makeCoordinator() -> Source { Source(file: file) }
    func makeUIViewController(context: Context) -> QLPreviewController {
        let controller = QLPreviewController()
        controller.dataSource = context.coordinator
        return controller
    }
    func updateUIViewController(_ controller: QLPreviewController, context: Context) {}
    final class Source: NSObject, QLPreviewControllerDataSource {
        private let file: PreparedFile
        init(file: PreparedFile) { self.file = file }
        func numberOfPreviewItems(in controller: QLPreviewController) -> Int { 1 }
        func previewController(_ controller: QLPreviewController, previewItemAt index: Int) -> QLPreviewItem {
            file.url as NSURL
        }
    }
}

private struct Versions: View {
    let item: Item
    @Environment(DriveStore.self) private var drive
    @State private var versions: [Version] = []
    @State private var restore: Version?
    @State private var loading = true
    @State private var preview: Version?

    var body: some View {
        List {
            ForEach(versions) { value in
                VStack(alignment: .leading, spacing: 10) {
                    Text(value.head ? "Current version" : "Previous version").font(.headline)
                    if let modified = value.modified {
                        Text(Date(timeIntervalSince1970: Double(modified) / 1000).formatted()).foregroundStyle(.secondary)
                    }
                    HStack {
                        Button("Preview") { preview = value }
                        Spacer()
                        Text(fileSize(value.size)).foregroundStyle(.secondary)
                        if !value.head || item.conflict {
                            Button("Restore") { restore = value }
                        }
                    }.buttonStyle(.borderless)
                }.padding(.vertical, 4)
            }
        }
        .overlay { if loading { ProgressView() } }
        .navigationTitle("Version history")
        .task { await load() }
        .refreshable { await load() }
        .sheet(item: $preview) { version in
            NavigationStack { Preview(item: item, version: version.id).toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Close") { preview = nil } }
            } }
        }
        .confirmationDialog("Use this version?", isPresented: Binding(get: { restore != nil }, set: { if !$0 { restore = nil } })) {
            if let restore {
                Button("Restore version") {
                    Task {
                        let args: [String: Any] = ["node": item.id, "version": restore.id,
                                                  "heads": versions.filter(\.head).map(\.id)]
                        if await drive.run("restoreVersion", args) != nil { await load() }
                    }
                }
            }
        } message: { Text("Drive keeps the current contents in version history.") }
    }

    private func load() async {
        defer { loading = false }
        if let values = await drive.run("history", ["node": item.id])?.versions { versions = values }
    }
}
