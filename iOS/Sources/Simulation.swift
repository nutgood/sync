#if DRIVE_TEST && targetEnvironment(simulator)
import AVFoundation
import Foundation
import UIKit
import SwiftUI

/// Built only by the simulator test configuration. The harness writes one
/// disposable fixture to this app's sandbox. No credentials in launch args.
@MainActor enum Simulation {
    private struct Fixture: Decodable {
        var drive, user, password, recovery: String
        var movie: Bool
    }
    private enum Failure: Error { case check }
    private static let cache = URL.cachesDirectory
    private static let fm = FileManager.default
    private static var stage = "startup"
    static weak var player: AVPlayer?
    static var displayedText: String?
    static var displayedRoute: BrowserRoute?
    static var mediaBytes = 0
    static var didReadTail = false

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

    private static func wait(_ label: String, timeout: Duration = .seconds(35), until ready: () -> Bool) async throws {
        stage = label
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: timeout)
        while !ready() {
            guard clock.now < deadline else {
                stage = "timeout waiting for \(label)"
                throw Failure.check
            }
            try await Task.sleep(for: .milliseconds(100))
        }
    }

    private static func shot(_ name: String) async throws {
        stage = name
        try await Task.sleep(for: .milliseconds(850))
        try record("capture " + name)
        let saved = cache.appendingPathComponent("captured-" + name)
        // The host still has to launch simctl and write the PNG. On a busy
        // runner this can take longer than the app's own navigation checks.
        try await wait("host capture of \(name)", timeout: .seconds(90)) {
            fm.fileExists(atPath: saved.path)
        }
        stage = name
    }

    private static func show(_ panel: FilePanel, in parent: String, app: DriveStore, named name: String) async throws {
        app.presentation = FilePresentation(panel: panel, parent: parent)
        if name == "preview" {
            try await wait("render text") { displayedText == "Recorded on the phone" }
        }
        try await shot(name)
        guard app.presentation != nil, app.error == nil else { throw Failure.check }
        app.presentation = nil
        try await Task.sleep(for: .milliseconds(650))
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
        app.trails[.files] = [.folder(research.parent), .folder(research.id)]
        try await shot("nested")
        stage = "download"
        let note = try await app.fetch(launch)
        guard try String(contentsOf: note.url, encoding: .utf8) == "Book studio" else { throw Failure.check }
        try await show(.edit(launch), in: research.id, app: app, named: "editor")
        stage = "document"
        guard let revision = launch.version else { throw Failure.check }
        let draft = try await app.request("openText", ["node": launch.id, "version": revision])
        guard let token = draft.token, draft.text == "Book studio" else { throw Failure.check }
        _ = try await app.request("saveText", ["node": launch.id, "token": token, "text": "Book studio on Friday"])
        try await wait("document save") { app.library.byID[launch.id]?.version != revision }
        app.trails[.files] = []
        try await wait("settled") { app.status?.state == "synced" }
        try await keepDraft(try item("Itinerary.txt"), app: app)
        try await cancelDownload(try item("Reference.bin"), app: app)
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
        let survey = try item("Survey.txt")
        let archive = try item("Archive")
        try await show(.move(survey, app.library.workerRevision), in: Item.root, app: app, named: "move")
        stage = "move file"
        _ = try await app.request("relocate", ["node": survey.id, "name": survey.name,
                                              "parent": archive.id, "revision": app.library.workerRevision])
        try await wait("moved") { (try? item("Archive/Survey.txt").id) == survey.id && app.status?.state == "synced" }
        try await show(.space, in: Item.root, app: app, named: "spaces")
        stage = "create space"
        let result = try await app.request("createSpace", ["name": "Studio", "confidentiality": "plaintext"])
        guard let studio = result.node else { throw Failure.check }
        try await wait("space") { app.library.byID[studio]?.ownedSpace == true && app.status?.state == "synced" }
        guard app.privacy(of: studio) == .plaintext, app.privacy(of: survey.id) == .e2ee,
              let version = survey.version else { throw Failure.check }
        stage = "copy into readable space"
        _ = try await app.request("copyEntry", ["node": survey.id, "version": version, "parent": studio,
                                                "name": survey.name, "confidentiality": "plaintext"])
        try await wait("copy") {
            (try? item("Studio/Survey.txt").parent) == studio && app.status?.state == "synced"
        }
        try await shot("files")
        for (size, label) in [(DynamicTypeSize.accessibility1, "large-text"),
                              (.accessibility2, "wide-text"),
                              (.accessibility3, "larger-text")] {
            app.simulatedTextSize = size
            try await shot(label)
        }
        if UIDevice.current.userInterfaceIdiom == .pad {
            app.simulateSearch = true
            try await shot("large-search")
            app.searches[.files] = "Survey"
            try await shot("large-results")
            app.simulateSearch = false
            try await wait("close search") { app.searches[.files] == "" }
            try await shot("large-returned")
            app.area = .starred
            try await shot("large-starred")
            app.area = .offline
            try await shot("large-offline")
            app.area = .settings
            try await shot("large-settings")
            app.area = .activity
            try await shot("large-activity")
            app.area = .files
        }
        app.simulatedTextSize = nil
        app.trails[.files] = [.folder(studio)]
        try await shot("readable")
        try await show(.preview(try item("Studio/Survey.txt")), in: studio, app: app, named: "preview")
        app.trails[.files] = []
        if f.movie {
            try await play(try item("Motion.mp4"), app: app)
        }
        app.area = .starred
        let stars = Set(app.library.starred(matching: "").map(\.id))
        guard stars.isSuperset(of: [design.id, launch.id]),
              app.library.starred(matching: "Launch").map(\.id) == [launch.id] else { throw Failure.check }
        try await shot("starred")
        app.area = .offline
        app.trails[.offline] = [.folder(design.id)]
        try await shot("offline")
        app.area = .activity
        try await wait("history") { app.activity.contains { $0.path == "Survey.txt" && ($0.kind == "upload" || $0.kind == "uploaded") } }
        try await shot("activity")
        app.area = .settings
        try await shot("account")
        for (route, name) in [(BrowserRoute.devices, "devices"), (.trash, "trash"), (.storage, "storage")] {
            displayedRoute = nil
            app.trails[.settings] = [route]
            try await wait(name) { displayedRoute == route }
            try await shot(name)
            app.trails[.settings] = []
            try await Task.sleep(for: .milliseconds(550))
        }
        displayedRoute = nil
        app.area = .offline
        try await wait("return to folder") { displayedRoute == .folder(design.id) }
        if UIDevice.current.userInterfaceIdiom == .pad {
            // Exercise both sides of the adaptive layout while a folder is open.
            for compact in [true, false] {
                displayedRoute = nil
                app.simulateCompact = compact
                try await wait("adaptive navigation") { displayedRoute == .folder(design.id) }
                try await shot(compact ? "compact" : "expanded")
            }
        }
        stage = "offline folder path"
        guard app.trails[.offline] == [.folder(design.id)] else { throw Failure.check }
        stage = "final app error check"
        guard app.error == nil else { throw Failure.check }
    }

    /// End the session under an edited document, then let it come back. The
    /// server still accepts this device, so only the app sees a sign-out.
    private static func keepDraft(_ note: Item, app: DriveStore) async throws {
        let signedOut = #"""
        {"phase":"login","state":"login","label":"Simulator","unverified":false,"local":true,"hasProfile":true,
         "busy":false,"paused":false,"askBeforeDelete":false,"realtime":false,"online":true,"uploadRate":0,
         "downloadRate":0,"pendingBytes":0,"verified":0,"pending":0,"issues":[],"queue":[]}
        """#
        app.presentation = FilePresentation(panel: .edit(note), parent: note.parent)
        try await wait("open draft") { app.draft?.attached == true }
        guard let text = app.draft?.text else { throw Failure.check }
        app.draft?.text = text + "\nNight train"
        app.simulate(.status(try JSONDecoder().decode(Status.self, from: Data(signedOut.utf8))))
        stage = "draft after sign-out"
        guard app.presentation != nil, app.library.items.isEmpty, app.draft?.attached == false,
              app.draft?.text == text + "\nNight train" else { throw Failure.check }
        app.presentation = nil
        try await Task.sleep(for: .milliseconds(650))
        guard app.draft?.edited == true else { throw Failure.check }
        // Every reply is preceded by the worker's real status.
        _ = try await app.request("library")
        try await wait("restore draft") { app.presentation != nil && app.draft?.attached == true }
        stage = "save draft"
        guard await app.saveDraft() else { throw Failure.check }
        app.presentation = nil
        try await wait("release saved draft") { app.draft == nil }
        try await wait("publish draft") {
            app.library.byID[note.id]?.version != note.version && app.status?.state == "synced"
        }
    }

    private static func cancelDownload(_ large: Item, app: DriveStore) async throws {
        stage = "cancel download"
        let download = Task { try await app.fetch(large) }
        for _ in 0..<10_000 where !app.transferring { await Task.yield() }
        download.cancel()
        do {
            _ = try await download.value
            throw Failure.check
        } catch is CancellationError {}
        guard !app.transferring else { throw Failure.check }
    }

    private static func play(_ movie: Item, app: DriveStore) async throws {
        stage = "media preview"
        guard !movie.local, movie.size > 20_000_000 else { throw Failure.check }
        app.presentation = FilePresentation(panel: .preview(movie), parent: Item.root)
        try await wait("first frame") {
            player?.currentItem?.status == .readyToPlay && (player?.currentTime().seconds ?? 0) > 0.3
        }
        let before = mediaBytes
        guard before > 0 && before < movie.size / 2 else { throw Failure.check }
        stage = "media seek"
        guard let player else { throw Failure.check }
        let position = CMTime(seconds: 152, preferredTimescale: 600)
        await player.seek(to: position, toleranceBefore: .zero, toleranceAfter: .zero)
        try await wait("after seek") { player.currentTime().seconds > 152.3 && didReadTail }
        try await shot("player")
        guard mediaBytes < movie.size && app.library.byID[movie.id]?.local == false else { throw Failure.check }
        try record("media \(before) \(mediaBytes) \(movie.size)")
        try await wait("media measurement") { fm.fileExists(atPath: cache.appendingPathComponent("measured").path) }
        app.presentation = nil
        try await Task.sleep(for: .milliseconds(700))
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
