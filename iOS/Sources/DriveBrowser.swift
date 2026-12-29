import SwiftUI
import UniformTypeIdentifiers

private struct BrowserTitle: ViewModifier {
    @Environment(\.horizontalSizeClass) private var width
    @Environment(\.dynamicTypeSize) private var size
    let root: Bool

    func body(content: Content) -> some View {
        // iPad tabs occupy both inline title slots at the root. The large
        // style puts the title and subtitle on their own row below the tabs.
        let tabRow = width == .regular && size >= .accessibility2
        content.toolbarTitleDisplayMode(root ? (tabRow ? .large : .inlineLarge) : .inline)
    }
}

extension View {
    func browserTitle(root: Bool = true) -> some View {
        modifier(BrowserTitle(root: root))
    }
}

struct DriveBrowser: View {
    @Environment(DriveStore.self) private var drive
    @Environment(\.horizontalSizeClass) private var width
    @Environment(\.dynamicTypeSize) private var textSize

    private var currentTextSize: DynamicTypeSize {
        #if DRIVE_TEST && targetEnvironment(simulator)
        if let size = drive.simulatedTextSize { return size }
        #endif
        return textSize
    }

    private var regular: Bool {
        #if DRIVE_TEST && targetEnvironment(simulator)
        if drive.simulateCompact { return false }
        #endif
        // Give labels and file names the full width before sidebar items
        // begin wrapping mid-word. Both layouts share the same folder paths.
        return width == .regular && currentTextSize < .accessibility2
    }

    var body: some View {
        @Bindable var store = drive
        ZStack {
            if regular {
                expanded
            } else {
                TabView(selection: $store.area) {
                    ForEach(Area.allCases) { area in
                        Tab(area == .files ? "Files" : area.rawValue, systemImage: area.icon, value: area) {
                            section(area)
                        }
                    }
                }
                .tabBarMinimizeBehavior(.onScrollDown)
            }
        }
        #if DRIVE_TEST && targetEnvironment(simulator)
        .environment(\.dynamicTypeSize, currentTextSize)
        #endif
    }

    private var expanded: some View {
        NavigationSplitView {
            List(selection: Binding<Area?>(get: { drive.area }, set: { if let area = $0 { drive.area = area } })) {
                Section {
                    ForEach(Area.allCases) { area in
                        Label(area.rawValue, systemImage: area.icon).tag(area)
                    }
                } footer: {
                    if let status = drive.status { AccountBadge(status: status) }
                }
            }
            .navigationTitle("Drive")
            .navigationSplitViewColumnWidth(min: 190, ideal: 230, max: 300)
        } detail: {
            section(drive.area).id(drive.area)
        }
        .navigationSplitViewStyle(.balanced)
    }

    private func section(_ area: Area) -> some View {
        // Keep one typed stack in the detail column. Switching between a bound
        // folder stack and an unbound stack can trap inside NavigationSplitView.
        NavigationStack(path: Binding(
            get: { drive.trails[area] ?? [] },
            // A section being replaced writes an empty path on its way out.
            set: { if area == drive.area { drive.trails[area] = $0 } }
        )) {
            Group {
                switch area {
                case .files, .starred, .offline:
                    FileList(area: area, parent: Item.root)
                case .activity:
                    ActivityView()
                case .settings:
                    SettingsView()
                }
            }
            .id(area)
            .navigationDestination(for: BrowserRoute.self) { route in
                destination(route, area: area)
                    #if DRIVE_TEST && targetEnvironment(simulator)
                    .onAppear { Simulation.displayedRoute = route }
                    #endif
            }
        }
    }

    @ViewBuilder
    private func destination(_ route: BrowserRoute, area: Area) -> some View {
        switch route {
        case .folder(let id): FileList(area: area, parent: id)
        case .devices: DevicesView()
        case .trash: TrashView()
        case .storage: StorageView(node: Item.root)
        case .recovered(let path): RecoveredFilesView(path: path)
        }
    }
}

private struct AccountBadge: View {
    let status: Status
    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            if let name = status.name { Text(name).font(.subheadline.weight(.medium)).foregroundStyle(.primary).lineLimit(2) }
            if let host = status.host { Text(host).lineLimit(2).truncationMode(.middle) }
            if let used = status.used, let quota = status.quota, quota > 0 {
                ProgressView(value: Double(min(used, quota)), total: Double(quota))
                Text("\(fileSize(used)) of \(fileSize(quota))")
                    .lineLimit(nil)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }.padding(.top)
    }
}

struct FileList: View {
    let area: Area
    let parent: String
    @Environment(DriveStore.self) private var drive
    @Environment(\.horizontalSizeClass) private var width
    @Environment(\.dynamicTypeSize) private var textSize
    @State private var searching = false
    @State private var importing = false
    @State private var pendingTrash: Item?
    @State private var release: Item?
    @State private var order = Sort.name
    @State private var selectedRevision: UInt64 = 0

    private enum Sort: String, CaseIterable {
        case name = "Name"
        case recent = "Last modified"
        case size = "Size"
    }

    private var folder: Item? { drive.library.byID[parent] }
    private var root: Bool { parent == Item.root }
    private var query: String { (drive.searches[area] ?? "").trimmingCharacters(in: .whitespacesAndNewlines) }
    private var title: String { folder?.name ?? area.rawValue }
    private var canAdd: Bool {
        drive.status?.paused != true && query.isEmpty &&
            (root ? area == .files : folder?.writable == true)
    }

    private var visible: [Item] {
        let library = drive.library
        var items: [Item]
        if area == .starred && (root || !query.isEmpty) {
            items = library.starred(matching: query)
        } else {
            items = query.isEmpty ? library.contents(parent) : library.search(query)
        }
        if area == .offline {
            let ids = library.offlineIDs(materialized: [])
            items = items.filter { ids.contains($0.id) }
        }
        return items.sorted { a, b in
            switch order {
            case .recent where a.modified != b.modified: return (a.modified ?? 0) > (b.modified ?? 0)
            case .size where a.size != b.size: return a.size > b.size
            default: return Item.ordered(a, b)
            }
        }
    }

    private var subtitle: String {
        guard let status = drive.status else { return "" }
        // Starred, Offline and search may combine items with different policies.
        guard query.isEmpty, !root || area == .files, let privacy = drive.privacy(of: parent)
            else { return status.headline }
        return "\(status.headline) · \(privacy.shortName)"
    }

    private var sortMenu: some View {
        Menu {
            Picker("Sort by", selection: $order) {
                ForEach(Sort.allCases, id: \.self) { sort in Text(sort.rawValue).tag(sort) }
            }
            Divider()
            Button("Sync activity", systemImage: "clock.arrow.circlepath") { drive.area = .activity }
            Button("Refresh", systemImage: "arrow.clockwise") { drive.resume() }
        } label: {
            Label("Sort and refresh", systemImage: "arrow.up.arrow.down")
        }
    }

    private func closeSearch() {
        searching = false
        drive.searches[area] = ""
    }

    @ViewBuilder
    private func group(_ name: LocalizedStringKey, _ items: [Item], sort: Bool) -> some View {
        if !items.isEmpty {
            Section {
                ForEach(items) { item in
                    row(item).contextMenu { operations(item) }
                        .swipeActions(edge: .leading) { star(item) }
                        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                            if item.canOrganize { trash(item) }
                        }
                }
            } header: {
                HStack {
                    Text(name)
                    if sort {
                        Spacer()
                        sortMenu.labelStyle(.iconOnly).font(.body).tint(.accentColor)
                    }
                }
            }
            .headerProminence(.increased)
        }
    }

    var body: some View {
        let items = visible
        // An always-present drawer collapses the native title and subtitle
        // when iPad tabs first appear. Keep search one tap away at this size.
        let searchButton = root && width == .regular && textSize >= .accessibility2
        let sortInList = searchButton && canAdd && !items.isEmpty
        let folders = items.filter(\.folder)
        List {
            if let status = drive.status, let transfer = status.progress, transfer.total > 0 {
                Button { drive.area = .activity } label: {
                    ProgressView(value: transfer.fraction) {
                        Text(transfer.path).lineLimit(1).truncationMode(.middle)
                    } currentValueLabel: {
                        Text(transfer.fraction, format: .percent.precision(.fractionLength(0)))
                    }
                }
                .accessibilityHint("Show transfer details")
            }
            if items.isEmpty {
                emptyView.listRowSeparator(.hidden)
            } else {
                group("Folders", folders, sort: sortInList)
                group("Files", items.filter { !$0.folder }, sort: sortInList && folders.isEmpty)
            }
        }
        .listStyle(.plain)
        .listSectionSpacing(.compact)
        .contentMargins(.top, 0, for: .scrollContent)
        .safeAreaInset(edge: .top, spacing: 0) {
            // While searching, iPadOS can hide both the tabs and toolbar.
            // Keep a dismissal control available above the scrolling results.
            if searchButton && searching {
                HStack {
                    if !query.isEmpty {
                        Text(items.count == 1 ? "1 result" : "\(items.count) results")
                            .foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Done", action: closeSearch)
                        .keyboardShortcut(.cancelAction)
                }
                .font(.headline)
                .padding(.horizontal)
                .padding(.vertical, 8)
                .background(.bar)
            }
        }
        #if DRIVE_TEST && targetEnvironment(simulator)
        .onChange(of: drive.simulateSearch) { _, active in
            guard searchButton, area == drive.area else { return }
            if active { searching = true } else { closeSearch() }
        }
        #endif
        .navigationTitle(title)
        .navigationSubtitle(subtitle)
        .browserTitle(root: root)
        .searchable(text: Binding(get: { drive.searches[area] ?? "" }, set: { drive.searches[area] = $0 }),
                    isPresented: $searching,
                    placement: .navigationBarDrawer(displayMode: searchButton ? .automatic : .always),
                    prompt: area == .files ? "Search Drive" : "Search \(area.rawValue)")
        .refreshable { await drive.refresh() }
        .toolbar {
            ToolbarItemGroup(placement: .topBarTrailing) {
                if searchButton && !searching {
                    Button("Search", systemImage: "magnifyingglass") { searching = true }
                }
                if !sortInList { sortMenu }
                if canAdd {
                    Menu {
                        Button("Upload files", systemImage: "arrow.up.doc") { importing = true }
                            .disabled(drive.transferring)
                        Button("New folder", systemImage: "folder.badge.plus") { present(.folder) }
                        Button("New document", systemImage: "doc.badge.plus") { present(.document) }
                        if root, drive.status?.storage?.choices.isEmpty == false {
                            Divider()
                            Button("New space", systemImage: "square.stack.3d.up.badge.plus") { present(.space) }
                        }
                    } label: {
                        Label("Add to \(title)", systemImage: "plus")
                    }
                }
            }
        }
        .fileImporter(isPresented: $importing, allowedContentTypes: [.item], allowsMultipleSelection: true) { result in
            do {
                let files = try result.get()
                Task { await drive.upload(files, to: parent) }
            } catch { drive.error = error.localizedDescription }
        }
        .confirmationDialog("Move “\(pendingTrash?.name ?? "")” to Trash?", isPresented: show($pendingTrash), titleVisibility: .visible) {
            if let item = pendingTrash {
                Button("Move to Trash", role: .destructive) {
                    drive.send("moveToTrash", ["node": item.id, "revision": selectedRevision])
                }
            }
        }
        .confirmationDialog("Remove offline copy of “\(release?.name ?? "")”?", isPresented: show($release), titleVisibility: .visible) {
            if let item = release {
                Button("Remove download", role: .destructive) { drive.keep(item.id, offline: false) }
            }
        } message: { Text("It stays in Drive and can be downloaded again.") }
    }

    private func present(_ panel: FilePanel) {
        // Unsaved text comes first. Opening another editor would replace it.
        if drive.draft?.edited == true { drive.reviewDraft(); return }
        drive.presentation = FilePresentation(panel: panel, parent: parent)
    }

    private func show(_ item: Binding<Item?>) -> Binding<Bool> {
        Binding(get: { item.wrappedValue != nil }, set: { if !$0 { item.wrappedValue = nil } })
    }

    private var emptyView: some View {
        Group {
            if !query.isEmpty {
                ContentUnavailableView.search(text: query)
            } else if root && area == .offline {
                ContentUnavailableView("No offline files", systemImage: "arrow.down.circle",
                    description: Text("Open the menu on a file or folder in My Drive and choose Keep Offline."))
            } else if root && area == .starred {
                ContentUnavailableView("No stars yet", systemImage: "star",
                    description: Text("Swipe right on a file or folder to find it here."))
            } else if drive.status?.busy == true {
                HStack { Spacer(); ProgressView(); Spacer() }.padding()
            } else {
                ContentUnavailableView("No files here", systemImage: "folder",
                    description: canAdd ? Text("Tap + to upload a file or create a folder.") : nil)
            }
        }
        .padding(.vertical, 32)
    }

    private func row(_ item: Item) -> some View {
        HStack(spacing: 8) {
            Button {
                if item.folder {
                    closeSearch()
                    drive.trails[area, default: []].append(.folder(item.id))
                } else if item.document && item.canEditText { present(.edit(item)) }
                else { present(.preview(item)) }
            } label: {
                FileLabel(item: item, showPath: !query.isEmpty || (root && area == .starred))
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(!item.available)
            Menu { operations(item) } label: {
                Image(systemName: "ellipsis").font(.headline)
                    .dynamicTypeSize(...DynamicTypeSize.xxxLarge)
                    .frame(width: 44, height: 44).contentShape(Rectangle())
            }.accessibilityLabel("More actions for \(item.name)")
        }
        .listRowInsets(EdgeInsets(top: 6, leading: 16, bottom: 6, trailing: 8))
    }

    @ViewBuilder private func operations(_ item: Item) -> some View {
        if item.file && item.available {
            if item.canEditText {
                Button("Edit text", systemImage: "square.and.pencil") { present(.edit(item)) }
            }
            Button("Preview and share", systemImage: "eye") { present(.preview(item)) }
            if item.version != nil && !item.conflict {
                Button("Copy to space", systemImage: "doc.on.doc") { present(.copy(item)) }
            }
        }
        if item.available { star(item) }
        if item.topLevel && item.share == nil && item.available {
            if item.selected {
                Button("Remove download", systemImage: "minus.circle") { release = item }
            } else {
                Button("Keep Offline", systemImage: "arrow.down.circle") { drive.keep(item.id, offline: true) }
            }
        }
        if item.canOrganize {
            Button("Move", systemImage: "folder") { present(.move(item, drive.library.workerRevision)) }
            Button("Rename", systemImage: "pencil") { present(.rename(item, drive.library.workerRevision)) }
        }
        Button("Details", systemImage: "info.circle") { present(.details(item)) }
        if item.canOrganize { Divider(); trash(item) }
    }

    private func star(_ item: Item) -> some View {
        Button(item.starred ? "Remove star" : "Star", systemImage: item.starred ? "star.slash" : "star") {
            drive.send("star", ["node": item.id, "on": !item.starred])
        }.tint(.orange)
    }

    private func trash(_ item: Item) -> some View {
        Button("Move to Trash", systemImage: "trash", role: .destructive) {
            selectedRevision = drive.library.workerRevision
            pendingTrash = item
        }
    }
}

struct FileLabel: View {
    let item: Item
    var showPath = false
    @Environment(\.dynamicTypeSize) private var textSize
    private var detailsLayout: AnyLayout {
        textSize.isAccessibilitySize
            ? AnyLayout(VStackLayout(alignment: .leading, spacing: 3))
            : AnyLayout(HStackLayout(spacing: 6))
    }

    var body: some View {
        HStack(spacing: 14) {
            FileIcon(item: item)
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 5) {
                    Text(item.name).lineLimit(textSize.isAccessibilitySize ? 3 : 1).truncationMode(.middle)
                    if item.starred { Image(systemName: "star.fill").font(.caption2).foregroundStyle(.orange).accessibilityLabel("Starred") }
                }
                detailsLayout {
                    if !item.available { Text("Unavailable") }
                    else if item.conflict { Label("Conflict", systemImage: "exclamationmark.triangle").foregroundStyle(.orange) }
                    else if item.local && item.selected { Image(systemName: "checkmark.circle.fill").foregroundStyle(.green).accessibilityLabel("Offline") }
                    else if item.selected { Image(systemName: "arrow.down.circle").accessibilityLabel("Downloading") }
                    if showPath && !item.location.isEmpty { Text(item.location).lineLimit(1).truncationMode(.middle) }
                    else if item.shareRoot { Text(item.ownedSpace ? "Space" : "Shared") }
                    else if item.document { Text("Collaborative document") }
                    else if item.knownSize { Text(fileSize(item.size)) }
                    if let date = item.date, !showPath { Text(date.formatted(date: .abbreviated, time: .omitted)) }
                }.font(.caption).foregroundStyle(.secondary).lineLimit(textSize.isAccessibilitySize ? 2 : 1)
            }
            Spacer(minLength: 0)
        }.padding(.vertical, 5).accessibilityElement(children: .combine)
    }
}

struct FileIcon: View {
    let item: Item
    @ScaledMetric(relativeTo: .title2) private var scaledSide: CGFloat = 42

    var body: some View {
        let (icon, color) = style
        // Grow the decorative tile and symbol together, leaving room for
        // large text and the trailing action on a narrow phone.
        let side = min(scaledSide, 58)
        Image(systemName: icon).font(.system(size: side * 22 / 42, weight: .medium)).foregroundStyle(color)
            .frame(width: side, height: side)
            .background(color.opacity(0.11), in: .rect(cornerRadius: side * 12 / 42))
            .accessibilityHidden(true)
    }

    private var style: (String, Color) {
        if item.folder { return (item.shareRoot ? "folder.badge.person.crop" : "folder.fill", .driveBlue) }
        if item.document { return ("doc.text.fill", .indigo) }
        switch (item.name as NSString).pathExtension.lowercased() {
        case "pdf": return ("doc.richtext.fill", .red)
        case "csv", "xlsx", "xls", "ods": return ("tablecells.fill", .green)
        case "png", "jpg", "heic", "jpeg", "gif", "webp": return ("photo.fill", .purple)
        case "mov", "mp4", "mkv", "m4v": return ("film.fill", .pink)
        case "mp3", "m4a", "flac", "wav": return ("waveform", .orange)
        case "ppt", "pptx", "odp": return ("rectangle.on.rectangle.angled.fill", .orange)
        case "zip", "tar", "gz": return ("doc.zipper", .brown)
        default: return ("doc.text", .teal)
        }
    }
}
