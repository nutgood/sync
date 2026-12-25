import FileProvider
import FinderKit
import Foundation
import UniformTypeIdentifiers

final class ProviderItem: NSObject, NSFileProviderItem {
    let record: FinderRecord
    var refetch = false
    init(_ record: FinderRecord) { self.record = record }

    var itemIdentifier: NSFileProviderItemIdentifier { FinderWire.identifier(record.id) }
    var parentItemIdentifier: NSFileProviderItemIdentifier { FinderWire.identifier(record.parent) }
    var filename: String { record.name }
    var contentType: UTType {
        if record.folder { return .folder }
        return UTType(filenameExtension: (record.name as NSString).pathExtension) ?? .data
    }
    var itemVersion: NSFileProviderItemVersion {
        NSFileProviderItemVersion(contentVersion: Data((record.version ?? "folder").utf8),
                                  metadataVersion: Data(record.metadata.utf8))
    }
    var documentSize: NSNumber? { record.folder ? nil : NSNumber(value: record.size) }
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
