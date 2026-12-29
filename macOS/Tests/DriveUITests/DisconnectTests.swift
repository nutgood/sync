import DriveKit
@testable import DriveUI
import FileProvider
import Foundation
import XCTest

/// Runs the real view model against a scripted helper and a fake system. No
/// account, Keychain item or Finder location is involved.
@MainActor
final class DisconnectTests: XCTestCase {
    private let id = "org.fsync.test." + UUID().uuidString
    private var folder = URL(fileURLWithPath: "/")
    private var registered = true
    private var opened = 0
    private var removals = 0
    private var failRemoval = false
    private var unsent = false
    private var profileRemoved = false
    private var revealed: [URL] = []

    private let helper = #"""
    #!/bin/sh
    cd "$1" || exit 2
    while IFS= read -r line; do
        id=${line##*'"id":'}
        id=${id%%[!0-9]*}
        case "$line" in
            *'"action":"crash"'*) exit 3 ;;
            *'"action":"disconnect"'*)
                if [ -e refuse ]; then
                    printf '{"id":%s,"error":"Wait for pending changes to finish before disconnecting."}\n' "$id"
                    continue
                fi
                cat disconnected
                printf '{"id":%s,"result":{}}\n' "$id"
                exit 0 ;;
        esac
        cat status
        printf '{"id":%s,"result":{}}\n' "$id"
    done
    """#

    override func setUp() async throws {
        folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: false)
        let script = folder.appendingPathComponent("helper")
        try Data((helper + "\n").utf8).write(to: script)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: script.path)
        try writeStatus("ready")
        try writeStatus("disconnected", to: "disconnected")
    }

    override func tearDown() async throws {
        try? FileManager.default.removeItem(at: folder)
        for key in ["DriveFinderOff.", "DriveSignedOut."] { UserDefaults.standard.removeObject(forKey: key + id) }
    }

    private func writeStatus(_ phase: String, paused: Bool = false, to name: String = "status") throws {
        let fields: [String: Any] = [
            "event": "status", "phase": phase, "state": "synced", "label": "Mac", "unverified": false, "local": true,
            "hasProfile": true, "busy": false, "paused": paused, "askBeforeDelete": false, "realtime": true,
            "online": true, "uploadRate": 0, "downloadRate": 0, "pendingBytes": 0, "verified": 0, "pending": 0,
            "issues": [String](), "queue": [String](),
        ]
        let line = try JSONSerialization.data(withJSONObject: fields) + Data([10])
        try line.write(to: folder.appendingPathComponent(name))
    }

    private var enrollment: Enrollment { Enrollment(finderID: id) { self.profileRemoved = true } }

    private func makeModel() -> DriveModel {
        let model = DriveModel(workspace: NotificationCenter())
        let domain = NSFileProviderDomain(identifier: NSFileProviderDomainIdentifier(id), displayName: "Drive")
        model.finderSystem = FinderSystem(
            registration: { id in
                guard self.registered, id == domain.identifier else { return nil }
                return FinderSystem.Registration(domain: domain, userEnabled: true)
            },
            add: { _ in self.registered = true },
            remove: { _ in
                self.removals += 1
                if self.failRemoval { throw CocoaError(.fileWriteUnknown) }
                self.registered = false
                return URL(fileURLWithPath: "/Preserved", isDirectory: true)
            },
            open: { _ in
                self.opened += 1
                throw NSFileProviderError(.serverUnreachable)
            },
            unsent: { _ in self.unsent },
            pause: { _ in try await Task.sleep(for: .seconds(3600)) }
        )
        model.reveal = { self.revealed += $0 }
        return model
    }

    private func connect(_ model: DriveModel) async throws {
        try await model.connect(executable: folder.appendingPathComponent("helper"), directory: folder,
                                key: Data(repeating: 1, count: 32), computerName: "Test", enrollment: enrollment)
    }

    private func wait(_ label: String, _ done: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(10)
        while !done() {
            guard ContinuousClock.now < deadline else { throw DriveError.message("Timed out: " + label) }
            try await Task.sleep(for: .milliseconds(20))
        }
    }

    func testRefusedDisconnectLeavesFinderAlone() async throws {
        let model = makeModel()
        try await connect(model)
        try await wait("Finder attempt") { self.opened == 1 && model.finder.registered }
        let refuse = folder.appendingPathComponent("refuse")
        try Data().write(to: refuse)
        await model.disconnect()
        XCTAssertEqual(removals, 0)
        XCTAssertTrue(registered)
        XCTAssertFalse(profileRemoved)
        XCTAssertTrue(revealed.isEmpty)
        XCTAssertEqual(model.status?.ready, true)
        XCTAssertTrue(model.error?.contains("pending changes") == true)
        model.error = nil
        try FileManager.default.removeItem(at: refuse)
        await model.disconnect()
        XCTAssertNil(model.error)
        XCTAssertEqual(removals, 1)
        XCTAssertEqual(revealed.map(\.path), ["/Preserved"])
        XCTAssertTrue(profileRemoved)
        XCTAssertTrue(model.disconnected)
        XCTAssertNil(model.worker)
        XCTAssertNil(model.status)
    }

    func testDisconnectWarnsAboutChangesDriveNeverReceived() async throws {
        let model = makeModel()
        try await connect(model)
        await model.checkUnsentChanges()
        XCTAssertFalse(model.disconnectMessage.contains("may not have reached Drive"))
        unsent = true
        await model.checkUnsentChanges()
        XCTAssertTrue(model.disconnectMessage.contains("Finder may not have reached Drive"))
        // The system never lists new files, so a paused Drive always warns.
        unsent = false
        await model.checkUnsentChanges()
        try writeStatus("ready", paused: true)
        await model.run("refresh", quiet: true)
        XCTAssertEqual(model.status?.paused, true)
        XCTAssertTrue(model.disconnectMessage.contains("Drive is paused"))
        XCTAssertTrue(model.disconnectMessage.contains("will stay on this Mac"))
        await model.stop()
    }

    func testDisconnectRemovesALocationThisLaunchNeverOpened() async throws {
        try writeStatus("restricted")
        let model = makeModel()
        try await connect(model)
        XCTAssertEqual(model.status?.phase, "restricted")
        XCTAssertFalse(model.finder.registered)
        await model.disconnect()
        XCTAssertEqual(opened, 0)
        XCTAssertEqual(removals, 1)
        XCTAssertFalse(registered)
        XCTAssertEqual(revealed.count, 1)
        XCTAssertTrue(profileRemoved)
        XCTAssertTrue(model.disconnected)
    }

    func testProfileStaysUntilFinderRemovesTheLocation() async throws {
        failRemoval = true
        let model = makeModel()
        try await connect(model)
        await model.disconnect()
        XCTAssertEqual(removals, 1)
        XCTAssertFalse(profileRemoved)
        XCTAssertFalse(model.disconnected)
        XCTAssertNotNil(model.offlineError)
        XCTAssertTrue(UserDefaults.standard.bool(forKey: "DriveSignedOut." + id))
        // A later launch has the profile but no session object.
        failRemoval = false
        let next = makeModel()
        await next.retire(enrollment)
        XCTAssertEqual(removals, 2)
        XCTAssertTrue(profileRemoved)
        XCTAssertTrue(next.disconnected)
        XCTAssertFalse(UserDefaults.standard.bool(forKey: "DriveSignedOut." + id))
    }

    func testRestartedHelperGetsItsOwnFinderChannel() async throws {
        let model = makeModel()
        try await connect(model)
        try await wait("Finder attempt") { self.opened == 1 && model.finder.registered }
        await model.run("crash", quiet: true)
        try await wait("helper exit") { model.worker == nil }
        XCTAssertNotNil(model.offlineError)
        XCTAssertNil(model.status)
        XCTAssertFalse(model.finder.registered)
        try await connect(model)
        try await wait("new Finder attempt") { self.opened == 2 && model.finder.registered }
        await model.stop()
        XCTAssertNil(model.status)
        XCTAssertFalse(model.finder.registered)
        try await connect(model)
        try await wait("attempt after a stop") { self.opened == 3 }
        await model.stop()
        XCTAssertEqual(removals, 0)
    }
}
