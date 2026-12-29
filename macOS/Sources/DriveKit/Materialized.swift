import FileProvider
import FinderKit
import Foundation

/// A File Provider directory can be materialized even when every child is
/// dataless. Only use these IDs for files, never as proof of a folder pin.
package struct FinderDownloads {
    package private(set) var identifiers = Set<String>()
    private var anchor: NSFileProviderSyncAnchor?

    package init() {}

    /// Commit a full set or an entire change stream at once. A partial page,
    /// cancelled scan or disconnected extension must never imply an eviction.
    package mutating func refresh(_ enumerator: NSFileProviderEnumerator) async throws {
        defer { enumerator.invalidate() }
        if let anchor {
            do {
                let (updated, next) = try await changes(enumerator, since: anchor, in: identifiers)
                identifiers = updated
                self.anchor = next
                return
            } catch {
                try Task.checkCancellation()
                // A stale anchor, or an enumerator without incremental
                // support, requires another full pass.
            }
        }

        // Capture the anchor before walking pages, then catch up with any
        // downloads and evictions that raced that walk.
        let start = try await MaterializedPage.read { page in
            if enumerator.currentSyncAnchor?(completionHandler: { page.captured($0) }) == nil {
                page.captured(nil)
            }
        }.anchor
        var ids = Set<String>()
        var page: NSFileProviderPage? = NSFileProviderPage(Data())
        while let token = page {
            try Task.checkCancellation()
            let batch = try await MaterializedPage.read { observer in
                enumerator.enumerateItems(for: observer, startingAt: token)
            }
            ids.formUnion(batch.added)
            page = batch.page
        }
        if let start, enumerator.enumerateChanges != nil {
            let (complete, next) = try await changes(enumerator, since: start, in: ids)
            identifiers = complete
            anchor = next
        } else {
            identifiers = ids
            anchor = nil
        }
    }

    private func changes(_ enumerator: NSFileProviderEnumerator, since start: NSFileProviderSyncAnchor,
                         in existing: Set<String>) async throws -> (Set<String>, NSFileProviderSyncAnchor) {
        var ids = existing
        var cursor = start
        while true {
            try Task.checkCancellation()
            let batch = try await MaterializedPage.read { observer in
                if enumerator.enumerateChanges?(for: observer, from: cursor) == nil {
                    observer.finishEnumeratingWithError(CocoaError(.featureUnsupported))
                }
            }
            guard let next = batch.anchor, !batch.more || next != cursor else { throw DriveError.protocolError }
            ids.subtract(batch.removed)
            ids.formUnion(batch.added)
            if !batch.more { return (ids, next) }
            cursor = next
        }
    }
}

/// Changes the system still has to hand over. It also lists items waiting for
/// a download, which are safe on the server.
package enum FinderPending {
    package static func unsent(_ enumerator: NSFileProviderEnumerator) async throws -> Bool {
        defer { enumerator.invalidate() }
        var page: NSFileProviderPage? = NSFileProviderPage(Data())
        while let token = page {
            try Task.checkCancellation()
            let batch = try await MaterializedPage.read(within: .seconds(3)) { observer in
                enumerator.enumerateItems(for: observer, startingAt: token)
            }
            if batch.unsent { return true }
            page = batch.page
        }
        return false
    }
}

private final class MaterializedPage: NSObject, NSFileProviderEnumerationObserver, NSFileProviderChangeObserver, @unchecked Sendable {
    struct Batch {
        var added = Set<String>()
        var removed = Set<String>()
        var page: NSFileProviderPage?
        var anchor: NSFileProviderSyncAnchor?
        var more = false
        var unsent = false
    }
    private let lock = NSLock()
    private var result = Batch()
    private var pending: CheckedContinuation<Batch, Error>?

    static func read(within limit: Duration = .seconds(20), _ begin: (MaterializedPage) -> Void) async throws -> Batch {
        let observer = MaterializedPage()
        let deadline = Task {
            do { try await Task.sleep(for: limit) } catch { return }
            observer.finishEnumeratingWithError(URLError(.timedOut))
        }
        defer { deadline.cancel() }
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                observer.lock.withLock { observer.pending = continuation }
                if Task.isCancelled { observer.finishEnumeratingWithError(CancellationError()) }
                else { begin(observer) }
            }
        } onCancel: {
            observer.finishEnumeratingWithError(CancellationError())
        }
    }
    func captured(_ anchor: NSFileProviderSyncAnchor?) {
        finish { $0.anchor = anchor; return .success($0) }
    }

    func didEnumerate(_ items: [NSFileProviderItem]) { didUpdate(items) }
    func didUpdate(_ items: [NSFileProviderItem]) {
        lock.withLock {
            for item in items {
                if item.itemIdentifier != .rootContainer, item.isUploaded != true { result.unsent = true }
                guard let id = try? FinderWire.node(item.itemIdentifier), id != FinderWire.root else { continue }
                result.removed.remove(id)
                result.added.insert(id)
            }
        }
    }
    func didDeleteItems(withIdentifiers items: [NSFileProviderItemIdentifier]) {
        lock.withLock {
            for item in items {
                guard let id = try? FinderWire.node(item), id != FinderWire.root else { continue }
                result.added.remove(id)
                result.removed.insert(id)
            }
        }
    }
    private func finish(_ complete: (inout Batch) -> Result<Batch, Error>) {
        lock.withLock {
            pending?.resume(with: complete(&result))
            pending = nil
        }
    }
    func finishEnumerating(upTo nextPage: NSFileProviderPage?) {
        finish { $0.page = nextPage; return .success($0) }
    }
    func finishEnumeratingChanges(upTo anchor: NSFileProviderSyncAnchor, moreComing: Bool) {
        finish { $0.anchor = anchor; $0.more = moreComing; return .success($0) }
    }
    func finishEnumeratingWithError(_ error: Error) { finish { _ in .failure(error) } }
}
