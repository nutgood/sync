import Foundation
import Security

/// Every account has its own Keychain entry, replica and worker lock. The
/// selected Finder directory is independent and survives disconnection.
package struct Profile {
    #if os(iOS)
    private static let container = "org.fsync.drive.ios"
    package var offline: URL { directory.deletingLastPathComponent().appendingPathComponent("Offline", isDirectory: true) }
    /// The worker creates this inside the offline folder.
    package var recovered: URL { offline.appendingPathComponent(".drive-local/Recovered", isDirectory: true) }
    #else
    private static let container = "org.fsync.drive.mac"
    #endif
    private static let service = container + ".replica"
    private let root: URL
    private let id: UUID
    #if os(macOS)
    package var finderID: String { Self.container + "." + id.uuidString }
    #endif
    package let directory: URL
    // Keep the wrapping key out of the long-lived view model. Only the
    // unlock call needs the copy read from the login Keychain.
    package static func open() throws -> (profile: Profile, key: Data) {
        let fm = FileManager.default
        let support = try fm.url(for: .applicationSupportDirectory, in: .userDomainMask,
                                 appropriateFor: nil, create: true)
        let root = support.appendingPathComponent(container, isDirectory: true)
        try fm.createDirectory(at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        #if os(iOS)
        // The device-bound key cannot follow an iCloud backup. Restore a
        // new device through enrollment and keep this replica on this device.
        var excluded = root
        var settings = URLResourceValues()
        settings.isExcludedFromBackup = true
        try excluded.setResourceValues(settings)
        try fm.setAttributes([.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
                             ofItemAtPath: root.path)
        #endif
        let pointer = root.appendingPathComponent("Current")
        let id: UUID
        let key: Data
        if fm.fileExists(atPath: pointer.path) {
            guard let current = UUID(uuidString: try String(contentsOf: pointer, encoding: .utf8)) else {
                throw DriveError.message("Drive couldn’t identify the current profile. Your files are unchanged.")
            }
            id = current
            var lookup = query(id)
            lookup[kSecReturnData] = true
            lookup[kSecMatchLimit] = kSecMatchLimitOne
            var result: CFTypeRef?
            let code = SecItemCopyMatching(lookup as CFDictionary, &result)
            guard code == errSecSuccess, let secret = result as? Data, secret.count == 32 else {
                throw keyError(code)
            }
            key = secret
        } else {
            id = UUID()
            var secret = Data(count: 32)
            let result = secret.withUnsafeMutableBytes { bytes in
                SecRandomCopyBytes(kSecRandomDefault, bytes.count, bytes.baseAddress!)
            }
            guard result == errSecSuccess else { throw keyError(result) }
            var attributes = query(id)
            #if os(iOS)
            attributes[kSecAttrLabel] = "Drive on this device"
            attributes[kSecAttrAccessible] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
            #else
            // Use the current user's non-synchronizing login Keychain. The
            // macOS file-based Keychain does not support kSecAttrAccessible.
            attributes[kSecAttrLabel] = "Drive on this Mac"
            #endif
            attributes[kSecValueData] = secret
            let code = SecItemAdd(attributes as CFDictionary, nil)
            guard code == errSecSuccess else { throw keyError(code) }
            do { try Data(id.uuidString.utf8).write(to: pointer, options: .withoutOverwriting) }
            catch {
                SecItemDelete(query(id) as CFDictionary)
                throw error
            }
            key = secret
        }
        let profile = root.appendingPathComponent(id.uuidString, isDirectory: true)
        #if os(iOS)
        let directory = profile.appendingPathComponent("Replica", isDirectory: true)
        #else
        let directory = profile
        #endif
        return (Profile(root: root, id: id, directory: directory), key)
    }

    private static func query(_ id: UUID) -> [CFString: Any] {
        [kSecClass: kSecClassGenericPassword, kSecAttrService: service, kSecAttrAccount: id.uuidString,
         kSecAttrSynchronizable: false]
    }

    private static func keyError(_ code: OSStatus) -> DriveError {
        #if os(iOS)
        if code == errSecInteractionNotAllowed {
            return .message("Unlock this device to open Drive.")
        }
        return .message("Drive couldn’t open its device key (\(code)).")
        #else
        let text = SecCopyErrorMessageString(code, nil) as String? ?? "Keychain error \(code)"
        return .message("Drive couldn’t unlock its key on this Mac. \(text)")
        #endif
    }

    /// Call only after the worker acknowledged disconnect and closed the DB.
    package func remove() throws {
        let pointer = root.appendingPathComponent("Current")
        guard try String(contentsOf: pointer, encoding: .utf8) == id.uuidString else {
            throw DriveError.message("The active Drive account changed. Reopen the app.")
        }
        let fm = FileManager.default
        try fm.removeItem(at: pointer)
        let result = SecItemDelete(Self.query(id) as CFDictionary)
        guard result == errSecSuccess || result == errSecItemNotFound else {
            try Data(id.uuidString.utf8).write(to: pointer, options: .withoutOverwriting)
            throw Self.keyError(result)
        }
        let profile = root.appendingPathComponent(id.uuidString, isDirectory: true)
        if fm.fileExists(atPath: profile.path) { try fm.removeItem(at: profile) }
    }
}

/// Setup can stop after the worker marks a new offline folder but before it
/// saves that choice. The worker then refuses the folder on every retry.
package enum UnfinishedFolder {
    /// Remove only the worker's own empty bookkeeping. Any other entry keeps
    /// the folder intact. Call only while no folder is configured.
    @discardableResult
    package static func remove(_ folder: URL) throws -> Bool {
        let fm = FileManager.default
        func isDirectory(_ url: URL) -> Bool {
            let info = try? fm.attributesOfItem(atPath: url.path)
            return info?[.type] as? FileAttributeType == .typeDirectory
        }
        func holds(_ url: URL, only expected: Set<String>) throws -> Bool {
            try Set(fm.contentsOfDirectory(atPath: url.path)).isSubset(of: expected)
        }
        guard isDirectory(folder), try holds(folder, only: [".drive-local"]) else { return false }
        let marker = folder.appendingPathComponent(".drive-local", isDirectory: true)
        if isDirectory(marker) {
            guard try holds(marker, only: ["identity", "Recovered"]) else { return false }
            let recovered = marker.appendingPathComponent("Recovered", isDirectory: true)
            if isDirectory(recovered), try !holds(recovered, only: []) { return false }
        }
        try fm.removeItem(at: folder)
        return true
    }
}

/// A copy the worker kept because its contents would have left this device.
package struct RecoveredFile: Identifiable, Hashable, Sendable {
    package let url: URL
    package let name: String
    package let folder: Bool
    /// Unknown for a folder, or if the system can't describe the file.
    package let size: UInt64?
    package let modified: Date?
    package var id: URL { url }

    package static let keys: Set<URLResourceKey> = [.isDirectoryKey, .fileSizeKey, .contentModificationDateKey]

    /// Newest first. A folder that doesn't exist yet has no copies. The worker
    /// puts a random prefix before each name at the top level. List a file even
    /// if nothing else about it can be read, because it may be the only copy.
    package static func list(in folder: URL, top: Bool = true,
                             describe: (URL) throws -> URLResourceValues = { try $0.resourceValues(forKeys: RecoveredFile.keys) }
    ) throws -> [RecoveredFile] {
        let urls: [URL]
        do { urls = try FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: Array(keys)) }
        catch let error as CocoaError where error.code == .fileReadNoSuchFile { return [] }
        return urls
            .filter { $0.lastPathComponent != ".DS_Store" }
            .map { url in
                let values = try? describe(url)
                let name = url.lastPathComponent
                return RecoveredFile(url: url, name: top ? original(name) : name, folder: values?.isDirectory == true,
                                     size: values?.fileSize.map { UInt64($0) }, modified: values?.contentModificationDate)
            }
            .sorted { ($0.modified ?? .distantPast, $1.name) > ($1.modified ?? .distantPast, $0.name) }
    }

    private static func original(_ name: String) -> String {
        let parts = name.split(separator: " ", maxSplits: 1, omittingEmptySubsequences: false)
        guard parts.count == 2, !parts[1].isEmpty, parts[0].utf8.count == 12,
              parts[0].allSatisfy(\.isHexDigit) else { return name }
        return String(parts[1])
    }
}

/// What disconnecting would leave behind or delete. A folder that can't be
/// read may well hold the only copy of something.
package enum RecoveredFiles: Equatable {
    case empty, present, unreadable

    package static func check(_ folder: URL) -> RecoveredFiles {
        do { return try RecoveredFile.list(in: folder).isEmpty ? .empty : .present }
        catch { return .unreadable }
    }
}

extension Data {
    package var hexadecimal: String { map { String(format: "%02x", $0) }.joined() }
}
