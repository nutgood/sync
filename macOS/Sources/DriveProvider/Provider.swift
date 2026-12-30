import CryptoKit
import FileProvider
import FinderKit
import Foundation
import UniformTypeIdentifiers

/// File Provider owns materialization and eviction. The extension receives
/// a file descriptor only for an explicit read or user-initiated write.
@objc(DriveFileProvider)
public final class DriveFileProvider: NSObject, NSFileProviderReplicatedExtension,
    NSFileProviderServicing, NSFileProviderCustomAction {
    private let link: ProviderLink
    private let manager: NSFileProviderManager?

    public required init(domain: NSFileProviderDomain) {
        link = ProviderLink(domain.identifier.rawValue)
        manager = NSFileProviderManager(for: domain)
        super.init()
    }

    /// Tests answer requests themselves and register no domain.
    init(link: ProviderLink) {
        self.link = link
        manager = nil
        super.init()
    }

    public func invalidate() { link.invalidate() }

    public func materializedItemsDidChange(completionHandler: @escaping @Sendable () -> Void) {
        link.signalDownloads()
        completionHandler()
    }

    public func supportedServiceSources(for itemIdentifier: NSFileProviderItemIdentifier,
        completionHandler: @escaping ([NSFileProviderServiceSource]?, Error?) -> Void) -> Progress {
        completionHandler(itemIdentifier == .rootContainer ? [link] : [], nil)
        return Progress.completed
    }

    public func enumerator(for containerItemIdentifier: NSFileProviderItemIdentifier,
                           request: NSFileProviderRequest) throws -> NSFileProviderEnumerator {
        if containerItemIdentifier == .trashContainer { throw CocoaError(.featureUnsupported) }
        return try ProviderEnumerator(containerItemIdentifier, link: link)
    }

    public func item(for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest,
                     completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void) -> Progress {
        perform { [link] progress in
            do {
                let query = FinderQuery("item", node: try FinderWire.node(identifier))
                let reply = try await link.send(query, file: nil, progress: progress)
                completionHandler(ProviderItem(try reply.requireItem()), nil)
            } catch { completionHandler(nil, FinderWire.failure(error)) }
        }
    }

    public func fetchContents(for identifier: NSFileProviderItemIdentifier, version: NSFileProviderItemVersion?,
                              request: NSFileProviderRequest,
                              completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void) -> Progress {
        perform { [link, manager] progress in
            do {
                guard let manager else { throw NSFileProviderError(.serverUnreachable) }
                let directory = try manager.temporaryDirectoryURL()
                let (url, item) = try await ProviderFiles.fetch(
                    identifier, version: version, to: directory, link: link, progress: progress)
                completionHandler(url, item, nil)
                await ProviderFiles.received(item, link: link)
            } catch { completionHandler(nil, nil, FinderWire.failure(error)) }
        }
    }

    public func createItem(basedOn template: NSFileProviderItem, fields: NSFileProviderItemFields,
                           contents url: URL?, options: NSFileProviderCreateItemOptions, request: NSFileProviderRequest,
                           completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        perform { [link] progress in
            do {
                let query = try ProviderFiles.creation(of: template, hasContents: url != nil, options: options)
                let item = try await ProviderFiles.save(query, from: url, link: link, progress: progress)
                completionHandler(item, [], item.refetch, nil)
                await ProviderFiles.received(item, link: link)
            } catch { completionHandler(nil, fields, false, FinderWire.failure(error)) }
        }
    }

    public func modifyItem(_ item: NSFileProviderItem, baseVersion: NSFileProviderItemVersion,
                           changedFields fields: NSFileProviderItemFields, contents url: URL?,
                           options: NSFileProviderModifyItemOptions, request: NSFileProviderRequest,
                           completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        perform { [link] progress in
            do {
                let id = try FinderWire.node(item.itemIdentifier)
                let meta = try ProviderFiles.token(baseVersion.metadataVersion)
                let moved = fields.intersection([.filename, .parentItemIdentifier])
                let result: ProviderItem
                var remaining: NSFileProviderItemFields = []
                if fields.contains(.contents) {
                    guard let url else { throw CocoaError(.fileReadNoSuchFile) }
                    var query = FinderQuery("write", node: id)
                    query.version = try ProviderFiles.token(baseVersion.contentVersion)
                    query.metadata = meta
                    result = try await ProviderFiles.saveEdit(query, from: url, requestedName: item.filename,
                                                              failOnConflict: options.contains(.failOnConflict),
                                                              link: link, progress: progress)
                    // Let the system retry a combined save/rename with the
                    // version returned by the conditional content write.
                    remaining = moved
                } else if !moved.isEmpty {
                    var query = FinderQuery("move", node: id)
                    query.name = item.filename
                    query.parent = try FinderWire.node(item.parentItemIdentifier)
                    query.metadata = meta
                    query.version = ProviderFiles.held(baseVersion)
                    result = try await ProviderFiles.save(query, from: nil, link: link, progress: progress)
                } else {
                    var query = FinderQuery("item", node: id)
                    query.version = ProviderFiles.held(baseVersion)
                    result = try await ProviderFiles.save(query, from: nil, link: link, progress: progress)
                }
                completionHandler(result, remaining, result.refetch, nil)
            } catch { completionHandler(nil, fields, false, FinderWire.failure(error)) }
        }
    }

    public func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion: NSFileProviderItemVersion,
                           options: NSFileProviderDeleteItemOptions, request: NSFileProviderRequest,
                           completionHandler: @escaping (Error?) -> Void) -> Progress {
        perform { [link] progress in
            do {
                try await ProviderFiles.delete(identifier, base: baseVersion, link: link, progress: progress)
                completionHandler(nil)
            } catch { completionHandler(FinderWire.failure(error)) }
        }
    }

    public func performAction(identifier: NSFileProviderExtensionActionIdentifier,
                              onItemsWithIdentifiers ids: [NSFileProviderItemIdentifier],
                              completionHandler: @escaping (Error?) -> Void) -> Progress {
        perform { [link, manager] progress in
            do {
                guard let manager else { throw NSFileProviderError(.serverUnreachable) }
                var query = FinderQuery("pin")
                switch identifier.rawValue {
                case "org.fsync.drive.mac.keep": query.on = true
                case "org.fsync.drive.mac.release": query.on = false
                default: throw CocoaError(.featureUnsupported)
                }
                query.nodes = try ids.map(FinderWire.node)
                _ = try await link.send(query, file: nil, progress: progress)
                try await manager.signalEnumerator(for: .workingSet)
                if query.on == true {
                    for id in ids {
                        try Task.checkCancellation()
                        try await manager.requestDownloadForItem(withIdentifier: id)
                    }
                }
                completionHandler(nil)
            } catch { completionHandler(FinderWire.failure(error)) }
        }
    }

    private func perform(_ work: @escaping (Progress) async -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        let task = Task {
            defer { progress.completedUnitCount = progress.totalUnitCount }
            await work(progress)
        }
        progress.cancellationHandler = { task.cancel() }
        return progress
    }
}

private extension Progress {
    static var completed: Progress {
        let progress = Progress(totalUnitCount: 1)
        progress.completedUnitCount = 1
        return progress
    }
}

enum ProviderFiles {
    static func token(_ data: Data) throws -> String {
        guard let value = String(data: data, encoding: .utf8), !value.isEmpty else {
            throw NSFileProviderError(.versionNoLongerAvailable)
        }
        return value
    }

    /// The contents this Mac has for an item. The system takes them for the
    /// version Drive answers with, so Drive has to know if they are older.
    static func held(_ base: NSFileProviderItemVersion) -> String? {
        guard let value = String(data: base.contentVersion, encoding: .utf8),
              value.utf8.count == 64, value.allSatisfy(\.isHexDigit) else { return nil }
        return value
    }

    static func fetch(_ identifier: NSFileProviderItemIdentifier, version: NSFileProviderItemVersion?,
                      to directory: URL, link: ProviderSession, progress: Progress) async throws -> (URL, ProviderItem) {
        var query = FinderQuery("fetch", node: try FinderWire.node(identifier))
        if let version { query.version = try token(version.contentVersion) }
        query.confirm = true
        let url = directory.appendingPathComponent(UUID().uuidString)
        try Data().write(to: url, options: .withoutOverwriting)
        do {
            let handle = try FileHandle(forWritingTo: url)
            defer { try? handle.close() }
            let reply = try await link.send(query, file: handle, progress: progress)
            try Task.checkCancellation()
            let record = try reply.requireItem()
            guard record.id == query.node, query.version == nil || query.version == record.version,
                  try handle.seekToEnd() == record.size else { throw NSFileProviderError(.versionNoLongerAvailable) }
            try handle.synchronize()
            let item = ProviderItem(record)
            item.receipt = reply.receipt
            // Until here, Drive compares a save with the contents this Mac had
            // before. If it can't be told, don't hand over anything.
            if let receipt = reply.receipt {
                var delivery = FinderQuery("deliver", node: record.id)
                delivery.receipt = receipt
                _ = try await link.request(delivery)
                try Task.checkCancellation()
            }
            return (url, item)
        } catch {
            try? FileManager.default.removeItem(at: url)
            throw error
        }
    }

    static func save(_ query: FinderQuery, from url: URL?, link: ProviderSession, progress: Progress) async throws -> ProviderItem {
        var handle: FileHandle?
        defer { try? handle?.close() }
        if query.writesBytes, let url {
            let values = try url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey])
            guard values.isRegularFile == true, values.isSymbolicLink != true else {
                throw CocoaError(.fileReadUnsupportedScheme)
            }
            handle = try FileHandle(forReadingFrom: url)
        }
        let value = try await link.send(query, file: handle, progress: progress)
        let item = ProviderItem(try value.requireItem())
        item.refetch = value.refetch == true
        item.receipt = value.receipt
        return item
    }

    /// Call this once the system has the reply. The system reports nothing
    /// back, so this is the last step Drive can observe. Without the message,
    /// Drive assumes that the reply was lost and never risks another version.
    static func received(_ item: ProviderItem, link: ProviderSession) async {
        guard let receipt = item.receipt else { return }
        var query = FinderQuery("received", node: item.record.id)
        query.receipt = receipt
        _ = try? await link.request(query)
    }
}

extension ProviderFiles {
    /// Decide what to create before anything reaches the account. An item of
    /// unknown size without contents must never become an empty file.
    static func creation(of template: NSFileProviderItem, hasContents: Bool,
                         options: NSFileProviderCreateItemOptions = []) throws -> FinderQuery {
        guard !FinderWire.excluded(template.filename) else { throw NSFileProviderError(.excludedFromSync) }
        var query = FinderQuery("create")
        query.parent = try FinderWire.node(template.parentItemIdentifier)
        query.name = template.filename
        // Packages such as .rtfd and .app conform to directory but not to
        // folder. The system creates their children as separate items.
        let directory = template.contentType?.conforms(to: .directory) == true
        query.folder = directory
        let empty = template.documentSize??.uint64Value == 0
        guard template.contentType != .symbolicLink, directory ? !hasContents : hasContents || empty else {
            throw CocoaError(.fileReadUnsupportedScheme)
        }
        // Tells a repeated request from another file with the same name. If a
        // retry had a new identifier, newer contents would become a second
        // file, never replace the first. An item the system imports again can
        // match an existing one, whatever its identifier is.
        if !options.contains(.mayAlreadyExist) { query.source = template.itemIdentifier.rawValue }
        return query
    }

    /// A folder may have gained files since the system listed it. Hand back
    /// the current item, so that the system restores it and never retries the
    /// deletion against contents the user hasn't seen.
    static func delete(_ identifier: NSFileProviderItemIdentifier, base: NSFileProviderItemVersion,
                       link: ProviderSession, progress: Progress) async throws {
        let node = try FinderWire.node(identifier)
        var query = FinderQuery("delete", node: node)
        query.metadata = try token(base.metadataVersion)
        do { _ = try await link.send(query, file: nil, progress: progress) }
        catch let error as NSFileProviderError where error.code == .versionNoLongerAvailable {
            let current: FinderRecord
            do { current = try await link.request(FinderQuery("item", node: node)).requireItem() }
            catch let error as NSFileProviderError where error.code == .noSuchItem { return }
            throw NSError.fileProviderErrorForRejectedDeletion(of: ProviderItem(current))
        }
    }

    static func saveEdit(_ query: FinderQuery, from url: URL, requestedName: String, failOnConflict: Bool,
                         link: ProviderSession, progress: Progress) async throws -> ProviderItem {
        do { return try await save(query, from: url, link: link, progress: progress) }
        catch let error as NSFileProviderError where error.code == .versionNoLongerAvailable {
            if failOnConflict { throw NSFileProviderError(.localVersionConflictingWithServer) }
            // Preserve this edit under a distinct name before refreshing the
            // original. A pending rename/reparent is returned to the system.
            // Until that refresh, the original holds this edit and not the
            // current version, which Drive has to know for the next save.
            var item = FinderQuery("item", node: query.node)
            item.version = query.version
            let current = try await link.request(item).requireItem()
            var copy = FinderQuery("create")
            copy.folder = false
            copy.parent = current.parent
            let filename = requestedName as NSString
            let suffix = filename.pathExtension
            let base = filename.deletingPathExtension.prefix(38)
            let tag = try conflictTag(query, contents: url)
            copy.name = "\(base) (Mac conflict \(tag))" + (suffix.isEmpty ? "" : "." + suffix.prefix(12))
            _ = try await save(copy, from: url, link: link, progress: progress)
            let original = ProviderItem(current)
            original.refetch = true
            return original
        }
    }

    /// The same edit of the same version always gets the same name. If a reply
    /// is lost, the next attempt finds its copy instead of adding another.
    static func conflictTag(_ query: FinderQuery, contents url: URL) throws -> String {
        var hash = SHA256()
        hash.update(data: Data("\(query.node ?? "") \(query.version ?? "") ".utf8))
        let file = try FileHandle(forReadingFrom: url)
        defer { try? file.close() }
        while let data = try file.read(upToCount: 1024 * 1024), !data.isEmpty {
            try Task.checkCancellation()
            hash.update(data: data)
        }
        return hash.finalize().prefix(4).map { String(format: "%02X", $0) }.joined()
    }
}
