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
    /// Folder names below Recovered Files.
    case recovered([String])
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
    /// Outlives the editor's view, so a session that ends can't discard it.
    let drafts = Drafts()
    var draft: TextDraft? { drafts.current }
    var trails: [Area: [BrowserRoute]] = [:]
    #if DRIVE_TEST && targetEnvironment(simulator)
    var simulateCompact = false
    var simulateSearch = false
    var simulatedTextSize: DynamicTypeSize?
    var simulatedCancel: PendingChange?
    #endif
    var searches: [Area: String] = [:]
    var error: String?
    @ObservationIgnored var downloadID: UUID?
    @ObservationIgnored private var worker: Worker?
    private(set) var disconnecting = false
    @ObservationIgnored private var preparing: Task<Void, Never>?

    var privacy: SpacePrivacy? { status?.storage?.confidentiality }
    func privacy(of id: String) -> SpacePrivacy? {
        library.parents(of: id).reversed().compactMap(\.confidentiality).first ?? privacy
    }

    /// Disconnecting deletes these copies, and nothing else has them.
    var recovered: RecoveredFiles { profile.map { RecoveredFiles.check($0.recovered) } ?? .empty }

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
            drafts.use(DraftVault(file: DraftVault.file(in: profile), profileKey: key))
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
            if value.phase == "login" || value.phase == "removed" || (previous?.ready == true && !value.ready) {
                endSession()
            }
            if value.phase != previous?.phase { restoreDraft(value) }
            if value.ready && previous?.ready != true {
                reviewDraft()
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
        guard let status, status.ready else { return }
        if drafts.waiting {
            restoreDraft(status)
            reviewDraft()
        }
        Task { await refresh() }
    }

    func refresh() async {
        guard let worker, status?.ready == true else { return }
        _ = try? await worker.call("refresh")
        _ = try? await worker.call("activity")
    }

    /// The sign-in screen starts this by itself and also offers a button.
    /// A second call waits for the first instead of clearing its folder.
    func prepareOfflineDirectory() async {
        if let preparing { return await preparing.value }
        let setup = Task {
            defer { self.preparing = nil }
            await self.configureOfflineDirectory()
        }
        preparing = setup
        await setup.value
    }

    private func configureOfflineDirectory() async {
        guard status?.phase == "folder", let profile else { return }
        // The worker answers in order. A setup that timed out here may still
        // be creating the folder, and this waits for it and its status.
        guard await run("activity") != nil, status?.phase == "folder" else { return }
        // The worker has no folder yet. Clear what an interrupted setup left.
        if status?.folder == nil { _ = try? UnfinishedFolder.remove(profile.offline) }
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

    /// Drop everything that belongs to the account, except text the user
    /// typed and hasn't saved. The same account must sign in to continue, and
    /// disconnecting discards the text along with its sealed copy.
    private func endSession() {
        library = Library()
        activity = []
        searches = [:]
        trails = [:]
        area = .files
        drafts.endSession()
        if draft == nil { presentation = nil }
    }

    private func clear() {
        endSession()
        status = nil
        profile = nil
    }

    private func restoreDraft(_ status: Status) {
        do { try drafts.restore(status) }
        catch { self.error = error.localizedDescription }
    }

    /// Bring back unsaved text, whether or not anyone is signed in.
    func reviewDraft() {
        guard let draft, draft.edited, presentation == nil else { return }
        presentation = FilePresentation(panel: .edit(draft.item), parent: draft.item.parent)
    }

    func saveDraft() async -> Bool {
        guard let draft, let token = draft.token else { return false }
        // The app can stop before the reply arrives.
        drafts.store()
        let input = ["node": draft.item.id, "token": token, "text": draft.text]
        guard await run("saveText", input) != nil else { return false }
        drafts.saved()
        return true
    }

    #if DRIVE_TEST && targetEnvironment(simulator)
    /// Hold the simulated session through view updates and captures. A
    /// worker heartbeat must not replace it with the real session mid-test.
    func withSimulatedStatus(_ value: Status, perform: () async throws -> Void) async rethrows {
        let live = worker
        let receiveLive = live?.receive
        live?.receive = nil
        defer { live?.receive = receiveLive }
        receive(.status(value))
        try await perform()
    }
    #endif

    /// Saving a large file first can take a while. Returns what kept Drive
    /// from disconnecting. `discard` agrees to lose what couldn't be saved.
    @discardableResult
    func disconnect(discard: Bool = false) async -> HeldChanges? {
        guard let worker, let profile, !disconnecting else { return nil }
        guard !transferring else {
            error = "Finish or cancel the current transfer before disconnecting."
            return nil
        }
        disconnecting = true
        defer { disconnecting = false }
        drafts.withdraw()
        do {
            if let held = try await worker.call("disconnect", discard ? ["discard": true] : [:]).held {
                drafts.putBack()
                return held
            }
            drafts.signedOut()
            await worker.waitForExit()
            self.worker = nil
            clear()
            try await Task.detached { try profile.remove() }.value
            disconnecting = false
            await start()
        } catch {
            drafts.putBack()
            if self.worker == nil { startError = error.localizedDescription }
            else { self.error = error.localizedDescription }
        }
        return nil
    }
}
