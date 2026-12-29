import DriveKit
import SwiftUI

private extension NativePublication {
    var icon: String {
        switch state {
        case .published where published == head: "checkmark.circle.fill"
        case .awaitingApproval: "person.badge.key"
        case .failed: "exclamationmark.triangle.fill"
        case .paused: "pause.circle"
        default: "arrow.triangle.2.circlepath"
        }
    }
    var tint: Color {
        switch state {
        case .awaitingApproval, .paused, .failed: .orange
        case .published where published == head: .green
        default: .accentColor
        }
    }
}

struct NativeFilesControl: View {
    @EnvironmentObject private var model: DriveModel
    @Environment(\.scenePhase) private var scene
    let root: String
    let privacy: SpacePrivacy
    @State private var publication: NativePublication?
    @State private var showing = false
    @State private var stale = true

    private var connected: Bool {
        model.status?.ready == true && model.status?.online == true && model.status?.paused == false
    }
    private var name: String {
        root == Item.root ? "My Drive" : (model.library.byID[root]?.name ?? "Shared space")
    }
    private var polling: Bool { connected && !showing && scene != .background }

    var body: some View {
        ZStack {
            if let publication, publication.layout == .native, publication.confidentiality == privacy {
                let live = connected && !stale
                let label = live ? publication.label : "Last known status"
                Button { showing = true } label: {
                    ViewThatFits(in: .horizontal) {
                        Label(label, systemImage: live ? publication.icon : "clock").fixedSize()
                        Image(systemName: live ? publication.icon : "clock").accessibilityLabel(label)
                    }
                    .font(.caption.weight(.medium))
                    .foregroundStyle(live ? publication.tint : .secondary)
                    .padding(.vertical, 5).padding(.horizontal, 8)
                    .background(.quaternary.opacity(0.35), in: Capsule())
                }
                .buttonStyle(.plain)
                .help("External storage for \(name)")
            }
        }
        .task(id: polling) {
            guard polling, let worker = model.worker else { return }
            while !Task.isCancelled {
                do {
                    let fresh = try await worker.call("storageStatus", ["node": root]).publication
                    guard !Task.isCancelled else { return }
                    publication = fresh
                    stale = false
                    if fresh == nil { return } // Older server
                } catch {
                    guard !Task.isCancelled else { return }
                    stale = true
                }
                let seconds = publication?.layout == .managed ? 90 : (publication?.state == .pending ? 3 : 12)
                do { try await Task.sleep(for: .seconds(seconds)) } catch { return }
            }
        }
        .sheet(isPresented: $showing) {
            if let publication {
                NativeFilesSheet(root: root, name: name, initial: publication) { self.publication = $0 }
            }
        }
    }
}

struct NativeFilesSheet: View {
    @EnvironmentObject private var model: DriveModel
    @Environment(\.dismiss) private var dismiss
    let root, name: String
    let initial: NativePublication
    let onChange: (NativePublication) -> Void
    @State private var latest: NativePublication?
    @State private var plan: NativeImport?
    @State private var check: NativeReview?
    @State private var error: String?
    @State private var working = false
    @State private var submitting = false
    @State private var attempt = 0
    @State private var seen = 0
    private struct Attempt: Equatable { let number: Int; let connected: Bool }
    private var status: NativePublication { latest ?? initial }
    private var connected: Bool { model.status?.online == true && model.status?.paused == false }

    var body: some View {
        NativeFilesDetails(name: name, status: status, plan: plan, check: check,
                           loading: working || (latest == nil && error == nil && connected),
                           saving: submitting, error: connected ? error : "Reconnect and resume sync to check the current status.",
                           close: { dismiss() }, reload: { attempt += 1 },
                           stop: { Task { await stop() } },
                           approve: { Task { await approve() } })
            .interactiveDismissDisabled(submitting)
            // Closing the sheet ends the task, but not the server's check.
            .task(id: Attempt(number: attempt, connected: connected)) {
                guard connected else { return }
                let restart = attempt != seen
                seen = attempt
                await refresh(restart: restart)
            }
    }

    private func refresh(restart: Bool) async {
        guard let worker = model.worker, !submitting else { return }
        working = true
        // A replaced task must not hide the progress of the next one.
        defer { if !Task.isCancelled { working = false } }
        error = nil
        plan = nil
        check = nil
        do {
            guard let fresh = try await worker.call("storageStatus", ["node": root]).publication,
                  fresh.spaceID == initial.spaceID, fresh.confidentiality == initial.confidentiality,
                  fresh.layout == .native else { throw DriveError.protocolError }
            guard !Task.isCancelled else { return }
            latest = fresh
            onChange(fresh)
            if fresh.canApprove, let name = fresh.source {
                let snapshot = try await NativeReview.follow(
                    root: root, space: fresh.spaceID, source: name, restart: restart,
                    call: { try await worker.call($0, $1) }, progress: { check = $0 })
                guard !Task.isCancelled else { return }
                plan = snapshot
            }
        } catch {
            guard !Task.isCancelled else { return }
            self.error = error.localizedDescription
        }
    }

    /// The next progress report ends the wait.
    private func stop() async {
        guard let worker = model.worker, let latest, let check else { return }
        do {
            let command = ["action": "cancel", "id": check.id]
            try await worker.call("importReview", ["node": root, "space": latest.spaceID, "command": command])
        } catch {
            if working { self.error = error.localizedDescription }
        }
    }

    private func approve() async {
        guard let worker = model.worker, let latest, !working, !submitting, connected, error == nil else { return }
        submitting = true
        defer { submitting = false }
        do {
            let fields = try latest.approvalFields(root: root, plan: plan)
            guard let fresh = try await worker.call("enableNative", fields).publication,
                  fresh.spaceID == latest.spaceID else { throw DriveError.protocolError }
            onChange(fresh)
            dismiss()
        } catch {
            plan = nil
            check = nil
            self.error = error.localizedDescription
        }
    }
}

/// Separate view so every permission and publication state can be exercised
/// with a synthetic account and no running worker.
struct NativeFilesDetails: View {
    let name: String
    let status: NativePublication
    let plan: NativeImport?
    var check: NativeReview?
    var loading = false
    var saving = false
    var error: String?
    var close: () -> Void
    var reload: () -> Void
    var stop: () -> Void = {}
    var approve: () -> Void

    private var reviewing: Bool { status.canApprove }
    private var backfill: Bool { reviewing && status.source != nil }
    private var encrypted: Bool { status.confidentiality == .e2ee }
    private var title: String {
        if reviewing { return backfill ? "Connect existing files" : "Allow external access" }
        return encrypted ? "Protected files" : "External files"
    }
    private var subtitle: String {
        if reviewing {
            return backfill ? "Add the existing files to \(name) and keep changes in sync both ways."
                : "Publish files from \(name) to the folder or bucket chosen by your administrator."
        }
        if encrypted {
            return "Drive publishes an encrypted copy of each regular file in \(name). File names and contents stay private. Open and edit files using Drive."
        }
        if status.state == .awaitingApproval || status.state == .paused {
            return "An owner must allow external access from an approved device. You can keep working in \(name)."
        }
        return "Files in \(name) also appear in a folder or bucket on the server. Changes made there sync back to Drive."
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            HStack(alignment: .center, spacing: 12) {
                Image(systemName: encrypted ? "lock.doc.fill" : "externaldrive.fill")
                    .font(.system(size: 25, weight: .medium))
                    .foregroundStyle(encrypted ? Color.teal : Color.accentColor)
                    .frame(width: 48, height: 48)
                    .background((encrypted ? Color.teal : Color.accentColor).opacity(0.11),
                                in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                VStack(alignment: .leading, spacing: 3) {
                    Text(name).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                    Text(title).font(.title2.bold())
                }
                Spacer()
                if loading || saving {
                    ProgressView().controlSize(.small)
                } else if !reviewing {
                    Button(action: reload) { Label("Refresh", systemImage: "arrow.clockwise") }
                        .labelStyle(.iconOnly).buttonStyle(.borderless).help("Refresh publication status")
                }
            }
            Text(subtitle).fixedSize(horizontal: false, vertical: true)
            if reviewing {
                if backfill {
                    VStack(spacing: 12) {
                        HStack {
                            Label(status.source ?? "", systemImage: "folder.fill")
                                .font(.headline).lineLimit(2)
                            Spacer()
                        }
                        if let plan {
                            Divider()
                            HStack(spacing: 20) {
                                metric("Files", plan.files.formatted())
                                metric("Folders", plan.folders.formatted())
                                metric("Total size", Format.bytes(plan.bytes))
                            }
                            if let leftOut = check?.leftOut {
                                Text(leftOut).font(.callout).foregroundStyle(.secondary)
                                    .fixedSize(horizontal: false, vertical: true)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        } else if loading {
                            VStack(alignment: .leading, spacing: 6) {
                                Text("Checking files and folders…")
                                if let check {
                                    Text(check.found).monospacedDigit()
                                    if let reason = check.reason { Text(reason) }
                                    Text("You can close this window. The check continues on the server.").font(.callout)
                                }
                            }
                            .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                            .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }.padding(14).background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 12))
                }
                Notice(text: "Anyone with access to the folder or bucket can read these files. People with write access can change or delete them in Drive.")
                Text("You can revoke the server’s access in Drive on the web under Service accounts. Files already published will stay on the server.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            } else {
                VStack(spacing: 11) {
                    detailRow("Publication") {
                        Label(status.label, systemImage: status.icon).foregroundStyle(status.tint).fontWeight(.medium)
                    }
                    Divider()
                    detailRow("Stored in Drive") { Text("Revision \(status.head)") }
                    detailRow("Published externally") {
                        Text(status.published.map { "Revision \($0)" } ?? "Waiting")
                    }
                    detailRow("Last checked") {
                        Text(status.checked?.formatted(date: .abbreviated, time: .standard) ?? "No check yet")
                    }
                }
                .monospacedDigit().padding(15)
                .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 12))
                if let reason = status.reason { Notice(text: reason) }
                Text("Changes still waiting to upload from this Mac are shown in Activity.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            if let error { Notice(text: error) }
            HStack {
                Spacer()
                if loading, let check, check.state == .running, !check.id.isEmpty {
                    Button("Stop checking", action: stop)
                }
                Button(reviewing && !loading ? "Cancel" : "Close", action: close)
                    .keyboardShortcut(.cancelAction).disabled(saving)
                if error != nil {
                    Button("Check again", action: reload).disabled(loading || saving)
                } else if reviewing {
                    Button(backfill ? "Import and allow access" : "Allow external access", action: approve)
                        .buttonStyle(.borderedProminent)
                        .disabled(loading || saving || (backfill && plan == nil))
                }
            }
        }
        .padding(24).frame(width: 478)
    }

    private func detailRow<Value: View>(_ title: String, @ViewBuilder value: () -> Value) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 0) {
            Text(title).foregroundStyle(.secondary)
            Spacer(minLength: 12)
            value().multilineTextAlignment(.trailing)
        }
        .accessibilityElement(children: .combine)
    }

    private func metric(_ title: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(title).font(.caption).foregroundStyle(.secondary)
            Text(value).font(.title3.weight(.medium)).monospacedDigit()
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}
