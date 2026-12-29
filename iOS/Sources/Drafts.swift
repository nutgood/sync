import CryptoKit
import Foundation

/// Unsaved text belongs to one account on one server.
struct DraftOwner: Codable, Equatable {
    let server, account: String

    init?(_ status: Status?) {
        guard let server = status?.api, let account = status?.account else { return nil }
        self.server = server
        self.account = account
    }
}

/// Everything needed to continue an edit in a later launch. The worker's
/// edit base isn't here, because it ends with the session that issued it.
struct SavedDraft: Codable {
    /// The fields that identify a file. The listing supplies its current
    /// state, so the rest only has to satisfy Item's decoder.
    private struct Source: Codable {
        let id, top, parent, path, kind: String
        let size: UInt64
        let share: String?
        var available = true
        var conflict = false
        var starred = false
        var local = false
        var selected = false
    }

    let owner: DraftOwner
    let original: String
    private let source: Source
    private let text: String

    init(_ draft: TextDraft, original: String, owner: DraftOwner) {
        let item = draft.item
        self.owner = owner
        source = Source(id: item.id, top: item.top, parent: item.parent, path: item.path,
                        kind: item.kind, size: item.size, share: item.share)
        self.original = original
        text = draft.text
    }

    /// The result can't be saved until the file is opened and compared again.
    func open() throws -> TextDraft? {
        let item = try JSONDecoder().decode(Item.self, from: JSONEncoder().encode(source))
        var draft = TextDraft(item: item, version: "", token: "", text: original)
        draft.text = text
        return TextDraft.surviving(draft)
    }
}

/// One sealed file inside the profile. Removing the profile deletes both the
/// file and the only key that opens it. The profile is excluded from backups
/// and its key never leaves this device.
struct DraftVault {
    private static let context = Data("org.fsync.drive.ios draft 1".utf8)
    let file: URL
    private let key: SymmetricKey
    /// Text the user agreed to lose, in case signing out is interrupted.
    private var withdrawn: URL { file.appendingPathExtension("withdrawn") }

    /// Derive a separate key, so the app doesn't hold on to the replica's.
    init(file: URL, profileKey: Data) {
        self.file = file
        key = HKDF<SHA256>.deriveKey(inputKeyMaterial: SymmetricKey(data: profileKey),
                                     info: Self.context, outputByteCount: 32)
    }

    static func file(in profile: Profile) -> URL {
        profile.directory.deletingLastPathComponent().appendingPathComponent("Draft", isDirectory: false)
    }

    var exists: Bool { FileManager.default.fileExists(atPath: file.path) }

    func write(_ draft: SavedDraft) throws {
        let box = try AES.GCM.seal(JSONEncoder().encode(draft), using: key, authenticating: Self.context)
        guard let bytes = box.combined else { throw DriveError.protocolError }
        // Locking the phone sends the app to the background. This class can
        // still create a file then, but needs an unlocked phone to read it.
        try bytes.write(to: file, options: [.atomic, .completeFileProtectionUnlessOpen])
    }

    func read() throws -> SavedDraft {
        let box = try AES.GCM.SealedBox(combined: Data(contentsOf: file))
        return try JSONDecoder().decode(SavedDraft.self, from: AES.GCM.open(box, using: key, authenticating: Self.context))
    }

    func remove() throws { try Self.delete(file) }

    func withdraw() throws {
        try Self.delete(withdrawn)
        if exists { try FileManager.default.moveItem(at: file, to: withdrawn) }
    }

    func putBack() throws {
        guard FileManager.default.fileExists(atPath: withdrawn.path) else { return }
        try FileManager.default.moveItem(at: withdrawn, to: file)
    }

    func discardWithdrawn() throws { try Self.delete(withdrawn) }

    private static func delete(_ url: URL) throws {
        do { try FileManager.default.removeItem(at: url) }
        catch let error as CocoaError where error.code == .fileNoSuchFile {}
    }
}

/// The text being edited and its sealed copy. The copy exists only while
/// there are unsaved edits. All file work is small and runs in order on the
/// main actor, so a late write can never bring back discarded text.
@MainActor @Observable
final class Drafts {
    private(set) var current: TextDraft?
    /// An earlier launch left text that hasn't been opened yet.
    private(set) var waiting = false
    /// The latest edits exist only in memory.
    private(set) var exposed = false
    @ObservationIgnored private var vault: DraftVault?
    @ObservationIgnored private var owner: DraftOwner?
    @ObservationIgnored private var original = ""
    @ObservationIgnored private var stored = false
    @ObservationIgnored private var withdrawn = false
    @ObservationIgnored private var timer: Task<Void, Never>?

    var unsaved: Bool { waiting || current?.edited == true }

    /// Start using a profile. This never opens or shows its text.
    func use(_ vault: DraftVault) {
        self.vault = vault
        try? vault.discardWithdrawn()
        waiting = current == nil && vault.exists
    }

    /// Open the stored text once the worker confirms whose session this is.
    func restore(_ status: Status) throws {
        if current != nil {
            // The worker only accepts the same account again. Don't depend on it.
            if status.ready, let reader = DraftOwner(status), let owner, reader != owner {
                store()
                release()
            }
            return
        }
        guard waiting, !withdrawn, let vault else { return }
        switch status.phase {
        // A removed device never becomes ready again. Let its user export.
        case "ready", "removed", "restricted": break
        default: return
        }
        do {
            let saved = try vault.read()
            guard belongs(saved.owner, to: status) else { waiting = false; return }
            guard let draft = try saved.open() else { waiting = false; try? vault.remove(); return }
            current = draft
            owner = saved.owner
            original = saved.original
            stored = true
            waiting = false
        } catch let error where error is CryptoKitError || error is DecodingError {
            // Trying again can't help, and the file would block new drafts.
            waiting = false
            try? vault.remove()
            throw DriveError.message("Drive couldn’t recover the text you hadn’t saved.")
        } catch {
            throw DriveError.message("Drive couldn’t open the text you hadn’t saved. Reopen Drive to try again.")
        }
    }

    private func belongs(_ owner: DraftOwner, to status: Status) -> Bool {
        if status.ready { return DraftOwner(status) == owner }
        // The worker may no longer name the account of a removed device.
        return status.api == owner.server && (status.account ?? owner.account) == owner.account
    }

    func open(_ item: Item, version: String, token: String, text: String, for status: Status?) {
        guard current?.edited != true else { return }
        current = TextDraft(item: item, version: version, token: token, text: text)
        original = text
        owner = DraftOwner(status)
        exposed = false
    }

    func edit(_ text: String) {
        current?.text = text
        changed()
    }

    func attach(token: String, contents: String, version: String) {
        current?.attach(token: token, contents: contents, version: version)
        if current?.attached == true { original = contents }
        changed()
    }

    /// Call only after the worker confirmed the save.
    func saved() {
        guard let text = current?.text else { return }
        original = text
        current?.saved()
        changed()
    }

    func discard() {
        current = nil
        changed()
    }

    /// Unchanged text is only a copy of the file. Don't hold on to it.
    func close() {
        if current?.edited != true { discard() }
    }

    func endSession() { current = TextDraft.surviving(current) }

    /// Write at most once a second while typing, even without a pause.
    /// Remove the copy at once when nothing is left to save.
    private func changed() {
        guard current?.edited == true else { return store() }
        guard timer == nil else { return }
        timer = Task { [weak self] in
            try? await Task.sleep(for: .seconds(1))
            guard !Task.isCancelled else { return }
            self?.store()
        }
    }

    /// Bring the sealed copy up to date. Also call this when leaving the
    /// foreground. The system can end the app at any time after that.
    func store() {
        timer?.cancel()
        timer = nil
        guard !withdrawn else { return }
        guard let current, current.edited else {
            exposed = false
            // If this fails, the next call tries again.
            if stored, (try? vault?.remove()) != nil { stored = false }
            return
        }
        // Never replace text from an earlier launch that couldn't be opened.
        guard let vault, let owner, !waiting else { exposed = true; return }
        do {
            try vault.write(SavedDraft(current, original: original, owner: owner))
            stored = true
            exposed = false
        } catch { exposed = true }
    }

    /// Set the stored text aside before signing out. If the app stops before
    /// that finishes, the next launch deletes the text instead of showing it.
    func withdraw() {
        store()
        withdrawn = true
        try? vault?.withdraw()
    }

    /// Signing out was refused, so nothing was discarded.
    func putBack() {
        guard withdrawn else { return }
        withdrawn = false
        do { try vault?.putBack() } catch { exposed = true }
        store()
    }

    /// The account is gone from this device.
    func signedOut() {
        try? vault?.discardWithdrawn()
        try? vault?.remove()
        release()
        withdrawn = false
        vault = nil
    }

    /// Forget the text in memory without touching the stored copy.
    private func release() {
        timer?.cancel()
        timer = nil
        current = nil
        owner = nil
        original = ""
        waiting = false
        stored = false
        exposed = false
    }
}
