import DriveKit
import Foundation
import XCTest

final class DriveKitTests: XCTestCase {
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
