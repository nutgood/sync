import SwiftUI

extension Item {
    var canEditText: Bool {
        guard writable, !conflict, version != nil else { return false }
        return (document && size <= TextDraft.limit) || (file && size <= TextDraft.limit &&
            ["txt", "md", "markdown", "csv", "tsv"].contains((name as NSString).pathExtension.lowercased()))
    }
}

/// Edits the draft held by the store. The view can disappear with the
/// session while the text stays available to share or to save later.
struct DocumentEditor: View {
    let item: Item
    @Binding var saving: Bool
    @Environment(DriveStore.self) private var drive
    @Environment(\.dismiss) private var dismiss
    @State private var failure: String?
    @State private var attempt = 0

    /// Open the text again when any of these change and the draft needs it.
    private struct Source: Equatable {
        let ready, online: Bool
        let version: String?
        let attempt: Int
    }

    private var draft: TextDraft? { drive.draft.flatMap { $0.item.id == item.id ? $0 : nil } }
    private var current: Item? { drive.library.byID[item.id] }
    private var signedIn: Bool { drive.status?.ready == true }

    private func newer(_ draft: TextDraft) -> Bool { draft.attached && current?.version != draft.version }

    private func canSave(_ draft: TextDraft) -> Bool {
        signedIn && draft.attached && draft.edited && !draft.tooLarge && !saving && (item.document || !newer(draft))
    }

    private func notice(_ draft: TextDraft) -> String? {
        if !signedIn {
            return drive.status?.phase == "removed"
                ? "This device no longer has access. Share a copy of your text to keep it."
                : "Sign in again to save. Until then this device keeps your text. You can also share a copy."
        }
        if draft.replaced {
            return "This file changed after you started editing. Share a copy of your text before reopening it."
        }
        if !draft.attached {
            return failure ?? "Checking the current version. If this file is no longer in Drive, share a copy of your text."
        }
        guard newer(draft) else { return nil }
        return item.document
            ? "Other edits arrived. Saving will merge your changes."
            : "A newer version is available. Save a copy of your text before reopening."
    }

    var body: some View {
        Group {
            if let draft {
                VStack(alignment: .leading, spacing: 0) {
                    if let notice = notice(draft) {
                        HStack {
                            Label(notice, systemImage: "arrow.triangle.2.circlepath")
                                .foregroundStyle(.orange)
                            if signedIn && !draft.attached && !draft.replaced && failure != nil {
                                Spacer()
                                Button("Try again") { attempt += 1 }
                            }
                        }.font(.footnote).padding()
                    }
                    if drive.drafts.exposed {
                        Label("Drive can’t keep a copy of this text on this device. Save it or share a copy before you leave the app.",
                              systemImage: "exclamationmark.triangle")
                            .foregroundStyle(.orange).font(.footnote).padding()
                    }
                    TextEditor(text: Binding(get: { self.draft?.text ?? "" }, set: { drive.drafts.edit($0) }))
                        .font(item.document ? .body : .body.monospaced())
                        .padding(.horizontal, 14)
                        .disabled(saving)
                        .accessibilityLabel("Document text")
                    Divider()
                    HStack {
                        if draft.tooLarge { Text("128 KB limit exceeded").foregroundStyle(.red) }
                        else { Text(item.document ? "Plain text · Formatting retained" : "UTF-8 text") }
                        Spacer()
                        Text("\(draft.text.count) characters").monospacedDigit()
                    }.font(.caption).foregroundStyle(.secondary).padding()
                }
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Save") {
                            saving = true
                            Task {
                                defer { saving = false }
                                if await drive.saveDraft() { dismiss() }
                            }
                        }.disabled(!canSave(draft))
                    }
                    ToolbarItem(placement: .secondaryAction) {
                        ShareLink(item: draft.text) { Label("Share plain text", systemImage: "square.and.arrow.up") }
                    }
                }
            } else if let failure {
                ContentUnavailableView {
                    Label("Can’t edit text", systemImage: "doc")
                } description: {
                    Text(failure)
                } actions: {
                    NavigationLink("Preview and share") { Preview(item: item) }
                }
            } else { ProgressView("Opening editor…") }
        }
        .navigationTitle(item.name)
        .navigationBarTitleDisplayMode(.inline)
        .task(id: Source(ready: signedIn, online: drive.status?.online == true, version: current?.version, attempt: attempt)) { await open() }
    }

    private func open() async {
        guard signedIn, draft?.attached != true else { return }
        // After signing in, wait for the listing. The worker can only open a
        // version it has listed, and this item can be out of date by then.
        guard let version = current?.version ?? (draft == nil ? item.version : nil),
              version != draft?.version else { return }
        failure = nil
        do {
            let reply = try await drive.request("openText", ["node": item.id, "version": version])
            // The editor may have closed or the session ended meanwhile.
            guard !Task.isCancelled, signedIn else { return }
            guard let token = reply.token, let contents = reply.text else { throw DriveError.protocolError }
            if draft != nil {
                drive.drafts.attach(token: token, contents: contents, version: version)
            } else {
                drive.drafts.open(item, version: version, token: token, text: contents, for: drive.status)
            }
        } catch {
            if !Task.isCancelled { failure = error.localizedDescription }
        }
    }
}
