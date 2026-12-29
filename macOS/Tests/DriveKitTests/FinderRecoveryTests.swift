import AppKit
import DriveKit
import FileProvider
import Foundation
import XCTest

/// Answers for the system without registering anything in the user session.
@MainActor
private final class FakeSystem {
    var registered: NSFileProviderDomain?
    var opened = 0
    var removed: [String] = []
    var delays: [Duration] = []

    var calls: FinderSystem {
        FinderSystem(
            registration: { id in
                guard let domain = self.registered, domain.identifier == id else { return nil }
                return FinderSystem.Registration(domain: domain, userEnabled: true)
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
            // Never elapses. Any further attempt must have another cause.
            pause: { delay in
                self.delays.append(delay)
                try await Task.sleep(for: .seconds(3600))
            }
        )
    }
}

@MainActor
final class FinderRecoveryTests: XCTestCase {
    private func status(ready: Bool = true, online: Bool = true, paused: Bool = false, used: Int? = nil,
                        quota: Int = 100, locked: Bool = false) throws -> Status {
        var fields: [String: Any] = [
            "phase": ready ? "ready" : "login", "state": "synced", "label": "Mac", "unverified": false, "local": true,
            "hasProfile": true, "busy": false, "paused": paused, "askBeforeDelete": false, "realtime": true,
            "online": online, "uploadRate": 0, "downloadRate": 0, "pendingBytes": 0, "verified": 0, "pending": 0,
            "issues": [String](), "queue": [String](),
            "storage": ["allowEncrypted": true, "allowPlaintext": true, "plaintextOnly": locked,
                        "readableLogin": false, "unlocking": false],
        ]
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
