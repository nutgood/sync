import DriveKit
import SwiftUI

struct TrashView: View {
    @EnvironmentObject private var model: DriveModel
    @State private var items: [Trashed]?
    @State private var snapshot: String?
    @State private var loading = false
    @State private var failed = false
    @State private var preview: TrashDeletion?
    @State private var confirming = false
    @State private var target: Trashed?
    @State private var renaming = false
    @State private var name = ""

    private var busy: Bool { loading || model.blocked || model.status?.paused != false }
    private var cannotDelete: Bool { busy || model.status?.online != true || snapshot == nil }

    private func reload() async {
        guard !loading else { return }
        loading = true
        defer { loading = false }
        snapshot = nil
        let response = await model.run("trash", quiet: true)
        failed = response?.items == nil
        items = response?.items?.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        snapshot = response?.snapshot
    }

    private func restore(_ item: Trashed, to newName: String? = nil) {
        var fields: [String: Any] = ["node": item.id]
        if let newName { fields["name"] = newName }
        Task {
            if await model.run("restore", fields) != nil { await reload() }
        }
    }

    private func review(_ item: Trashed?) {
        guard let snapshot else { return }
        target = item
        var fields: [String: Any] = ["snapshot": snapshot]
        if let item { fields["node"] = item.id }
        Task {
            guard let plan = await model.run("previewTrash", fields)?.deletion else {
                await reload()
                return
            }
            preview = plan
            confirming = true
        }
    }

    private func warning(_ plan: TrashDeletion) -> String {
        var details = [String]()
        if plan.count > 0 {
            details.append("Permanently delete \(Format.count(plan.count)), including folder contents and file versions, from Drive on all devices.")
        }
        if plan.shortcuts > 0 {
            details.append("Remove \(Format.count(plan.shortcuts, singular: "shortcut")). Shared files and access permissions will stay in place.")
        }
        details.append("You can’t undo this.")
        return details.joined(separator: " ")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text("Trash").font(.title2.bold())
                if let items { Text(Format.count(items.count)).foregroundStyle(.secondary) }
                Spacer()
                Button("Reload") { Task { await reload() } }.disabled(loading || model.blocked)
                Button("Empty Trash…", role: .destructive) { review(nil) }
                    .disabled(items?.isEmpty != false || cannotDelete)
            }.padding(.horizontal, 20).padding(.vertical, 14)
            Text(model.status?.online == true && model.status?.paused == false
                 ? "Restore items to My Drive or permanently delete them from all devices."
                 : "Reconnect and resume sync to delete items permanently.")
                .foregroundStyle(.secondary).padding(.horizontal, 20).padding(.bottom, 12)
            List(items ?? []) { item in
                HStack(spacing: 10) {
                    ItemIcon(name: item.name, kind: item.folder ? "folder" : "file", size: 32)
                    Text(item.name).lineLimit(1).truncationMode(.middle)
                    if item.shortcut { Text("Shortcut").font(.caption).foregroundStyle(.secondary) }
                    Spacer()
                    Button("Restore") { restore(item) }.disabled(busy)
                    Menu {
                        Button("Restore as…") {
                            target = item
                            name = item.name
                            renaming = true
                        }.disabled(busy || item.shortcut)
                        Divider()
                        Button("Delete permanently…", role: .destructive) { review(item) }
                            .disabled(cannotDelete)
                    } label: {
                        Label("More actions for \(item.name)", systemImage: "ellipsis.circle")
                    }.labelStyle(.iconOnly).menuStyle(.borderlessButton).fixedSize()
                }.padding(.vertical, 5)
            }
            .listStyle(.inset)
            .overlay {
                if failed {
                    ContentUnavailableView("Couldn’t load Trash", systemImage: "exclamationmark.triangle",
                                           description: Text("Select Reload to try again."))
                } else if items == nil { ProgressView() }
                else if items?.isEmpty == true { ContentUnavailableView("Trash is empty", systemImage: "trash") }
            }
        }
        .alert("Restore as", isPresented: $renaming, presenting: target) { item in
            TextField("Name", text: $name).autocorrectionDisabled()
            Button("Cancel", role: .cancel) {}
            Button("Restore") { restore(item, to: name) }.disabled(name.isEmpty || busy)
        }
        .alert(target.map { "Delete “\($0.name)” permanently?" } ?? "Empty Trash?", isPresented: $confirming, presenting: preview) { plan in
            Button("Cancel", role: .cancel) {}
            Button("Delete permanently", role: .destructive) {
                Task {
                    _ = await model.run("discardTrash", ["confirmation": plan.confirmation])
                    await reload()
                }
            }.disabled(cannotDelete)
        } message: { plan in Text(warning(plan)) }
        .task { await reload() }
    }
}
