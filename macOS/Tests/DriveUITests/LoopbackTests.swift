import AppKit
import DriveKit
@testable import DriveUI
import Foundation
import SwiftUI
import XCTest

private struct DisposableAccount: Decodable {
    let drive, user, password, recovery: String
}

extension DriveUITests {
    /// Called by the Rust interop test after seeding an account on a fresh
    /// loopback instance. Exercise the view model without the user Keychain,
    /// the user preferences domain, real Finder folders, or browser sessions.
    func testLoopbackDrive() async throws {
        guard let path = ProcessInfo.processInfo.environment["DRIVE_MAC_FIXTURE"] else {
            throw XCTSkip("macOS/test.sh starts the disposable Drive instance.")
        }
        _ = NSApplication.shared
        let executable = try XCTUnwrap(ProcessInfo.processInfo.environment["DRIVE_DESKTOP_BIN"])
        let url = URL(fileURLWithPath: path)
        let base = url.deletingLastPathComponent()
        let account = try JSONDecoder().decode(DisposableAccount.self, from: Data(contentsOf: url))
        guard account.drive.hasPrefix("http://127.0.0.1:") else { throw DriveError.protocolError }
        let child = URL(fileURLWithPath: executable)
        let directory = base.appendingPathComponent("Profile")
        let folder = base.appendingPathComponent("Drive")
        let key = Data((0..<32).map { _ in UInt8.random(in: 0...255) })
        let workspace = NotificationCenter()
        var model = DriveModel(workspace: workspace)
        defer { model.clearPreview() }

        func waitFor(_ label: String, _ done: () -> Bool) async throws {
            let deadline = ContinuousClock.now + .seconds(42)
            while !done() {
                if let text = model.error ?? model.offlineError { throw DriveError.message(text) }
                guard ContinuousClock.now < deadline else {
                    throw DriveError.message("Timed out during \(label). \(model.status?.headline ?? "No status"). \(model.status?.detail ?? "")")
                }
                try await Task.sleep(for: .milliseconds(150))
            }
        }
        func send(_ action: String, _ fields: [String: Any] = [:]) async throws {
            guard await model.run(action, fields) != nil else {
                throw DriveError.message(model.error ?? "Command failed during \(action)")
            }
        }
        do {
            try await model.connect(executable: child, directory: directory, key: key, computerName: "Studio")
            try await send("inspect", ["drive": account.drive])
            try await send("password", ["username": account.user, "password": account.password])
            XCTAssertEqual(model.status?.phase, "device")
            try await send("recover", ["key": account.recovery])
            XCTAssertEqual(model.status?.phase, "folder")
            try await waitFor("directory") { model.library.roots.count == 7 }
            let archive = try XCTUnwrap(model.library.roots.first { $0.name == "Archive" })
            let selection = Selection(all: true, exceptions: [archive.id])
            try await send("configure", ["path": folder.path, "selection": selection])
            try await waitFor("first sync") {
                model.status?.state == "synced" && model.library.items.contains { $0.local && $0.name == "Reference.bin" }
            }
            let binding = try XCTUnwrap(model.status?.binding)
            XCTAssertEqual(try binding.checkedRoot().path, folder.path)
            XCTAssertEqual(try binding.checkedRoot(recovered: true).lastPathComponent, "Recovered")
            let list = await model.run("devices")
            let connected = try XCTUnwrap(list?.devices)
            XCTAssertTrue(connected.known.contains { $0.current })
            XCTAssertTrue(connected.known.contains { !$0.current })
            XCTAssertTrue(connected.requests.isEmpty)
            model.go(.devices)
            try await renderWindow(MainWindow().environmentObject(model), name: "devices", width: 1020, height: 648)
            try await renderWindow(MainWindow().environmentObject(model), name: "devices-dark", width: 830, height: 600, appearance: .darkAqua)
            model.go(.drive)
            for event in [NSWorkspace.didWakeNotification, NSWorkspace.didUnmountNotification, NSWorkspace.didMountNotification] {
                let lastCheck = try XCTUnwrap(model.status?.lastGood)
                workspace.post(name: event, object: nil)
                try await waitFor("rescan after \(event.rawValue)") {
                    (model.status?.lastGood ?? 0) > lastCheck && model.status?.state == "synced"
                }
            }
            let reference = try Data(contentsOf: base.appendingPathComponent("original.bin"))
            let referenceURL = folder.appendingPathComponent("Reference.bin")
            XCTAssertTrue(try Data(contentsOf: referenceURL) == reference)
            XCTAssertFalse(FileManager.default.fileExists(atPath: folder.appendingPathComponent("Archive").path))
            do {
                try await waitFor("following the shared space") {
                    model.library.items.contains { $0.path == "Shared project/Research/Field notes.txt" }
                }
                let project = try XCTUnwrap(model.browserItems().first { $0.name == "Shared project" })
                XCTAssertTrue(project.folder && project.shareRoot && project.writable)
                XCTAssertFalse(project.canOrganize)
                XCTAssertFalse(project.local)
                model.show(project)
                let research = try XCTUnwrap(model.browserItems().first { $0.name == "Research" })
                model.show(research)
                XCTAssertEqual(model.library.parents(of: model.parent).map(\.id), [project.id, research.id])
                let note = try XCTUnwrap(model.browserItems().first { $0.name == "Field notes.txt" })
                let launch = try XCTUnwrap(model.browserItems().first { $0.name == "Launch plan.txt" })
                XCTAssertTrue(launch.file && launch.document && launch.writable)
                XCTAssertFalse(note.document)
                XCTAssertTrue(note.canOrganize)
                XCTAssertTrue(model.canImport)
                let empty = try XCTUnwrap(model.browserItems().first { $0.name == "Empty" })
                XCTAssertTrue(empty.folder)
                model.show(empty)
                XCTAssertTrue(model.browserItems().isEmpty)
                model.enclosingFolder()
                XCTAssertEqual(model.parent, research.id)
                XCTAssertFalse(FileManager.default.fileExists(atPath: folder.appendingPathComponent("Shared project").path))
                XCTAssertEqual(BrowserRow(note, model: model).stateLabel, "Online only")
                var finderState = FinderDomain.State()
                finderState.userEnabled = true
                finderState.channelReady = true
                // Simulate the system's downloaded set. Enumerated folders
                // alone are not proof of a downloaded file.
                finderState.materialized = [project.id, research.id, empty.id, note.id]
                model.receiveFinder(finderState)
                XCTAssertEqual(BrowserRow(note, model: model).stateLabel, "On this Mac")
                XCTAssertEqual(BrowserRow(research, model: model).stateLabel, "Some offline")
                XCTAssertEqual(BrowserRow(empty, model: model).stateLabel, "Online only")
                try await renderWindow(MainWindow().environmentObject(model), name: "shared-folder", width: 998, height: 600, appearance: .darkAqua)
                model.go(.offline)
                XCTAssertTrue(model.browserItems().contains(project))
                model.show(project)
                model.show(research)
                XCTAssertEqual(model.tab, .offline)
                XCTAssertEqual(model.browserItems().map(\.id), [note.id])
                try await renderWindow(MainWindow().environmentObject(model), name: "offline-folder", width: 1010, height: 600)
                finderState.materialized = [project.id, research.id]
                model.receiveFinder(finderState)
                XCTAssertEqual(model.parent, Item.root)
                XCTAssertFalse(model.browserItems().contains(project))
                XCTAssertEqual(BrowserRow(note, model: model).stateLabel, "Online only")
                model.receiveFinder(FinderDomain.State())
                model.go(.drive)
            }
            let instruction = try FinderFiles.existing("Design/Instructions.txt", under: folder)
            XCTAssertEqual(try String(contentsOf: instruction, encoding: .utf8), "Updated on the first device")
            // Run the cancel action on the next main-actor turn. The first
            // call has queued its request and is suspended awaiting the helper.
            let large = try XCTUnwrap(model.library.roots.first { $0.name == "Reference.bin" })
            let cancelled = base.appendingPathComponent("cancelled.bin")
            let cancel = Task { @MainActor [model] in await model.run("cancelTransfer") }
            let download = await model.run("download", ["node": large.id, "destination": cancelled.path])
            let acknowledgement = await cancel.value
            let accepted = try XCTUnwrap(acknowledgement?.cancellationRequested)
            XCTAssertNil(model.error)
            if accepted {
                XCTAssertNil(download)
                XCTAssertFalse(FileManager.default.fileExists(atPath: cancelled.path))
            } else {
                // This file is cached. A late cancel must leave the
                // completed download intact, with its successful reply.
                XCTAssertNotNil(download)
                XCTAssertTrue(try Data(contentsOf: cancelled) == reference)
            }
            let star = try XCTUnwrap(model.library.items.first { $0.name == "Field notes.md" })
            try await send("star", ["node": star.id, "on": true])
            try await waitFor("star") { model.library.byID[star.id]?.starred == true }
            // No explicit change signal. This write must be noticed by the
            // production folder watch, well before the next periodic scan.
            let finderURL = folder.appendingPathComponent("From Finder.bin")
            try reference.write(to: finderURL, options: .atomic)
            try await waitFor("Finder upload") {
                model.library.items.contains { $0.name == "From Finder.bin" && $0.local } && model.status?.state == "synced"
            }
            try await send("pause", ["on": true])
            try Data("Saved while paused".utf8).write(to: folder.appendingPathComponent("Field notes.md"), options: .atomic)
            workspace.post(name: NSWorkspace.didWakeNotification, object: nil)
            try await Task.sleep(for: .milliseconds(650))
            XCTAssertTrue(model.status?.paused == true && model.library.byID[star.id]?.version == star.version)
            await model.stop()
            // A fresh view model cannot retain the old directory in memory.
            // While paused it must repopulate the list from the disk cache.
            model = DriveModel(workspace: workspace)
            XCTAssertTrue(model.library.items.isEmpty)
            try await model.connect(executable: child, directory: directory, key: key, computerName: "Studio")
            XCTAssertEqual(model.status?.paused, true)
            try await waitFor("cached directory while paused") {
                model.library.byID[star.id]?.version == star.version && model.library.roots.count == 8
            }
            XCTAssertNil(model.status?.lastGood)
            XCTAssertTrue(model.library.byID[archive.id]?.selected == false)
            try await send("pause", ["on": false])
            try await waitFor("resume edit") {
                model.status?.state == "synced" && model.library.byID[star.id]?.version != star.version &&
                model.library.byID[star.id]?.local == true
            }
            let history = await model.run("history", ["node": star.id])
            XCTAssertGreaterThanOrEqual(history?.versions?.count ?? 0, 2)
            try await waitFor("verified activity") {
                model.activity.contains { $0.kind == "uploaded" && $0.path == "From Finder.bin" }
            }
            let copy = base.appendingPathComponent("saved.md")
            try await send("download", ["node": star.id, "destination": copy.path])
            XCTAssertEqual(try String(contentsOf: copy, encoding: .utf8), "Saved while paused")
            try await renderWindow(MainWindow().environmentObject(model), name: "synced", width: 1030, height: 650)
            model.go(.activity)
            try await renderWindow(MainWindow().environmentObject(model), name: "activity", width: 1030, height: 650)
            let note = try XCTUnwrap(model.library.byID[star.id])
            try await render(PanelHost(panel: .history(note)).environmentObject(model), name: "versions", width: 570, height: 402)
            let changed = try XCTUnwrap(note.version)
            let original = try XCTUnwrap(star.version)
            try await send("restoreVersion", ["node": star.id, "version": original, "heads": [changed]])
            try await waitFor("restore first version") {
                guard let value = model.library.byID[star.id] else { return false }
                return value.version != changed && model.status?.state == "synced"
            }
            let notesURL = folder.appendingPathComponent("Field notes.md")
            XCTAssertEqual(try String(contentsOf: notesURL, encoding: .utf8), "Updated on the first device")
            let restored = try XCTUnwrap(model.library.byID[star.id]?.version)
            try await send("restoreVersion", ["node": star.id, "version": changed, "heads": [restored]])
            try await waitFor("bring back the later Mac edit") {
                model.library.byID[star.id]?.version != restored && model.status?.state == "synced"
            }
            XCTAssertEqual(try String(contentsOf: notesURL, encoding: .utf8), "Saved while paused")
            let itinerary = try XCTUnwrap(model.library.roots.first { $0.name == "Itinerary.txt" })
            let beforeMove = model.library.workerRevision
            try await send("relocate", ["node": itinerary.id, "parent": archive.id,
                                        "name": "Route.txt", "revision": beforeMove])
            try await waitFor("move to online-only folder") {
                guard let moved = model.library.byID[itinerary.id] else { return false }
                return moved.path == "Archive/Route.txt" && !moved.local && model.status?.state == "synced"
            }
            XCTAssertFalse(FileManager.default.fileExists(atPath: folder.appendingPathComponent("Itinerary.txt").path))
            XCTAssertFalse(FileManager.default.fileExists(atPath: folder.appendingPathComponent("Archive").path))
            XCTAssertNotEqual(model.library.workerRevision, beforeMove)
            model.show(try XCTUnwrap(model.library.byID[itinerary.id]))
            try await waitFor("online-only preview") { model.preview != nil && model.saving == nil }
            let previewURL = try XCTUnwrap(model.preview)
            XCTAssertEqual(try String(contentsOf: previewURL, encoding: .utf8), "Updated on the first device")
            model.clearPreview()
            XCTAssertFalse(FileManager.default.fileExists(atPath: previewURL.path))
            XCTAssertFalse(FileManager.default.fileExists(atPath: folder.appendingPathComponent("Archive").path))
            try await send("moveToTrash", ["node": itinerary.id, "revision": model.library.workerRevision])
            try await waitFor("move to Trash") {
                model.library.byID[itinerary.id] == nil && model.status?.state == "synced"
            }
            let trash = await model.run("trash")
            XCTAssertTrue(trash?.items?.contains { $0.id == itinerary.id } == true)
            model.go(.trash)
            try await renderWindow(MainWindow().environmentObject(model), name: "trash", width: 1020, height: 648)
            try await renderWindow(MainWindow().environmentObject(model), name: "trash-dark", width: 830, height: 600, appearance: .darkAqua)
            model.go(.drive)
            let snapshot = try XCTUnwrap(trash?.snapshot)
            let preview = await model.run("previewTrash", ["snapshot": snapshot, "node": itinerary.id])
            XCTAssertEqual(preview?.deletion?.count, 1)
            XCTAssertEqual(preview?.deletion?.shortcuts, 0)
            try await send("restore", ["node": itinerary.id, "name": "Road trip.txt"])
            try await waitFor("restore from Trash") {
                model.library.byID[itinerary.id]?.path == "Archive/Road trip.txt" && model.status?.state == "synced"
            }
            model.go(.drive, folder: archive.id)
            XCTAssertTrue(model.canImport)
            let importSource = base.appendingPathComponent("Upload.txt")
            try Data("From the Mac picker".utf8).write(to: importSource)
            model.importFiles([importSource])
            model.go(.drive)
            try await waitFor("online-only upload") {
                model.library.items.contains { $0.path == "Archive/Upload.txt" && !$0.local } &&
                !model.transferring && model.status?.state == "synced"
            }
            XCTAssertEqual(try String(contentsOf: importSource, encoding: .utf8), "From the Mac picker")
            XCTAssertFalse(FileManager.default.fileExists(atPath: folder.appendingPathComponent("Archive").path))
            try await send("moveToTrash", ["node": itinerary.id, "revision": model.library.workerRevision])
            try await waitFor("second removal") {
                model.library.byID[itinerary.id] == nil && model.status?.state == "synced"
            }
            let current = await model.run("trash")
            let plan = await model.run("previewTrash", ["snapshot": try XCTUnwrap(current?.snapshot), "node": itinerary.id])
            let confirmed = try XCTUnwrap(plan?.deletion?.confirmation)
            try await send("discardTrash", ["confirmation": confirmed])
            let after = await model.run("trash")
            XCTAssertFalse(try XCTUnwrap(after?.items).contains { $0.id == itinerary.id })
            try await waitFor("before linking a file") { model.status?.state == "synced" }
            let originals = base.appendingPathComponent("Originals", isDirectory: true)
            try FileManager.default.createDirectory(at: originals, withIntermediateDirectories: false)
            let single = originals.appendingPathComponent("Outline.txt")
            try Data("First draft".utf8).write(to: single)
            try Data("Sibling".utf8).write(to: originals.appendingPathComponent("Private.txt"))
            let check = await model.run("previewLocation", ["path": single.path])
            XCTAssertEqual(check?.selection?.files, 1)
            let regularWatch = model.watchLocation
            model.watchLocation = { _, _, _ in throw DriveError.message("Temporary notification error") }
            let linked = await model.run("addLocation", ["name": "Outline.txt", "token": try XCTUnwrap(check?.token)])
            let linkedID = try XCTUnwrap(linked?.node)
            try await waitFor("in-place upload") {
                model.library.byID[linkedID]?.local == true && model.status?.state == "synced"
            }
            let linkedItem = try XCTUnwrap(model.library.byID[linkedID])
            XCTAssertTrue(linkedItem.inPlace)
            XCTAssertEqual(model.watchIssues[linkedID], "Temporary notification error")
            model.watchLocation = regularWatch
            model.retryWatches()
            XCTAssertTrue(model.watchIssues.isEmpty)
            try await Task.sleep(for: .seconds(1.4))
            try await waitFor("watch restarted") { model.status?.state == "synced" }
            XCTAssertEqual(try model.localURL(linkedItem).path, single.path)
            XCTAssertFalse(FileManager.default.fileExists(atPath: folder.appendingPathComponent("Outline.txt").path))
            try Data("Final draft".utf8).write(to: single, options: .atomic)
            try await waitFor("file watcher") {
                model.library.byID[linkedID]?.version != linkedItem.version && model.status?.state == "synced"
            }
            try await send("pauseLocation", ["node": linkedID, "on": true])
            try await waitFor("pause location") { model.status?.locations?.first?.paused == true && model.status?.state == "synced" }
            try await send("stopLocation", ["node": linkedID])
            try await waitFor("stop location") { model.status?.locations?.isEmpty == true && model.status?.state == "synced" }
            XCTAssertEqual(try String(contentsOf: single, encoding: .utf8), "Final draft")
            XCTAssertNil(model.library.items.first { $0.name == "Private.txt" })
            let chosen = base.appendingPathComponent("Projects", isDirectory: true)
            let asset = chosen.appendingPathComponent("Brief.txt")
            try FileManager.default.createDirectory(at: chosen, withIntermediateDirectories: false)
            try Data("Brief".utf8).write(to: asset)
            let dirCheck = await model.run("previewLocation", ["path": chosen.path])
            XCTAssertEqual(dirCheck?.selection?.folder, true)
            let dirLink = await model.run("addLocation", ["name": "Projects", "token": try XCTUnwrap(dirCheck?.token)])
            let dirID = try XCTUnwrap(dirLink?.node)
            try await waitFor("folder watcher") {
                model.library.items.contains { $0.path == "Projects/Brief.txt" && $0.local && $0.inPlace } &&
                    model.status?.state == "synced"
            }
            let project = try XCTUnwrap(model.library.byID[dirID])
            XCTAssertEqual(try model.localURL(project).path, chosen.path)
            let brief = try XCTUnwrap(model.library.items.first { $0.path == "Projects/Brief.txt" })
            XCTAssertEqual(try model.localURL(brief).path, asset.path)
            try Data("Updated brief".utf8).write(to: asset, options: .atomic)
            try await waitFor("nested edit in linked folder") {
                model.library.byID[brief.id]?.version != brief.version && model.status?.state == "synced"
            }
            XCTAssertFalse(FileManager.default.fileExists(atPath: folder.appendingPathComponent("Projects").path))
            try await send("stopLocation", ["node": dirID])
            try await waitFor("stop folder") { model.status?.locations?.isEmpty == true && model.status?.state == "synced" }
            try await exerciseFinderBridge(try XCTUnwrap(model.worker), root: base, onlineOnly: linkedID)
            try await waitFor("live Finder activity") {
                model.activity.contains { $0.path == "Outline.txt" && $0.kind == "download" && $0.detail == "Finder" } &&
                model.activity.contains { $0.path == "Outline.txt" && $0.kind == "uploaded" && $0.detail == "Finder" }
            }
            model.go(.activity)
            try await renderWindow(MainWindow().environmentObject(model), name: "finder-activity", width: 1050, height: 770)
            model.go(.drive)
            try await waitFor("Finder write from extension") {
                model.library.byID[linkedID]?.size == 24 &&
                    model.library.items.contains { $0.name.hasPrefix("New title (Mac conflict ") } &&
                    model.status?.state == "synced"
            }
            XCTAssertEqual(try String(contentsOf: single, encoding: .utf8), "Final draft")
            try await send("pause", ["on": true])
            let movedFolder = base.appendingPathComponent("Moved Drive", isDirectory: true)
            let fm = FileManager.default
            try fm.moveItem(at: folder, to: movedFolder)
            try fm.createDirectory(at: folder, withIntermediateDirectories: false)
            XCTAssertThrowsError(try binding.checkedRoot())
            model.importFiles([importSource])
            XCTAssertTrue(model.error?.contains("Reconnect") == true)
            XCTAssertTrue(try fm.contentsOfDirectory(atPath: folder.path).isEmpty)
            model.error = nil
            try await send("locate", ["path": movedFolder.path])
            XCTAssertEqual(try model.status?.binding?.checkedRoot().path, movedFolder.path)
            try await send("disconnect")
            XCTAssertTrue(try Data(contentsOf: movedFolder.appendingPathComponent("From Finder.bin")) == reference)
            await model.stop()
        } catch {
            await model.stop()
            throw error
        }
    }
}
