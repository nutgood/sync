import DriveKit
import SwiftUI

struct Organize: View {
    @EnvironmentObject private var model: DriveModel
    @Environment(\.dismiss) private var dismiss
    @State private var name: String
    @State private var destination: String?
    @State private var query = ""
    @FocusState private var focused: Bool
    let item: Item
    let action: FileChange
    let revision: UInt64

    init(item: Item, action: FileChange, revision: UInt64) {
        self.item = item
        self.action = action
        self.revision = revision
        _name = State(initialValue: item.name)
        _destination = State(initialValue: item.parent)
    }

    private var stale: Bool { model.library.workerRevision != revision }
    private var choices: [Item] {
        model.library.items.filter {
            $0.folder && $0.writable && $0.share == item.share && $0.id != item.id && !$0.path.hasPrefix(item.path + "/") &&
            (query.isEmpty || $0.path.localizedStandardContains(query))
        }.sorted { $0.path.localizedStandardCompare($1.path) == .orderedAscending }
    }
    private var valid: Bool {
        if model.blocked || stale || model.status?.paused == true { return false }
        switch action {
        case .move: return destination != nil && destination != item.parent
        case .rename:
            return name != item.name && !name.trimmingCharacters(in: .whitespaces).isEmpty &&
                !name.contains("/") && (!item.document || name.lowercased().hasSuffix(".txt"))
        case .trash: return true
        }
    }

    private func apply() {
        guard valid else { return }
        var fields: [String: Any] = ["node": item.id, "revision": revision]
        if action != .trash {
            fields["name"] = name
            fields["parent"] = destination
        }
        model.error = nil
        Task {
            if await model.run(action == .trash ? "moveToTrash" : "relocate", fields) != nil {
                dismiss()
            }
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 15) {
            HStack(spacing: 12) {
                ItemIcon(name: item.name, kind: item.kind, size: 42)
                VStack(alignment: .leading, spacing: 3) {
                    Text(action.rawValue).font(.title2.bold())
                    Text(item.path).foregroundStyle(.secondary).truncationMode(.middle).lineLimit(2)
                }
            }
            switch action {
            case .rename:
                TextField("New name", text: $name).autocorrectionDisabled().controlSize(.large).focused($focused)
                if item.document {
                    Text("Keep the .txt extension so text editors can open this document.").font(.caption).foregroundStyle(.secondary)
                }
            case .move:
                TextField("Find a destination", text: $query).autocorrectionDisabled()
                List(selection: $destination) {
                    if item.share == nil { Label("My Drive", systemImage: "externaldrive.fill").tag(Item.root) }
                    ForEach(choices) { folder in
                        HStack {
                            ItemIcon(name: folder.name, kind: "folder", size: 22)
                            Text(folder.path).lineLimit(1).truncationMode(.middle)
                            Spacer()
                            if !folder.selected { Image(systemName: "icloud").help("Online only") }
                        }.tag(folder.id)
                    }
                }
                .listStyle(.inset).frame(height: 200)
                if let destination, let folder = model.library.byID[destination], folder.selected != item.selected {
                    Text(folder.selected
                         ? "Drive will download this item into the destination folder on your Mac."
                         : "This folder is online only. The Finder copy will move to Recovered Files.")
                        .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
            case .trash:
                Text(item.folder
                     ? "Move this folder and all its contents to Drive Trash on every device? You can restore them from Trash."
                     : "Move this file to Drive Trash on every device? You can restore it from Trash.")
                    .fixedSize(horizontal: false, vertical: true)
            }
            if stale {
                Notice(text: "The file list changed. Close this window and select the item again.")
            } else { ErrorBanner() }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                if action == .trash {
                    Button(action.rawValue, role: .destructive, action: apply).disabled(!valid)
                } else {
                    Button(action.rawValue, action: apply).disabled(!valid).keyboardShortcut(.defaultAction)
                }
            }
        }
        .padding(24).frame(width: action == .move ? 490 : 420)
        .onAppear { focused = action == .rename }
    }
}
