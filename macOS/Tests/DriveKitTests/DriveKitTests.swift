import DriveKit
import Foundation
import XCTest

final class DriveKitTests: XCTestCase {
    func testUnlockCanUseAnExistingApprovalWithoutASecondCode() throws {
        let decoder = JSONDecoder()
        let approved = try decoder.decode(Reply.self, from: Data(#"{"unlocked":true}"#.utf8))
        XCTAssertEqual(approved.unlocked, true)
        XCTAssertNil(approved.code)
        XCTAssertNil(approved.fingerprint)
        let payload = #"{"code":"123456","fingerprint":"1234-5678"}"#
        let pairing = try decoder.decode(Reply.self, from: Data(payload.utf8))
        XCTAssertNil(pairing.unlocked)
        XCTAssertEqual(pairing.code, "123456")
        XCTAssertEqual(pairing.fingerprint, "1234-5678")
    }

    func testDeviceRemovalWarningsAlsoDecodeOlderWorkers() throws {
        let decoder = JSONDecoder()
        let legacy = #"{"id":"abc","label":"Phone","clientId":"drive","current":false}"#
        let warned = #"{"id":"abc","label":"Phone","clientId":"drive","current":false,"recoveryUnavailable":true}"#
        XCTAssertNil(try decoder.decode(ConnectedDevice.self, from: Data(legacy.utf8)).removalWarning)
        let device = try decoder.decode(ConnectedDevice.self, from: Data(warned.utf8))
        XCTAssertTrue(device.removalWarning?.contains(device.title) == true)
        XCTAssertFalse(device.removalWarning?.localizedCaseInsensitiveContains("this device") == true)
        XCTAssertNil(try decoder.decode(Reply.self, from: Data("{}".utf8)).recoveryWarning)
        let reply = try decoder.decode(Reply.self, from: Data(#"{"unrecoverable":1}"#.utf8))
        XCTAssertNotNil(reply.recoveryWarning)
        let pending = try decoder.decode(Reply.self, from: Data(#"{"unrotated":1}"#.utf8))
        XCTAssertTrue(pending.recoveryWarning?.contains("syncs") == true)
        let orphaned = try decoder.decode(Reply.self, from: Data(#"{"unrotated":1,"withoutHolder":1}"#.utf8))
        XCTAssertTrue(orphaned.recoveryWarning?.contains("account recovery") == true)
        XCTAssertFalse(orphaned.recoveryWarning?.contains("syncs") == true)
    }

    func testExternalStorageApprovalBindsTheReviewedSpaceAndSource() throws {
        let payload = #"{"publication":{"space_id":"abc","confidentiality":"plaintext","layout":"native","state":"awaiting_approval","import":"Studio","can_activate":true,"head":2},"plan":{"space_id":"abc","name":"Studio","files":3,"folders":1,"bytes":40000000000,"ticket":"snapshot"}}"#
        let decoder = JSONDecoder()
        let reply = try decoder.decode(Reply.self, from: Data(payload.utf8))
        let status = try XCTUnwrap(reply.publication)
        let plan = try XCTUnwrap(reply.plan)
        XCTAssertEqual(status.label, "Review import")
        XCTAssertTrue(status.canApprove)
        XCTAssertThrowsError(try status.approvalFields(root: Item.root, plan: nil))
        let fields = try status.approvalFields(root: Item.root, plan: plan)
        XCTAssertEqual(fields["space"] as? String, "abc")
        XCTAssertEqual(fields["node"] as? String, Item.root)
        let encoded = try JSONSerialization.data(withJSONObject: XCTUnwrap(fields["plan"]))
        XCTAssertEqual(try decoder.decode(NativeImport.self, from: encoded), plan)
        for (find, replace) in [("abc","def"), ("Studio","Another"), ("plaintext","e2ee"), ("true","false"), ("awaiting_approval","pending")] {
            let altered = payload.replacingOccurrences(of: find, with: replace)
            let other = try decoder.decode(Reply.self, from: Data(altered.utf8))
            let denied = try XCTUnwrap(other.publication)
            XCTAssertThrowsError(try denied.approvalFields(root: Item.root, plan: plan))
        }
        let old = try decoder.decode(Reply.self, from: Data("{}".utf8))
        XCTAssertNil(old.publication)
    }

    @MainActor
    func testImportReviewReportsProgressAndSurvivesInterruptions() async throws {
        func reply(_ state: String, _ extra: String = "") throws -> Reply {
            let payload = #"{"review":{"space_id":"abc","name":"Studio","id":"run","state":"\#(state)","files":3,"folders":1,"bytes":40,"skipped":[{"name":"@eaDir","count":2}],"elapsed_ms":9\#(extra)}}"#
            return try JSONDecoder().decode(Reply.self, from: Data(payload.utf8))
        }
        let plan = #","plan":{"space_id":"abc","name":"Studio","files":3,"folders":1,"bytes":40,"ticket":"snapshot"}"#
        var replies = [try reply("running"), nil, try reply("interrupted"), try reply("ready", plan)]
        var actions: [String?] = []
        var states: [NativeReview.Phase] = []
        let result = try await NativeReview.follow(
            root: Item.root, space: "abc", source: "Studio", restart: true,
            call: { action, fields in
                XCTAssertEqual(action, "importReview")
                actions.append((fields["command"] as? [String: String])?["action"])
                guard let next = replies.removeFirst() else { throw DriveError.closed }
                return next
            }, progress: { states.append($0.state); XCTAssertTrue($0.leftOut?.contains("@eaDir (2)") == true) })
        XCTAssertEqual(result.files, 3)
        XCTAssertEqual(actions, ["restart", nil, nil, "start"])
        XCTAssertEqual(states, [.running, .interrupted, .ready])
        let failed = try reply("failed", #","reason":"No access""#)
        do {
            _ = try await NativeReview.follow(root: Item.root, space: "abc", source: "Studio", restart: false,
                                              call: { _, _ in failed }, progress: { _ in })
            XCTFail("A failed check has no plan")
        } catch { XCTAssertEqual(error.localizedDescription, "No access") }
    }

    func testRecoveryFileMatchesNumberedGroupsOnScreen() throws {
        let key = (["FSMK1"] + (1...15).map { String(format: "%04d", $0) }).joined(separator: "-")
        let recovery = try XCTUnwrap(RecoverySheet(text: key, challenge: [2, 16]))
        XCTAssertNil(RecoverySheet(text: key, challenge: [1, 16]))
        XCTAssertNil(RecoverySheet(text: key, challenge: [3, 3]))
        XCTAssertNil(RecoverySheet(text: "missing", challenge: [2, 16]))
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: url) }
        for _ in 1...2 {
            try recovery.save(to: url)
            let contents = try String(contentsOf: url, encoding: .utf8)
            XCTAssertTrue(contents.hasPrefix(key + "\n"))
            XCTAssertTrue(contents.contains("Group 1   FSMK1\nGroup 2   0001\n"))
            XCTAssertTrue(contents.hasSuffix("Group 16  0015\n"))
            let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
            XCTAssertEqual(attributes[.posixPermissions] as? Int, 0o600)
        }
    }

    func testServiceHandshakeAloneDoesNotEnableFinder() {
        var state = FinderDomain.State()
        XCTAssertFalse(state.registered)
        state.userEnabled = false
        state.channelReady = true
        XCTAssertTrue(state.registered)
        XCTAssertTrue(state.needsApproval)
        XCTAssertFalse(state.connected)
        state.userEnabled = true
        XCTAssertTrue(state.connected)
        state.userEnabled = nil
        XCTAssertFalse(state.connected)
        XCTAssertFalse(state.needsApproval)
    }

    func testSelectionModesAndStableIdentity() throws {
        var selection = Selection()
        XCTAssertTrue(selection.includes("future"))
        selection.keep("a", false)
        XCTAssertFalse(selection.includes("a"))
        selection.keep("a", true)
        XCTAssertTrue(selection.exceptions.isEmpty)
        selection = Selection(all: false)
        selection.keep("b", true)
        XCTAssertTrue(selection.includes("b"))
        XCTAssertFalse(selection.includes("future"))
        XCTAssertEqual(try JSONDecoder().decode(Selection.self, from: JSONEncoder().encode(selection)), selection)
    }

    func testLibrarySearchAndMoves() throws {
        let json = #"""
        [
          {"id":"f","top":"f","parent":"00000000000000000000000000000000","path":"Books","kind":"folder","size":0,"conflict":false,"starred":false,"local":true,"selected":true,"available":true},
          {"id":"n","top":"f","parent":"f","path":"Books/L'été.pdf","kind":"file","size":1048576,"conflict":false,"starred":true,"local":true,"selected":true,"available":true}
        ]
        """#
        let library = Library(try JSONDecoder().decode([Item].self, from: Data(json.utf8)))
        XCTAssertEqual(library.contents().map(\.id), ["f"])
        XCTAssertEqual(library.contents("f").map(\.name), ["L'été.pdf"])
        XCTAssertEqual(library.parents(of: "n").map(\.id), ["f", "n"])
        XCTAssertEqual(library.search("ete").map(\.id), ["n"])
        XCTAssertEqual(library.roots.count, 1)
        XCTAssertEqual(library.starred(matching: "").map(\.id), ["n"])
        XCTAssertEqual(library.starred(matching: "ete").map(\.id), ["n"])
        XCTAssertTrue(library.starred(matching: "Books").isEmpty)
    }

    func testMoveChoicesRespectAncestorIdentityAndSpace() throws {
        func folder(_ id: String, parent: String = Item.root, share: String? = nil,
                    readOnly: Bool = false, available: Bool = true) throws -> Item {
            var fields: [String: Any] = [
                "id": id, "top": id, "parent": parent, "path": id, "kind": "folder", "size": 0,
                "conflict": false, "local": false, "starred": false, "selected": false,
                "available": available, "readOnly": readOnly
            ]
            fields["share"] = share
            return try JSONDecoder().decode(Item.self, from: JSONSerialization.data(withJSONObject: fields))
        }
        let source = try folder("Photos")
        let root = try folder("Team", share: "Team")
        let sub = try folder("Launch", parent: "Team", share: "Team")
        let library = try Library([source, folder("Child", parent: "Photos"), folder("Nested", parent: "Child"),
                                   folder("Album"), folder("Old", readOnly: true),
                                   folder("Unavailable", available: false), root, sub])
        XCTAssertEqual(library.destinations(for: source).map(\.id), ["Album"])
        XCTAssertTrue(library.destinations(for: source, matching: "Team").isEmpty)
        XCTAssertTrue(library.destinations(for: root).isEmpty)
        XCTAssertEqual(library.destinations(for: sub).map(\.id), ["Team"])
    }

    func testFinderPathsAndCopies() throws {
        let files = FileManager.default
        let base = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let folder = base.appendingPathComponent("Drive")
        try files.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? files.removeItem(at: base) }
        let source = base.appendingPathComponent("Letters.txt")
        try Data("first".utf8).write(to: source)
        let file = try FinderFiles.copy(source, into: folder)
        XCTAssertEqual(try FinderFiles.existing("Letters.txt", under: folder).path, file.path)
        try Data("second".utf8).write(to: source)
        XCTAssertThrowsError(try FinderFiles.copy(source, into: folder))
        XCTAssertEqual(try String(contentsOf: file, encoding: .utf8), "first")
        try files.createSymbolicLink(at: folder.appendingPathComponent("Link"), withDestinationURL: base)
        for path in ["Link/Letters.txt", "/Letters.txt", "../Letters.txt", "", ".drive-local/identity"] {
            XCTAssertThrowsError(try FinderFiles.existing(path, under: folder))
        }
        XCTAssertEqual(try files.contentsOfDirectory(atPath: folder.path).sorted(), ["Letters.txt", "Link"])
    }

    @MainActor
    func testFolderNotifications() async throws {
        let files = FileManager.default
        let folder = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try files.createDirectory(at: folder, withIntermediateDirectories: false)
        defer { try? files.removeItem(at: folder) }
        let changed = expectation(description: "FSEvents delivered a real write")
        changed.assertForOverFulfill = false
        let watch = try FolderWatch(root: folder) { changed.fulfill() }
        try Data("Hello".utf8).write(to: folder.appendingPathComponent("Notes.txt"))
        await fulfillment(of: [changed], timeout: 12)
        withExtendedLifetime(watch) {}
    }

    @MainActor
    func testWorkerProtocol() async throws {
        guard let path = ProcessInfo.processInfo.environment["DRIVE_DESKTOP_BIN"] else {
            throw XCTSkip("Set DRIVE_DESKTOP_BIN to run the compiled worker.")
        }
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: folder) }
        let worker = try Worker(executable: URL(fileURLWithPath: path), directory: folder)
        var phase: String?
        worker.receive = { if case .status(let status) = $0 { phase = status.phase } }
        do {
            try await worker.call("unlock", ["key": Data(repeating: 7, count: 32).hexadecimal, "label": "Test Mac"])
            XCTAssertEqual(phase, "server")
            do {
                try await worker.call("inspect", ["drive": "https://example.com/bad-path"])
                XCTFail("Invalid server was accepted")
            } catch { XCTAssertTrue(error.localizedDescription.contains("address")) }
            XCTAssertEqual(phase, "server")
        } catch {
            await worker.waitForExit()
            throw error
        }
        await worker.waitForExit()
    }
}

/// Wakes on demand and can report more time than was asked for, like a
/// continuous clock after the process was suspended.
private final class ManualClock: Clock, @unchecked Sendable {
    struct Instant: InstantProtocol {
        let offset: Duration
        func advanced(by duration: Duration) -> Instant { Instant(offset: offset + duration) }
        func duration(to other: Instant) -> Duration { other.offset - offset }
        static func < (lhs: Instant, rhs: Instant) -> Bool { lhs.offset < rhs.offset }
    }
    private let lock = NSLock()
    private var time = Duration.zero
    private var oversleep: [Duration]
    private var count = 0
    init(oversleep: [Duration] = []) { self.oversleep = oversleep }
    var now: Instant { lock.withLock { Instant(offset: time) } }
    var minimumResolution: Duration { .zero }
    var sleeps: Int { lock.withLock { count } }
    func sleep(until deadline: Instant, tolerance: Duration?) async throws {
        try Task.checkCancellation()
        lock.withLock {
            time = deadline.offset + (oversleep.isEmpty ? .zero : oversleep.removeFirst())
            count += 1
        }
    }
}

extension DriveKitTests {
    func testReplyDeadlineIgnoresTimeSpentSuspended() async throws {
        let awake = ManualClock()
        try await ActiveTime.wait(.seconds(90), clock: awake)
        XCTAssertEqual(awake.now.offset, .seconds(90))
        // Two minutes asleep during one tick must not use up the limit.
        let suspended = ManualClock(oversleep: [.zero, .seconds(120)])
        try await ActiveTime.wait(.seconds(90), clock: suspended)
        XCTAssertEqual(suspended.sleeps, awake.sleeps + 1)
        XCTAssertEqual(suspended.now.offset, .seconds(215))
        let late = ManualClock(oversleep: Array(repeating: .milliseconds(200), count: 18))
        try await ActiveTime.wait(.seconds(90), clock: late)
        XCTAssertEqual(late.sleeps, awake.sleeps)
    }

    private func note() throws -> Item {
        let json = #"""
        {"id":"n","top":"n","parent":"00000000000000000000000000000000","path":"Notes.txt","kind":"document","size":5,"version":"1",
         "conflict":false,"starred":false,"local":false,"selected":false,"available":true}
        """#
        return try JSONDecoder().decode(Item.self, from: Data(json.utf8))
    }

    func testUnsavedTextSurvivesTheEndOfASession() throws {
        var draft = TextDraft(item: try note(), version: "1", token: "first", text: "Hello")
        XCTAssertFalse(draft.edited)
        XCTAssertNil(TextDraft.surviving(draft))
        XCTAssertNil(TextDraft.surviving(nil))
        draft.text = "Hello, world"
        var kept = try XCTUnwrap(TextDraft.surviving(draft))
        XCTAssertEqual(kept.text, "Hello, world")
        XCTAssertTrue(kept.edited)
        XCTAssertFalse(kept.attached)
        kept.text += "!"
        kept.attach(token: "second", contents: "Hello", version: "1")
        XCTAssertEqual(kept.token, "second")
        XCTAssertEqual(kept.text, "Hello, world!")
        XCTAssertTrue(kept.edited)
        kept.saved()
        XCTAssertFalse(kept.edited)
    }

    func testUnsavedTextNeverReplacesAnEditMadeWhileSignedOut() throws {
        var draft = TextDraft(item: try note(), version: "1", token: "first", text: "Hello")
        draft.text = "Mine"
        var kept = try XCTUnwrap(TextDraft.surviving(draft))
        kept.attach(token: "second", contents: "Theirs", version: "2")
        XCTAssertFalse(kept.attached)
        XCTAssertTrue(kept.replaced)
        XCTAssertEqual(kept.text, "Mine")
        XCTAssertTrue(kept.edited)
        // The original text can come back, for example from version history.
        kept.attach(token: "third", contents: "Hello", version: "3")
        XCTAssertTrue(kept.attached)
        XCTAssertFalse(kept.replaced)
        // The save went through but its reply was lost with the session.
        var sent = try XCTUnwrap(TextDraft.surviving(draft))
        sent.attach(token: "fourth", contents: "Mine", version: "2")
        XCTAssertTrue(sent.attached)
        XCTAssertFalse(sent.edited)
    }

    func testOnlyUnfinishedSetupIsCleared() throws {
        let files = FileManager.default
        let base = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? files.removeItem(at: base) }
        let folder = base.appendingPathComponent("Offline")
        let marker = folder.appendingPathComponent(".drive-local")
        let recovered = marker.appendingPathComponent("Recovered")
        XCTAssertFalse(try UnfinishedFolder.remove(folder))
        try files.createDirectory(at: recovered, withIntermediateDirectories: true)
        try Data("marker".utf8).write(to: marker.appendingPathComponent("identity"))
        for extra in [folder.appendingPathComponent("Letters.txt"), marker.appendingPathComponent("Transfer"),
                      recovered.appendingPathComponent("Letters.txt")] {
            try Data("Keep".utf8).write(to: extra)
            XCTAssertFalse(try UnfinishedFolder.remove(folder))
            XCTAssertTrue(files.fileExists(atPath: extra.path))
            try files.removeItem(at: extra)
        }
        XCTAssertTrue(try UnfinishedFolder.remove(folder))
        XCTAssertFalse(files.fileExists(atPath: folder.path))
        try files.createSymbolicLink(at: folder, withDestinationURL: base)
        XCTAssertFalse(try UnfinishedFolder.remove(folder))
    }

    func testRecoveredFilesShowTheirOriginalNamesNewestFirst() throws {
        let files = FileManager.default
        let folder = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        XCTAssertEqual(try RecoveredFile.list(in: folder), [])
        try files.createDirectory(at: folder.appendingPathComponent("0123456789ab Photos"), withIntermediateDirectories: true)
        defer { try? files.removeItem(at: folder) }
        for (name, age) in [("a1b2c3d4e5f6 My notes.txt", 10.0), ("partial-0123", 20), ("Two words", 30), (".DS_Store", 0)] {
            let url = folder.appendingPathComponent(name)
            try Data("Keep".utf8).write(to: url)
            try files.setAttributes([.modificationDate: Date(timeIntervalSinceNow: -age)], ofItemAtPath: url.path)
        }
        let rows = try RecoveredFile.list(in: folder)
        XCTAssertEqual(rows.map(\.name), ["Photos", "My notes.txt", "partial-0123", "Two words"])
        XCTAssertEqual(rows.map(\.folder), [true, false, false, false])
        XCTAssertEqual(rows[1].size, 4)
        XCTAssertEqual(try RecoveredFile.list(in: folder, top: false)[1].name, "a1b2c3d4e5f6 My notes.txt")
        // One file the system can't describe must not hide the others.
        let partial = try RecoveredFile.list(in: folder) { url in
            guard !url.lastPathComponent.hasSuffix("My notes.txt") else { throw CocoaError(.fileReadCorruptFile) }
            return try url.resourceValues(forKeys: RecoveredFile.keys)
        }
        XCTAssertEqual(partial.map(\.name), ["Photos", "partial-0123", "Two words", "My notes.txt"])
        XCTAssertNil(partial.last?.size)
    }

    func testAnUnreadableRecoveryFolderIsNotEmpty() throws {
        let files = FileManager.default
        let folder = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        XCTAssertEqual(RecoveredFiles.check(folder), .empty)
        try files.createDirectory(at: folder, withIntermediateDirectories: false)
        defer {
            try? files.setAttributes([.posixPermissions: 0o700], ofItemAtPath: folder.path)
            try? files.removeItem(at: folder)
        }
        XCTAssertEqual(RecoveredFiles.check(folder), .empty)
        try Data("Keep".utf8).write(to: folder.appendingPathComponent("a1b2c3d4e5f6 Plan.md"))
        XCTAssertEqual(RecoveredFiles.check(folder), .present)
        try files.setAttributes([.posixPermissions: 0], ofItemAtPath: folder.path)
        XCTAssertThrowsError(try RecoveredFile.list(in: folder))
        XCTAssertEqual(RecoveredFiles.check(folder), .unreadable)
    }

    @MainActor
    func testSavingACopyMayTakeLongerThanTheReplyLimit() async throws {
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: folder) }
        let script = folder.appendingPathComponent("helper")
        try Data((#"""
        #!/bin/sh
        while IFS= read -r line; do
            id=${line##*'"id":'}
            id=${id%%[!0-9]*}
            case "$line" in
                *'"action":"cancelUpload"'* | *'"action":"disconnect"'*)
                    sleep 1
                    printf '{"id":%s,"result":{}}\n' "$id" ;;
            esac
        done
        """# + "\n").utf8).write(to: script)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: script.path)
        let worker = try Worker(executable: script, directory: folder)
        worker.replyLimit = .milliseconds(200)
        try await worker.call("cancelUpload", ["intent": 1])
        try await worker.call("disconnect")
        do {
            try await worker.call("refresh")
            XCTFail("A command without an answer never ended")
        } catch { XCTAssertTrue(error.localizedDescription.contains("answered")) }
        await worker.waitForExit()
    }

    func testCancellingNamesWhatHappensToTheContents() throws {
        let decoder = JSONDecoder()
        let row = #"{"id":4,"name":"Plan.md","state":"blocked","blocked":"quota_exceeded","bytes":9,"time":1,"cancellable":true"#
        let upload = try decoder.decode(PendingChange.self, from: Data((row + "}").utf8))
        XCTAssertEqual(upload.cancelTitle, "Cancel upload")
        XCTAssertTrue(upload.cancelMessage.contains("later changes"))
        let stuck = try decoder.decode(PendingChange.self, from: Data((row + #","recovery":true}"#).utf8))
        XCTAssertEqual(stuck.cancelTitle, "Recover and remove")
        for change in [upload, stuck] {
            XCTAssertTrue(change.cancelMessage.contains("Plan.md"))
            XCTAssertTrue(change.cancelMessage.contains("Recovered Files"))
        }
    }

    func testConfirmedReplacementWaitsForTheWholeDownload() throws {
        let files = FileManager.default
        let base = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try files.createDirectory(at: base, withIntermediateDirectories: false)
        defer { try? files.removeItem(at: base) }
        let target = base.appendingPathComponent("Report.pdf")
        let fresh = try SavedCopy(target)
        XCTAssertEqual(fresh.download, target)
        try Data("old".utf8).write(to: target)

        let failed = try SavedCopy(target)
        XCTAssertNotEqual(failed.download, target)
        XCTAssertFalse(files.fileExists(atPath: failed.download.path))
        failed.discard()
        XCTAssertEqual(try String(contentsOf: target, encoding: .utf8), "old")

        let copy = try SavedCopy(target)
        try Data("new".utf8).write(to: copy.download)
        XCTAssertEqual(try String(contentsOf: target, encoding: .utf8), "old")
        try copy.commit()
        copy.discard()
        XCTAssertEqual(try String(contentsOf: target, encoding: .utf8), "new")
        XCTAssertFalse(files.fileExists(atPath: copy.download.deletingLastPathComponent().path))
        XCTAssertThrowsError(try SavedCopy(target, protecting: base))
        XCTAssertThrowsError(try SavedCopy(base))
    }
}
