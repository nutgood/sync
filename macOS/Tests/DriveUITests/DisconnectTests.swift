import DriveKit
@testable import DriveProvider
@testable import DriveUI
import FileProvider
import FinderKit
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
    private var link: ProviderLink?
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
            *'"action":"finder"'*)
                (
                    touch saving
                    while [ ! -e release ]; do sleep 0.05; done
                    printf '{"id":%s,"result":{"finder":%s}}\n' "$id" "$(cat answer)"
                ) &
                continue ;;
            *'"action":"disconnect"'*)
                if [ -e refuse ]; then
                    printf '{"id":%s,"error":"Wait for pending changes to finish before disconnecting."}\n' "$id"
                    continue
                fi
                if [ -e held ]; then
                    case "$line" in
                        *'"discard":true'*) ;;
                        *)
                            printf '{"id":%s,"result":{"held":%s}}\n' "$id" "$(cat held)"
                            continue ;;
                    esac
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

    private func writeStatus(_ phase: String, paused: Bool = false, to name: String = "status",
                             adding extra: [String: Any] = [:]) throws {
        let fields: [String: Any] = [
            "event": "status", "phase": phase, "state": "synced", "label": "Mac", "unverified": false, "local": true,
            "hasProfile": true, "busy": false, "paused": paused, "askBeforeDelete": false, "realtime": true,
            "online": true, "uploadRate": 0, "downloadRate": 0, "pendingBytes": 0, "verified": 0, "pending": 0,
            "issues": [String](), "queue": [String](),
        ]
        let line = try JSONSerialization.data(withJSONObject: fields.merging(extra) { $1 }) + Data([10])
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
                guard let link = self.link else { throw NSFileProviderError(.serverUnreachable) }
                let connection = NSXPCConnection(listenerEndpoint: try link.makeListenerEndpoint())
                return FinderSystem.Channel(manager: nil, connection: connection)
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

    /// Connect the extension's side and leave one save waiting for the helper.
    private func beginSave(_ model: DriveModel) async throws -> Task<ProviderItem, Error> {
        let link = ProviderLink(id)
        self.link = link
        try await connect(model)
        try await wait("Finder") { model.finder.connected }
        let node = String(repeating: "a", count: 32)
        let answer = #"{"item":{"id":"\#(node)","parent":"\#(FinderWire.root)","name":"Plan.md","folder":false,"size":4,"#
            + #""version":"v2","metadata":"m","pinned":false,"readOnly":false},"refetch":false}"#
        try Data(answer.utf8).write(to: folder.appendingPathComponent("answer"))
        let edited = folder.appendingPathComponent("edited")
        try Data("Plan".utf8).write(to: edited)
        var query = FinderQuery("write", node: node)
        query.version = "v1"
        let save = Task { [query] in
            try await ProviderFiles.save(query, from: edited, link: link, progress: Progress(totalUnitCount: 1))
        }
        try await wait("save") { FileManager.default.fileExists(atPath: self.folder.appendingPathComponent("saving").path) }
        return save
    }

    private func release() throws { try Data().write(to: folder.appendingPathComponent("release")) }

    func testARunningSaveAnswersAfterTheSessionEnds() async throws {
        let model = makeModel()
        let save = try await beginSave(model)
        let link = try XCTUnwrap(link)
        defer { link.invalidate() }
        try writeStatus("login")
        model.send("refresh")
        try await wait("login") { model.status?.phase == "login" }
        XCTAssertFalse(model.finder.connected)
        do {
            _ = try await link.request(FinderQuery("anchor"))
            XCTFail("A request was accepted without a session")
        } catch { XCTAssertEqual((error as? NSFileProviderError)?.code, .serverUnreachable) }
        // Signing in again must not cut off the old channel either.
        try writeStatus("ready")
        model.send("refresh")
        try await wait("ready") { model.status?.ready == true }
        try await Task.sleep(for: .milliseconds(200))
        XCTAssertEqual(opened, 1)
        try release()
        let saved = try await save.value
        XCTAssertEqual(saved.record.version, "v2")
        try await wait("second channel") { model.finder.connected }
        XCTAssertEqual(opened, 2)
        await model.stop()
    }

    func testARunningSaveAnswersBeforeDriveQuits() async throws {
        let model = makeModel()
        let save = try await beginSave(model)
        defer { link?.invalidate() }
        let quit = Task { await model.stop() }
        try await wait("closed session") { !model.finder.connected }
        XCTAssertNotNil(model.worker)
        try release()
        let saved = try await save.value
        XCTAssertEqual(saved.record.version, "v2")
        await quit.value
        XCTAssertNil(model.worker)
    }

    func testASaveThatNeverAnswersCannotHoldUpQuitting() async throws {
        let worker = try Worker(executable: folder.appendingPathComponent("helper"), directory: folder)
        let host = FinderHost(worker)
        let answered = expectation(description: "The save got an answer")
        var query = FinderQuery("move", node: String(repeating: "a", count: 32))
        query.name = "Plan.md"
        host.perform(UUID().uuidString, request: try JSONEncoder().encode(query), file: nil) { _ in answered.fulfill() }
        XCTAssertTrue(host.saving)
        let start = ContinuousClock.now
        await host.finish(within: .milliseconds(200))
        XCTAssertLessThan(ContinuousClock.now - start, .seconds(3))
        try Data(#"{"fault":"cancelled"}"#.utf8).write(to: folder.appendingPathComponent("answer"))
        try release()
        await fulfillment(of: [answered], timeout: 5)
        try await wait("finished save") { !host.saving }
        await worker.waitForExit()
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

    func testEveryStepThatStopsSyncingWarnsAboutMissedChanges() async throws {
        let model = makeModel()
        try await connect(model)
        XCTAssertFalse(model.finderRemovalMessage.contains("may not have reached Drive"))
        unsent = true
        await model.checkUnsentChanges()
        XCTAssertTrue(model.finderRemovalMessage.contains("Finder may not have reached Drive"))
        XCTAssertTrue(model.finderRemovalMessage.contains("keep downloaded files"))
        unsent = false
        await model.checkUnsentChanges()
        try writeStatus("ready", paused: true)
        await model.run("refresh", quiet: true)
        XCTAssertTrue(model.finderRemovalMessage.contains("Drive is paused"))
        // The system can't tell what it missed since the session ended.
        for (phase, hint) in [("login", "sign in again"), ("removed", "lost access"), ("restricted", "lost access")] {
            try writeStatus(phase, adding: ["unsaved": 1])
            await model.run("refresh", quiet: true)
            XCTAssertEqual(model.status?.phase, phase)
            XCTAssertTrue(model.disconnectMessage.contains(hint), phase)
            XCTAssertTrue(model.disconnectMessage.contains("may not have reached Drive"), phase)
            XCTAssertTrue(model.disconnectMessage.contains("1 change hasn’t reached Drive"), phase)
        }
        await model.stop()
    }

    func testOfflineDisconnectWarnsEvenWithoutEnumeratedEdits() async throws {
        try writeStatus("ready", adding: ["online": false])
        let model = makeModel()
        try await connect(model)
        await model.checkUnsentChanges()
        XCTAssertFalse(model.unsentChanges)
        for warning in [model.disconnectMessage, model.finderRemovalMessage] {
            XCTAssertTrue(warning.contains("Drive is offline"))
            XCTAssertTrue(warning.contains("may not have reached Drive"))
        }
        await model.stop()
    }

    func testRecoveredCopiesInLinkedLocationsStayReachableAfterRemoval() async throws {
        func location(_ name: String, external: Bool) throws -> ([String: Any], URL) {
            let root = folder.appendingPathComponent(name, isDirectory: true)
            let marker = String(repeating: "a", count: 48)
            let dir = external ? ".drive-local-" + marker.prefix(12) : ".drive-local"
            let storage = root.appendingPathComponent(dir, isDirectory: true)
            let recovered = storage.appendingPathComponent("Recovered", isDirectory: true)
            try FileManager.default.createDirectory(at: recovered, withIntermediateDirectories: true)
            try Data(marker.utf8).write(to: storage.appendingPathComponent("identity"))
            let info = try FileManager.default.attributesOfItem(atPath: root.path)
            let inode = try XCTUnwrap(info[.systemFileNumber] as? NSNumber)
            return (["path": root.path, "marker": marker, "inode": inode, "external": external], recovered)
        }
        let (main, first) = try location("Drive", external: false)
        let (linked, second) = try location("Project", external: true)
        let locations: [[String: Any]] = [["id": "link", "name": "Project", "paused": false, "binding": linked]]
        try Data("work".utf8).write(to: second.appendingPathComponent("work.txt"))
        try writeStatus("removed", adding: ["binding": main, "locations": locations])
        let model = makeModel()
        var opened: [String] = []
        model.openFolder = { opened.append($0.path); return true }
        try await connect(model)
        XCTAssertTrue(model.hasRecoveryFolders)
        XCTAssertTrue(model.disconnectMessage.contains("Show Recovered Files"))
        model.showFolder(recovered: true)
        XCTAssertEqual(opened, [second.path])
        XCTAssertNil(model.error)

        try Data("other".utf8).write(to: first.appendingPathComponent("other.txt"))
        opened = []
        model.showFolder(recovered: true)
        XCTAssertEqual(opened, [first.path, second.path])

        try writeStatus("login", adding: ["locations": locations])
        await model.run("refresh", quiet: true)
        XCTAssertTrue(model.hasRecoveryFolders)
        opened = []
        model.showFolder(recovered: true)
        XCTAssertEqual(opened, [second.path])
        await model.stop()
    }

    func testAnUnreadableRecoveryFolderStillWarns() async throws {
        let model = makeModel()
        try await connect(model)
        XCTAssertFalse(model.disconnectMessage.contains("Recovered Files"))
        let missing: [String: Any] = ["path": folder.appendingPathComponent("Missing").path, "inode": 1,
                                      "marker": String(repeating: "a", count: 48)]
        try writeStatus("ready", adding: ["binding": missing])
        await model.run("refresh", quiet: true)
        XCTAssertTrue(model.disconnectMessage.contains("couldn’t check Recovered Files"))
        await model.stop()
    }

    func testDisconnectKeepsTheAccountUntilItsChangesAreSafe() async throws {
        try writeStatus("removed", adding: ["unsaved": 2])
        let model = makeModel()
        try await connect(model)
        let held = folder.appendingPathComponent("held")
        try Data(#"{"saved":2,"failed":0,"reason":null}"#.utf8).write(to: held)
        let first = await model.disconnect()
        XCTAssertEqual(first?.saved, 2)
        XCTAssertEqual(first?.incomplete, false)
        XCTAssertTrue(first?.message.contains("2 unsent changes") == true)
        // Losing something always takes a second, explicit decision.
        try Data(#"{"saved":1,"failed":1,"reason":"The disk is full."}"#.utf8).write(to: held)
        let second = await model.disconnect()
        XCTAssertEqual(second?.incomplete, true)
        XCTAssertTrue(second?.message.contains("you lose them") == true)
        XCTAssertTrue(second?.message.contains("The disk is full.") == true)
        XCTAssertNil(model.error)
        XCTAssertEqual(removals, 0)
        XCTAssertFalse(profileRemoved)
        XCTAssertFalse(model.disconnecting)
        XCTAssertNotNil(model.worker)
        let last = await model.disconnect(discard: true)
        XCTAssertNil(last)
        XCTAssertEqual(removals, 1)
        XCTAssertTrue(profileRemoved)
        XCTAssertTrue(model.disconnected)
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
