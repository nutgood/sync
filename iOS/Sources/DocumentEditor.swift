import SwiftUI

extension Item {
    var canEditText: Bool {
        guard writable, !conflict, version != nil else { return false }
        return (document && size <= 131_072) || (file && size <= 131_072 &&
            ["txt", "md", "markdown", "csv", "tsv"].contains((name as NSString).pathExtension.lowercased()))
    }
}

struct DocumentEditor: View {
    let item: Item
    @Binding var edited: Bool
    @Binding var saving: Bool
    @Environment(DriveStore.self) private var drive
    @Environment(\.dismiss) private var dismiss
    @State private var original = ""
    @State private var text = ""
    @State private var draft: String?
    @State private var failure: String?

    private var newer: Bool { drive.library.byID[item.id]?.version != item.version }
    private var tooLarge: Bool { text.utf8.count > 131_072 }

    var body: some View {
        Group {
            if let draft {
                VStack(alignment: .leading, spacing: 0) {
                    if newer {
                        Label(item.document
                              ? "Other edits arrived. Saving will merge your changes."
                              : "A newer version is available. Save a copy of your text before reopening.",
                              systemImage: "arrow.triangle.2.circlepath")
                        .font(.footnote).foregroundStyle(.orange).padding()
                    }
                    TextEditor(text: $text)
                        .font(item.document ? .body : .body.monospaced())
                        .padding(.horizontal, 14)
                        .disabled(saving)
                        .onChange(of: text) { _, value in edited = !value.utf8.elementsEqual(original.utf8) }
                        .accessibilityLabel("Document text")
                    Divider()
                    HStack {
                        if tooLarge { Text("128 KB limit exceeded").foregroundStyle(.red) }
                        else { Text(item.document ? "Plain text · Formatting retained" : "UTF-8 text") }
                        Spacer()
                        Text("\(text.count) characters").monospacedDigit()
                    }.font(.caption).foregroundStyle(.secondary).padding()
                }
                .toolbar {
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Save") {
                            saving = true
                            Task {
                                defer { saving = false }
                                let input = ["node": item.id, "token": draft, "text": text]
                                if await drive.run("saveText", input) != nil { edited = false; dismiss() }
                            }
                        }.disabled(!edited || saving || tooLarge || (newer && !item.document))
                    }
                    ToolbarItem(placement: .secondaryAction) {
                        ShareLink(item: text) { Label("Share plain text", systemImage: "square.and.arrow.up") }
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
        .task {
            guard draft == nil else { return }
            do {
                guard let version = item.version else { throw DriveError.protocolError }
                let reply = try await drive.request("openText", ["node": item.id, "version": version])
                guard let token = reply.token, let contents = reply.text else { throw DriveError.protocolError }
                text = contents
                original = contents
                draft = token
            } catch { failure = error.localizedDescription }
        }
    }
}
