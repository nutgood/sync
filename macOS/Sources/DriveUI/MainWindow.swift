import AppKit
import DriveKit
import SwiftUI

private struct Sidebar: View {
    @EnvironmentObject private var model: DriveModel
    let status: Status
    private func link(_ tab: Destination, count: Int = 0) -> some View {
        let current = model.tab == tab
        return Button { model.go(tab) } label: {
            HStack(spacing: 8) {
                Image(systemName: tab.icon).symbolRenderingMode(.monochrome).frame(width: 18)
                    .foregroundStyle(current ? Color.accentColor : Color(nsColor: .labelColor).opacity(0.72))
                Text(tab.rawValue).fontWeight(current ? .semibold : .regular)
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

    var body: some View {
        List {
            Section {
                link(.drive)
                link(.recent)
                link(.favorites)
                link(.offline)
            }
            Section {
                link(.activity, count: status.pending)
                if !status.issues.isEmpty || status.review != nil || ["blocked", "attention", "update"].contains(status.state) || model.tab == .issues {
                    link(.issues, count: status.issues.count + (status.review == nil ? 0 : 1))
                }
                link(.trash)
            } header: {
                Text("Sync").foregroundStyle(Color(nsColor: .secondaryLabelColor))
            }
            Section {
                Button { model.showFolder() } label: {
                    Label("Open in Finder", systemImage: "folder").foregroundStyle(Color(nsColor: .labelColor))
                }
                Button { model.openWeb() } label: {
                    Label("Drive on the web", systemImage: "safari").foregroundStyle(Color(nsColor: .labelColor))
                }
            }
            .buttonStyle(.plain)
        }
        .listStyle(.sidebar)
        .navigationSplitViewColumnWidth(min: 188, ideal: 214, max: 310)
        .safeAreaInset(edge: .bottom, spacing: 0) {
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
                    case .issues: IssuesView(status: status)
                    default: TrashView()
                    }
                }
            }
            .frame(minWidth: 550, minHeight: 415)
            .toolbar {
                ToolbarItem(placement: .navigation) {
                    Button { model.go(.drive, folder: model.current?.parent ?? Item.root) } label: {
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
            Button("New Folder…") { openWindow(id: "drive"); model.panel = .newFolder }
                .keyboardShortcut("n", modifiers: [.shift, .command])
                .disabled(model.status?.ready != true || model.tab != .drive || model.status?.paused == true)
            Button("Add Files…") { model.chooseImport() }.keyboardShortcut("o").disabled(!model.canImport)
        }
        CommandMenu("Sync") {
            Button("Sync Now") { model.send("refresh") }.keyboardShortcut("r")
                .disabled(model.status?.ready != true || model.status?.paused == true)
            Button(model.status?.paused == true ? "Resume Sync" : "Pause Sync") {
                model.send("pause", ["on": model.status?.paused != true])
            }.disabled(model.status?.ready != true)
            Divider()
            Button("Show Drive in Finder") { model.showFolder() }.keyboardShortcut("f", modifiers: [.command, .shift])
                .disabled(model.status?.ready != true)
            Button("Open Drive on the Web") { model.openWeb() }.disabled(model.status?.drive == nil)
            Button("Show Activity") { model.go(.activity); openWindow(id: "drive") }.keyboardShortcut("2")
                .disabled(model.status?.ready != true)
        }
    }
}
