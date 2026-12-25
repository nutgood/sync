import AppKit
import DriveKit
import SwiftUI

private struct FolderBranch: View {
    @EnvironmentObject private var model: DriveModel
    let item: Item

    private var expanded: Binding<Bool> {
        Binding(get: { model.expandedFolders.contains(item.id) }, set: { isOpen in
            if isOpen { model.expandedFolders.insert(item.id) }
            else { model.expandedFolders.remove(item.id) }
        })
    }

    private var label: some View {
        let current = model.tab == .drive && model.parent == item.id && model.search.isEmpty
        return Button { model.go(.drive, folder: item.id) } label: {
            HStack(spacing: 7) {
                Image(systemName: item.ownedSpace ? (item.confidentiality?.icon ?? "square.stack.3d.up") : item.shareRoot ? "folder.fill.badge.person.crop" : "folder.fill")
                    .symbolRenderingMode(.hierarchical).foregroundStyle(Color.accentColor).frame(width: 18)
                Text(item.name).lineLimit(1).truncationMode(.middle)
                    .foregroundStyle(Color(nsColor: .labelColor))
                    .fontWeight(current ? .semibold : .regular)
                Spacer(minLength: 0)
            }
            .frame(height: 26).padding(.horizontal, 5).contentShape(Rectangle())
            .background(current ? Color.accentColor.opacity(0.15) : Color.clear, in: RoundedRectangle(cornerRadius: 7))
        }
        .buttonStyle(.plain).accessibilityAddTraits(current ? .isSelected : [])
        .help(item.path).contextMenu { FileActions(item: item) }
    }

    var body: some View {
        let folders = model.library.folders(in: item.id)
        if folders.isEmpty {
            label
        } else {
            DisclosureGroup(isExpanded: expanded) {
                ForEach(folders) { child in FolderBranch(item: child) }
            } label: { label }
        }
    }
}

private struct Sidebar: View {
    @EnvironmentObject private var model: DriveModel
    let status: Status
    private func row(_ title: String, icon: String, current: Bool = false, count: Int = 0,
                     action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 8) {
                Image(systemName: icon).symbolRenderingMode(.monochrome).frame(width: 18)
                    .foregroundStyle(current ? Color.accentColor : Color(nsColor: .labelColor).opacity(0.72))
                Text(title).fontWeight(current ? .semibold : .regular)
                    .foregroundStyle(Color(nsColor: .labelColor))
                Spacer(minLength: 0)
                if count > 0 {
                    Text(count.formatted()).font(.caption.monospacedDigit())
                        .foregroundStyle(Color(nsColor: .secondaryLabelColor))
                }
            }
            .padding(.horizontal, 9).frame(height: 30).contentShape(Rectangle())
            .background(current ? Color.accentColor.opacity(0.15) : Color.clear, in: RoundedRectangle(cornerRadius: 8))
        }.buttonStyle(.plain).accessibilityAddTraits(current ? .isSelected : [])
            .listRowInsets(EdgeInsets(top: 1, leading: 0, bottom: 1, trailing: 0))
    }

    private func link(_ tab: Destination, count: Int = 0) -> some View {
        row(tab.rawValue, icon: tab.icon, current: model.tab == tab && (tab != .drive || model.parent == Item.root), count: count) { model.go(tab) }
            .id(tab.rawValue)
    }

    var body: some View {
        VStack(spacing: 0) {
            ScrollViewReader { proxy in
                List {
                    Section {
                        link(.drive)
                        link(.recent)
                        link(.favorites)
                        link(.offline)
                    }
                    let roots = model.library.folders(in: Item.root)
                    let spaces = roots.filter(\.ownedSpace)
                    let folders = roots.filter { !$0.ownedSpace }
                    if !spaces.isEmpty || status.storage?.canUnlock == true {
                        Section {
                            ForEach(spaces) { item in FolderBranch(item: item) }
                            if status.storage?.canUnlock == true {
                                row("Unlock encrypted spaces…", icon: "lock.open") { model.panel = .unlockSpaces }
                            }
                        } header: {
                            Text("Spaces").foregroundStyle(Color(nsColor: .secondaryLabelColor))
                        }
                    }
                    if !folders.isEmpty {
                        Section {
                            ForEach(folders) { item in FolderBranch(item: item) }
                        } header: {
                            Text("Folders").foregroundStyle(Color(nsColor: .secondaryLabelColor))
                        }
                    }
                    Section {
                        link(.activity, count: status.pending)
                        link(.locations)
                        if !status.issues.isEmpty || status.review != nil || ["blocked", "attention", "update"].contains(status.state) || model.tab == .issues {
                            link(.issues, count: status.issues.count + (status.review == nil ? 0 : 1))
                        }
                        link(.devices)
                        link(.trash)
                    } header: {
                        Text("Sync").foregroundStyle(Color(nsColor: .secondaryLabelColor))
                    }
                    Section {
                        if model.finder.needsApproval || model.finder.problem != nil {
                            row("Set up Finder…", icon: "exclamationmark.triangle") { model.panel = .account }
                        }
                        row(model.finder.connected ? "Open in Finder" : "Offline folder", icon: "folder") {
                            model.showInFinder()
                        }
                        row("Drive on the web", icon: "safari") { model.openWeb() }
                    }
                }
                .listStyle(.sidebar)
                .onChange(of: model.tab, initial: true) { _, tab in
                    proxy.scrollTo(tab.rawValue)
                }
            }
            VStack(alignment: .leading, spacing: 12) {
                Button { model.go(.activity) } label: {
                    VStack(alignment: .leading, spacing: 5) {
                        StatusLabel(status: status).font(.callout)
                        if let t = status.progress {
                            ProgressView(value: t.fraction).controlSize(.small)
                            Text((t.path as NSString).lastPathComponent).font(.caption).foregroundStyle(Color(nsColor: .secondaryLabelColor))
                                .lineLimit(1).truncationMode(.middle)
                        }
                    }
                }.buttonStyle(.plain)
                Capacity(status: status)
                Rectangle().fill(Color(nsColor: .separatorColor)).frame(height: 1)
                Button { model.panel = .account } label: { AccountBadge(status: status) }
                    .buttonStyle(.plain).help("Account and settings")
            }.padding(16)
        }
        .navigationSplitViewColumnWidth(min: 188, ideal: 214, max: 310)
    }
}

private struct ConnectedDrive: View {
    @EnvironmentObject private var model: DriveModel
    let status: Status
    var body: some View {
        NavigationSplitView {
            Sidebar(status: status)
                .navigationTitle("Drive")
        } detail: {
            VStack(spacing: 0) {
                if model.error != nil && model.panel == nil { ErrorBanner().padding(14) }
                if model.tab.showsItems {
                    if let review = status.review {
                        HStack {
                            Label("Review \(Format.count(review.count)) removed in Finder", systemImage: "trash")
                            Spacer()
                            Button("Review…") { model.panel = .review(review) }.buttonStyle(.borderedProminent)
                        }.padding(12).background(Color.orange.opacity(0.1))
                    } else if let text = status.explanation {
                        Notice(text: text, icon: status.symbol, tint: status.color).padding(.horizontal, 18).padding(.top, 10)
                    }
                    BrowserView()
                        .searchable(text: $model.search, placement: .toolbar, prompt: "Search Drive")
                } else {
                    switch model.tab {
                    case .activity: ActivityView(status: status)
                    case .locations: LocationsView(status: status)
                    case .issues: IssuesView(status: status)
                    case .devices: DevicesView()
                    default: TrashView()
                    }
                }
            }
            .frame(minWidth: 550, minHeight: 415)
            .toolbar {
                ToolbarItem(placement: .navigation) {
                    Button { model.enclosingFolder() } label: {
                        Label("Enclosing folder", systemImage: "chevron.left")
                    }
                    .disabled(model.parent == Item.root || !model.search.isEmpty)
                    .help("Go to enclosing folder")
                }
                if model.tab != .activity {
                    ToolbarItemGroup(placement: .primaryAction) { StatusActions(status: status) }
                }
                ToolbarItem(placement: .primaryAction) {
                    Button { model.panel = .choose } label: { Label("Choose files", systemImage: "checklist") }
                        .help("Choose files and folders to keep on this Mac")
                }
            }
        }
        .navigationSplitViewStyle(.balanced)
        .sheet(item: $model.panel) { panel in PanelHost(panel: panel) }
    }
}

package struct MainWindow: View {
    @EnvironmentObject private var model: DriveModel
    package init() {}

    package var body: some View {
        Group {
            if let status = model.status, status.ready, model.offlineError == nil {
                ConnectedDrive(status: status)
            } else { SetupView() }
        }
        .frame(minWidth: 780, minHeight: 550)
        .disconnectAlert($model.disconnectPrompt, model: model)
    }
}

package struct AppCommands: Commands {
    @ObservedObject var model: DriveModel
    @Environment(\.openWindow) private var openWindow
    package init(model: DriveModel) { self.model = model }

    package var body: some Commands {
        CommandGroup(replacing: .newItem) {
            Button("Open Drive") { openWindow(id: "drive") }.keyboardShortcut("0")
            Divider()
            Button("New Collaborative Document…") { openWindow(id: "drive"); model.panel = .newDocument }
                .keyboardShortcut("n")
                .disabled(!model.canImport || model.status?.paused == true)
            Button("New Folder…") { openWindow(id: "drive"); model.panel = .newFolder }
                .keyboardShortcut("n", modifiers: [.shift, .command])
                .disabled(!model.canImport || model.status?.paused == true)
            Button("Add Files…") { model.chooseImport() }.keyboardShortcut("o").disabled(!model.canImport)
        }
        CommandMenu("Go") {
            Button("Open Selection") { if let item = model.chosen { model.show(item) } }
                .keyboardShortcut(.downArrow, modifiers: .command)
                .disabled(model.chosen == nil || !model.tab.showsItems)
            Button("Enclosing Folder") { model.enclosingFolder() }
                .keyboardShortcut(.upArrow, modifiers: .command)
                .disabled(model.parent == Item.root || !model.search.isEmpty)
            Button("My Drive") { model.go(.drive); openWindow(id: "drive") }
                .keyboardShortcut("1").disabled(model.status?.ready != true)
        }
        CommandMenu("Sync") {
            Button("Sync Now") { model.send("refresh") }.keyboardShortcut("r")
                .disabled(model.status?.ready != true || model.status?.paused == true)
            Button(model.status?.paused == true ? "Resume Sync" : "Pause Sync") {
                model.send("pause", ["on": model.status?.paused != true])
            }.disabled(model.status?.ready != true)
            Divider()
            Button("Show Drive in Finder") { model.showInFinder() }.keyboardShortcut("f", modifiers: [.command, .shift])
                .disabled(model.status?.ready != true)
            Button("Open Drive on the Web") { model.openWeb() }.disabled(model.status?.drive == nil)
            Button("Show Activity") { model.go(.activity); openWindow(id: "drive") }.keyboardShortcut("2")
                .disabled(model.status?.ready != true)
        }
    }
}
