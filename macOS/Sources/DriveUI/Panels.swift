import AppKit
import DriveKit
import SwiftUI

struct ChooseFiles: View {
    @EnvironmentObject private var model: DriveModel
    @Environment(\.dismiss) private var dismiss
    @State private var selection: Selection
    @State private var search = ""
    @State private var saving = false
    let apply: (Selection) async -> Bool
    init(initial: Selection, apply: @escaping (Selection) async -> Bool) {
        _selection = State(initialValue: initial)
        self.apply = apply
    }

    var body: some View {
        let roots = model.library.roots.filter { !$0.inPlace }
        let rows = roots.filter { search.isEmpty || $0.name.localizedStandardContains(search) }
        let count = roots.filter { selection.includes($0.id) }.count
        VStack(alignment: .leading, spacing: 14) {
            SectionTitle(title: "Keep on this Mac", detail: "Choose top-level files and folders to sync with Finder. A folder includes everything inside it.")
            TextField("Find files and folders", text: $search).autocorrectionDisabled().textFieldStyle(.roundedBorder)
            HStack {
                Text("\(count) of \(roots.count) selected").foregroundStyle(.secondary)
                Spacer()
                Button("All") { selection = Selection() }
                Button("None") { selection = Selection(all: false) }
            }
            List(rows) { item in
                Toggle(isOn: Binding(
                    get: { selection.includes(item.id) },
                    set: { selection.keep(item.id, $0) }
                )) {
                    HStack {
                        ItemIcon(name: item.name, kind: item.kind, size: 23)
                        Text(item.name).lineLimit(1).truncationMode(.middle)
                        Spacer()
                        if item.knownSize { Text(Format.bytes(item.size)).foregroundStyle(.secondary) }
                    }.padding(.vertical, 2)
                }.toggleStyle(.checkbox)
            }
            .listStyle(.inset)
            .overlay {
                if rows.isEmpty {
                    if model.status?.busy == true { ProgressView() }
                    else { Text(roots.isEmpty ? "No files to choose yet" : "No matches").foregroundStyle(.secondary) }
                }
            }
            .frame(minHeight: 142, idealHeight: 216, maxHeight: 285)
            Toggle("Also keep new items added from other devices", isOn: Binding(
                get: { selection.all },
                set: { newValue in
                    var next = Selection(all: newValue)
                    for root in roots { next.keep(root.id, selection.includes(root.id)) }
                    selection = next
                }
            ))
            Text("Unchecking an item keeps it in Drive. Files removed from Finder go to Recovered Files on this Mac.")
                .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            ErrorBanner()
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Apply") {
                    saving = true
                    Task {
                        if await apply(selection) { dismiss() }
                        saving = false
                    }
                }.keyboardShortcut(.defaultAction).disabled(saving)
            }
        }
        .padding(24).frame(width: 505)
    }
}

private struct Availability: View {
    @EnvironmentObject var model: DriveModel
    @Environment(\.dismiss) var dismiss
    let item: Item
    var body: some View {
        let top = model.library.byID[item.top] ?? item
        VStack(alignment: .leading, spacing: 16) {
            ItemIcon(name: top.name, kind: top.kind, size: 48)
            SectionTitle(title: item.selected ? "Make “\(top.name)” online only?" : "Keep “\(top.name)” on this Mac?",
                         detail: item.selected
                            ? "This keeps the original in Drive and moves the Finder copy into Recovered Files. You can remove that copy later to free up space."
                            : "Drive will download this \(top.folder ? "folder and its contents" : "file") to Finder and keep changes in sync.")
            if top.id != item.id {
                Notice(text: "This choice applies to the whole top-level folder.", icon: "folder", tint: .accentColor)
            }
            ErrorBanner()
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button(item.selected ? "Make online only" : "Keep on this Mac") {
                    var next = model.status?.selection ?? Selection(all: false)
                    next.keep(top.id, !item.selected)
                    Task { if await model.run("select", ["selection": next]) != nil { dismiss() } }
                }
                .keyboardShortcut(.defaultAction).disabled(model.blocked || model.library.byID[item.id] == nil)
            }
        }.padding(24).frame(width: 430)
    }
}

private struct NewItem: View {
    let document: Bool
    @EnvironmentObject private var model: DriveModel
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @FocusState private var focused: Bool
    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            SectionTitle(title: document ? "New collaborative document" : "New folder", detail: "In \(model.current?.path ?? "My Drive")")
            HStack {
                TextField(document ? "Document name" : "Folder name", text: $name)
                    .autocorrectionDisabled().controlSize(.large).focused($focused)
                if document && !name.lowercased().hasSuffix(".txt") {
                    Text(".txt").foregroundStyle(.secondary)
                }
            }
            if document {
                Text("Edit the text in any text editor. Drive keeps rich formatting, fields and lists with the original document.")
                    .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            ErrorBanner()
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("Create") {
                    Task {
                        if let result = await model.run(document ? "createDocument" : "createFolder",
                                                        ["parent": model.parent, "name": name]) {
                            model.selected = result.node
                            dismiss()
                        }
                    }
                }.keyboardShortcut(.defaultAction).disabled(model.blocked || name.trimmingCharacters(in: .whitespaces).isEmpty)
            }
        }.padding(24).frame(width: 400).onAppear { focused = true }
    }
}

private struct Deletions: View {
    @EnvironmentObject private var model: DriveModel
    @Environment(\.dismiss) private var dismiss
    let review: Review
    private func decide(_ trash: Bool) {
        Task { if await model.run("decide", ["token": review.token, "trash": trash]) != nil { dismiss() } }
    }
    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            SectionTitle(title: "Review Finder deletions", detail: "\(Format.count(review.count)) missing from this Mac. Restore the files here or move them to Drive Trash on all devices.")
            VStack(alignment: .leading, spacing: 6) {
                ForEach(review.paths, id: \.self) { path in
                    Text(path).lineLimit(1).truncationMode(.middle).help(path)
                }
                if review.paths.count < review.count {
                    Text("Including \(review.count - review.paths.count) more").foregroundStyle(.secondary)
                }
            }.frame(maxWidth: .infinity, alignment: .leading).padding(14)
                .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 9))
            ErrorBanner()
            HStack {
                Button("Later") { dismiss() }.keyboardShortcut(.cancelAction)
                Spacer()
                Button("Move to Trash", role: .destructive) { decide(true) }
                Button("Restore on Mac") { decide(false) }.keyboardShortcut(.defaultAction)
            }.disabled(model.blocked)
        }.padding(24).frame(width: 480)
        .onChange(of: model.status?.review?.token) { if model.status?.review?.token != review.id { dismiss() } }
    }
}

private struct VersionList: View {
    let item: Item
    @EnvironmentObject private var model: DriveModel
    @Environment(\.dismiss) private var dismiss
    @State private var versions: [Version]?
    @State private var choice: Version?
    @State private var confirm = false

    private var heads: [String] { (versions ?? []).filter(\.head).map(\.id) }
    private var competing: Bool { heads.count > 1 }
    private var stale: Bool {
        guard let current = model.library.byID[item.id] else { return true }
        return current.version != item.version || current.conflict != item.conflict || current.path != item.path
    }
    private var unavailable: Bool {
        model.blocked || model.transferring || model.status?.paused == true
    }
    private func description(_ version: Version) -> String {
        var result = Format.bytes(version.size)
        if version.id == item.version { result += " · Current" }
        else if version.head { result += " · Conflicting edit" }
        return result
    }

    private func restore(_ version: Version) {
        guard !stale else { return }
        let expected = heads
        Task {
            if await model.run("restoreVersion", ["node": item.id, "version": version.id, "heads": expected]) != nil {
                dismiss()
            }
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            SectionTitle(title: "Version history", detail: item.path)
            if stale {
                Notice(text: "This file changed. Reopen Version History before restoring a version.")
            } else if competing {
                Notice(text: "Several devices edited this file. Save copies to compare them, then choose which edit to keep.")
            }
            List(versions ?? []) { version in
                HStack {
                    ItemIcon(name: version.name)
                    VStack(alignment: .leading, spacing: 3) {
                        if let ms = version.modified {
                            Text(Date(timeIntervalSince1970: Double(ms) / 1000).formatted(date: .abbreviated, time: .standard))
                        } else { Text(version.name).lineLimit(1) }
                        Text(description(version)).font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Save a copy…") { model.save(item, version: version) }
                        .disabled(unavailable)
                    if !version.head || competing {
                        Button(version.head ? "Keep…" : "Restore…") {
                            choice = version
                            confirm = true
                        }
                        .disabled(unavailable || stale || heads.isEmpty)
                    }
                }.padding(.vertical, 5)
            }
            .buttonStyle(.bordered)
            .overlay {
                if versions == nil { ProgressView() }
                else if versions?.isEmpty == true { Text("No saved versions").foregroundStyle(.secondary) }
            }
            .frame(height: 250)
            ErrorBanner()
            HStack {
                if model.saving != nil { ProgressView().controlSize(.small); Text("Saving a copy…") }
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.defaultAction)
            }
        }.padding(24).frame(width: 570)
        .task { versions = await model.run("history", ["node": item.id])?.versions ?? [] }
        .alert(competing ? "Keep this version?" : "Restore this version?",
               isPresented: $confirm, presenting: choice) { version in
            Button("Cancel", role: .cancel) {}
            Button(competing ? "Keep version" : "Restore") { restore(version) }.disabled(stale)
        } message: { version in
            Text("Drive will make this copy of “\(version.name)” current on every device. Other edits stay in version history.")
        }
    }
}

struct PanelHost: View {
    @EnvironmentObject var model: DriveModel
    let panel: Panel
    var body: some View {
        switch panel {
        case .choose:
            ChooseFiles(initial: model.status?.selection ?? Selection(all: false)) { next in
                await model.run("select", ["selection": next]) != nil
            }
        case .availability(let item): Availability(item: item)
        case .review(let review): Deletions(review: review)
        case .newSpace: NewSpace()
        case .unlockSpaces: UnlockSpaces()
        case .copyEntry(let item): CopyEntry(item: item)
        case .newFolder: NewItem(document: false)
        case .newDocument: NewItem(document: true)
        case .history(let item): VersionList(item: item)
        case .account: AccountPane()
        case .change(let item, let change, let revision):
            Organize(item: item, action: change, revision: revision)
        }
    }
}
