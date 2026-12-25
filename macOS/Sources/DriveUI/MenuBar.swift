import AppKit
import DriveKit
import SwiftUI

package struct MenuIcon: View {
    @EnvironmentObject private var model: DriveModel
    package init() {}
    package var body: some View {
        let state = model.status?.state
        Image(systemName: model.offlineError != nil ? "exclamationmark.triangle" :
                state == "paused" ? "pause.circle.fill" :
                state == "syncing" ? "arrow.triangle.2.circlepath" :
                model.status?.ready == true && ["review", "attention", "blocked"].contains(state ?? "") ?
                "exclamationmark.triangle.fill" : "paperplane.fill")
            .accessibilityLabel("Drive")
            .help(model.status?.headline ?? "Drive")
    }
}

package struct DriveMenu: View {
    @EnvironmentObject var model: DriveModel
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openSettings) private var openSettings
    @Environment(\.dismiss) private var dismiss
    package init() {}

    private func open(_ tab: Destination) {
        dismiss()
        model.go(tab)
        openWindow(id: "drive")
        NSApp.activate(ignoringOtherApps: true)
    }

    package var body: some View {
        VStack(alignment: .leading, spacing: 13) {
            HStack(spacing: 8) {
                DriveMark().frame(width: 27, height: 27)
                Text("Drive").font(.title3.weight(.semibold))
                Spacer()
                if model.status?.ready == true && model.offlineError == nil {
                    Button { model.showInFinder(); dismiss() } label: { Image(systemName: "folder") }
                        .help("Open Finder folder").accessibilityLabel("Open Finder folder")
                    Button { model.openWeb(); dismiss() } label: { Image(systemName: "safari") }
                        .help("Open Drive on the web").accessibilityLabel("Open Drive on the web")
                }
                Button { dismiss(); openSettings(); NSApp.activate(ignoringOtherApps: true) } label: { Image(systemName: "gearshape") }
                    .help("Settings").accessibilityLabel("Settings")
            }
            .buttonStyle(.borderless)
            if let status = model.status, status.ready, model.offlineError == nil {
                Divider()
                HStack {
                    StatusLabel(status: status)
                    Spacer()
                    StatusActions(status: status)
                }.labelStyle(.iconOnly).buttonStyle(.borderless)
                if let transfer = status.progress { TransferRow(progress: transfer) }
                if let text = status.explanation { Text(text).foregroundStyle(.secondary).lineLimit(3) }
                HStack {
                    Speeds(status: status)
                    Spacer()
                    if status.pending > 0 { Text("\(status.pending) queued").font(.caption) }
                }
                if status.review != nil || !status.issues.isEmpty {
                    Button("Review sync issues…") { open(.issues) }
                }
                if !model.activity.isEmpty {
                    Divider()
                    VStack(alignment: .leading, spacing: 3) {
                        ForEach(model.activity.prefix(4)) { entry in ActivityRow(event: entry, compact: true) }
                    }
                    Button("View all activity") { open(.activity) }.buttonStyle(.link)
                }
                Divider()
                AccountBadge(status: status)
                Capacity(status: status)
            } else {
                Text(model.offlineError ?? model.status?.headline ?? "Opening Drive…").foregroundStyle(.secondary)
            }
            HStack {
                Button("Open Drive") { open(.drive) }.buttonStyle(.borderedProminent)
                Spacer()
                Button("Quit Drive") { NSApp.terminate(nil) }.keyboardShortcut("q")
            }
        }.padding(17).frame(width: 356)
    }
}
