import FileProvider
import FinderKit
import Foundation

final class ProviderEnumerator: NSObject, NSFileProviderEnumerator {
    private let container: String?
    private let link: ProviderSession
    private let lock = NSLock()
    private var invalidated = false

    init(_ id: NSFileProviderItemIdentifier, link: ProviderSession) throws {
        self.link = link
        self.container = try FinderWire.parent(id)
    }
    func invalidate() { lock.withLock { invalidated = true } }
    private var active: Bool { lock.withLock { !invalidated } }

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        Task {
            do {
                var query = FinderQuery("page")
                query.parent = container
                if page.rawValue != NSFileProviderPage.initialPageSortedByName as Data,
                   page.rawValue != NSFileProviderPage.initialPageSortedByDate as Data {
                    guard let value = String(data: page.rawValue, encoding: .utf8) else { throw NSFileProviderError(.pageExpired) }
                    query.cursor = value
                }
                let result = try await link.request(query)
                guard active else { throw CocoaError(.userCancelled) }
                let items = (result.items ?? []).map(ProviderItem.init)
                observer.didEnumerate(items)
                observer.finishEnumerating(upTo: result.cursor.map { NSFileProviderPage(Data($0.utf8)) })
            } catch { observer.finishEnumeratingWithError(FinderWire.failure(error)) }
        }
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        Task {
            let reply = try? await link.request(FinderQuery("anchor"))
            completionHandler(reply?.anchor.map { NSFileProviderSyncAnchor(Data($0.utf8)) })
        }
    }

    func enumerateChanges(for observer: NSFileProviderChangeObserver, from syncAnchor: NSFileProviderSyncAnchor) {
        Task {
            do {
                guard let anchor = String(data: syncAnchor.rawValue, encoding: .utf8) else {
                    throw NSFileProviderError(.syncAnchorExpired)
                }
                var query = FinderQuery("changes")
                query.parent = container
                query.anchor = anchor
                let result = try await link.request(query)
                guard active else { throw CocoaError(.userCancelled) }
                guard let next = result.anchor else { throw NSFileProviderError(.syncAnchorExpired) }
                if let removed = result.removed, !removed.isEmpty {
                    observer.didDeleteItems(withIdentifiers: removed.map(FinderWire.identifier))
                }
                if let items = result.items, !items.isEmpty { observer.didUpdate(items.map(ProviderItem.init)) }
                observer.finishEnumeratingChanges(upTo: NSFileProviderSyncAnchor(Data(next.utf8)), moreComing: result.more == true)
            } catch { observer.finishEnumeratingWithError(FinderWire.failure(error)) }
        }
    }
}
