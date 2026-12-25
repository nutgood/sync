import AppKit
import Combine
import FileProvider
import FinderKit
import Foundation

// NSXPCConnection supports sending from multiple threads. Do not retain
// the connection from its own exported object.
private final class ProgressChannel: @unchecked Sendable {
    private weak var channel: NSXPCConnection?
    init(_ channel: NSXPCConnection) { self.channel = channel }
    func report(_ ticket: String, _ bytes: Int64, _ total: Int64) {
        (channel?.remoteObjectProxyWithErrorHandler { _ in } as? DriveFinderHandshake)?
            .progress(ticket, bytes: bytes, total: total)
    }
}

/// One domain per local enrollment. Disconnecting retires the domain, so
/// an old dataless file cannot be resolved against a different account.
@MainActor
package final class FinderDomain {
    package struct State: Equatable {
        // The system may accept a domain and open its service while user
        // approval is still pending. A service alone cannot list files.
        package var userEnabled: Bool?
        package var registered: Bool { userEnabled != nil }
        package var needsApproval: Bool { userEnabled == false }
        package var channelReady = false
        package var materialized = Set<String>()
        package var connected: Bool { userEnabled == true && channelReady }
        package var busy = false
        package var problem: String?
        package init() {}
    }
    package private(set) var state = State() { didSet { changed?(state) } }
    package var changed: ((State) -> Void)?
    private let identifier: NSFileProviderDomainIdentifier
    private let name: String
    private let worker: Worker
    private var domain: NSFileProviderDomain?
    private var manager: NSFileProviderManager?
    private var connection: NSXPCConnection?
    private var host: FinderHost?
    private var binding: Task<Void, Never>?
    private var signals: Task<Void, Never>?
    private var requestID = UUID()
    private var changedParents: Set<String> = []
    private var suspended = false
    private var changes: AnyCancellable?
    private var recheck = false
    private var downloads = FinderDownloads()
    private var checking: Task<Void, Never>?
    private var needsCheck = false

    package init(id: String, name: String = "Drive", worker: Worker) {
        identifier = NSFileProviderDomainIdentifier(id)
        self.name = name
        self.worker = worker
    }

    /// Keep system error codes for support without logging paths or XPC objects.
    package static func diagnostic(_ error: Error) -> String {
        var current: NSError? = error as NSError
        var codes: [String] = []
        while let cause = current, codes.count < 5 {
            codes.append("\(cause.domain) \(cause.code)")
            current = cause.userInfo[NSUnderlyingErrorKey] as? NSError
        }
        return codes.joined(separator: " → ")
    }

    package func connect() {
        guard !state.connected, !state.busy else { return }
        suspended = false
        if changes == nil {
            let center = NotificationCenter.default
            changes = center.publisher(for: .fileProviderDomainDidChange)
                .merge(with: center.publisher(for: .fileProviderMaterializedSetDidChange),
                       center.publisher(for: NSApplication.didBecomeActiveNotification))
                .debounce(for: .milliseconds(200), scheduler: DispatchQueue.main)
                .sink { [weak self] _ in self?.refresh() }
        }
        state.busy = true
        state.problem = nil
        let request = UUID()
        requestID = request
        binding = Task { [weak self] in
            guard let self else { return }
            defer {
                if requestID == request {
                    state.busy = false
                    if recheck { refresh() }
                }
            }
            do {
                let domains = try await NSFileProviderManager.domains()
                try Task.checkCancellation()
                let target: NSFileProviderDomain
                if let current = domains.first(where: { $0.identifier == self.identifier }) {
                    target = current
                } else {
                    let proposed = NSFileProviderDomain(identifier: identifier, displayName: name)
                    try await NSFileProviderManager.add(proposed)
                    try Task.checkCancellation()
                    guard let actual = try await registeredDomain() else {
                        throw NSFileProviderError(.serverUnreachable)
                    }
                    target = actual
                }
                try Task.checkCancellation()
                domain = target
                state.userEnabled = target.userEnabled
                guard target.userEnabled else { return }
                guard let provider = NSFileProviderManager(for: target) else {
                    throw NSFileProviderError(.serverUnreachable)
                }
                manager = provider
                guard let service = try await provider.service(named: FinderWire.service, for: .rootContainer) else {
                    throw NSFileProviderError(.serverUnreachable)
                }
                let channel = try await service.fileProviderConnection()
                try Task.checkCancellation()
                let relay = ProgressChannel(channel)
                let bridge = FinderHost(worker, changed: { [weak self] in
                    Task { @MainActor in
                        guard let self, self.requestID == request else { return }
                        self.refreshDownloads()
                    }
                }) { ticket, bytes, total in
                    relay.report(ticket, bytes, total)
                }
                channel.exportedInterface = NSXPCInterface(with: DriveFinderHost.self)
                channel.exportedObject = bridge
                channel.remoteObjectInterface = NSXPCInterface(with: DriveFinderHandshake.self)
                channel.invalidationHandler = { [weak self] in Task { @MainActor in self?.interrupted(request) } }
                channel.interruptionHandler = { [weak channel] in channel?.invalidate() }
                connection = channel
                host = bridge
                channel.resume()
                let accepted: Bool = await withCheckedContinuation { reply in
                    let proxy = channel.remoteObjectProxyWithErrorHandler { _ in reply.resume(returning: false) }
                    guard let port = proxy as? DriveFinderHandshake else { reply.resume(returning: false); return }
                    port.attach(self.identifier.rawValue) { reply.resume(returning: $0) }
                }
                try Task.checkCancellation()
                guard accepted else { throw NSFileProviderError(.serverUnreachable) }
                guard requestID == request else { return }
                state.channelReady = true
                refreshDownloads()
                notify([Item.root])
            } catch {
                guard requestID == request, !Task.isCancelled else { return }
                closeChannel()
                let error = error as NSError
                state.problem = "Finder couldn’t connect to Drive. Check that Drive is in Applications and enabled under System Settings → General → Login Items & Extensions → File Providers. \(error.localizedDescription) (\(Self.diagnostic(error)))"
            }
        }
    }

    private func registeredDomain() async throws -> NSFileProviderDomain? {
        try await NSFileProviderManager.domains().first { $0.identifier == identifier }
    }

    /// Re-read the system's copy after a change. Never re-add a domain the
    /// user removed or try to override an extension they turned off.
    private func refresh() {
        guard !suspended else { return }
        if state.busy { recheck = true; return }
        recheck = false
        let request = requestID
        Task { [weak self] in
            guard let self else { return }
            do {
                let current = try await registeredDomain()
                guard request == requestID, !suspended, !state.busy else { return }
                let enabled = current?.userEnabled
                guard enabled != state.userEnabled else {
                    refreshDownloads()
                    return
                }
                closeChannel()
                domain = current
                state.userEnabled = enabled
                state.problem = nil
                if enabled == true { connect() }
            } catch {
                // A transient lookup failure gives no evidence of removal.
            }
        }
    }

    private func interrupted(_ request: UUID) {
        guard requestID == request, !suspended, state.connected else { return }
        closeChannel()
        // The system can terminate an idle extension. Rebind the same domain
        // once, without spinning when an extension is disabled or unavailable.
        connect()
    }

    private func closeChannel() {
        host?.invalidate()
        host = nil
        connection?.invalidate()
        connection = nil
        checking?.cancel()
        checking = nil
        needsCheck = false
        downloads = FinderDownloads()
        state.materialized.removeAll()
        state.channelReady = false
        manager = nil
        signals?.cancel()
        signals = nil
    }

    package func stop() {
        suspended = true
        changes = nil
        recheck = false
        requestID = UUID()
        binding?.cancel()
        binding = nil
        closeChannel()
        state.busy = false
    }

    package func remove() async throws -> URL? {
        let pending = binding
        stop()
        await pending?.value
        state.busy = true
        defer { state.busy = false }
        let current = try await registeredDomain()
        var saved: URL?
        if let current {
            saved = try await NSFileProviderManager.remove(current, mode: .preserveDownloadedUserData)
        }
        domain = nil
        manager = nil
        state = State()
        return saved
    }

    package func url(for node: String) async throws -> URL {
        guard state.connected, let manager else { throw NSFileProviderError(.serverUnreachable) }
        return try await manager.getUserVisibleURL(for: FinderWire.identifier(node))
    }

    package func download(_ node: String) async throws {
        guard state.connected, let manager else { throw NSFileProviderError(.serverUnreachable) }
        try await manager.requestDownloadForItem(withIdentifier: FinderWire.identifier(node))
        refreshDownloads()
    }

    /// Use the system index, never open an item to find out if it is local.
    private func refreshDownloads() {
        guard state.connected, let manager else { return }
        needsCheck = true
        guard checking == nil else { return }
        let id = requestID
        checking = Task { [weak self] in
            guard let self else { return }
            defer { if requestID == id { checking = nil } }
            var retries = 0
            while needsCheck, requestID == id, !Task.isCancelled {
                needsCheck = false
                var next = downloads
                do {
                    try await next.refresh(manager.enumeratorForMaterializedItems())
                    guard !Task.isCancelled, requestID == id, state.connected else { return }
                    downloads = next
                    if state.materialized != next.identifiers { state.materialized = next.identifiers }
                    retries = 0
                } catch {
                    guard !Task.isCancelled, requestID == id, retries < 2 else { return }
                    retries += 1
                    needsCheck = true
                    try? await Task.sleep(for: .seconds(retries))
                }
            }
        }
    }

    package func notify(_ parents: Set<String>) {
        guard state.connected, let manager else { return }
        changedParents.formUnion(parents)
        guard signals == nil else { return }
        signals = Task { [weak self] in
            guard let self else { return }
            defer { if !Task.isCancelled { signals = nil } }
            repeat {
                let batch = changedParents
                changedParents.removeAll()
                try? await manager.signalEnumerator(for: .workingSet)
                for parent in batch {
                    if Task.isCancelled { return }
                    try? await manager.signalEnumerator(for: FinderWire.identifier(parent))
                }
            } while !changedParents.isEmpty && !Task.isCancelled
        }
    }
}
