import Darwin
import FileProvider
import Foundation

// Only the application managing this domain can open its restricted service.
// The extension passes open descriptors, never a path for the app to open.
@objc(DriveFinderHost)
package protocol DriveFinderHost {
    func perform(_ ticket: String, request: Data, file: FileHandle?, reply: @escaping (Data) -> Void)
    func cancel(_ ticket: String)
    func materializedItemsChanged()
}

@objc(DriveFinderHandshake)
package protocol DriveFinderHandshake {
    func attach(_ domain: String, reply: @escaping (Bool) -> Void)
    func progress(_ ticket: String, bytes: Int64, total: Int64)
}

package enum FinderWire {
    // Foundation file operations can wrap a POSIX storage failure. Check a
    // bounded chain, including errors that come from the extension itself.
    package static func diskFull(_ error: Error) -> Bool {
        var current: NSError? = error as NSError
        for _ in 0..<8 {
            guard let cause = current else { break }
            if cause.domain == NSCocoaErrorDomain && cause.code == CocoaError.Code.fileWriteOutOfSpace.rawValue {
                return true
            }
            if cause.domain == NSPOSIXErrorDomain && (cause.code == Int(ENOSPC) || cause.code == Int(EDQUOT)) {
                return true
            }
            current = cause.userInfo[NSUnderlyingErrorKey] as? NSError
        }
        return false
    }

    package static func failure(_ error: Error) -> Error {
        if error is CancellationError { return CocoaError(.userCancelled) }
        if diskFull(error) { return CocoaError(.fileWriteOutOfSpace) }
        let code = (error as NSError).domain
        if code == NSCocoaErrorDomain || code == NSFileProviderErrorDomain { return error }
        return NSFileProviderError(.serverUnreachable)
    }
    package static let service = NSFileProviderServiceName("org.fsync.drive.mac.session")
    package static let root = String(repeating: "0", count: 32)
    package static func identifier(_ value: String) -> NSFileProviderItemIdentifier {
        value == root ? .rootContainer : NSFileProviderItemIdentifier(value)
    }
    package static func node(_ value: NSFileProviderItemIdentifier) throws -> String {
        if value == .rootContainer { return root }
        guard value.rawValue.utf8.count == 32, value.rawValue.allSatisfy(\.isHexDigit) else {
            throw NSFileProviderError(.noSuchItem)
        }
        return value.rawValue
    }
    /// Names Drive leaves on this Mac. Keep in step with `ignored` in
    /// crates/drive-desktop/src/disk.rs, which skips them in local folders.
    package static func excluded(_ name: String) -> Bool {
        name.utf8.starts(with: ".".utf8) || name.utf8.starts(with: "~$".utf8) || name == "Icon\r"
            || name.hasSuffix(".crdownload") || name.hasSuffix(".download")
    }
    package static func parent(_ value: NSFileProviderItemIdentifier) throws -> String? {
        value == .workingSet ? nil : try node(value)
    }
}

package struct FinderRecord: Codable, Equatable, Sendable {
    package let id: String
    package let parent: String
    package let name: String
    package let folder: Bool
    package let size: UInt64
    package let modified: Int64?
    package let version: String?
    package let metadata: String
    package let pinned: Bool
    package let readOnly: Bool
    package let shareRoot: Bool?
    package let document: Bool?
}

package struct FinderQuery: Codable, Sendable {
    package let op: String
    package var node, parent, cursor, anchor, name, version, metadata: String?
    /// The system's identifier for a new item that has no Drive ID yet.
    package var source: String?
    package var receipt: String?
    /// Set for a download if `deliver` and `received` will follow.
    package var confirm: Bool?
    package var folder, on: Bool?
    package var nodes: [String]?
    package init(_ op: String, node: String? = nil) {
        self.op = op
        self.node = node
    }
    package var writesBytes: Bool { op == "write" || (op == "create" && folder == false) }
    package var downloads: Bool { op == "fetch" }
    package var changesTree: Bool { ["create", "write", "move", "delete"].contains(op) }
}

package struct FinderReply: Codable, Sendable {
    package let fault: String?
    package let item: FinderRecord?
    package let items: [FinderRecord]?
    package let removed: [String]?
    package let anchor, cursor: String?
    package let more: Bool?
    package let refetch: Bool?
    /// Drive wants to know that this reply arrived. See `ProviderFiles.received`.
    package let receipt: String?
    package let bytes: UInt64?

    package func validate() throws {
        switch fault {
        case nil: break
        case "missing": throw NSFileProviderError(.noSuchItem)
        case "page": throw NSFileProviderError(.pageExpired)
        case "anchor": throw NSFileProviderError(.syncAnchorExpired)
        case "stale": throw NSFileProviderError(.versionNoLongerAvailable)
        case "account", "key": throw NSFileProviderError(.notAuthenticated)
        case "diskFull": throw CocoaError(.fileWriteOutOfSpace)
        case "collision": throw NSFileProviderError(.filenameCollision)
        case "quota": throw NSFileProviderError(.insufficientQuota)
        case "cancelled": throw CocoaError(.userCancelled)
        case "invalid": throw CocoaError(.fileWriteInvalidFileName)
        case "readonly": throw CocoaError(.fileWriteNoPermission)
        // Trying again can't help until the file itself changes.
        case "encoding":
            throw CocoaError(.fileWriteInapplicableStringEncoding, userInfo: [
                NSLocalizedDescriptionKey: "Drive can’t save this document. Save it as plain text in UTF-8 or UTF-16.",
            ])
        case "size":
            throw CocoaError(.fileReadTooLarge, userInfo: [
                NSLocalizedDescriptionKey: "This text is too large for a collaborative document. Save it as a new file instead.",
            ])
        default: throw NSFileProviderError(.serverUnreachable)
        }
    }

    package func requireItem() throws -> FinderRecord {
        try validate()
        guard let item else { throw NSFileProviderError(.noSuchItem) }
        return item
    }
}
