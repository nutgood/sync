import SwiftUI
import UniformTypeIdentifiers

private struct RecoveryFile: FileDocument {
    static var readableContentTypes: [UTType] { [.plainText] }
    let text: String
    init(_ text: String) { self.text = text }
    init(configuration: ReadConfiguration) throws { throw DriveError.protocolError }
    func fileWrapper(configuration: WriteConfiguration) throws -> FileWrapper {
        FileWrapper(regularFileWithContents: Data(text.utf8))
    }
}

/// The recovery file is requested explicitly, stays out of the shared
/// account status and is never used for a readable-only sign-in.
struct UnlockSpaces: View {
    @Environment(DriveStore.self) private var drive
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var phase
    @State private var recovery: RecoverySheet?
    @State private var approval: Approval?
    @State private var answers: [Int: String] = [:]
    @State private var saving = false
    @State private var ready = false
    @State private var busy = false

    var body: some View {
        NavigationStack {
            Form {
                if let recovery {
                    if ready {
                        Section("Check your recovery file") {
                            Text("Enter these two numbered groups from your saved copy.")
                            ForEach(recovery.challenge, id: \.self) { index in
                                TextField("Group \(index)", text: Binding(
                                    get: { answers[index] ?? "" },
                                    set: { answers[index] = String($0.uppercased().prefix(4)) }
                                ))
                                .font(.body.monospaced())
                                .textInputAutocapitalization(.characters)
                                .autocorrectionDisabled()
                                .privacySensitive()
                            }
                            Button("Finish setup") { Task { await verify(recovery) } }
                                .disabled(busy || !recovery.challenge.allSatisfy { answers[$0]?.count == 4 })
                            Button("Show recovery key") { ready = false; answers = [:] }
                        }
                    } else {
                        Section("Save your recovery key") {
                            Text("Keep this key somewhere private, outside Drive. Anyone with the key and account access can recover your encrypted spaces.")
                            LazyVGrid(columns: [GridItem(.adaptive(minimum: 92))], spacing: 12) {
                                ForEach(recovery.values.indices, id: \.self) { i in
                                    HStack {
                                        Text("\(i + 1)").foregroundStyle(.secondary).font(.caption)
                                        Text(recovery.values[i]).font(.callout.bold())
                                    }.monospaced().accessibilityLabel("Group \(i + 1), \(recovery.values[i])")
                                }
                            }.privacySensitive()
                            Button("Save recovery file", systemImage: "square.and.arrow.down") { saving = true }
                            Button("I wrote it down") { ready = true }
                        }
                    }
                } else if let approval {
                    Verification(code: approval.code, fingerprint: approval.fingerprint)
                    if drive.status?.storage?.unlocking == true {
                        Text("Waiting for another device to approve access.").foregroundStyle(.secondary)
                    } else {
                        Text("Approval ended. You can still use server-readable files.").foregroundStyle(.secondary)
                        Button("Try again") { Task { await begin() } }.disabled(busy)
                    }
                } else if busy { ProgressView("Checking your account…") }
                else { Button("Try again") { Task { await begin() } } }
            }
            .navigationTitle("Encrypted spaces")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") {
                        Task {
                            if drive.status?.storage?.unlocking == true {
                                guard await drive.run("cancelUnlock") != nil else { return }
                            }
                            dismiss()
                        }
                    }.disabled(busy)
                }
            }
        }
        .interactiveDismissDisabled()
        .task { await begin() }
        .onChange(of: drive.status?.storage?.canUnlock) { _, locked in
            if locked == false { dismiss() }
        }
        .overlay { if phase != .active { Color(uiColor: .systemBackground).ignoresSafeArea() } }
        .fileExporter(isPresented: $saving, document: recovery.map { RecoveryFile($0.text) },
                      contentType: .plainText, defaultFilename: "Drive recovery key.txt") { result in
            switch result {
            case .success: ready = true
            case .failure(let error): drive.error = error.localizedDescription
            }
        }
    }

    private func begin() async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        approval = nil
        guard let reply = await drive.run("unlockSpaces") else { return }
        if reply.unlocked == true {
            dismiss()
        } else if let text = reply.backup, let challenge = reply.groups,
           let sheet = RecoverySheet(text: text, challenge: challenge) {
            recovery = sheet
        } else if let code = reply.code, let fingerprint = reply.fingerprint {
            approval = Approval(code: code, fingerprint: fingerprint)
        } else { drive.error = DriveError.protocolError.localizedDescription }
    }

    private func verify(_ value: RecoverySheet) async {
        guard !busy else { return }
        let fields: [[Any]] = value.challenge.map { [$0, answers[$0] ?? ""] }
        answers = [:]
        busy = true
        let complete = await drive.run("confirmBackup", ["answers": fields]) != nil
        busy = false
        if complete { dismiss() }
        else { await begin() }
    }
}
