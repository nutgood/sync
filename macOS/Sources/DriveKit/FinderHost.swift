import FileProvider
import FinderKit
import Foundation

/// The domain has a narrow request interface. Only Drive owns the SDK and
/// a path inside a private temporary directory. Never expose the worker pipe.
package final class FinderHost: NSObject, DriveFinderHost, @unchecked Sendable {
    private struct Job {
        let task: Task<Void, Never>
        let saves: Bool
    }
    private weak var worker: Worker?
    private let lock = NSLock()
    private var jobs: [String: Job] = [:]
    private var active = true
    private let progress: @Sendable (String, Int64, Int64) -> Void

    private let changed: @Sendable () -> Void
    package enum Outcome: Sendable {
        case serverUnavailable(FinderRetryKey), keyUnavailable(FinderRetryKey), resolved(FinderRetryKey)

        package init?(_ key: FinderRetryKey, fault: String?, cancelled: Bool) {
            switch fault {
            case "unavailable": self = .serverUnavailable(key)
            // Pausing Drive cancels requests the system still wants.
            case "cancelled" where !cancelled: self = .serverUnavailable(key)
            case "key": self = .keyUnavailable(key)
            // Finder still receives the original error. A final reply ends
            // this request's retry even when the user must fix the file.
            case nil, "missing", "page", "anchor", "stale", "collision", "invalid",
                 "readonly", "encoding", "size", "diskFull", "cancelled":
                self = .resolved(key)
            default: return nil
            }
        }
    }

    private let outcome: @Sendable (Outcome) -> Void
    /// Report transient refusals and when the system can stop retrying.
    package init(_ worker: Worker, changed: @escaping @Sendable () -> Void = {},
                 outcome: @escaping @Sendable (Outcome) -> Void = { _ in },
                 progress: @escaping @Sendable (String, Int64, Int64) -> Void = { _, _, _ in }) {
        self.worker = worker
        self.progress = progress
        self.changed = changed
        self.outcome = outcome
    }

    package func materializedItemsChanged() {
        if lock.withLock({ active }) { changed() }
    }

    package func invalidate() {
        let tasks = lock.withLock {
            active = false
            return jobs.values.map(\.task)
        }
        tasks.forEach { $0.cancel() }
    }

    package var saving: Bool { lock.withLock { jobs.values.contains(where: \.saves) } }

    /// Accept nothing new, but let running saves answer first. The system
    /// repeats a save without an answer, possibly after both sides changed.
    package func finish(within limit: Duration) async {
        let others = lock.withLock {
            active = false
            return jobs.values.filter { !$0.saves }.map(\.task)
        }
        others.forEach { $0.cancel() }
        let deadline = ContinuousClock.now + limit
        while saving, ContinuousClock.now < deadline {
            try? await Task.sleep(for: .milliseconds(20))
        }
        invalidate()
    }

    package func cancel(_ ticket: String) {
        lock.withLock { jobs[ticket]?.task }?.cancel()
    }

    package func perform(_ ticket: String, request: Data, file: FileHandle?, reply: @escaping (Data) -> Void) {
        let failed = Data(#"{"fault":"unavailable"}"#.utf8)
        let query = request.count < 512 * 1024
            ? (try? JSONDecoder().decode(FinderQuery.self, from: request)) : nil
        // A create has no Drive node yet. Use the system's stable item
        // identifier so a retry can be matched even with a new ticket.
        let key = FinderRetryKey(query?.op ?? "unknown", item: query?.node ?? query?.source ?? query?.parent)
        let accepted = lock.withLock {
            guard active, jobs[ticket] == nil, jobs.count < 48, UUID(uuidString: ticket) != nil,
                  let query, let worker else { return false }
            let task = Task.detached(priority: .userInitiated) { [self] in
                defer { lock.withLock { jobs[ticket] = nil } }
                let fault: String?
                do {
                    let answer = try await withTaskCancellationHandler {
                        try await process(worker, ticket, query, file)
                    } onCancel: {
                        Task { @MainActor in _ = try? await worker.call("cancelFinder", ["ticket": ticket]) }
                    }
                    reply(try JSONEncoder().encode(answer))
                    fault = answer.fault
                } catch is CancellationError {
                    reply(Data(#"{"fault":"cancelled"}"#.utf8))
                    fault = "cancelled"
                } catch where FinderWire.diskFull(error) {
                    reply(Data(#"{"fault":"diskFull"}"#.utf8))
                    fault = "diskFull"
                } catch {
                    reply(failed)
                    fault = "unavailable"
                }
                if let result = Outcome(key, fault: fault, cancelled: Task.isCancelled) {
                    outcome(result)
                }
            }
            jobs[ticket] = Job(task: task, saves: query.changesTree)
            return true
        }
        if !accepted {
            reply(failed)
            outcome(.serverUnavailable(key))
        }
    }

    private func copy(_ input: FileHandle, to output: FileHandle, ticket: String, expected: UInt64) throws {
        var bytes: Int64 = 0
        var lastUpdate = ContinuousClock.now
        while true {
            try Task.checkCancellation()
            guard let data = try input.read(upToCount: 1024 * 1024), !data.isEmpty else { break }
            try output.write(contentsOf: data)
            bytes += Int64(data.count)
            if ContinuousClock.now - lastUpdate >= .milliseconds(150) {
                progress(ticket, bytes, Int64(clamping: expected))
                lastUpdate = .now
            }
        }
        guard bytes == Int64(clamping: expected) else { throw DriveError.protocolError }
        try output.synchronize()
    }

    private func process(_ worker: Worker, _ ticket: String, _ query: FinderQuery, _ file: FileHandle?) async throws -> FinderReply {
        try Task.checkCancellation()
        let fm = FileManager.default
        let stage = fm.temporaryDirectory.appendingPathComponent("Drive-" + UUID().uuidString, isDirectory: true)
        var created = false
        defer { if created { try? fm.removeItem(at: stage) } }
        // A fetch descriptor belongs to File Provider. A write descriptor
        // refers to the immutable snapshot supplied to modifyItem/createItem.
        if let file {
            var state = stat()
            guard fstat(file.fileDescriptor, &state) == 0, (state.st_mode & S_IFMT) == S_IFREG else { throw DriveError.protocolError }
        }
        let body = try JSONEncoder().encode(query)
        var fields: [String: Any] = ["ticket": ticket, "query": try JSONSerialization.jsonObject(with: body)]
        let url = stage.appendingPathComponent("Contents", isDirectory: false)
        if query.writesBytes || query.downloads {
            try fm.createDirectory(at: stage, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
            created = true
            fields["file"] = url.path
            if query.writesBytes {
                try Data().write(to: url, options: .withoutOverwriting)
                if let file {
                    let dest = try FileHandle(forWritingTo: url)
                    defer { try? dest.close() }
                    let size = try file.seekToEnd()
                    try file.seek(toOffset: 0)
                    try copy(file, to: dest, ticket: ticket, expected: size)
                } else if query.op != "create" { throw DriveError.protocolError }
            } else if file == nil { throw DriveError.protocolError }
        } else if file != nil { throw DriveError.protocolError }
        try Task.checkCancellation()
        let result = try await worker.call("finder", fields)
        guard let answer = result.finder else { throw DriveError.protocolError }
        if query.downloads, answer.fault == nil, let file, let count = answer.bytes {
            let source = try FileHandle(forReadingFrom: url)
            defer { try? source.close() }
            try copy(source, to: file, ticket: ticket, expected: count)
        }
        return answer
    }
}
