import Foundation
import Security

/// Every account has its own Keychain entry, replica and worker lock. The
/// selected Finder directory is independent and survives disconnection.
package struct Profile {
    private static let service = "org.fsync.drive.mac.replica"
    private let root: URL
    private let id: UUID
    package var finderID: String { "org.fsync.drive.mac." + id.uuidString }
    package let directory: URL
    // Keep the wrapping key out of the long-lived view model. Only the
    // unlock call needs the copy read from the login Keychain.
    package static func open() throws -> (profile: Profile, key: Data) {
        let fm = FileManager.default
        let support = try fm.url(for: .applicationSupportDirectory, in: .userDomainMask,
                                 appropriateFor: nil, create: true)
        let root = support.appendingPathComponent("org.fsync.drive.mac", isDirectory: true)
        try fm.createDirectory(at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let pointer = root.appendingPathComponent("Current")
        let id: UUID
        let key: Data
        if fm.fileExists(atPath: pointer.path) {
            guard let current = UUID(uuidString: try String(contentsOf: pointer, encoding: .utf8)) else {
                throw DriveError.message("Drive couldn’t identify the current profile. Your Finder files are safe.")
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
            // Use the current user's non-synchronizing login Keychain. The
            // macOS file-based Keychain does not support kSecAttrAccessible.
            attributes[kSecAttrLabel] = "Drive on this Mac"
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
        let directory = root.appendingPathComponent(id.uuidString, isDirectory: true)
        return (Profile(root: root, id: id, directory: directory), key)
    }

    private static func query(_ id: UUID) -> [CFString: Any] {
        [kSecClass: kSecClassGenericPassword, kSecAttrService: service, kSecAttrAccount: id.uuidString,
         kSecAttrSynchronizable: false]
    }

    private static func keyError(_ code: OSStatus) -> DriveError {
        let text = SecCopyErrorMessageString(code, nil) as String? ?? "Keychain error \(code)"
        return .message("Drive couldn’t unlock its key on this Mac. \(text)")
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
        if fm.fileExists(atPath: directory.path) { try fm.removeItem(at: directory) }
    }
}

extension Data {
    package var hexadecimal: String { map { String(format: "%02x", $0) }.joined() }
}
