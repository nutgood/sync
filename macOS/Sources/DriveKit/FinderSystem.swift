import FileProvider
import FinderKit
import Foundation

/// The File Provider calls behind a Finder location. Tests replace them, so
/// no suite can register, open or remove a location in the user's session.
package struct FinderSystem {
    package struct Registration {
        package let domain: NSFileProviderDomain
        package let userEnabled: Bool
        package init(domain: NSFileProviderDomain, userEnabled: Bool) {
            self.domain = domain
            self.userEnabled = userEnabled
        }
    }
    package struct Channel {
        /// Only a registered domain has one. Tests answer without it.
        package let manager: NSFileProviderManager?
        package let connection: NSXPCConnection
        package init(manager: NSFileProviderManager?, connection: NSXPCConnection) {
            self.manager = manager
            self.connection = connection
        }
    }

    package var registration: @MainActor (NSFileProviderDomainIdentifier) async throws -> Registration?
    package var add: @MainActor (NSFileProviderDomain) async throws -> Void
    package var remove: @MainActor (NSFileProviderDomain) async throws -> URL?
    package var open: @MainActor (NSFileProviderDomain) async throws -> Channel
    /// Whether the system lists changes it hasn't handed to Drive yet.
    package var unsent: @MainActor (NSFileProviderDomain) async throws -> Bool
    package var pause: @MainActor (Duration) async throws -> Void

    package init(registration: @escaping @MainActor (NSFileProviderDomainIdentifier) async throws -> Registration?,
                 add: @escaping @MainActor (NSFileProviderDomain) async throws -> Void,
                 remove: @escaping @MainActor (NSFileProviderDomain) async throws -> URL?,
                 open: @escaping @MainActor (NSFileProviderDomain) async throws -> Channel,
                unsent: @escaping @MainActor (NSFileProviderDomain) async throws -> Bool = { _ in false },
                 pause: @escaping @MainActor (Duration) async throws -> Void) {
        self.registration = registration
        self.add = add
        self.remove = remove
        self.open = open
        self.unsent = unsent
        self.pause = pause
    }

    package static var live: FinderSystem {
        FinderSystem(
            registration: { id in
                try await NSFileProviderManager.domains().first { $0.identifier == id }
                    .map { Registration(domain: $0, userEnabled: $0.userEnabled) }
            },
            add: { try await NSFileProviderManager.add($0) },
            remove: { try await NSFileProviderManager.remove($0, mode: .preserveDownloadedUserData) },
            open: { domain in
                guard let manager = NSFileProviderManager(for: domain),
                      let service = try await manager.service(named: FinderWire.service, for: .rootContainer) else {
                    throw NSFileProviderError(.serverUnreachable)
                }
                return Channel(manager: manager, connection: try await service.fileProviderConnection())
            },
            unsent: { domain in
                guard let manager = NSFileProviderManager(for: domain) else {
                    throw NSFileProviderError(.serverUnreachable)
                }
                return try await FinderPending.unsent(manager.enumeratorForPendingItems())
            },
            pause: { try await Task.sleep(for: $0) }
        )
    }
}

/// Space out attempts to reach an extension that is enabled but not
/// answering. Finder must recover without the user opening Drive.
package struct FinderRetry {
    private var failures = 0
    package init() {}
    package mutating func next() -> Duration {
        defer { failures += 1 }
        return .seconds(min(300, 2 << min(failures, 8)))
    }
}

package struct FinderRetryKey: Hashable, Sendable {
    private let operation: String
    private let item: String?

    package init(_ operation: String, item: String?) {
        self.operation = operation
        self.item = item
    }
}

/// A request can fail while Drive stays connected, for example after a brief
/// server problem. No status change follows, so release held work after a
/// delay. A cause that persists is tried less and less often.
@MainActor
package final class FinderRelease {
    private let pause: @MainActor (Duration) async throws -> Void
    private let release: @MainActor () -> Void
    // macOS releases a whole error category at once. Remember delays
    // for recent requests separately, with a bound for items the system
    // never retries (for example a file that disappeared).
    private let limit = 64
    private var recent: [(key: FinderRetryKey, retry: FinderRetry)] = []
    private var pending: Set<FinderRetryKey> = []
    private var overflow = FinderRetry()
    private var overLimit = false
    private var waiting: (delay: Duration, task: Task<Void, Never>)?

    package init(pause: @escaping @MainActor (Duration) async throws -> Void,
                 release: @escaping @MainActor () -> Void) {
        self.pause = pause
        self.release = release
    }

    /// Requests refused before the next release share it.
    package func refused(_ key: FinderRetryKey) {
        // The system can change the retry order. Count every request
        // once per release, even if another file started the timer.
        if pending.count == limit {
            guard !overLimit, !pending.contains(key) else { return }
            overLimit = true
            // We can't remember every item in a large outage. Only
            // repeated large groups extend the shared delay.
            let delay = overflow.next()
            if let waiting, delay > waiting.delay {
                waiting.task.cancel()
                schedule(delay)
            }
            return
        }
        guard pending.insert(key).inserted else { return }
        var retry = FinderRetry()
        if let index = recent.firstIndex(where: { $0.key == key }) {
            retry = recent.remove(at: index).retry
        }
        let delay = retry.next()
        if recent.count == limit { recent.removeFirst() }
        recent.append((key, retry))
        if waiting == nil { schedule(delay) }
    }

    private func schedule(_ delay: Duration) {
        let pause = self.pause
        let task = Task { [weak self] in
            guard !Task.isCancelled else { return }
            do { try await pause(delay) } catch { return }
            guard !Task.isCancelled, let self else { return }
            self.waiting = nil
            self.pending.removeAll()
            if !self.overLimit { self.overflow = FinderRetry() }
            self.overLimit = false
            self.release()
        }
        waiting = (delay, task)
    }

    /// A long transfer might fail twice many minutes apart. Only a
    /// success for this item and operation resets its delay. Preserve
    /// any pending release, as other requests may still depend on it.
    package func succeeded(_ key: FinderRetryKey) {
        pending.remove(key)
        recent.removeAll { $0.key == key }
        // All remembered requests can recover without another release.
        // Don't make a later group inherit the delay from this outage.
        if recent.isEmpty { overflow = FinderRetry() }
    }

    package func reset() {
        waiting?.task.cancel()
        waiting = nil
        pending.removeAll()
        recent.removeAll()
        overLimit = false
        overflow = FinderRetry()
    }
}

/// File Provider holds back work after these errors until the app reports
/// that the cause is gone. Signalling enumerators does not release it.
package struct FinderAvailability: Equatable {
    package static let held: [NSFileProviderError.Code] = [.serverUnreachable, .notAuthenticated, .insufficientQuota]
    package let reachable: Bool
    private let revision: UInt64?
    package let unlocked: Bool
    private let free: UInt64?

    package init(_ status: Status) {
        revision = status.finderRevision
        reachable = status.ready && status.online && !status.paused
        unlocked = status.ready && status.storage?.canUnlock != true
        if let used = status.used, let quota = status.quota {
            // Zero means that the server sets no limit.
            free = quota == 0 ? UInt64.max : (quota > used ? quota - used : 0)
        } else { free = nil }
    }

    // Working-set enumeration reads the current tree independently of
    // mirror scans. Ignore repeated progress ticks for the same revision.
    package func needsEnumeration(since previous: FinderAvailability?) -> Bool {
        guard reachable, let previous else { return false }
        return !previous.reachable || revision != previous.revision
    }

    package func resolved(since previous: FinderAvailability?) -> [NSFileProviderError.Code] {
        guard let previous else { return [] }
        var codes: [NSFileProviderError.Code] = []
        if reachable && !previous.reachable { codes.append(.serverUnreachable) }
        if unlocked && !previous.unlocked { codes.append(.notAuthenticated) }
        if let free, let before = previous.free, free > before { codes.append(.insufficientQuota) }
        return codes
    }
}
