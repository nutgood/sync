import FileProvider
import FinderKit
import Foundation
import UniformTypeIdentifiers

final class ProviderItem: NSObject, NSFileProviderItem {
    let record: FinderRecord
    var refetch = false
    /// Set if Drive has to know that the system received this reply.
    var receipt: String?
    init(_ record: FinderRecord) { self.record = record }

    var itemIdentifier: NSFileProviderItemIdentifier { FinderWire.identifier(record.id) }
    var parentItemIdentifier: NSFileProviderItemIdentifier { FinderWire.identifier(record.parent) }
    var filename: String { record.name }
    var contentType: UTType {
        if record.folder { return .folder }
        if record.document == true { return .utf8PlainText }
        return UTType(filenameExtension: (record.name as NSString).pathExtension) ?? .data
    }
    var itemVersion: NSFileProviderItemVersion {
        NSFileProviderItemVersion(contentVersion: Data((record.version ?? "folder").utf8),
                                  metadataVersion: Data(record.metadata.utf8))
    }
    var documentSize: NSNumber? {
        // A directory walk never materializes the body just to compute
        // its UTF-8 length. An unknown size is not a zero-byte placeholder.
        if record.folder || (record.document == true && record.size == 0) { return nil }
        return NSNumber(value: record.size)
    }
    var contentModificationDate: Date? {
        record.modified.map { Date(timeIntervalSince1970: Double($0) / 1000) }
    }
    var capabilities: NSFileProviderItemCapabilities {
        var result: NSFileProviderItemCapabilities = [.allowsReading]
        if record.folder { result.insert(.allowsContentEnumerating) }
        if !record.readOnly {
            if record.folder { result.insert(.allowsAddingSubItems) }
            else { result.insert(.allowsWriting) }
            if record.id != FinderWire.root && record.shareRoot != true {
                result.formUnion([.allowsDeleting, .allowsRenaming, .allowsReparenting])
            }
        }
        return result
    }
    var contentPolicy: NSFileProviderContentPolicy {
        record.pinned ? .downloadEagerlyAndKeepDownloaded : .downloadLazily
    }
    var namespacePolicy: NSFileProviderNamespacePolicy {
        if record.folder && record.pinned { return .materializeEagerly }
        return record.id == FinderWire.root ? .materializeLazily : .inherited
    }
    var userInfo: [AnyHashable: Any]? { ["drivePinned": record.pinned] }
}
