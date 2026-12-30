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
    private let system: FinderSystem
    private var manager: NSFileProviderManager?
    private var connection: NSXPCConnection?
    private var host: FinderHost?
    private var binding: Task<Void, Never>?
    private var closing: Task<Void, Never>?
    private var signals: Task<Void, Never>?
    private var requestID = UUID()
    private var changedParents: Set<String> = []
    private var suspended = false
    private var changes: [AnyCancellable] = []
    private var retry = FinderRetry()
    private var retrying: Task<Void, Never>?
    private var availability: FinderAvailability?
    private lazy var held = FinderRelease(pause: system.pause) { [weak self] in
        // Coming back online releases everything by itself.
        guard let self, self.availability?.reachable != false else { return }
        self.resolve([.serverUnreachable])
    }
    private lazy var heldForKey = FinderRelease(pause: system.pause) { [weak self] in
        // Unlocking explicitly already releases these. A key can also arrive
        // through sync without the app ever entering its locked state.
        guard let self, self.availability?.unlocked != false else { return }
        self.resolve([.notAuthenticated])
    }
    private var recheck = false
    private var downloads = FinderDownloads()
    private var checking: Task<Void, Never>?
    private var needsCheck = false

    package init(id: String, name: String = "Drive", worker: Worker, system: FinderSystem? = nil) {
        identifier = NSFileProviderDomainIdentifier(id)
        self.name = name
        self.worker = worker
        self.system = system ?? .live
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
        retrying?.cancel()
        retrying = nil
        if changes.isEmpty {
            let center = NotificationCenter.default
            changes = [
                center.publisher(for: .fileProviderDomainDidChange)
                    .merge(with: center.publisher(for: .fileProviderMaterializedSetDidChange))
                    .debounce(for: .milliseconds(200), scheduler: DispatchQueue.main)
                    .sink { [weak self] _ in self?.refresh() },
                center.publisher(for: NSApplication.didBecomeActiveNotification)
                    .debounce(for: .milliseconds(200), scheduler: DispatchQueue.main)
                    .sink { [weak self] _ in self?.refresh(returning: true) },
            ]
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
                // The extension drops the old channel for a new one, with
                // any answer that is still on its way.
                await closing?.value
                try Task.checkCancellation()
                let existing = try await system.registration(identifier)
                try Task.checkCancellation()
                let target: FinderSystem.Registration
                if let existing {
                    target = existing
                } else {
                    try await system.add(NSFileProviderDomain(identifier: identifier, displayName: name))
                    try Task.checkCancellation()
                    guard let actual = try await system.registration(identifier) else {
                        throw NSFileProviderError(.serverUnreachable)
                    }
                    target = actual
                }
                try Task.checkCancellation()
                state.userEnabled = target.userEnabled
                guard target.userEnabled else { return }
                let opened = try await system.open(target.domain)
                try Task.checkCancellation()
                manager = opened.manager
                let channel = opened.connection
                let relay = ProgressChannel(channel)
                let bridge = FinderHost(worker, changed: { [weak self] in
                    Task { @MainActor in
                        guard let self, self.requestID == request else { return }
                        self.refreshDownloads()
                    }
                }, outcome: { [weak self] result in
                    Task { @MainActor in
                        guard let self, self.requestID == request else { return }
                        switch result {
                        case .serverUnavailable(let key): self.held.refused(key)
                        case .keyUnavailable(let key): self.heldForKey.refused(key)
                        case .succeeded(let key):
                            self.held.succeeded(key)
                            self.heldForKey.succeeded(key)
                        }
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
                retry = FinderRetry()
                // While Drive was away the extension could only report that
                // the server is unreachable. Release anything held since then.
                resolve(FinderAvailability.held)
                refreshDownloads()
                notify([Item.root])
            } catch {
                guard requestID == request, !Task.isCancelled else { return }
                closeChannel()
                let error = error as NSError
                state.problem = "Finder couldn’t connect to Drive. Check that Drive is in Applications and enabled under System Settings → General → Login Items & Extensions → File Providers. \(error.localizedDescription) (\(Self.diagnostic(error)))"
                scheduleRetry()
            }
        }
    }

    private func scheduleRetry() {
        // The first lookup can fail before the system says whether the
        // location is enabled. Only a location turned off waits for the user.
        guard !suspended, state.userEnabled != false else { return }
        let delay = retry.next()
        let pause = system.pause
        retrying?.cancel()
        retrying = Task { [weak self] in
            do { try await pause(delay) } catch { return }
            guard !Task.isCancelled else { return }
            self?.connect()
        }
    }

    /// Release work the system held back once its cause has cleared.
    package func update(_ status: Status) {
        let next = FinderAvailability(status)
        let codes = next.resolved(since: availability)
        if next.needsEnumeration(since: availability) { notify([Item.root]) }
        availability = next
        if codes.contains(.serverUnreachable) { held.reset() }
        if codes.contains(.notAuthenticated) { heldForKey.reset() }
        resolve(codes)
    }

    private func resolve(_ codes: [NSFileProviderError.Code]) {
        guard state.connected, let manager, !codes.isEmpty else { return }
        Task {
            for code in codes { try? await manager.signalErrorResolved(NSFileProviderError(code)) }
        }
    }

    /// Re-read the system's copy after a change. Never re-add a domain the
    /// user removed or try to override an extension they turned off. Only
    /// returning to Drive skips the retry delay, because a system change can
    /// be the result of our own attempt.
    private func refresh(returning: Bool = false) {
        guard !suspended else { return }
        if state.busy { recheck = true; return }
        recheck = false
        let request = requestID
        Task { [weak self] in
            guard let self else { return }
            do {
                let current = try await system.registration(identifier)
                guard request == requestID, !suspended, !state.busy else { return }
                let enabled = current?.userEnabled
                guard enabled != state.userEnabled else {
                    if state.connected { refreshDownloads() }
                    else if returning && enabled == true { connect() }
                    return
                }
                closeChannel()
                state.userEnabled = enabled
                state.problem = nil
                if enabled == true { connect() }
                else {
                    // A pending attempt must not bring back a removed location.
                    retrying?.cancel()
                    retrying = nil
                }
            } catch {
                // A transient lookup failure gives no evidence of removal.
            }
        }
    }

    private func interrupted(_ request: UUID) {
        guard requestID == request, !suspended, state.connected else { return }
        closeChannel()
        // The system can terminate an idle extension. Rebind the same domain
        // now. Later attempts are spaced out if the extension stays away.
        connect()
    }

    private func closeChannel() {
        held.reset()
        heldForKey.reset()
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

    /// Stop, and wait until running saves have answered.
    package func close() async {
        stop()
        await closing?.value
    }

    /// Hand the channel over to the saves that still need it. Everything else
    /// about this session ends right away.
    private func finishSaves() {
        guard let host, let connection, host.saving else { return }
        self.host = nil
        self.connection = nil
        closing = Task {
            await host.finish(within: .seconds(5))
            // Answers are sent in order. Close the channel after the last one.
            connection.scheduleSendBarrierBlock { connection.invalidate() }
        }
    }

    package func stop() {
        suspended = true
        changes = []
        retrying?.cancel()
        retrying = nil
        retry = FinderRetry()
        recheck = false
        requestID = UUID()
        binding?.cancel()
        binding = nil
        finishSaves()
        closeChannel()
        state.busy = false
    }

    package func remove() async throws -> URL? {
        let pending = binding
        stop()
        state.busy = true
        defer { state.busy = false }
        await pending?.value
        await closing?.value
        let saved = try await Self.remove(identifier, system)
        state = State()
        return saved
    }

    /// Remove a location by ID, including one registered by an earlier launch
    /// that this launch never connected to. Returns the preserved downloads.
    package static func remove(id: String, system: FinderSystem? = nil) async throws -> URL? {
        try await remove(NSFileProviderDomainIdentifier(id), system ?? .live)
    }

    private static func remove(_ identifier: NSFileProviderDomainIdentifier, _ system: FinderSystem) async throws -> URL? {
        let current: FinderSystem.Registration?
        do { current = try await system.registration(identifier) }
        catch let error as NSFileProviderError where error.code == .providerNotFound {
            // macOS doesn't know this app's extension, for example in a build
            // run outside Applications. There is no location to remove.
            return nil
        }
        guard let current else { return nil }
        return try await system.remove(current.domain)
    }

    /// Whether signing out could leave behind changes that Drive never got.
    /// The system doesn't list files it has never offered to Drive, so `false`
    /// alone is no proof while Drive is paused.
    package static func unsent(id: String, system: FinderSystem? = nil) async -> Bool {
        let system = system ?? .live
        do {
            guard let current = try await system.registration(NSFileProviderDomainIdentifier(id)) else { return false }
            return try await system.unsent(current.domain)
        } catch let error as NSFileProviderError where error.code == .providerNotFound {
            return false
        } catch { return true }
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
