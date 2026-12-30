import SwiftUI

struct StatusIcon: View {
    let status: Status
    var body: some View {
        Group {
            switch status.state {
            case "synced": Image(systemName: "checkmark.circle.fill").foregroundStyle(.green)
            case "offline": Image(systemName: "wifi.slash").foregroundStyle(.secondary)
            case "paused": Image(systemName: "pause.circle.fill").foregroundStyle(.orange)
            case "attention", "blocked", "review", "update": Image(systemName: "exclamationmark.circle.fill").foregroundStyle(.orange)
            default: Image(systemName: "arrow.triangle.2.circlepath").foregroundStyle(Color.driveBlue)
            }
        }.font(.title2)
    }
}

private struct Rates: View {
    let status: Status
    var body: some View {
        Grid(alignment: .trailing, horizontalSpacing: 4, verticalSpacing: 3) {
            rate(status.uploadRate, title: "Upload", symbol: "arrow.up")
            rate(status.downloadRate, title: "Download", symbol: "arrow.down")
        }.font(.caption.monospacedDigit()).foregroundStyle(.secondary)
    }

    private func rate(_ bytes: UInt64, title: String, symbol: String) -> some View {
        let rate = bytes < 1_000 ? String(bytes) + " B/s" : fileSize(bytes) + "/s"
        return GridRow {
            Image(systemName: symbol).imageScale(.small).accessibilityHidden(true)
            Text(rate).lineLimit(1).accessibilityLabel(title + " " + rate)
        }
    }
}

struct ActivityView: View {
    @Environment(DriveStore.self) private var drive
    @State private var confirming = false
    @State private var review: Review?
    @State private var cancelling: PendingChange?
    var body: some View {
        List {
            if let status = drive.status {
                Section {
                    HStack(spacing: 12) {
                        StatusIcon(status: status)
                        VStack(alignment: .leading) {
                            Text(status.headline).font(.headline)
                            if let last = status.lastSync {
                                Text("Last sync \(last, style: .relative) ago").font(.caption).foregroundStyle(.secondary)
                            }
                        }
                        Spacer()
                        Rates(status: status)
                    }
                    if let detail = status.explanation { Text(detail).font(.subheadline) }
                    if let transfer = status.progress {
                        VStack(alignment: .leading, spacing: 8) {
                            Text(transfer.path).lineLimit(1).truncationMode(.middle)
                            ProgressView(value: transfer.fraction)
                            Text("\(fileSize(transfer.bytes)) of \(fileSize(transfer.total))")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                        if status.saving == true {
                            Button("Cancel transfer", role: .destructive) { drive.send("cancelTransfer") }
                        }
                    }
                    if status.pending > 0 {
                        LabeledContent("Pending changes", value: "\(status.pending) · \(fileSize(status.pendingBytes))")
                    }
                    ForEach(status.queue) { file in
                        VStack(alignment: .leading, spacing: 4) {
                            Text(file.name)
                            Text(file.explanation).font(.caption).foregroundStyle(.secondary)
                            if status.isCancelling(file) {
                                HStack(spacing: 8) {
                                    ProgressView()
                                    Text("Saving a copy…").font(.caption).foregroundStyle(.secondary)
                                }
                            } else if file.cancellable == true {
                                Button(file.cancelTitle, role: .destructive) { cancelling = file }
                                    .buttonStyle(.borderless)
                            }
                        }
                    }
                    if let removal = status.review {
                        Button("Review \(removal.count) local removals") { review = removal }
                    }
                    ForEach(status.issues, id: \.self) { issue in
                        VStack(alignment: .leading, spacing: 4) {
                            Text(issue.path)
                            Text(issue.reason).font(.caption).foregroundStyle(.orange)
                        }
                    }
                    Button(status.paused ? "Resume sync" : "Pause sync", systemImage: status.paused ? "play" : "pause") {
                        drive.send("pause", ["on": !status.paused])
                    }
                    if !status.paused && status.state != "synced" {
                        Button("Retry now", systemImage: "arrow.clockwise") { drive.send("retry") }
                    }
                }
            }
            Section { RecoveredFilesLink() }
            Section("Recent activity") {
                if drive.activity.isEmpty { Text("No recent activity").foregroundStyle(.secondary) }
                ForEach(drive.activity) { event in ActivityRow(event: event) }
            }
        }
        .navigationTitle("Activity")
        .browserTitle()
        .refreshable { await drive.refresh() }
        .task { await drive.run("activity") }
        .toolbar {
            if !drive.activity.isEmpty {
                Button("Clear history", systemImage: "trash") { confirming = true }
            }
        }
        .confirmationDialog("Clear activity on this device?", isPresented: $confirming, titleVisibility: .visible) {
            Button("Clear history", role: .destructive) { drive.send("clearActivity") }
        }
        .alert(cancelling?.cancelQuestion ?? "Cancel this upload?", isPresented: Binding(get: { cancelling != nil }, set: { if !$0 { cancelling = nil } }),
               presenting: cancelling) { file in
            Button(file.recovery == true ? "Not now" : "Keep waiting", role: .cancel) {}
            Button(file.cancelTitle, role: .destructive) { drive.send("cancelUpload", ["intent": file.id]) }
        } message: { file in
            Text(file.cancelMessage + " Open them from Activity or Settings.")
        }
        #if DRIVE_TEST && targetEnvironment(simulator)
        .onChange(of: drive.simulatedCancel?.id) { cancelling = drive.simulatedCancel }
        #endif
        .sheet(item: $review) { ticket in
            NavigationStack {
                List {
                    Text("These items were removed from the offline folder. Restore them here or move them to Drive Trash.")
                    ForEach(ticket.paths, id: \.self) { path in Text(path) }
                    Button("Restore local copies") {
                        review = nil
                        drive.send("decide", ["token": ticket.token, "trash": false])
                    }
                    Button("Move \(ticket.count) to Trash", role: .destructive) {
                        review = nil
                        drive.send("decide", ["token": ticket.token, "trash": true])
                    }
                }.navigationTitle("Review removals")
            }
        }
    }
}

private struct ActivityRow: View {
    @ScaledMetric(relativeTo: .title2) private var iconWidth: CGFloat = 30
    let event: Activity
    private var label: (String, String) {
        switch event.kind {
        case "upload": ("Saved on this device", "arrow.up.circle")
        case "uploaded": ("Uploaded", "arrow.up.circle.fill")
        case "exported": ("Saved a copy", "square.and.arrow.down")
        case "added": ("Added to Drive", "plus.circle.fill")
        case "updated": ("Updated in Drive", "square.and.pencil")
        case "starred": ("Added to Starred", "star.fill")
        case "unstarred": ("Removed from Starred", "star")
        case "noLongerVisible": ("No longer in My Drive", "minus.circle")
        case "released": ("Made online only", "icloud")
        case "removed": ("Moved to Recovered Files", "arrow.uturn.backward.circle")
        case "restored": ("Restored", "arrow.uturn.backward.circle")
        case "receivedMove": ("Moved in Drive", "folder.fill")
        case "download": ("Downloaded", "arrow.down.circle.fill")
        case "trashed": ("Moved to Trash", "trash.fill")
        case "created": ("Created", "plus.circle.fill")
        case "cancelled": ("Upload cancelled", "xmark.circle")
        case "moved": ("Moved", "folder.fill")
        case "conflict": ("Conflict", "exclamationmark.triangle.fill")
        default: ("Synced", "arrow.triangle.2.circlepath")
        }
    }

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: label.1).font(.title2).foregroundStyle(Color.driveBlue).frame(width: iconWidth)
            VStack(alignment: .leading, spacing: 3) {
                Text(event.path).lineLimit(1).truncationMode(.middle)
                Text(label.0 + (event.bytes > 0 ? " · " + fileSize(UInt64(event.bytes)) : ""))
                    .font(.caption).foregroundStyle(.secondary)
                if !event.detail.isEmpty { Text(event.detail).font(.caption).foregroundStyle(.secondary) }
            }
            Spacer()
            Text(event.date, style: .time).font(.caption).foregroundStyle(.secondary)
        }.padding(.vertical, 3)
    }
}
