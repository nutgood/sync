import Foundation

/// A preview or picked file lives outside both the private replica and
/// the offline mirror. Never let a remote name select its parent directory.
final class PreparedFile: Sendable {
    static let base = FileManager.default.temporaryDirectory.appendingPathComponent("Transfers", isDirectory: true)
    private let folder: URL
    let url: URL

    init(name: String) throws {
        guard !name.isEmpty, name != ".", name != "..", !name.contains("/"), !name.contains("\0") else {
            throw DriveError.message("This name can’t be saved on this device.")
        }
        folder = Self.base.appendingPathComponent(UUID().uuidString, isDirectory: true)
        url = folder.appendingPathComponent(name, isDirectory: false)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700, .protectionKey: FileProtectionType.complete])
    }

    deinit { try? FileManager.default.removeItem(at: folder) }

    /// Avoid spinning up a Quick Look service for short notes and tables.
    /// Stay bounded even if the downloaded size differs from the listing.
    func textPreview() -> String? {
        let limit = 512 * 1024
        let extensions = ["txt", "csv", "tsv", "md", "markdown", "log", "json", "yaml", "toml"]
        guard extensions.contains(url.pathExtension.lowercased()),
              let handle = try? FileHandle(forReadingFrom: url) else { return nil }
        defer { try? handle.close() }
        do {
            let bytes = try handle.read(upToCount: limit + 1) ?? Data()
            guard bytes.count <= limit, !bytes.contains(0) else { return nil }
            return String(data: bytes, encoding: .utf8)
        } catch { return nil }
    }

    static func importCopy(_ source: URL) throws -> PreparedFile {
        let scoped = source.startAccessingSecurityScopedResource()
        defer { if scoped { source.stopAccessingSecurityScopedResource() } }
        let copy = try PreparedFile(name: source.lastPathComponent)
        var coordinationError: NSError?
        var result: Result<Void, Error>?
        NSFileCoordinator().coordinate(readingItemAt: source, options: [], error: &coordinationError) { url in
            result = Result {
                let values = try url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey])
                guard values.isRegularFile == true, values.isSymbolicLink != true else {
                    throw DriveError.message("Choose an individual file to upload.")
                }
                try FileManager.default.copyItem(at: url, to: copy.url)
            }
        }
        if let coordinationError { throw coordinationError }
        guard let result else { throw DriveError.message("Couldn’t copy this file from its provider.") }
        try result.get()
        return copy
    }

    /// Share a copy under the original name. Another app can't change or
    /// move the only one.
    static func recoveredCopy(_ file: RecoveredFile) throws -> PreparedFile {
        let copy = try PreparedFile(name: file.name)
        try FileManager.default.copyItem(at: file.url, to: copy.url)
        return copy
    }

    static func localCopy(_ item: Item, root: URL) throws -> PreparedFile {
        let relative = item.path.split(separator: "/", omittingEmptySubsequences: false)
        var file = root
        for part in relative {
            guard !part.isEmpty, part != ".", part != ".." else { throw DriveError.protocolError }
            file.appendPathComponent(String(part))
            let values = try file.resourceValues(forKeys: [.isSymbolicLinkKey])
            guard values.isSymbolicLink == false else { throw DriveError.protocolError }
        }
        guard try file.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile == true else {
            throw DriveError.message("The offline file changed. Refresh Drive before opening it.")
        }
        let result = try PreparedFile(name: item.name)
        try FileManager.default.copyItem(at: file, to: result.url)
        return result
    }
}

extension DriveStore {
    func upload(_ files: [URL], to parent: String) async {
        guard !transferring else { error = "A transfer is already in progress."; return }
        transferring = true
        defer { transferring = false }
        do {
            for source in files {
                try Task.checkCancellation()
                let file = try await Task.detached(priority: .userInitiated) {
                    try PreparedFile.importCopy(source)
                }.value
                defer { withExtendedLifetime(file) {} }
                let result = try await request("upload", ["parent": parent, "source": file.url.path])
                if result.cancelled == true { break }
            }
        } catch is CancellationError {
        } catch { self.error = error.localizedDescription }
    }

    func fetch(_ item: Item, version: String? = nil) async throws -> PreparedFile {
        if item.local && item.selected, version == nil, let root = profile?.offline {
            return try await Task.detached(priority: .userInitiated) {
                try PreparedFile.localCopy(item, root: root)
            }.value
        }
        try Task.checkCancellation()
        guard !transferring else { throw DriveError.message("Wait for the current transfer to finish.") }
        let id = UUID()
        transferring = true
        downloadID = id
        defer { transferring = false; downloadID = nil }
        let copy = try PreparedFile(name: item.name)
        var fields: [String: Any] = ["node": item.id, "destination": copy.url.path]
        if let version { fields["version"] = version }
        // Closing a preview in any way cancels its task. Stop the transfer
        // too, so that it can't block the next one.
        let result = try await withTaskCancellationHandler {
            try await request("download", fields)
        } onCancel: {
            Task { @MainActor in self.cancelDownload(id) }
        }
        if result.cancelled == true { throw CancellationError() }
        return copy
    }

    /// The worker cancels whichever transfer is active. Only ask while this
    /// one still holds the slot.
    private func cancelDownload(_ id: UUID) {
        guard downloadID == id else { return }
        Task { _ = try? await request("cancelTransfer") }
    }
}
