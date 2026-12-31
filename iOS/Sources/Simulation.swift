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
    /// The names on screen, or nil if Recovered Files couldn't be loaded.
    static var recovered: [String]? = []
    static var mediaBytes = 0
    static var didReadTail = false

    static func exercise(_ app: DriveStore) async {
        guard ProcessInfo.processInfo.environment["DRIVE_SIMULATION"] == "1" else { return }
        // The script edits the store without touch events. Keep the test
        // display awake while the host is reading and checking screenshots.
        let previous = UIApplication.shared.isIdleTimerDisabled
        UIApplication.shared.isIdleTimerDisabled = true
        defer { UIApplication.shared.isIdleTimerDisabled = previous }
        do {
            if let error = app.startError { throw DriveError.message(error) }
            let test = cache.appendingPathComponent("loopback.json")
            let left = cache.appendingPathComponent("signed-out")
            if fm.fileExists(atPath: test.path) {
                let input = try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: test))
                try fm.removeItem(at: test)
                guard let site = URL(string: input.drive), site.scheme == "http",
                      site.host == "127.0.0.1", site.port != nil else { throw Failure.check }
                try await first(app, input)
                try record("restart")
            } else if !fm.fileExists(atPath: left.path) {
                try await relaunch(app)
                try await signOut(app)
                try Data().write(to: left)
                try record("restart")
            } else {
                try await afterSignOut(app)
                try record("done")
            }
        } catch {
            let detail = (error as? DriveError)?.localizedDescription ?? app.startError ?? "Check failed"
            let safe = detail.replacingOccurrences(of: "\n", with: " ").prefix(170)
            let state = app.status.map { $0.phase + " " + $0.state } ?? "no session"
            // The host can report the stage without publishing the error detail.
            try? record("failed \(stage)\n\(state) \(safe)")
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
        // Duo allows 190s for capture after a tool stalls, plus 50s to
        // start the script and acknowledge the result.
        // On a busy host, starting a process can itself take over 35 seconds.
        let model = ProcessInfo.processInfo.environment["DRIVE_PHONE"]
        let isDuo = model == "duo" || model == "duo-inner"
        try await wait("host capture of \(name)", timeout: .seconds(isDuo ? 240 : 90)) {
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
        if ProcessInfo.processInfo.environment["DRIVE_PHONE"] == "duo" {
            try record("display")
            // The host has 120 seconds to confirm the display, plus time
            // for starting the script and sending the acknowledgement.
            try await wait("duo display", timeout: .seconds(130)) {
                fm.fileExists(atPath: cache.appendingPathComponent("display-ready").path)
            }
        }
        try await shot("welcome")
        stage = "inspect"
        _ = try await app.request("inspect", ["drive": f.drive])
        stage = "login"
        _ = try await app.request("password", ["username": f.user, "password": f.password])
        try await wait("enroll") { app.status?.phase == "device" }
        stage = "recover"
        _ = try await app.request("recover", ["key": f.recovery])
        // The sign-in screen starts the same setup when this phase appears.
        stage = "overlapping folder setup"
        async let once: Void = app.prepareOfflineDirectory()
        async let again: Void = app.prepareOfflineDirectory()
        _ = await (once, again)
        guard app.error == nil, app.status?.ready == true, let offline = app.profile?.offline,
              fm.fileExists(atPath: offline.appendingPathComponent(".drive-local/identity").path)
        else { throw Failure.check }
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
        try await recover(app)
        try await confirmCancel(app)
        try await losesAccess(app)
        displayedRoute = nil
        app.area = .offline
        app.trails[.offline] = [.folder(design.id)]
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
        try checkDraftOwners(try item("Costs.csv"))
        // The harness ends the process next, without any lifecycle callback.
        try await leaveDraft(try item("Costs.csv"), app: app)
    }

    /// Show and export one recovered copy, then make its folder unreadable.
    private static func recover(_ app: DriveStore) async throws {
        stage = "recovered file"
        guard let folder = app.profile?.recovered else { throw Failure.check }
        let file = folder.appendingPathComponent("a1b2c3d4e5f6 Packing list.txt")
        try Data("Boots and maps".utf8).write(to: file)
        guard app.recovered == .present else { throw Failure.check }
        app.trails[.settings] = [.recovered([])]
        try await wait("recovered list") { recovered?.contains("Packing list.txt") == true }
        try await shot("recovered")
        app.trails[.settings] = []
        try await Task.sleep(for: .milliseconds(550))
        stage = "export recovered file"
        guard let row = try RecoveredFile.list(in: folder).first(where: { $0.name == "Packing list.txt" })
            else { throw Failure.check }
        let copy = try PreparedFile.recoveredCopy(row)
        guard copy.url.lastPathComponent == "Packing list.txt", copy.textPreview() == "Boots and maps",
              fm.fileExists(atPath: file.path) else { throw Failure.check }

        stage = "unreadable recovered files"
        try fm.setAttributes([.posixPermissions: 0], ofItemAtPath: folder.path)
        defer { try? fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: folder.path) }
        guard app.recovered == .unreadable else { throw Failure.check }
        app.trails[.settings] = [.recovered([])]
        try await wait("recovered failure") { recovered == nil }
        try await shot("recovered-failure")
        app.trails[.settings] = []
        try fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: folder.path)
        try fm.removeItem(at: file)
        guard app.error == nil else { throw Failure.check }
        try await Task.sleep(for: .milliseconds(550))
    }

    private static func confirmCancel(_ app: DriveStore) async throws {
        stage = "cancel confirmation"
        app.area = .activity
        try await Task.sleep(for: .milliseconds(650))
        let row = #"""
        {"id":1,"name":"Holiday.mov","state":"blocked","blocked":"quota_exceeded","bytes":9000000,"time":1,"cancellable":true}
        """#
        app.simulatedCancel = try JSONDecoder().decode(PendingChange.self, from: Data(row.utf8))
        try await shot("cancel-upload")
        app.simulatedCancel = nil
        try await Task.sleep(for: .milliseconds(650))
    }

    /// The server still accepts this device, so only the app sees a removal.
    private static func losesAccess(_ app: DriveStore) async throws {
        stage = "removed device"
        let removed = #"""
        {"phase":"removed","state":"removed","label":"Simulator","unverified":false,"local":true,"hasProfile":true,
         "busy":false,"paused":false,"askBeforeDelete":false,"realtime":false,"online":false,"uploadRate":0,
         "downloadRate":0,"pendingBytes":9,"verified":0,"pending":2,"unsaved":2,"issues":[],"queue":[]}
        """#
        let status = try JSONDecoder().decode(Status.self, from: Data(removed.utf8))
        try await app.withSimulatedStatus(status) {
            guard app.status?.unsavedWarning?.contains("2 changes") == true else { throw Failure.check }
            try await shot("removed")
            guard app.status?.phase == "removed" else { throw Failure.check }
        }
        // Every reply is preceded by the worker's real status.
        _ = try await app.request("library")
        try await wait("return after removal") { app.status?.ready == true && !app.library.items.isEmpty }
        guard app.error == nil else { throw Failure.check }
    }

    private static let typed = "\nLisbon hotel,212"

    private static func draftFile(_ app: DriveStore) throws -> URL {
        guard let profile = app.profile else { throw Failure.check }
        return DraftVault.file(in: profile)
    }

    /// Type into an open editor and wait for the timer to seal the text.
    private static func leaveDraft(_ sheet: Item, app: DriveStore) async throws {
        let file = try draftFile(app)
        guard !fm.fileExists(atPath: file.path) else { throw Failure.check }
        app.presentation = FilePresentation(panel: .edit(sheet), parent: sheet.parent)
        try await wait("open unsaved text") { app.draft?.attached == true }
        guard let text = app.draft?.text else { throw Failure.check }
        app.drafts.edit(text + typed)
        try await wait("seal unsaved text", timeout: .seconds(5)) { fm.fileExists(atPath: file.path) }
        stage = "sealed text"
        let bytes = try Data(contentsOf: file)
        for plain in ["Lisbon", "Costs.csv", "first device", sheet.id] {
            guard bytes.range(of: Data(plain.utf8)) == nil else { throw Failure.check }
        }
        // Everything in the profile's parent directory stays out of backups.
        let root = file.deletingLastPathComponent().deletingLastPathComponent()
        guard try root.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup == true,
              !app.drafts.exposed else { throw Failure.check }
    }

    /// Text sealed for one account must stay hidden from every other one.
    private static func checkDraftOwners(_ sheet: Item) throws {
        stage = "draft owners"
        func status(_ phase: String, _ api: String, _ account: String?) throws -> Status {
            var fields: [String: Any] = [
                "phase": phase, "state": phase, "label": "Simulator", "api": api, "unverified": false,
                "local": true, "hasProfile": true, "busy": false, "paused": false, "askBeforeDelete": false,
                "realtime": false, "online": true, "uploadRate": 0, "downloadRate": 0, "pendingBytes": 0,
                "verified": 0, "pending": 0, "issues": [String](), "queue": [String](),
            ]
            if let account { fields["account"] = account }
            return try JSONDecoder().decode(Status.self, from: JSONSerialization.data(withJSONObject: fields))
        }
        let folder = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try fm.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: folder) }
        let vault = DraftVault(file: folder.appendingPathComponent("Draft"), profileKey: Data(repeating: 7, count: 32))
        func launch(_ vault: DraftVault) -> Drafts {
            let drafts = Drafts()
            drafts.use(vault)
            return drafts
        }
        let mine = try status("ready", "https://one.example", "me")
        let writer = launch(vault)
        writer.open(sheet, version: "1", token: "t", text: "Original", for: mine)
        writer.store()
        guard !vault.exists else { throw Failure.check }
        writer.edit("Mine")
        writer.store()
        guard vault.exists, !writer.exposed else { throw Failure.check }

        for other in [try status("ready", "https://one.example", "you"), try status("ready", "https://two.example", "me"),
                      try status("ready", "https://one.example", nil), try status("removed", "https://two.example", nil),
                      try status("removed", "https://one.example", "you"), try status("login", "https://one.example", "me")] {
            let reader = launch(vault)
            try reader.restore(other)
            guard reader.current == nil, vault.exists else { throw Failure.check }
        }
        // Text in memory also belongs to one account.
        try writer.restore(try status("ready", "https://one.example", "you"))
        guard writer.current == nil, vault.exists else { throw Failure.check }

        // A removed device can still export its own text.
        for own in [mine, try status("removed", "https://one.example", nil)] {
            let reader = launch(vault)
            guard reader.unsaved else { throw Failure.check }
            try reader.restore(own)
            guard reader.current?.text == "Mine", reader.current?.edited == true, reader.current?.attached == false,
                  reader.current?.item.id == sheet.id, reader.current?.item.name == sheet.name else { throw Failure.check }
        }

        // A refused sign-out keeps the text. An interrupted one doesn't.
        let leaving = launch(vault)
        leaving.withdraw()
        guard !vault.exists else { throw Failure.check }
        leaving.putBack()
        guard vault.exists, leaving.unsaved else { throw Failure.check }
        leaving.withdraw()
        guard !launch(vault).unsaved, try fm.contentsOfDirectory(atPath: folder.path).isEmpty else { throw Failure.check }

        // The file is useless without the key of its profile.
        try writer.restore(mine)
        writer.open(sheet, version: "1", token: "t", text: "Original", for: mine)
        writer.edit("Mine")
        writer.store()
        let stranger = launch(DraftVault(file: vault.file, profileKey: Data(repeating: 8, count: 32)))
        do {
            try stranger.restore(mine)
            throw Failure.check
        } catch is DriveError {}
        guard stranger.current == nil, !stranger.unsaved else { throw Failure.check }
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
        app.drafts.edit(text + "\nNight train")
        app.drafts.store()
        let file = try draftFile(app)
        guard fm.fileExists(atPath: file.path) else { throw Failure.check }
        let status = try JSONDecoder().decode(Status.self, from: Data(signedOut.utf8))
        try await app.withSimulatedStatus(status) {
            stage = "draft after sign-out"
            guard app.presentation != nil, app.library.items.isEmpty, app.draft?.attached == false,
                  app.draft?.text == text + "\nNight train" else { throw Failure.check }
            app.presentation = nil
            try await Task.sleep(for: .milliseconds(650))
            guard app.draft?.edited == true, app.status?.phase == status.phase else { throw Failure.check }
        }
        // Every reply is preceded by the worker's real status.
        _ = try await app.request("library")
        try await wait("restore draft") { app.presentation != nil && app.draft?.attached == true }
        stage = "save draft"
        guard await app.saveDraft(), !fm.fileExists(atPath: file.path) else { throw Failure.check }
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
        try await wait("recover unsaved text") { app.draft?.attached == true && app.presentation != nil }
        let file = try draftFile(app)
        guard let draft = app.draft, draft.item.name == "Costs.csv", draft.edited, !draft.replaced,
              draft.text.hasSuffix(typed), fm.fileExists(atPath: file.path) else { throw Failure.check }
        stage = "discard unsaved text"
        app.drafts.discard()
        app.presentation = nil
        guard !fm.fileExists(atPath: file.path), !app.drafts.unsaved else { throw Failure.check }
        try await Task.sleep(for: .milliseconds(650))
        stage = "offline"
        guard let item = app.library.items.first(where: { $0.path == "Design/Colors.txt" }) else { throw Failure.check }
        _ = try await app.request("pause", ["on": true])
        let copy = try await app.fetch(item)
        guard try String(contentsOf: copy.url, encoding: .utf8) == "Cobalt and sky" else { throw Failure.check }
        _ = try await app.request("pause", ["on": false])
        try await wait("resync") { app.status?.state == "synced" }
        try await shot("resumed")
    }

    /// Disconnect with unsaved text open for the next launch to find.
    private static func signOut(_ app: DriveStore) async throws {
        guard let sheet = app.library.items.first(where: { $0.path == "Costs.csv" }) else { throw Failure.check }
        try await leaveDraft(sheet, app: app)
        let file = try draftFile(app)
        app.presentation = nil
        try await Task.sleep(for: .milliseconds(650))
        guard app.draft?.edited == true else { throw Failure.check }
        for _ in 0..<40 {
            stage = "sign out"
            app.error = nil
            await app.disconnect()
            guard app.error != nil else { break }
            // The worker refuses while it checks for changes. Nothing is lost.
            guard app.draft?.edited == true, fm.fileExists(atPath: file.path) else { throw Failure.check }
            try await Task.sleep(for: .milliseconds(500))
        }
        guard app.error == nil, app.startError == nil, app.draft == nil, !app.drafts.unsaved,
              !fm.fileExists(atPath: file.deletingLastPathComponent().path) else { throw Failure.check }
        try await wait("signed out") { app.status?.phase == "server" }
    }

    private static func afterSignOut(_ app: DriveStore) async throws {
        try await wait("start without an account") { app.status?.phase == "server" }
        let file = try draftFile(app)
        guard app.draft == nil, !app.drafts.unsaved, app.presentation == nil,
              !fm.fileExists(atPath: file.path) else { throw Failure.check }
    }
}
#endif
