import AppKit
import DriveKit
import QuickLook
import SwiftUI

struct BrowserRow: Identifiable {
    let item: Item
    let stateLabel, stateImage: String
    let stateColor: Color
    let localSort: Int
    var id: String { item.id }
    var sortName: String { (item.folder ? "0" : "1") + item.name }
    var size: UInt64 { item.size }
    var modifiedForSort: Int64 { item.modified ?? 0 }

    @MainActor init(_ item: Item, model: DriveModel) {
        self.item = item
        let state: (String, String, Color, Int)
        if item.conflict {
            state = ("Conflict", "exclamationmark.triangle.fill", .orange, 0)
        } else if !item.available {
            if item.kind == "shared" { state = ("No access", "lock", .secondary, 5) }
            else { state = (item.kind == "document" ? "Web" : "Unavailable", "globe", .secondary, 5) }
        } else if item.inPlace {
            state = item.local ? ("Linked", "link", .green, 1) : ("Check link", "link", .orange, 0)
        } else if model.downloaded(item) {
            state = ("On this Mac", "checkmark.circle.fill", .green, 1)
        } else if item.selected {
            state = ("Syncing", "arrow.triangle.2.circlepath", .secondary, 2)
        } else if item.folder && model.offlineIDs.contains(item.id) {
            state = ("Some offline", "circle.lefthalf.filled", .secondary, 3)
        } else {
            state = ("Online only", "icloud", .secondary, 4)
        }
        (stateLabel, stateImage, stateColor, localSort) = state
    }
}

private struct Trail: View {
    @EnvironmentObject private var model: DriveModel
    var body: some View {
        HStack(spacing: 8) {
            if !model.search.isEmpty {
                Text("Search results").font(.title2.bold())
            } else if model.parent == Item.root {
                Text(model.tab.rawValue).font(.title2.bold())
            } else {
                let trail = model.library.parents(of: model.parent)
                Button(model.tab.rawValue) { model.go(model.tab) }.buttonStyle(.plain).foregroundStyle(.secondary)
                if trail.count > 3 {
                    Image(systemName: "chevron.right").foregroundStyle(.tertiary)
                    Menu {
                        ForEach(trail.dropLast(2)) { item in
                            Button(item.name) { model.go(model.tab, folder: item.id) }
                        }
                    } label: { Image(systemName: "ellipsis") }
                    .menuStyle(.borderlessButton).fixedSize()
                }
                ForEach(trail.suffix(trail.count > 3 ? 2 : 3)) { item in
                    Image(systemName: "chevron.right").font(.caption).foregroundStyle(.tertiary)
                    if item.id == model.parent {
                        Text(item.name).font(.title2.bold()).lineLimit(1).truncationMode(.middle)
                    } else {
                        Button(item.name) { model.go(model.tab, folder: item.id) }.buttonStyle(.plain)
                            .foregroundStyle(.secondary).lineLimit(1)
                    }
                }
            }
            if model.tab == .drive && model.search.isEmpty,
               let privacy = model.current?.confidentiality ?? model.status?.storage?.confidentiality {
                PrivacyBadge(mode: privacy)
                let spaceRoot = model.current?.share ?? Item.root
                NativeFilesControl(root: spaceRoot, privacy: privacy)
                    .id(spaceRoot)
            }
            Spacer(minLength: 10)
            if let selected = model.chosen {
                if selected.file && selected.available {
                    Button { model.quickLook(selected) } label: { Label("Quick Look", systemImage: "eye") }
                        .help("Quick Look (Space)").disabled(!model.downloaded(selected) && (model.transferring || model.status?.paused == true))
                }
                Menu { FileActions(item: selected) } label: { Label("Actions", systemImage: "ellipsis.circle") }
                    .menuStyle(.borderlessButton).fixedSize().help("File actions")
            }
            if model.tab == .drive && model.search.isEmpty {
                Menu {
                    Button { model.chooseImport() } label: { Label("Add files…", systemImage: "square.and.arrow.up") }
                        .disabled(!model.canImport)
                    Button { model.panel = .newDocument } label: { Label("New collaborative document…", systemImage: "doc.badge.plus") }
                        .disabled(model.status?.paused == true || model.current?.writable == false)
                    Button { model.panel = .newFolder } label: { Label("New folder…", systemImage: "folder.badge.plus") }
                        .disabled(model.status?.paused == true || model.current?.writable == false)
                    if let storage = model.status?.storage, !storage.choices.isEmpty {
                        Divider()
                        Button { model.panel = .newSpace } label: { Label("New space…", systemImage: "square.stack.3d.up.badge.plus") }
                            .disabled(model.status?.paused == true)
                    }
                } label: { Label("Add", systemImage: "plus") }
                .fixedSize().help("Add files, a document or a folder")
            }
        }
        .labelStyle(.iconOnly).padding(.horizontal, 20).padding(.vertical, 12)
    }
}

struct FileActions: View {
    @EnvironmentObject private var model: DriveModel
    let item: Item

    var body: some View {
        if item.folder || (item.file && (item.local || model.finder.connected) && item.available) {
            Button { model.show(item) } label: { Label("Open", systemImage: "arrow.up.forward.square") }
        }
        if item.available && item.file {
            Button { model.quickLook(item) } label: { Label("Quick Look", systemImage: "eye") }
                .disabled(!model.downloaded(item) && (model.transferring || model.status?.paused == true))
        }
        if (item.local || model.finder.connected) && item.available {
            Button { model.show(item, reveal: true) } label: { Label("Show in Finder", systemImage: "folder") }
        }
        if model.finder.connected && !model.downloaded(item) && item.available && item.file {
            Button { model.downloadInFinder(item) } label: { Label("Download Now in Finder", systemImage: "icloud.and.arrow.down") }
                .disabled(model.status?.paused == true)
        }
        if !item.available {
            Button { model.openWeb() } label: { Label("Open Drive on the web", systemImage: "globe") }
        }
        Divider()
        Button { model.send("star", ["node": item.id, "on": !item.starred]) } label: {
            Label(item.starred ? "Remove from Starred" : "Add to Starred", systemImage: item.starred ? "star.slash" : "star")
        }
        if item.inPlace {
            Button { model.go(.locations) } label: { Label("Manage synced locations", systemImage: "link") }
        } else if item.available && item.share == nil {
            Button { model.panel = .availability(item) } label: {
                Label(item.selected ? "Make online only…" : "Keep on this Mac…",
                      systemImage: item.selected ? "icloud" : "arrow.down.circle")
            }.disabled(model.status?.paused == true)
        }
        if item.file && item.available {
            Divider()
            if item.version != nil && model.status?.storage?.confidentiality != nil {
                Button { model.panel = .copyEntry(item) } label: { Label("Make a copy…", systemImage: "doc.on.doc") }
                    .disabled(model.transferring || model.status?.paused == true)
            }
            Button { model.save(item) } label: { Label("Download a copy…", systemImage: "arrow.down.to.line") }
                .disabled(model.transferring || model.status?.paused == true)
            if !item.document {
                Button { model.panel = .history(item) } label: { Label("Version history…", systemImage: "clock.arrow.circlepath") }
            }
        }
        if item.canOrganize {
            Divider()
            Group {
                Button { model.organize(item, .rename) } label: { Label("Rename…", systemImage: "pencil") }
                Button { model.organize(item, .move) } label: { Label("Move…", systemImage: "folder") }
                Button(role: .destructive) { model.organize(item, .trash) } label: {
                    Label("Move to Trash…", systemImage: "trash")
                }
            }.disabled(model.status?.paused == true)
        }
    }
}

private struct FileName: View {
    let item: Item
    let showLocation: Bool
    var body: some View {
        HStack(spacing: 9) {
            if item.ownedSpace {
                Image(systemName: item.confidentiality?.icon ?? "square.stack.3d.up")
                    .font(.title2).foregroundStyle(.tint).frame(width: 28, height: 28)
            } else {
                ItemIcon(name: item.name, kind: item.shareRoot && item.folder ? "shared" : item.kind, size: 28)
            }
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(item.name).lineLimit(1).truncationMode(.middle).fontWeight(.medium)
                    if item.ownedSpace, let privacy = item.confidentiality {
                        Text(privacy.shortName).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                    }
                    if item.folder {
                        Image(systemName: "chevron.right").font(.caption2.bold()).foregroundStyle(.tertiary)
                    }
                    if item.document {
                        Image(systemName: "person.2").font(.caption).foregroundStyle(.secondary)
                            .accessibilityLabel("Collaborative document")
                            .help("Edit the text in any text editor. Formatting, fields and lists stay in Drive.")
                    }
                    if item.starred {
                        Image(systemName: "star.fill").font(.caption).foregroundStyle(.yellow)
                            .accessibilityLabel("Starred")
                    }
                }
                if item.document && !showLocation {
                    Text("Collaborative document").font(.caption).foregroundStyle(.secondary)
                }
                if showLocation {
                    Text(item.location.isEmpty ? "My Drive" : item.location)
                        .lineLimit(1).truncationMode(.head).font(.caption).foregroundStyle(.secondary)
                }
            }
        }.padding(.vertical, 4).help(item.path)
    }
}

private struct EmptyBrowser: View {
    let tab: Destination
    let searching: Bool
    var body: some View {
        if searching {
            ContentUnavailableView("No matching files", systemImage: "magnifyingglass", description: Text("Try a shorter file or folder name."))
        } else {
            switch tab {
            case .favorites:
                ContentUnavailableView("No starred items", systemImage: "star", description: Text("Choose Add to Starred from a file’s menu to find it here."))
            case .offline:
                ContentUnavailableView("No offline files yet", systemImage: "laptopcomputer", description: Text("Keep folders on this Mac or add files in Finder."))
            case .recent:
                ContentUnavailableView("No recent files", systemImage: "clock")
            default:
                ContentUnavailableView("This folder is empty", systemImage: "folder", description: Text("Add files in Drive or drag them into your Finder folder."))
            }
        }
    }
}

struct BrowserView: View {
    @EnvironmentObject private var model: DriveModel
    @State private var rows: [BrowserRow] = []
    @State private var order = [KeyPathComparator(\BrowserRow.sortName, comparator: .localizedStandard)]
    @State private var dropping = false

    private var query: String { model.search.trimmingCharacters(in: .whitespacesAndNewlines) }

    private func reload() {
        rows = model.browserItems().map { BrowserRow($0, model: model) }.sorted(using: order)
        if let selected = model.selected, !rows.contains(where: { $0.id == selected }) { model.selected = nil }
    }

    private func changeView() {
        if model.tab == .recent {
            order = [KeyPathComparator(\BrowserRow.modifiedForSort, order: .reverse)]
        } else {
            order = [KeyPathComparator(\BrowserRow.sortName, comparator: .localizedStandard)]
        }
        reload()
    }

    private var table: some View {
        Table(rows, selection: $model.selected, sortOrder: $order) {
            TableColumn("Name", value: \.sortName) { row in
                let item = row.item
                let showLocation = !query.isEmpty || [.recent, .favorites].contains(model.tab)
                if item.folder {
                    Button { model.show(item) } label: {
                        FileName(item: item, showLocation: showLocation).contentShape(Rectangle())
                    }.buttonStyle(.plain).help("Open \(item.name)")
                } else {
                    FileName(item: item, showLocation: showLocation)
                }
            }.width(min: 150, ideal: 200)
            TableColumn("Availability", value: \.localSort) { item in
                HStack(spacing: 6) {
                    Image(systemName: item.stateImage).foregroundStyle(item.stateColor).frame(width: 16)
                    Text(item.stateLabel).foregroundStyle(.secondary)
                }.font(.callout)
            }.width(min: 102, ideal: 112, max: 156)
            TableColumn("Modified", value: \.modifiedForSort) { row in
                Text(row.item.date.map(Format.short) ?? "—").foregroundStyle(.secondary).monospacedDigit()
            }.width(min: 84, ideal: 100, max: 154)
            TableColumn("Size", value: \.size) { row in
                Text(row.item.knownSize ? Format.bytes(row.size) : "—").monospacedDigit().foregroundStyle(.secondary)
            }.width(min: 62, ideal: 74, max: 108)
        }
        .tableStyle(.inset(alternatesRowBackgrounds: false))
        .contextMenu(forSelectionType: String.self) { ids in
            if let id = ids.first, let item = model.library.byID[id] {
                FileActions(item: item)
            } else if model.canImport {
                Button("Add files…") { model.chooseImport() }
                Button("New collaborative document…") { model.panel = .newDocument }
                    .disabled(model.status?.paused == true)
                Button("New folder…") { model.panel = .newFolder }
            }
        } primaryAction: { ids in
            if let id = ids.first, let item = model.library.byID[id] { model.show(item) }
        }
        .overlay {
            if rows.isEmpty {
                if model.status?.busy == true && model.library.items.isEmpty {
                    ProgressView("Checking Drive…")
                } else { EmptyBrowser(tab: model.tab, searching: !query.isEmpty) }
            }
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            Trail()
            table
            Divider()
            HStack(spacing: 12) {
                Text(Format.count(rows.count))
                Spacer()
                if let name = model.importing ?? model.saving {
                    ProgressView().controlSize(.mini)
                    Text(name).lineLimit(1).truncationMode(.middle)
                    if model.status?.saving == true {
                        if let active = model.status?.progress {
                            ProgressView(value: active.fraction).controlSize(.small).frame(width: 80)
                        }
                        Button { model.send("cancelTransfer") } label: { Image(systemName: "xmark.circle.fill") }
                            .buttonStyle(.plain).help("Cancel transfer").accessibilityLabel("Cancel transfer")
                    }
                }
                if let status = model.status {
                    if status.pending > 0 { Text("\(status.pending) pending") }
                    Speeds(status: status)
                }
            }
            .font(.caption).foregroundStyle(.secondary).padding(.horizontal, 20).padding(.vertical, 9)
        }
        .onAppear(perform: changeView)
        .onChange(of: model.tab) { changeView() }
        .onChange(of: model.parent) { reload() }
        .onChange(of: model.library.revision) { reload() }
        .onChange(of: model.finder.materialized) { reload() }
        .onChange(of: model.search) { reload() }
        .onChange(of: order) { reload() }
        .onChange(of: model.preview) { if model.preview == nil { model.clearPreview() } }
        .quickLookPreview($model.preview)
        .onKeyPress(.space) {
            guard let item = model.chosen, item.available, item.file else { return .ignored }
            model.quickLook(item)
            return .handled
        }
        .dropDestination(for: URL.self) { urls, _ in
            guard model.canImport, urls.allSatisfy(\.isFileURL) else { return false }
            model.importFiles(urls)
            return true
        } isTargeted: { dropping = $0 }
        .overlay {
            if dropping && model.canImport {
                RoundedRectangle(cornerRadius: 12).stroke(Color.accentColor, style: StrokeStyle(lineWidth: 2, dash: [6, 4]))
                    .background(Color.accentColor.opacity(0.06)).padding(8).allowsHitTesting(false)
            }
        }
    }
}
