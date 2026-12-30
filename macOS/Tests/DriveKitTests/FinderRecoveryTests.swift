import AppKit
import DriveKit
import FileProvider
import Foundation
import XCTest

/// Answers for the system without registering anything in the user session.
@MainActor
private final class FakeSystem {
    var registered: NSFileProviderDomain?
    var userEnabled = true
    var opened = 0
    var removed: [String] = []
    var delays: [Duration] = []
    var failingLookups = 0
    var elapsing = 0
    var cancelled = 0

    var calls: FinderSystem {
        FinderSystem(
            registration: { id in
                if self.failingLookups > 0 {
                    self.failingLookups -= 1
                    throw CocoaError(.xpcConnectionInterrupted)
                }
                guard let domain = self.registered, domain.identifier == id else { return nil }
                return FinderSystem.Registration(domain: domain, userEnabled: self.userEnabled)
            },
            add: { self.registered = $0 },
            remove: { domain in
                self.removed.append(domain.identifier.rawValue)
                self.registered = nil
                return URL(fileURLWithPath: "/Preserved", isDirectory: true)
            },
            open: { _ in
                self.opened += 1
                throw NSFileProviderError(.serverUnreachable)
            },
            // Elapses only on request. Any other attempt must have another cause.
            pause: { delay in
                self.delays.append(delay)
                if self.elapsing > 0 {
                    self.elapsing -= 1
                    return
                }
                do { try await Task.sleep(for: .seconds(3600)) } catch {
                    self.cancelled += 1
                    throw error
                }
            }
        )
    }
}

@MainActor
final class FinderRecoveryTests: XCTestCase {
    private var delays: [Duration] = []
    private var releases = 0

    private func status(ready: Bool = true, online: Bool = true, paused: Bool = false, used: Int? = nil,
                        quota: Int = 100, locked: Bool = false, revision: UInt64? = nil) throws -> Status {
        var fields: [String: Any] = [
            "phase": ready ? "ready" : "login", "state": "synced", "label": "Mac", "unverified": false, "local": true,
            "hasProfile": true, "busy": false, "paused": paused, "askBeforeDelete": false, "realtime": true,
            "online": online, "uploadRate": 0, "downloadRate": 0, "pendingBytes": 0, "verified": 0, "pending": 0,
            "issues": [String](), "queue": [String](),
            "storage": ["allowEncrypted": true, "allowPlaintext": true, "plaintextOnly": locked,
                        "readableLogin": false, "unlocking": false],
        ]
        if let revision { fields["finderRevision"] = revision }
        if let used { fields["used"] = used; fields["quota"] = quota }
        return try JSONDecoder().decode(Status.self, from: JSONSerialization.data(withJSONObject: fields))
    }

    private func wait(_ label: String, _ done: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(10)
        while !done() {
            guard ContinuousClock.now < deadline else { throw DriveError.message("Timed out: " + label) }
            try await Task.sleep(for: .milliseconds(20))
        }
    }

    func testWorkingSetRefreshesOnTreeChangesEvenWithoutALibrarySnapshot() throws {
        let initial = FinderAvailability(try status(revision: 7))
        let changed = FinderAvailability(try status(revision: 8))
        let offline = FinderAvailability(try status(online: false, revision: 8))
        XCTAssertFalse(initial.needsEnumeration(since: nil))
        XCTAssertTrue(changed.needsEnumeration(since: initial))
        XCTAssertFalse(changed.needsEnumeration(since: changed))
        XCTAssertFalse(offline.needsEnumeration(since: initial))
        XCTAssertTrue(changed.needsEnumeration(since: offline))
    }

    func testHeldErrorsAreReleasedWhenTheirCauseClears() throws {
        func released(_ before: Status, _ after: Status) -> [NSFileProviderError.Code] {
            FinderAvailability(after).resolved(since: FinderAvailability(before))
        }
        XCTAssertEqual(released(try status(paused: true), try status()), [.serverUnreachable])
        XCTAssertEqual(released(try status(online: false), try status()), [.serverUnreachable])
        XCTAssertEqual(released(try status(ready: false), try status()), [.serverUnreachable, .notAuthenticated])
        XCTAssertEqual(released(try status(locked: true), try status()), [.notAuthenticated])
        XCTAssertEqual(released(try status(used: 100), try status(used: 40)), [.insufficientQuota])
        XCTAssertEqual(released(try status(used: 100), try status(used: 100, quota: 200)), [.insufficientQuota])
        XCTAssertEqual(released(try status(used: 100), try status(used: 100, quota: 0)), [.insufficientQuota])
        for (before, after) in [(try status(), try status()), (try status(), try status(paused: true)),
                                (try status(paused: true), try status(online: false)),
                                (try status(used: 40), try status(used: 100)), (try status(), try status(used: 40))] {
            XCTAssertTrue(released(before, after).isEmpty)
        }
        XCTAssertTrue(FinderAvailability(try status()).resolved(since: nil).isEmpty)
    }

    func testReconnectionAttemptsAreSpacedOut() {
        var retry = FinderRetry()
        XCTAssertEqual((0..<9).map { _ in retry.next() },
                       [2, 4, 8, 16, 32, 64, 128, 256, 300].map { Duration.seconds($0) })
        XCTAssertEqual(retry.next(), .seconds(300))
    }

    func testPendingLocationRetriesAfterApprovalWithoutReturningToDrive() async throws {
        let system = FakeSystem()
        system.userEnabled = false
        let worker = try Worker(executable: URL(fileURLWithPath: "/usr/bin/true"),
                                directory: FileManager.default.temporaryDirectory)
        let domain = FinderDomain(id: "test", worker: worker, system: system.calls)
        domain.connect()
        try await wait("pending approval") { domain.state.needsApproval && !domain.state.busy }
        XCTAssertFalse(domain.state.connected)
        XCTAssertEqual(system.opened, 0)
        XCTAssertTrue(system.delays.isEmpty)
        system.elapsing = 1
        system.userEnabled = true
        NotificationCenter.default.post(name: .fileProviderDomainDidChange, object: nil)
        // FakeSystem fails at the service boundary. It lets one retry run.
        try await wait("retrying the approved location") { system.delays.count == 2 }
        XCTAssertEqual(system.opened, 2)
        XCTAssertEqual(system.delays, [.seconds(2), .seconds(4)])
        XCTAssertFalse(domain.state.needsApproval)
        domain.stop()
        await worker.waitForExit()
    }

    func testReturningToDriveRetriesAFailedConnection() async throws {
        let system = FakeSystem()
        let worker = try Worker(executable: URL(fileURLWithPath: "/usr/bin/true"),
                                directory: FileManager.default.temporaryDirectory)
        let domain = FinderDomain(id: "test", worker: worker, system: system.calls)
        domain.connect()
        try await wait("first attempt") { domain.state.problem != nil && !domain.state.busy && system.delays.count == 1 }
        XCTAssertEqual(system.opened, 1)
        XCTAssertEqual(system.delays, [.seconds(2)])
        XCTAssertTrue(domain.state.registered)
        NotificationCenter.default.post(name: NSApplication.didBecomeActiveNotification, object: nil)
        try await wait("second attempt") { system.opened == 2 && system.delays.count == 2 }
        XCTAssertEqual(system.delays.last, .seconds(4))
        // A stopped session must not reconnect.
        domain.stop()
        NotificationCenter.default.post(name: NSApplication.didBecomeActiveNotification, object: nil)
        try await Task.sleep(for: .milliseconds(400))
        XCTAssertEqual(system.opened, 2)
        await worker.waitForExit()
    }

    func testAFailedFirstLookupIsRetried() async throws {
        let system = FakeSystem()
        system.failingLookups = 1
        system.elapsing = 1
        let worker = try Worker(executable: URL(fileURLWithPath: "/usr/bin/true"),
                                directory: FileManager.default.temporaryDirectory)
        let domain = FinderDomain(id: "test", worker: worker, system: system.calls)
        domain.connect()
        // Nobody opens Drive, yet the second attempt registers the location.
        try await wait("second attempt") { system.opened == 1 && system.delays.count == 2 }
        XCTAssertEqual(system.delays, [.seconds(2), .seconds(4)])
        XCTAssertEqual(system.registered?.identifier.rawValue, "test")
        domain.stop()
        await worker.waitForExit()
    }

    func testAPendingAttemptDoesNotRestoreARemovedLocation() async throws {
        let system = FakeSystem()
        let worker = try Worker(executable: URL(fileURLWithPath: "/usr/bin/true"),
                                directory: FileManager.default.temporaryDirectory)
        let domain = FinderDomain(id: "test", worker: worker, system: system.calls)
        domain.connect()
        try await wait("first attempt") { system.delays.count == 1 && !domain.state.busy }
        system.registered = nil
        NotificationCenter.default.post(name: .fileProviderDomainDidChange, object: nil)
        try await wait("cancelled attempt") { system.cancelled == 1 }
        XCTAssertFalse(domain.state.registered)
        XCTAssertNil(system.registered)
        XCTAssertEqual(system.opened, 1)
        domain.stop()
        await worker.waitForExit()
    }

    func testARefusedRequestIsReleasedOnceWithoutAStatusChange() async throws {
        let held = FinderRelease(pause: { delay in
            self.delays.append(delay)
            try await Task.sleep(for: .milliseconds(40))
        }, release: { self.releases += 1 })
        let request = FinderRetryKey("fetch", item: "a")
        // Requests that fail together share one release.
        held.refused(request)
        held.refused(request)
        try await wait("release") { releases == 1 }
        XCTAssertEqual(delays, [.seconds(2)])
        // Neither a neighbor's download nor getting metadata for
        // this item makes the same fetch succeed.
        held.resolved(FinderRetryKey("fetch", item: "b"))
        held.resolved(FinderRetryKey("item", item: "a"))
        held.refused(request)
        try await wait("second release") { releases == 2 }
        XCTAssertEqual(delays.last, .seconds(4))
        // No timeout resets the delay in the middle of a long transfer.
        held.refused(request)
        held.resolved(request)
        try await wait("third release") { releases == 3 }
        XCTAssertEqual(delays.last, .seconds(8))
        // Success restarts the delay without losing a pending release.
        held.refused(request)
        try await wait("fourth release") { releases == 4 }
        XCTAssertEqual(delays.last, .seconds(2))
        // Coming back online releases everything, so nothing is left to do.
        held.refused(request)
        held.reset()
        try await Task.sleep(for: .milliseconds(200))
        XCTAssertEqual(releases, 4)
    }

    func testRefusedRequestsKeepTheirDelaysWhenTheRetryOrderChanges() async throws {
        let held = FinderRelease(pause: { self.delays.append($0) }, release: { self.releases += 1 })
        let a = FinderRetryKey("fetch", item: "a")
        let b = FinderRetryKey("fetch", item: "b")
        for (round, keys) in [[a, b], [b, a, b], [a, b], [b, a]].enumerated() {
            for key in keys { held.refused(key) }
            try await wait("shared release") { releases == round + 1 }
        }
        held.resolved(a)
        held.refused(a)
        try await wait("reset a") { releases == 5 }
        held.refused(b)
        try await wait("preserve b") { releases == 6 }
        XCTAssertEqual(delays, [2, 4, 8, 16, 2, 32].map { .seconds($0) })
    }

    func testLargeGroupsBackOffEvenWhenTheFirstFileKeepsChanging() async throws {
        let held = FinderRelease(pause: { self.delays.append($0) }, release: { self.releases += 1 })
        for round in 0..<10 {
            for i in 0..<128 {
                let item = String((i + 64 * round) % 128)
                held.refused(FinderRetryKey("fetch", item: item))
            }
            try await wait("large group") { releases == round + 1 }
        }
        XCTAssertEqual(delays, [2, 4, 8, 16, 32, 64, 128, 256, 300, 300].map { .seconds($0) })
        // Some retries ended with a final error or a cancellation from
        // Finder. None of these requests should delay the next group.
        let finished = ["missing", "stale", "collision", "invalid", "readonly", "encoding",
                        "size", "anchor", "page", "diskFull", "cancelled"]
        for i in 0..<128 {
            let key = FinderRetryKey("fetch", item: String(i))
            let fault = i >= 128 - finished.count ? finished[127 - i] : nil
            let result = FinderHost.Outcome(key, fault: fault, cancelled: fault == "cancelled")
            if case let .resolved(item)? = result { held.resolved(item) }
        }
        for i in 128..<256 { held.refused(FinderRetryKey("fetch", item: String(i))) }
        try await wait("new group after recovery") { releases == 11 }
        XCTAssertEqual(delays.last, .seconds(2))
        // A single new failure isn't part of the repeated large group.
        held.refused(FinderRetryKey("fetch", item: "other"))
        try await wait("unrelated") { releases == 12 }
        XCTAssertEqual(delays.last, .seconds(2))
    }

    func testUnsentChangesAreAssumedUnlessTheSystemAnswers() async throws {
        let system = FakeSystem()
        var calls = system.calls
        calls.unsent = { _ in true }
        let unknown = await FinderDomain.unsent(id: "test", system: calls)
        XCTAssertFalse(unknown, "Nothing is registered")
        system.registered = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier("test"), displayName: "Drive")
        let waiting = await FinderDomain.unsent(id: "test", system: calls)
        XCTAssertTrue(waiting)
        calls.unsent = { _ in false }
        let none = await FinderDomain.unsent(id: "test", system: calls)
        XCTAssertFalse(none)
        calls.unsent = { _ in throw URLError(.timedOut) }
        let unanswered = await FinderDomain.unsent(id: "test", system: calls)
        XCTAssertTrue(unanswered)
    }

    func testLocationFromAnEarlierLaunchIsRemovedByID() async throws {
        let system = FakeSystem()
        system.registered = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier("old"), displayName: "Drive")
        let other = try await FinderDomain.remove(id: "other", system: system.calls)
        XCTAssertNil(other)
        XCTAssertTrue(system.removed.isEmpty)
        let kept = try await FinderDomain.remove(id: "old", system: system.calls)
        XCTAssertEqual(kept?.path, "/Preserved")
        XCTAssertEqual(system.removed, ["old"])
        var missing = system.calls
        missing.registration = { _ in throw NSFileProviderError(.providerNotFound) }
        let none = try await FinderDomain.remove(id: "old", system: missing)
        XCTAssertNil(none)
        missing.registration = { _ in throw NSFileProviderError(.serverUnreachable) }
        do {
            _ = try await FinderDomain.remove(id: "old", system: missing)
            XCTFail("A failed lookup was taken as proof of removal")
        } catch { XCTAssertEqual((error as? NSFileProviderError)?.code, .serverUnreachable) }
    }
}
