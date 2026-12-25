import Foundation

package enum SpacePrivacy: String, Decodable, Hashable, Sendable {
    case e2ee, plaintext
    package var name: String { self == .plaintext ? "Server-readable" : "End-to-end encrypted" }
    package var shortName: String { self == .plaintext ? "Server-readable" : "Encrypted" }
    package var icon: String { self == .plaintext ? "server.rack" : "lock.fill" }
    package var detail: String {
        self == .plaintext
            ? "The operator and anyone with storage access can read file names, contents and history."
            : "Only devices with the keys can read file names and contents."
    }
}

package struct StorageSettings: Decodable, Sendable {
    package let confidentiality: SpacePrivacy?
    package let allowEncrypted, allowPlaintext, plaintextOnly, readableLogin, unlocking: Bool
    package var canUnlock: Bool { allowEncrypted && plaintextOnly }
    package var choices: [SpacePrivacy] {
        var choices: [SpacePrivacy] = []
        if allowEncrypted && !plaintextOnly { choices.append(.e2ee) }
        if allowPlaintext { choices.append(.plaintext) }
        return choices
    }
}

/// The string on the first line and the group numbering match the browser.
/// Group 1 is the format prefix. Only payload groups can be challenged.
package struct RecoverySheet {
    package let values: [String]
    package let challenge: [Int]
    package init?(text: String, challenge: [Int]) {
        let values = text.components(separatedBy: "-")
        guard values.count == 16, values.first == "FSMK1",
              values.dropFirst().allSatisfy({ $0.utf8.count == 4 }),
              challenge.count == 2, challenge[0] != challenge[1],
              challenge.allSatisfy({ (2...16).contains($0) }) else { return nil }
        self.values = values
        self.challenge = challenge
    }
    package var text: String {
        let lines = values.enumerated().map { i, value in
            "Group \(i + 1)" + (i + 1 < 10 ? "   " : "  ") + value
        }
        return ([values.joined(separator: "-"), "",
                 "Keep this file private. To recover your account, paste the first line or the entire file.",
                 "", "Verification groups"] + lines + [""]).joined(separator: "\n")
    }
    /// Create the file with owner-only permissions before writing any bytes.
    /// Replace the selected destination only after the complete write succeeds.
    package func save(to destination: URL) throws {
        let fm = FileManager.default
        let folder = try fm.url(for: .itemReplacementDirectory, in: .userDomainMask,
                                appropriateFor: destination, create: true)
        defer { try? fm.removeItem(at: folder) }
        let staged = folder.appendingPathComponent("Recovery.txt")
        let bytes = Data(text.utf8)
        guard fm.createFile(atPath: staged.path, contents: nil, attributes: [.posixPermissions: 0o600])
        else { throw DriveError.message("Couldn’t create the recovery file.") }
        let file = try FileHandle(forWritingTo: staged)
        do {
            try file.write(contentsOf: bytes)
            try file.synchronize()
            try file.close()
        } catch {
            try? file.close()
            throw error
        }
        if fm.fileExists(atPath: destination.path) {
            _ = try fm.replaceItemAt(destination, withItemAt: staged, options: .usingNewMetadataOnly)
        } else {
            try fm.moveItem(at: staged, to: destination)
        }
    }
}
