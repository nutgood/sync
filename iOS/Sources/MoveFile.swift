import SwiftUI

struct MoveFile: View {
    let item: Item
    let revision: UInt64
    @Binding var saving: Bool
    @Environment(DriveStore.self) private var drive
    @Environment(\.dismiss) private var dismiss
    @State private var destination: String?
    @State private var search = ""

    private var stale: Bool { drive.library.workerRevision != revision }
    private var valid: Bool {
        guard !saving, !stale, drive.status?.paused == false,
              let destination, destination != item.parent else { return false }
        if destination == Item.root { return item.share == nil }
        return drive.library.byID[destination]?.writable == true
    }

    var body: some View {
        let folders = drive.library.destinations(for: item, matching: search)
        let offerRoot = item.share == nil && (search.isEmpty || "My Drive".localizedStandardContains(search))
        List {
            Section {
                FileLabel(item: item, showPath: true)
            } footer: {
                if stale {
                    Text("Drive changed. Close this sheet and choose Move again.").foregroundStyle(.orange)
                } else if let id = destination, let folder = drive.library.byID[id], item.selected != folder.selected {
                    Text(folder.selected
                         ? "The destination is kept offline. Drive will download this item."
                         : "The destination is online only. Drive will remove the offline copy.")
                }
            }
            Section("Choose a folder") {
                if offerRoot {
                    choice(Item.root, name: "My Drive", icon: "externaldrive.fill")
                }
                ForEach(folders) { folder in
                    choice(folder.id, name: folder.path, icon: "folder.fill")
                }
                if folders.isEmpty && !offerRoot {
                    Text("No other matching folders in this space.").foregroundStyle(.secondary)
                }
            }
        }
        .navigationTitle("Move")
        .navigationBarTitleDisplayMode(.inline)
        .searchable(text: $search, prompt: "Find a folder")
        .onChange(of: search) { destination = nil }
        .toolbar {
            ToolbarItem(placement: .confirmationAction) {
                Button("Move") { move() }.disabled(!valid)
            }
        }
    }

    private func choice(_ id: String, name: String, icon: String) -> some View {
        Button {
            destination = id
        } label: {
            HStack {
                Image(systemName: icon)
                Text(name).foregroundStyle(.primary).lineLimit(2).truncationMode(.middle)
                Spacer()
                if id == item.parent { Text("Current").font(.caption).foregroundStyle(.secondary) }
                if id == destination { Image(systemName: "checkmark") }
            }.contentShape(Rectangle())
        }
        .disabled(id == item.parent || saving || stale)
        .accessibilityAddTraits(id == destination ? .isSelected : [])
    }

    private func move() {
        guard valid, let destination else { return }
        saving = true
        Task {
            defer { saving = false }
            let args: [String: Any] = ["parent": destination, "name": item.name, "node": item.id, "revision": revision]
            if await drive.run("relocate", args) != nil { dismiss() }
        }
    }
}
