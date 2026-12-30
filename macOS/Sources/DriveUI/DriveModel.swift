import AppKit
import Combine
import DriveKit
import SwiftUI

enum Destination: String, Identifiable, CaseIterable {
    case drive = "My Drive", recent = "Recent", favorites = "Starred", offline = "On This Mac"
    case activity = "Activity", issues = "Sync issues", devices = "Devices", trash = "Trash"
    case locations = "Synced locations"
    var id: Self { self }
    var icon: String {
        switch self {
        case .drive: return "externaldrive.fill"
        case .recent: return "clock"
        case .favorites: return "star"
        case .offline: return "laptopcomputer"
        case .locations: return "folder.badge.gearshape"
        case .activity: return "arrow.up.arrow.down"
        case .issues: return "exclamationmark.triangle"
        case .devices: return "laptopcomputer.and.iphone"
        case .trash: return "trash"
        }
    }
    var showsItems: Bool { [.drive, .recent, .favorites, .offline].contains(self) }
}

enum FileChange: String {
    case rename = "Rename", move = "Move", trash = "Move to Trash"
}

enum Panel: Identifiable {
    case choose, review(Review), history(Item), newFolder, newDocument, availability(Item), account
    case newSpace, unlockSpaces, copyEntry(Item)
    case change(Item, FileChange, UInt64)
    var id: String {
        switch self {
        case .choose: return "choose"
        case .review(let value): return "review-" + value.token
        case .history(let item): return "history-" + item.id
        case .newSpace: return "newSpace"
        case .unlockSpaces: return "unlockSpaces"
        case .copyEntry(let item): return "copy-" + item.id
        case .newFolder: return "newFolder"
        case .newDocument: return "newDocument"
        case .availability(let item): return "availability-" + item.id
        case .account: return "account"
        case .change(let item, let change, _): return change.rawValue + item.id
        }
    }
}

/// The installed profile behind a session. Test fixtures that connect without
/// one never register a Finder location.
struct Enrollment {
    let finderID: String
    let remove: () throws -> Void
}

@MainActor
package final class DriveModel: ObservableObject {
    @Published var status: Status?
    @Published private(set) var finder = FinderDomain.State()
    private var domain: FinderDomain?
    private var finderPreference: String { "DriveFinderOff." + (enrollment?.finderID ?? "") }
    var finderSystem: FinderSystem?
    var reveal: ([URL]) -> Void = { NSWorkspace.shared.activateFileViewerSelecting($0) }
    var openFolder: (URL) -> Bool = { NSWorkspace.shared.open($0) }
    @Published var library = Library() {
        didSet { updateOfflineIDs() }
    }
    private(set) var offlineIDs = Set<String>()
    @Published var expandedFolders = Set<String>()
    private var quickLookAccess: URL?
    private var previewID = UUID()
    @Published var activity: [Activity] = []
    @Published var destination: Destination? = .drive
    @Published var parent = Item.root
    @Published var search = ""
    @Published var selected: String?
    @Published var panel: Panel?
    @Published var preview: URL?
    @Published var error: String?
    @Published var offlineError: String?
    @Published var authorizing = false
    @Published var inFlight = 0
    @Published var importing: String?
    @Published var saving: String?
    @Published var disconnectPrompt = false
    @Published private(set) var unsentChanges = false
    @Published var disconnected = false

    var blocked: Bool { inFlight > 0 }
    var tab: Destination { destination ?? .drive }
    var current: Item? { library.byID[parent] }
    var chosen: Item? { selected.flatMap { library.byID[$0] } }
    var transferring: Bool { importing != nil || saving != nil }
    var canImport: Bool {
        guard status?.ready == true, tab == .drive, search.isEmpty, !transferring else { return false }
        if parent == Item.root { return true }
        guard let current, current.writable, current.folder else { return false }
        return current.selected ? current.local : status?.paused == false
    }

    private(set) var worker: Worker?
    private var enrollment: Enrollment?
    private var dataDirectory: URL?
    private var watcher: FolderWatch?
    private var locationWatches: [String: (URL, FolderWatch)] = [:]
    private var watchRetry: Task<Void, Never>?
    var watchLocation: (URL, String?, @escaping () -> Void) throws -> FolderWatch = {
        try FolderWatch(root: $0, file: $1, changed: $2)
    }
    @Published private(set) var watchIssues: [String: String] = [:]
    private var watched: URL?
    private var workspaceEvents: AnyCancellable?
    private var closing = false
    private var opening = false
    @Published private(set) var disconnecting = false
    private let login = BrowserLogin()
    private var quickLookDirectory: URL?

    package init(workspace center: NotificationCenter? = nil) {
        let workspace = center ?? NSWorkspace.shared.notificationCenter
        workspaceEvents = Publishers.Merge3(
            workspace.publisher(for: NSWorkspace.didWakeNotification),
            workspace.publisher(for: NSWorkspace.didMountNotification),
            workspace.publisher(for: NSWorkspace.didUnmountNotification)
        )
        .debounce(for: .milliseconds(400), scheduler: DispatchQueue.main)
        .sink { [weak self] _ in self?.workspaceChanged() }
    }

    private func workspaceChanged() {
        guard let status, status.ready, !closing, let worker else { return }
        // A volume at the old path can have a new vnode. Reattach both
        // watches and let the helper re-check the original folder identity.
        watcher = nil
        locationWatches = [:]
        watchIssues = [:]
        watched = nil
        if status.paused { return }
        Task { _ = try? await worker.call("refresh") }
    }

    package func start() async {
        guard worker == nil, !opening else { return }
        opening = true
        defer { opening = false }
        offlineError = nil
        error = nil
        disconnected = false
        do {
            let (profile, key) = try Profile.open()
            let enrollment = Enrollment(finderID: profile.finderID, remove: profile.remove)
            if UserDefaults.standard.bool(forKey: Self.signedOut(enrollment)) {
                await retire(enrollment)
                return
            }
            let binary = Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/drive-desktop")
            try await connect(executable: binary, directory: profile.directory, key: key, enrollment: enrollment)
        } catch {
            await stop()
            offlineError = error.localizedDescription
        }
    }

    func connect(executable: URL, directory: URL, key: Data, computerName: String? = nil,
                 enrollment: Enrollment? = nil) async throws {
        self.enrollment = enrollment
        dataDirectory = directory
        let service = try Worker(executable: executable, directory: directory)
        worker = service
        service.receive = { [weak self] in self?.receive($0) }
        service.stopped = { [weak self] error in
            guard let self, !self.closing, self.status?.phase != "disconnected" else { return }
            self.watcher = nil
            self.stopRetryingWatches()
            self.locationWatches = [:]
            self.watchIssues = [:]
            self.watched = nil
            self.worker = nil
            self.forgetWorkerState()
            self.offlineError = error.localizedDescription
        }
        let label = String((computerName ?? Host.current().localizedName ?? "Mac").prefix(24))
        try await service.call("unlock", ["key": key.hexadecimal, "label": "Drive for Mac · " + label])
    }

    /// The next worker must bind its own Finder channel. Its first status can
    /// already be ready, so never compare it with one from the last worker.
    private func forgetWorkerState() {
        domain?.stop()
        domain = nil
        finder = FinderDomain.State()
        status = nil
        panel = nil
    }

    func receive(_ event: Event) {
        switch event {
        case .status(let next):
            let wasReady = status?.ready == true
            status = next
            if next.ready && !wasReady, !closing, let enrollment, let worker {
                let session = domain ?? FinderDomain(id: enrollment.finderID, worker: worker, system: finderSystem)
                domain = session
                session.changed = { [weak self, weak session] state in
                    guard let self, self.domain === session else { return }
                    self.receiveFinder(state)
                }
                if !UserDefaults.standard.bool(forKey: finderPreference) { session.connect() }
            } else if wasReady && !next.ready {
                domain?.stop()
            }
            domain?.update(next)
            if !next.ready {
                panel = nil
                if next.phase != "folder" { library = Library() }
                if next.phase == "removed" || next.phase == "login" { activity = [] }
            }
            let root = next.ready ? next.root : nil
            updateWatches(next)
            if root != watched {
                watcher = nil
                watched = root
                if let root {
                    do {
                        watcher = try FolderWatch(root: root) { [weak self] in self?.notifyChange() }
                    } catch { self.error = error.localizedDescription }
                }
            }
        case .library(let value):
            if finder.connected {
                var parents = Set<String>()
                for row in value.items where row != library.byID[row.id] {
                    parents.insert(row.parent)
                    if let old = library.byID[row.id] { parents.insert(old.parent) }
                }
                for old in library.items where value.byID[old.id] == nil { parents.insert(old.parent) }
                domain?.notify(parents)
            }
            library = value
            if parent != Item.root, value.byID[parent]?.folder != true { parent = Item.root }
            expandedFolders = expandedFolders.filter { value.byID[$0]?.folder == true }
            if let selected, value.byID[selected] == nil { self.selected = nil }
        case .activity(let list): activity = list
        }
    }

    private func updateWatches(_ status: Status) {
        let links = worker != nil && status.ready && !status.paused ? (status.locations ?? []).filter { !$0.paused } : []
        let paths = Dictionary(links.map { ($0.id, $0.url) }, uniquingKeysWith: { _, b in b })
        locationWatches = locationWatches.filter { paths[$0.key] == $0.value.0 }
        var errors = watchIssues.filter { paths[$0.key] != nil }
        for link in links where locationWatches[link.id] == nil && errors[link.id] == nil {
            let directory = URL(fileURLWithPath: link.binding.path, isDirectory: true)
            do {
                let watch = try watchLocation(directory, link.binding.only) { [weak self] in self?.notifyChange() }
                locationWatches[link.id] = (link.url, watch)
            } catch { errors[link.id] = error.localizedDescription }
        }
        if watchIssues != errors { watchIssues = errors }
        if errors.isEmpty { stopRetryingWatches() }
        else if watchRetry == nil {
            watchRetry = Task { [weak self] in
                do { try await Task.sleep(for: .seconds(30)) } catch { return }
                self?.retryWatches()
            }
        }
    }

    func retryWatches() {
        stopRetryingWatches()
        guard !closing, let status, worker != nil else { return }
        watchIssues = [:]
        updateWatches(status)
        notifyChange()
    }

    private func stopRetryingWatches() {
        watchRetry?.cancel()
        watchRetry = nil
    }

    private func notifyChange() {
        guard let worker, !closing else { return }
        Task { _ = try? await worker.call("changed") }
    }

    @discardableResult
    func run(_ action: String, _ fields: [String: Any] = [:], quiet: Bool = false) async -> Reply? {
        guard let worker, !closing else { return nil }
        if !quiet { inFlight += 1 }
        defer { if !quiet { inFlight -= 1 } }
        do {
            let result = try await worker.call(action, fields)
            return result.cancelled == true ? nil : result
        }
        catch {
            if !closing { self.error = error.localizedDescription }
            return nil
        }
    }

    func send(_ action: String, _ fields: [String: Any] = [:]) {
        Task { await run(action, fields) }
    }

    /// Drive answers once the contents are safe. Nothing else has to wait.
    func cancelUpload(_ change: PendingChange) {
        Task { await run("cancelUpload", ["intent": change.id], quiet: true) }
    }

    func signIn() {
        Task { [self] in
            guard let path = await run("beginOidc")?.url, let url = URL(string: path) else { return }
            authorizing = true
            login.launch(url) { [weak self] result in
                guard let self, self.authorizing else { return }
                self.authorizing = false
                switch result {
                case .success(let url): self.send("finishOidc", ["callback": url.absoluteString])
                case .failure(let error): self.error = error.localizedDescription
                case nil: break
                }
            }
        }
    }

    func cancelLogin() {
        authorizing = false
        login.cancel()
    }

    package func openURL(_ url: URL) {
        guard authorizing, status?.phase == "login", url.scheme == "org.fsync.drive.mac",
              url.host == "login", url.path == "/callback" else { return }
        cancelLogin()
        send("finishOidc", ["callback": url.absoluteString])
    }

    func receiveFinder(_ state: FinderDomain.State) {
        let previous = finder.materialized
        finder = state
        if previous != state.materialized { updateOfflineIDs() }
    }

    private func updateOfflineIDs() {
        offlineIDs = library.offlineIDs(materialized: finder.materialized)
        if tab == .offline, parent != Item.root, !offlineIDs.contains(parent) {
            parent = library.parents(of: parent).last(where: { offlineIDs.contains($0.id) })?.id ?? Item.root
        }
    }

    func downloaded(_ item: Item) -> Bool {
        item.local || (item.file && finder.materialized.contains(item.id))
    }

    func browserItems() -> [Item] {
        let query = search.trimmingCharacters(in: .whitespacesAndNewlines)
        if !query.isEmpty { return library.search(query) }
        switch tab {
        case .drive: return library.contents(parent)
        case .recent: return library.items.filter { !$0.folder && $0.modified != nil }
        case .offline: return library.contents(parent).filter { offlineIDs.contains($0.id) }
        case .favorites: return library.items.filter(\.starred)
        default: return []
        }
    }

    func enclosingFolder() {
        guard let current, search.isEmpty else { return }
        go(tab, folder: current.parent)
    }

    func go(_ newTab: Destination, folder: String = Item.root) {
        destination = newTab
        search = ""
        selected = nil
        parent = folder
        if newTab == .drive {
            expandedFolders.formUnion(library.parents(of: folder).map(\.id))
        }
    }

    func organize(_ item: Item, _ change: FileChange) {
        guard item.canOrganize, library.byID[item.id] == item else { return }
        error = nil
        panel = .change(item, change, library.workerRevision)
    }

    func openWeb() {
        guard let drive = status?.drive, let url = URL(string: drive),
              ["https", "http"].contains(url.scheme) else { return }
        NSWorkspace.shared.open(url)
    }

    func enableFinder() {
        guard let domain else { return }
        UserDefaults.standard.removeObject(forKey: finderPreference)
        domain.connect()
    }

    func disableFinder() {
        guard let domain else { return }
        Task {
            do {
                let kept = try await domain.remove()
                UserDefaults.standard.set(true, forKey: finderPreference)
                if let kept { reveal([kept]) }
            } catch {
                self.error = error.localizedDescription
                domain.connect()
            }
        }
    }

    func showInFinder(_ id: String = Item.root, reveal: Bool = false) {
        guard finder.connected, let domain else { showFolder(); return }
        Task {
            do {
                let url = try await domain.url(for: id)
                let access = url.startAccessingSecurityScopedResource()
                defer { if access { url.stopAccessingSecurityScopedResource() } }
                if reveal { NSWorkspace.shared.activateFileViewerSelecting([url]) }
                else if !NSWorkspace.shared.open(url) { self.error = "Finder couldn’t open this item." }
            } catch { self.error = error.localizedDescription }
        }
    }

    func downloadInFinder(_ item: Item) {
        guard let domain, finder.connected else { return }
        Task {
            do { try await domain.download(item.id) }
            catch { self.error = error.localizedDescription }
        }
    }

    func showFolder(recovered: Bool = false) {
        if recovered {
            // The per-location menus disappear on sign-out. Check the
            // same folders as the disconnect warning, including links.
            let folders = recoveryFolders
            let copies = folders.filter { $0.files == .present }.compactMap { $0.url }
            var failed = folders.contains { $0.files == .unreadable }
            if copies.isEmpty, !failed, let empty = folders.first?.url {
                failed = !openFolder(empty)
            } else {
                for folder in copies {
                    if !openFolder(folder) { failed = true }
                }
            }
            if failed { error = "Drive couldn’t open all Recovered Files. Check that each disk is connected and readable." }
            return
        }
        guard let binding = status?.binding else { return }
        do {
            let folder = try binding.checkedRoot()
            if !openFolder(folder) { error = "The Drive folder is unavailable. Reconnect its disk and try again." }
        } catch { self.error = error.localizedDescription }
    }

    func localURL(_ item: Item) throws -> URL {
        guard item.local, let status else { throw DriveError.protocolError }
        if item.inPlace {
            guard let link = status.locations?.first(where: { $0.id == item.top }) else { throw DriveError.protocolError }
            return try link.existing(item)
        }
        guard let binding = status.binding else { throw DriveError.protocolError }
        return try FinderFiles.existing(item.path, under: binding.checkedRoot())
    }

    func show(_ item: Item, reveal: Bool = false) {
        if item.folder && !reveal {
            go(tab == .offline && search.isEmpty ? .offline : .drive, folder: item.id)
            return
        }
        guard item.available else { openWeb(); return }
        guard item.local else {
            if finder.connected { showInFinder(item.id, reveal: reveal); return }
            if item.file && !reveal { quickLook(item) }
            return
        }
        do {
            let url = try localURL(item)
            if reveal { NSWorkspace.shared.activateFileViewerSelecting([url]) }
            else if !NSWorkspace.shared.open(url) { error = "No app could open this file. Try Show in Finder." }
        } catch { self.error = error.localizedDescription }
    }

    func quickLook(_ item: Item) {
        guard item.available, item.file, status?.ready == true else { return }
        guard downloaded(item) || !transferring else { return }
        guard downloaded(item) || status?.paused == false else {
            error = "Resume sync to preview online-only files."
            return
        }
        do {
            clearPreview()
            if item.local { preview = try localURL(item); return }
            if downloaded(item), let domain, finder.connected {
                let id = previewID
                Task {
                    do {
                        let url = try await domain.url(for: item.id)
                        guard previewID == id, !closing, self.domain === domain else { return }
                        if url.startAccessingSecurityScopedResource() { quickLookAccess = url }
                        preview = url
                    } catch { if previewID == id { self.error = error.localizedDescription } }
                }
                return
            }
            let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
            quickLookDirectory = directory
            let dest = directory.appendingPathComponent(item.name)
            saving = item.name
            Task {
                defer { saving = nil }
                guard await run("download", ["node": item.id, "destination": dest.path], quiet: true) != nil,
                      !closing, quickLookDirectory == directory else {
                    if quickLookDirectory == directory { quickLookDirectory = nil }
                    try? FileManager.default.removeItem(at: directory)
                    return
                }
                preview = dest
            }
        } catch { self.error = error.localizedDescription }
    }

    func clearPreview() {
        previewID = UUID()
        quickLookAccess?.stopAccessingSecurityScopedResource()
        quickLookAccess = nil
        preview = nil
        if let dir = quickLookDirectory { try? FileManager.default.removeItem(at: dir) }
        quickLookDirectory = nil
    }

    func save(_ item: Item, version: Version? = nil) {
        guard !transferring else { return }
        let dialog = NSSavePanel()
        dialog.title = version == nil ? "Download a copy" : "Save version"
        dialog.nameFieldStringValue = item.name
        dialog.canCreateDirectories = true
        guard dialog.runModal() == .OK, let url = dialog.url else { return }
        let copy: SavedCopy
        do { copy = try SavedCopy(url, protecting: dataDirectory) }
        catch { self.error = error.localizedDescription; return }
        var args: [String: Any] = ["node": item.id, "destination": copy.download.path]
        if let version { args["version"] = version.id }
        saving = item.name
        Task {
            defer { copy.discard(); saving = nil }
            guard await run("download", args, quiet: true) != nil else { return }
            do {
                try copy.commit()
                reveal([url])
            } catch { self.error = error.localizedDescription }
        }
    }

    func chooseImport() {
        let dialog = NSOpenPanel()
        dialog.allowsMultipleSelection = true
        dialog.canChooseDirectories = false
        dialog.prompt = "Add to Drive"
        if dialog.runModal() == .OK { importFiles(dialog.urls) }
    }

    func importFiles(_ urls: [URL]) {
        guard canImport, let binding = status?.binding, !urls.isEmpty else { return }
        if let duplicate = urls.first(where: { url in
            library.contents(parent).contains { $0.name.caseInsensitiveCompare(url.lastPathComponent) == .orderedSame }
        }) {
            error = "“\(duplicate.lastPathComponent)” already exists in Drive. Rename the copy before adding it."
            return
        }
        // Capture the folder ID now. Navigating during a batch must never
        // redirect the remaining files or pin a large online-only folder.
        if let target = current, !target.selected {
            importing = urls[0].lastPathComponent
            Task {
                defer { importing = nil }
                for source in urls {
                    do { try FinderFiles.validateFile(source) }
                    catch { self.error = error.localizedDescription; return }
                    importing = source.lastPathComponent
                    guard await run("upload", ["parent": target.id, "source": source.path], quiet: true) != nil else { return }
                }
            }
            return
        }
        do {
            let root = try binding.checkedRoot()
            let folder = try current.map { try FinderFiles.existing($0.path, under: root) } ?? root
            importing = urls[0].lastPathComponent
            Task {
                defer { importing = nil; notifyChange() }
                for source in urls {
                    importing = source.lastPathComponent
                    do {
                        _ = try await Task.detached(priority: .utility) {
                            _ = try binding.checkedRoot()
                            return try FinderFiles.copy(source, into: folder)
                        }.value
                    } catch { self.error = error.localizedDescription; return }
                }
            }
        } catch { self.error = error.localizedDescription }
    }

    /// Ask the system right before showing the confirmation.
    func checkUnsentChanges() async {
        guard let enrollment else { unsentChanges = false; return }
        unsentChanges = await FinderDomain.unsent(id: enrollment.finderID, system: finderSystem)
    }

    /// Drive can't show these copies any more once it is disconnected.
    private var recoveryBindings: [FolderIdentity] {
        [status?.binding].compactMap { $0 } + (status?.locations ?? []).map(\.binding)
    }

    var hasRecoveryFolders: Bool { !recoveryBindings.isEmpty }

    private var recoveryFolders: [(url: URL?, files: RecoveredFiles)] {
        recoveryBindings.map { binding in
            let url = try? binding.checkedRoot(recovered: true)
            return (url, url.map(RecoveredFiles.check) ?? .unreadable)
        }
    }

    /// Why this Mac may have changes that Drive never received. Every step
    /// that stops syncing them shows this.
    private var unsentWarning: String? {
        let missed = "Changes made on this Mac since then may not have reached Drive."
        switch status?.phase {
        case "ready" where status?.paused == true:
            return "Drive is paused. \(missed) To send them, resume sync and wait until Drive is up to date."
        case "ready" where status?.online == false:
            return "Drive is offline. Changes made on this Mac may not have reached Drive. To send them, reconnect and wait until Drive is up to date."
        case "login" where status?.hasProfile == true:
            return "Drive is signed out. \(missed) To send them, sign in again and wait until Drive is up to date."
        case "removed", "restricted":
            return "This Mac lost access to Drive. \(missed)"
        default:
            return unsentChanges
                ? "Some changes made in Finder may not have reached Drive. Only the copies on this Mac have them." : nil
        }
    }

    var finderRemovalMessage: String {
        let message = "macOS will keep downloaded files on this Mac. The offline folder, synced locations and files in Drive won’t be removed."
        return [unsentWarning, message].compactMap { $0 }.joined(separator: "\n\n")
    }

    var disconnectMessage: String {
        var parts = [unsentWarning, status?.unsavedWarning].compactMap { $0 }
        parts.append("Your Finder files will stay on this Mac and stop syncing. Drive will remove this account’s local sync data. Reconnecting requires approval and a new empty folder.")
        let folders = recoveryFolders
        if folders.contains(where: { $0.files == .present }) {
            parts.append("Recovered Files stay in hidden folders that Drive can’t open afterwards. Choose Show Recovered Files and copy what you need first.")
        }
        if folders.contains(where: { $0.files == .unreadable }) {
            parts.append("Drive couldn’t check Recovered Files in every location. Reconnect any missing disks and check those folders before disconnecting.")
        }
        return parts.joined(separator: "\n\n")
    }

    /// Saving a large file first can take a while. Returns what kept Drive
    /// from disconnecting. `discard` agrees to lose what couldn't be saved.
    @discardableResult
    func disconnect(discard: Bool = false) async -> HeldChanges? {
        guard !disconnecting else { return nil }
        guard importing == nil, saving == nil, let enrollment, let worker else {
            error = "Finish any file copies before signing out."
            return nil
        }
        disconnecting = true
        defer { disconnecting = false }
        // The worker checks for pending changes and signs out in one step. Ask
        // it first, so that a refusal leaves the Finder location untouched.
        guard let reply = await run("disconnect", discard ? ["discard": true] : [:]) else { return nil }
        if let held = reply.held { return held }
        UserDefaults.standard.set(true, forKey: Self.signedOut(enrollment))
        await worker.waitForExit()
        self.worker = nil
        status = nil
        activity = []
        library = Library()
        clearPreview()
        go(.drive)
        await retire(enrollment)
        return nil
    }

    private static func signedOut(_ enrollment: Enrollment) -> String { "DriveSignedOut." + enrollment.finderID }

    /// Finish a sign-out the worker has confirmed. Keep the profile until the
    /// Finder location is gone, because its ID is the only way to find that
    /// location again. "Try again" and the next launch both resume here.
    func retire(_ enrollment: Enrollment) async {
        self.enrollment = enrollment
        let kept: URL?
        do {
            if let domain { kept = try await domain.remove() }
            else { kept = try await FinderDomain.remove(id: enrollment.finderID, system: finderSystem) }
        } catch {
            offlineError = "You’re signed out, but Finder couldn’t remove the Drive location. Your downloaded files are still there. \(error.localizedDescription)"
            return
        }
        domain = nil
        finder = FinderDomain.State()
        if let kept { reveal([kept]) }
        do {
            try enrollment.remove()
            UserDefaults.standard.removeObject(forKey: finderPreference)
            UserDefaults.standard.removeObject(forKey: Self.signedOut(enrollment))
            self.enrollment = nil
            disconnected = true
        } catch { offlineError = error.localizedDescription }
    }

    package func stop() async {
        closing = true
        stopRetryingWatches()
        cancelLogin()
        watcher = nil
        locationWatches = [:]
        watched = nil
        await domain?.close()
        await worker?.waitForExit()
        worker = nil
        forgetWorkerState()
        clearPreview()
        closing = false
    }
}
