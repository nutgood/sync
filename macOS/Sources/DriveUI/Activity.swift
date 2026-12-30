import DriveKit
import SwiftUI

private extension Activity {
    var summary: String {
        switch kind {
        case "upload": return "Saved on this Mac"
        case "uploaded": return detail == "Finder" ? "Uploaded from Finder" : "Uploaded"
        case "download": return detail == "Finder" ? "Downloaded in Finder" : "Downloaded"
        case "exported": return "Saved a copy"
        case "added": return "Added to Drive"
        case "updated": return "Updated in Drive"
        case "noLongerVisible": return "No longer in My Drive"
        case "starred": return "Added to Starred"
        case "unstarred": return "Removed from Starred"
        case "pinned": return "Keep downloaded in Finder"
        case "unpinned": return "Stopped keeping downloaded in Finder"
        case "moved": return "Moved in Finder"
        case "receivedMove": return "Moved in Drive"
        case "released": return "Made online only"
        case "removed": return "Moved to Recovered Files"
        case "restored": return "Kept in Drive"
        case "conflict": return "Kept a conflict copy"
        case "trashed": return "Moved to Drive Trash"
        case "created": return "Created folder"
        case "cancelled": return "Upload cancelled"
        default: return "Synced"
        }
    }
    var symbol: String {
        switch kind {
        case "upload", "uploaded": return "arrow.up.circle"
        case "download": return "arrow.down.circle"
        case "exported": return "square.and.arrow.down"
        case "added": return "plus.circle"
        case "updated": return "square.and.pencil"
        case "noLongerVisible": return "minus.circle"
        case "starred": return "star.fill"
        case "unstarred": return "star"
        case "pinned": return "pin"
        case "unpinned": return "pin.slash"
        case "moved", "receivedMove": return "arrow.turn.down.right"
        case "released": return "icloud"
        case "removed", "restored": return "arrow.uturn.backward.circle"
        case "conflict": return "exclamationmark.triangle"
        case "trashed": return "trash"
        case "created": return "folder.badge.plus"
        case "cancelled": return "xmark.circle"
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
                    Text(event.summary).lineLimit(1).layoutPriority(1)
                    if !compact && event.bytes > 0 { Text("· " + Format.bytes(UInt64(event.bytes))) }
                    if !compact && event.path.contains("/") {
                        Text("· " + (event.path as NSString).deletingLastPathComponent)
                            .lineLimit(1).truncationMode(.head)
                    }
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
    @State private var cancelling: PendingChange?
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
                                Text(change.explanation).foregroundStyle(.secondary)
                                Text(Format.bytes(change.bytes)).monospacedDigit()
                                if status.isCancelling(change) {
                                    ProgressView("Saving a copy…").controlSize(.small)
                                } else if change.cancellable == true {
                                    Button(change.cancelTitle + "…") { cancelling = change }
                                }
                            }
                        }
                    }
                }
                if !model.activity.isEmpty {
                    Section("Recent activity") {
                        ForEach(model.activity) { entry in ActivityRow(event: entry) }
                    }
                }
            }
            .listStyle(.inset)
            .overlay {
                if model.activity.isEmpty && status.queue.isEmpty {
                    ContentUnavailableView("No recent activity", systemImage: "arrow.up.arrow.down",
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
        .onAppear { if model.worker != nil && status.ready { model.send("activity") } }
        .alert(cancelling?.cancelQuestion ?? "Cancel this upload?", isPresented: Binding(get: { cancelling != nil }, set: { if !$0 { cancelling = nil } }),
               presenting: cancelling) { change in
            Button(change.recovery == true ? "Not now" : "Keep waiting", role: .cancel) {}
            Button(change.cancelTitle, role: .destructive) { model.cancelUpload(change) }
        } message: { change in
            Text(change.cancelMessage)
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
