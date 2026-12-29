#if DRIVE_TEST && targetEnvironment(simulator)
import SwiftUI
#endif
import Foundation
import Observation
import UIKit

enum Area: String, CaseIterable, Identifiable {
    case files = "My Drive"
    case starred = "Starred"
    case offline = "Offline"
    case activity = "Activity"
    case settings = "Settings"

    var id: String { rawValue }
    var icon: String {
        switch self {
        case .files: "folder"
        case .starred: "star"
        case .offline: "arrow.down.circle"
        case .activity: "clock.arrow.circlepath"
        case .settings: "gearshape"
        }
    }
}

/// Each split-view detail uses the same path type, even when it is empty.
enum BrowserRoute: Hashable {
    case folder(String)
    case devices, trash, storage
}

/// One session for the whole scene. SwiftUI can replace its compact or
/// expanded navigation without tearing down the replica or restarting work.
@MainActor @Observable
final class DriveStore {
    private(set) var status: Status?
    private(set) var library = Library()
    private(set) var activity: [Activity] = []
    private(set) var starting = false
    private(set) var startError: String?
    var transferring = false
    private(set) var profile: Profile?
    var area: Area = .files
    var presentation: FilePresentation?
    var trails: [Area: [BrowserRoute]] = [:]
    #if DRIVE_TEST && targetEnvironment(simulator)
    var simulateCompact = false
    var simulateSearch = false
    var simulatedTextSize: DynamicTypeSize?
    #endif
    var searches: [Area: String] = [:]
    var error: String?
    @ObservationIgnored private var worker: Worker?
    @ObservationIgnored private var disconnecting = false
    @ObservationIgnored var downloadID: UUID?

    var privacy: SpacePrivacy? { status?.storage?.confidentiality }
    func privacy(of id: String) -> SpacePrivacy? {
        library.parents(of: id).reversed().compactMap(\.confidentiality).first ?? privacy
    }

    func start() async {
        guard !starting, worker == nil else { return }
        starting = true
        startError = nil
        // A force quit may have interrupted a preview or a file import.
        try? FileManager.default.removeItem(at: PreparedFile.base)
        defer { starting = false }
        do {
            let (profile, key) = try await Task.detached(priority: .userInitiated) {
                try Profile.open()
            }.value
            self.profile = profile
            let session = try Worker(directory: profile.directory)
            worker = session
            session.receive = { [weak self] in self?.receive($0) }
            session.stopped = { [weak self] error in
                guard let self, !self.disconnecting else { return }
                self.worker = nil
                self.clear()
                self.startError = error.localizedDescription
            }
            try await session.call("unlock", ["key": key.hexadecimal, "label": "Drive for iOS · " + UIDevice.current.model])
        } catch {
            if status?.phase == "opening" { self.error = error.localizedDescription; return }
            await worker?.waitForExit()
            worker = nil
            startError = error.localizedDescription
        }
    }

    private func receive(_ event: Event) {
        switch event {
        case .status(let value):
            let previous = status
            status = value
            if value.phase == "login" || value.phase == "removed" {
                library = Library()
                activity = []
                trails = [:]
                searches = [:]
                area = .files
                presentation = nil
            }
            if value.ready && previous?.ready != true {
                Task { await self.refresh() }
            }
        case .activity(let rows):
            activity = rows
        case .library(let next):
            library = next
            for (area, path) in trails {
                if let i = path.firstIndex(where: { route in
                    guard case .folder(let id) = route else { return false }
                    return next.byID[id]?.folder != true
                }) {
                    trails[area] = Array(path.prefix(i))
                }
            }
        }
    }

    func resume() {
        if status?.ready == true { Task { await refresh() } }
    }

    func refresh() async {
        guard let worker, status?.ready == true else { return }
        _ = try? await worker.call("refresh")
        _ = try? await worker.call("activity")
    }

    func prepareOfflineDirectory() async {
        // The worker has no folder yet. Clear what an interrupted setup left.
        if status?.folder == nil { try? UnfinishedFolder.remove(profile.offline) }
        guard status?.phase == "folder", let profile else { return }
        let selection = Selection(all: false)
        _ = await run("configure", ["path": profile.offline.path, "selection": selection])
    }

    func request(_ action: String, _ fields: [String: Any] = [:]) async throws -> Reply {
        guard let worker, !disconnecting else { throw DriveError.closed }
        return try await worker.call(action, fields)
    }

    @discardableResult
    func run(_ action: String, _ fields: [String: Any] = [:]) async -> Reply? {
        do { return try await request(action, fields) }
        catch {
            if !disconnecting { self.error = error.localizedDescription }
            return nil
        }
    }

    func send(_ action: String, _ fields: [String: Any] = [:]) {
        Task { await run(action, fields) }
    }

    func keep(_ top: String, offline: Bool) {
        guard var selection = status?.selection else { return }
        selection.keep(top, offline)
        send("select", ["selection": selection])
    }

    private func clear() {
        library = Library()
        status = nil
        activity = []
        profile = nil
        searches = [:]
        trails = [:]
        area = .files
        presentation = nil
    }

    func disconnect() async {
        guard let worker, let profile, !disconnecting else { return }
        guard !transferring else {
            error = "Finish or cancel the current transfer before disconnecting."
            return
        }
        disconnecting = true
        defer { disconnecting = false }
        do {
            try await worker.call("disconnect")
            await worker.waitForExit()
            self.worker = nil
            clear()
            try await Task.detached { try profile.remove() }.value
            disconnecting = false
            await start()
        } catch {
            if self.worker == nil { startError = error.localizedDescription }
            else { self.error = error.localizedDescription }
        }
    }
}
