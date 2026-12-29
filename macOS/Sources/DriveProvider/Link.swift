import FileProvider
import FinderKit
import Foundation

protocol ProviderSession: AnyObject {
    func send(_ query: FinderQuery, file: FileHandle?, progress: Progress?) async throws -> FinderReply
}

extension ProviderSession {
    func request(_ query: FinderQuery) async throws -> FinderReply {
        try await send(query, file: nil, progress: nil)
    }
}

/// A restricted service bootstraps a bidirectional connection. No network
/// listener, bearer token, shared private keys or second replica is needed.
final class ProviderLink: NSObject, NSFileProviderServiceSource, NSXPCListenerDelegate, ProviderSession, @unchecked Sendable {
    let serviceName = FinderWire.service
    let isRestricted = true
    private let domainID: String
    private let listener = NSXPCListener.anonymous()
    private let lock = NSLock()
    private var connection: NSXPCConnection?
    private var pending: [String: Progress] = [:]
    private var closed = false

    init(_ domainID: String) {
        self.domainID = domainID
        super.init()
        listener.delegate = self
        listener.resume()
    }

    func makeListenerEndpoint() throws -> NSXPCListenerEndpoint { listener.endpoint }

    func listener(_ listener: NSXPCListener, shouldAcceptNewConnection connection: NSXPCConnection) -> Bool {
        guard !lock.withLock({ closed }) else { return false }
        let handshake = Handshake(link: self, connection: connection)
        connection.remoteObjectInterface = NSXPCInterface(with: DriveFinderHost.self)
        connection.exportedInterface = NSXPCInterface(with: DriveFinderHandshake.self)
        connection.exportedObject = handshake
        connection.invalidationHandler = { [weak self, weak connection] in
            guard let self, let connection else { return }
            self.lock.withLock {
                if self.connection === connection { self.connection = nil }
            }
        }
        connection.interruptionHandler = { [weak connection] in connection?.invalidate() }
        connection.resume()
        return true
    }

    private final class Handshake: NSObject, DriveFinderHandshake {
        weak var link: ProviderLink?
        weak var connection: NSXPCConnection?
        init(link: ProviderLink, connection: NSXPCConnection) {
            self.link = link
            self.connection = connection
        }
        func attach(_ domain: String, reply: @escaping (Bool) -> Void) {
            guard let link, let connection, link.domainID == domain else { reply(false); return }
            let accepted = link.lock.withLock {
                guard !link.closed else { return false }
                if let old = link.connection, old !== connection { old.invalidate() }
                link.connection = connection
                return true
            }
            reply(accepted)
        }
        func progress(_ ticket: String, bytes: Int64, total: Int64) {
            guard let link, total > 0 else { return }
            let operation = link.lock.withLock { link.pending[ticket] }
            operation?.totalUnitCount = total
            operation?.completedUnitCount = max(0, min(bytes, total))
        }
    }

    func signalDownloads() {
        let channel = lock.withLock { connection }
        let host = channel?.remoteObjectProxyWithErrorHandler { _ in } as? DriveFinderHost
        host?.materializedItemsChanged()
    }

    func invalidate() {
        listener.invalidate()
        let old = lock.withLock {
            closed = true
            defer { connection = nil }
            return connection
        }
        old?.invalidate()
    }

    private func connected() async throws -> NSXPCConnection {
        // File Provider may begin the initial enumeration while the app is
        // still completing NSFileProviderManager.add.
        for _ in 0..<60 {
            let current = lock.withLock { (connection, closed) }
            if let conn = current.0 { return conn }
            if current.1 { break }
            try await Task.sleep(for: .milliseconds(100))
        }
        throw NSFileProviderError(.serverUnreachable)
    }

    func send(_ query: FinderQuery, file: FileHandle?, progress: Progress?) async throws -> FinderReply {
        let conn = try await connected()
        let ticket = UUID().uuidString
        let request = try JSONEncoder().encode(query)
        if let progress { lock.withLock { pending[ticket] = progress } }
        defer { lock.withLock { pending[ticket] = nil } }
        try Task.checkCancellation()
        let data: Data = try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                let proxy = conn.remoteObjectProxyWithErrorHandler { _ in
                    continuation.resume(throwing: NSFileProviderError(.serverUnreachable))
                }
                guard let host = proxy as? DriveFinderHost else {
                    continuation.resume(throwing: NSFileProviderError(.serverUnreachable))
                    return
                }
                host.perform(ticket, request: request, file: file) { continuation.resume(returning: $0) }
            }
        } onCancel: {
            (conn.remoteObjectProxyWithErrorHandler { _ in } as? DriveFinderHost)?.cancel(ticket)
        }
        let result = try JSONDecoder().decode(FinderReply.self, from: data)
        // Pausing Drive cancels work the system still wants. Report a cause
        // that Drive releases on resume, not a cancellation nobody asked for.
        if result.fault == "cancelled", !Task.isCancelled { throw NSFileProviderError(.serverUnreachable) }
        try result.validate()
        return result
    }
}
