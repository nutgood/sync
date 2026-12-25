import DriveKit
import SwiftUI

private extension Activity {
    var summary: String {
        switch kind {
        case "upload": return "Saved on this Mac"
        case "uploaded": return "Uploaded"
        case "download": return "Downloaded"
        case "moved": return "Moved in Finder"
        case "receivedMove": return "Moved in Drive"
        case "released": return "Made online only"
        case "removed": return "Moved to Recovered Files"
        case "restored": return "Kept in Drive"
        case "conflict": return "Kept a conflict copy"
        case "trashed": return "Moved to Drive Trash"
        case "created": return "Created folder"
        default: return "Synced"
        }
    }
    var symbol: String {
        switch kind {
        case "upload", "uploaded": return "arrow.up.circle"
        case "download": return "arrow.down.circle"
        case "moved", "receivedMove": return "arrow.turn.down.right"
        case "released": return "icloud"
        case "removed", "restored": return "arrow.uturn.backward.circle"
        case "conflict": return "exclamationmark.triangle"
        case "trashed": return "trash"
        case "created": return "folder.badge.plus"
        default: return "checkmark"
        }
    }
}

struct ActivityRow: View {
    let event: Activity
    var compact = false
    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: event.symbol).font(.body).frame(width: 24)
                .foregroundStyle(event.kind == "conflict" ? Color.orange : .accentColor)
            VStack(alignment: .leading, spacing: 3) {
                Text((event.path as NSString).lastPathComponent).lineLimit(1).truncationMode(.middle)
                HStack(spacing: 5) {
                    Text(event.summary).lineLimit(1)
                    if !compact && event.bytes > 0 { Text("· " + Format.bytes(UInt64(event.bytes))) }
                }.font(.caption).foregroundStyle(.secondary)
            }
            Spacer(minLength: 4)
            Text(Format.short(event.date)).font(.caption).monospacedDigit().foregroundStyle(.secondary)
        }
        .padding(.vertical, 4)
        .help([event.path, event.detail, event.date.formatted()].filter { !$0.isEmpty }.joined(separator: "\n"))
    }
}

struct StatusActions: View {
    @EnvironmentObject private var model: DriveModel
    let status: Status
    var body: some View {
        Button { model.send("pause", ["on": !status.paused]) } label: {
            Label(status.paused ? "Resume sync" : "Pause sync", systemImage: status.paused ? "play.fill" : "pause.fill")
        }.help(status.paused ? "Resume sync" : "Pause sync")
        if status.state == "blocked" || status.state == "attention" {
            Button { model.send("retry") } label: { Label("Try again", systemImage: "arrow.clockwise") }
                .disabled(status.paused).help("Retry blocked changes")
        } else {
            Button { model.send("refresh") } label: {
                Label("Sync now", systemImage: "arrow.clockwise")
            }.disabled(status.paused || status.busy).help("Check for changes now")
        }
    }
}

struct ActivityView: View {
    @EnvironmentObject private var model: DriveModel
    let status: Status
    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text("Activity").font(.title2.bold())
                Spacer()
                StatusActions(status: status)
            }.padding(.horizontal, 20).padding(.vertical, 14)
            VStack(alignment: .leading, spacing: 10) {
                HStack { StatusLabel(status: status); Spacer(); Speeds(status: status) }
                if let active = status.progress { TransferRow(progress: active) }
                if let name = model.saving { Label("Saving \(name)…", systemImage: "arrow.down.to.line") }
                if let name = model.importing { Label("Copying \(name)…", systemImage: "square.and.arrow.down") }
                if let text = status.explanation { Text(text).foregroundStyle(.secondary).textSelection(.enabled) }
                if status.pending > 0 {
                    Text("\(Format.count(status.pending, singular: "change")) queued · \(Format.bytes(status.pendingBytes))")
                }
                HStack(spacing: 6) {
                    Text("\(Format.count(status.verified)) checked")
                    if let time = status.lastSync { Text("· Last synced \(time.formatted(date: .abbreviated, time: .shortened))") }
                    Spacer()
                    if status.online && !status.paused {
                        Text(status.realtime ? "Live updates" : "Periodic checks")
                    }
                }.font(.caption).foregroundStyle(.secondary)
            }.padding(16).background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 14))
                .padding(.horizontal, 20).padding(.bottom, 12)
            if let review = status.review {
                HStack {
                    Label("Finder removed \(Format.count(review.count))", systemImage: "trash")
                    Spacer()
                    Button("Review…") { model.panel = .review(review) }.buttonStyle(.borderedProminent)
                }.padding(.horizontal, 20).padding(.bottom, 12)
            }
            Divider()
            List {
                if !status.queue.isEmpty {
                    Section("Pending changes") {
                        ForEach(status.queue) { change in
                            HStack {
                                Image(systemName: change.blocked == nil ? "clock" : "exclamationmark.triangle.fill")
                                    .foregroundStyle(change.blocked == nil ? Color.secondary : .orange)
                                Text(change.name).truncationMode(.middle).lineLimit(1)
                                Spacer()
                                Text(change.blocked ?? change.state).foregroundStyle(.secondary)
                                Text(Format.bytes(change.bytes)).monospacedDigit()
                            }
                        }
                    }
                }
                if !model.activity.isEmpty {
                    Section("Recent activity on this Mac") {
                        ForEach(model.activity) { entry in ActivityRow(event: entry) }
                    }
                }
            }
            .listStyle(.inset)
            .overlay {
                if model.activity.isEmpty && status.queue.isEmpty {
                    ContentUnavailableView("No transfers yet", systemImage: "arrow.up.arrow.down",
                                           description: Text("Changes made in Finder and Drive will appear here."))
                }
            }
            Divider()
            HStack {
                Button("Recovered Files") { model.showFolder(recovered: true) }
                Spacer()
                Button("Clear activity") { model.send("clearActivity") }.disabled(model.activity.isEmpty)
            }.padding(14)
        }
    }
}

struct IssuesView: View {
    let status: Status
    @EnvironmentObject private var model: DriveModel
    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text("Sync issues").font(.title2.bold())
                Spacer()
                Button("Retry") { model.send("retry") }.disabled(status.paused)
            }.padding(20)
            if let review = status.review {
                HStack {
                    Label("\(Format.count(review.count)) missing in Finder", systemImage: "trash")
                    Spacer()
                    Button("Review deletions…") { model.panel = .review(review) }.buttonStyle(.borderedProminent)
                }.padding(.horizontal, 20).padding(.bottom, 12)
            }
            if let text = status.explanation { Notice(text: text).padding(.horizontal, 20) }
            List(status.issues, id: \.self) { issue in
                VStack(alignment: .leading, spacing: 6) {
                    Text(issue.path).fontWeight(.medium).lineLimit(2).truncationMode(.middle)
                    Text(issue.reason).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    if let item = model.library.items.first(where: {
                        $0.path == issue.path && $0.file && $0.available && $0.conflict
                    }) {
                        Button("Review versions…") { model.panel = .history(item) }
                    }
                }.padding(.vertical, 8).textSelection(.enabled)
            }
            .overlay {
                if status.issues.isEmpty && status.review == nil && status.explanation == nil {
                    ContentUnavailableView("No sync issues", systemImage: "checkmark.circle")
                }
            }
        }
    }
}

struct TrashView: View {
    @EnvironmentObject private var model: DriveModel
    @State private var items: [Trashed]?
    @State private var loading = false
    private func reload() async {
        guard !loading else { return }
        loading = true
        defer { loading = false }
        if let response = await model.run("trash", quiet: true) {
            items = (response.items ?? []).sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        } else if items == nil { items = [] }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text("Trash").font(.title2.bold())
                Spacer()
                Button("Reload") { Task { await reload() } }.disabled(loading)
            }.padding(20)
            Text("Restore files to Drive. Open Drive on the web to permanently delete items.")
                .foregroundStyle(.secondary).padding(.horizontal, 20).padding(.bottom, 12)
            List(items ?? []) { item in
                HStack(spacing: 10) {
                    ItemIcon(name: item.name, kind: item.folder ? "folder" : "file", size: 32)
                    Text(item.name).lineLimit(1).truncationMode(.middle)
                    Spacer()
                    Button("Restore") {
                        Task {
                            if await model.run("restore", ["node": item.id]) != nil { await reload() }
                        }
                    }.disabled(model.blocked || model.status?.paused == true)
                }.padding(.vertical, 5)
            }
            .listStyle(.inset)
            .overlay {
                if items == nil { ProgressView() }
                else if items?.isEmpty == true { ContentUnavailableView("Trash is empty", systemImage: "trash") }
            }
        }
        .task { await reload() }
    }
}
