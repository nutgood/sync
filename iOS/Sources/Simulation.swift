#if DRIVE_TEST && targetEnvironment(simulator)
import Foundation

/// Built only by the simulator test configuration. The harness writes one
/// disposable fixture to this app's sandbox. No credentials in launch args.
@MainActor enum Simulation {
    private struct Fixture: Decodable {
        var drive, user, password, recovery: String
    }
    private enum Failure: Error { case check }
    private static let cache = URL.cachesDirectory
    private static let fm = FileManager.default
    private static var stage = "startup"

    static func exercise(_ app: DriveStore) async {
        guard ProcessInfo.processInfo.environment["DRIVE_SIMULATION"] == "1" else { return }
        do {
            if let error = app.startError { throw DriveError.message(error) }
            let test = cache.appendingPathComponent("loopback.json")
            if fm.fileExists(atPath: test.path) {
                let input = try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: test))
                try fm.removeItem(at: test)
                guard let site = URL(string: input.drive), site.scheme == "http",
                      site.host == "127.0.0.1", site.port != nil else { throw Failure.check }
                try await first(app, input)
                try record("restart")
            } else {
                try await relaunch(app)
                try record("done")
            }
        } catch {
            let detail = (error as? DriveError)?.localizedDescription ?? app.startError ?? "Check failed"
            let safe = detail.replacingOccurrences(of: "\n", with: " ").prefix(170)
            let state = app.status.map { $0.phase + " " + $0.state } ?? "no session"
            try? record("failed \(stage) \(state) \(safe)")
        }
    }

    private static func record(_ line: String) throws {
        try Data(line.utf8).write(to: cache.appendingPathComponent("progress"), options: .atomic)
    }

    private static func wait(_ label: String, until ready: () -> Bool) async throws {
        stage = label
        for _ in 0..<350 {
            if ready() { return }
            try await Task.sleep(for: .milliseconds(100))
        }
        throw Failure.check
    }

    private static func shot(_ name: String) async throws {
        stage = name
        try await Task.sleep(for: .milliseconds(850))
        try record("capture " + name)
        let saved = cache.appendingPathComponent("captured-" + name)
        try await wait(name) { fm.fileExists(atPath: saved.path) }
    }

    private static func first(_ app: DriveStore, _ f: Fixture) async throws {
        try await wait("welcome") { app.status?.phase == "server" }
        try await shot("welcome")
        stage = "inspect"
        _ = try await app.request("inspect", ["drive": f.drive])
        stage = "login"
        _ = try await app.request("password", ["username": f.user, "password": f.password])
        try await wait("enroll") { app.status?.phase == "device" }
        stage = "recover"
        _ = try await app.request("recover", ["key": f.recovery])
        try await wait("browse") {
            app.status?.ready == true && app.library.items.contains { $0.path == "Shared project/Research/Launch plan.txt" }
        }
        func item(_ path: String) throws -> Item {
            guard let row = app.library.items.first(where: { $0.path == path }) else { throw Failure.check }
            return row
        }
        let design = try item("Design")
        let research = try item("Shared project/Research")
        let launch = try item("Shared project/Research/Launch plan.txt")
        guard research.folder, launch.document else { throw Failure.check }
        try await wait("first sync") { app.status?.state == "synced" }
        stage = "star"
        _ = try await app.request("star", ["node": design.id, "on": true])
        _ = try await app.request("star", ["node": launch.id, "on": true])
        try await wait("favorite") { app.library.byID[launch.id]?.starred == true }
        app.trails[.files] = [research.parent, research.id]
        try await shot("nested")
        stage = "download"
        let note = try await app.fetch(launch)
        guard try String(contentsOf: note.url, encoding: .utf8) == "Book studio" else { throw Failure.check }
        stage = "document"
        guard let revision = launch.version else { throw Failure.check }
        let draft = try await app.request("openText", ["node": launch.id, "version": revision])
        guard let token = draft.token, draft.text == "Book studio" else { throw Failure.check }
        _ = try await app.request("saveText", ["node": launch.id, "token": token, "text": "Book studio on Friday"])
        try await wait("document save") { app.library.byID[launch.id]?.version != revision }
        app.trails[.files] = []
        try await wait("settled") { app.status?.state == "synced" }
        stage = "pin"
        let pin = Selection(all: false, exceptions: [design.id])
        _ = try await app.request("select", ["selection": pin])
        try await wait("pin") { (try? item("Design/Instructions.txt").local) == true && app.status?.state == "synced" }
        for (name, parent, contents) in [("Survey.txt", Item.root, "Recorded on the phone"),
                                        ("Colors.txt", design.id, "Cobalt and sky")] {
            stage = "upload"
            let source = try PreparedFile(name: name)
            try Data(contents.utf8).write(to: source.url)
            await app.upload([source.url], to: parent)
            if let error = app.error { throw DriveError.message(error) }
            try await wait("publish") {
                app.library.items.contains { $0.name == name && $0.parent == parent } && app.status?.state == "synced"
            }
        }
        try await wait("mirror") { (try? item("Design/Colors.txt").local) == true }
        try await shot("files")
        app.area = .starred
        try await shot("starred")
        app.area = .offline
        app.trails[.offline] = [design.id]
        try await shot("offline")
        app.area = .activity
        try await wait("history") { app.activity.contains { $0.path == "Survey.txt" && $0.kind == "upload" } }
        try await shot("activity")
        app.area = .settings
        try await shot("account")
    }

    private static func relaunch(_ app: DriveStore) async throws {
        try await wait("resume") {
            app.status?.ready == true && app.library.items.contains { $0.path == "Design/Colors.txt" && $0.local }
        }
        stage = "offline"
        guard let item = app.library.items.first(where: { $0.path == "Design/Colors.txt" }) else { throw Failure.check }
        _ = try await app.request("pause", ["on": true])
        let copy = try await app.fetch(item)
        guard try String(contentsOf: copy.url, encoding: .utf8) == "Cobalt and sky" else { throw Failure.check }
        _ = try await app.request("pause", ["on": false])
        try await wait("resync") { app.status?.state == "synced" }
        try await shot("resumed")
    }
}
#endif
