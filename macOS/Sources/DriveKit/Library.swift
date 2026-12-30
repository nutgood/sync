import Foundation
#if os(macOS)
import FinderKit
#endif

package struct Selection: Codable, Equatable {
    package var all: Bool
    package var exceptions: Set<String>

    package init(all: Bool = true, exceptions: Set<String> = []) {
        self.all = all
        self.exceptions = exceptions
    }

    package func includes(_ top: String) -> Bool { all != exceptions.contains(top) }

    package mutating func keep(_ top: String, _ on: Bool) {
        if all == on { exceptions.remove(top) } else { exceptions.insert(top) }
    }
}

package struct Item: Decodable, Identifiable, Hashable {
    package static let root = String(repeating: "0", count: 32)
    package let id, top, parent, path, kind: String
    package let size: UInt64
    package let modified: Int64?
    package let version: String?
    package let conflict, starred, available, local, selected: Bool
    private let linked: Bool?
    package let share: String?
    private let spaceRoot: Bool?
    package let confidentiality: SpacePrivacy?
    package var ownedSpace: Bool { spaceRoot == true }
    private let readOnly: Bool?
    package var writable: Bool { available && readOnly != true }
    package var shareRoot: Bool { share == id }
    package var canOrganize: Bool { writable && !shareRoot && !conflict }
    package var inPlace: Bool { linked == true }

    package var folder: Bool { kind == "folder" }
    package var document: Bool { kind == "document" }
    package var file: Bool { kind == "file" || document }
    package var knownSize: Bool { file && (!document || local || size > 0) }
    package var name: String { (path as NSString).lastPathComponent }
    package var location: String { (path as NSString).deletingLastPathComponent }
    package var date: Date? { modified.map { Date(timeIntervalSince1970: Double($0) / 1000) } }
    package var topLevel: Bool { top == id && parent == Self.root }

    package static func ordered(_ lhs: Item, _ rhs: Item) -> Bool {
        if lhs.folder != rhs.folder { return lhs.folder }
        switch lhs.name.localizedStandardCompare(rhs.name) {
        case .orderedSame: return lhs.id < rhs.id
        case .orderedAscending: return true
        case .orderedDescending: return false
        }
    }
}

package struct Library {
    package let revision = UUID()
    package let workerRevision: UInt64
    package let items: [Item]
    package let byID: [String: Item]
    private let children: [String: [Item]]
    private let folders: [String: [Item]]

    package init(_ items: [Item] = [], workerRevision: UInt64 = 0) {
        self.workerRevision = workerRevision
        self.items = items
        self.byID = Dictionary(items.map { ($0.id, $0) }, uniquingKeysWith: { _, b in b })
        self.children = Dictionary(grouping: items, by: \.parent)
        self.folders = Dictionary(grouping: items.filter(\.folder), by: \.parent)
            .mapValues { $0.sorted(by: Item.ordered) }
    }

    package func contents(_ parent: String = Item.root) -> [Item] { children[parent] ?? [] }

    // The separate offline mirror is limited to My Drive. A shared
    // folder's local contents are managed by File Provider.
    package var roots: [Item] { contents().filter { $0.available && $0.share == nil }.sorted(by: Item.ordered) }

    package func folders(in parent: String) -> [Item] {
        folders[parent] ?? []
    }

    /// Follow the same space boundary as the worker. Build the exclusion by
    /// node ID so renames and display name adjustments cannot hide a cycle.
    package func destinations(for item: Item, matching query: String = "") -> [Item] {
        guard item.canOrganize else { return [] }
        var exclude: Set<String> = []
        var pending = item.folder ? [item.id] : []
        while let id = pending.popLast() {
            guard exclude.insert(id).inserted else { continue }
            pending.append(contentsOf: folders(in: id).map(\.id))
        }
        return items.filter {
            $0.folder && $0.writable && $0.share == item.share && !exclude.contains($0.id) &&
                (query.isEmpty || $0.path.localizedStandardContains(query))
        }.sorted { $0.path.localizedStandardCompare($1.path) == .orderedAscending }
    }

    /// Show the path to each local file without inferring that an enumerated
    /// folder, or any of the file’s siblings, has been downloaded.
    package func offlineIDs(materialized: Set<String>) -> Set<String> {
        var result = Set<String>()
        for item in items where (item.local && (item.selected || item.inPlace)) || (item.file && materialized.contains(item.id)) {
            var id = item.id
            while id != Item.root, result.insert(id).inserted, let parent = byID[id]?.parent {
                id = parent
            }
        }
        return result
    }

    package func parents(of id: String) -> [Item] {
        var result: [Item] = []
        var next = id
        var seen = Set<String>()
        while next != Item.root, let item = byID[next], seen.insert(next).inserted {
            result.append(item)
            next = item.parent
        }
        return result.reversed()
    }

    package func starred(matching query: String) -> [Item] {
        items.filter { $0.starred && (query.isEmpty || $0.name.localizedStandardContains(query)) }
    }

    package func search(_ query: String) -> [Item] {
        items.filter { $0.name.localizedStandardContains(query) }
    }
}

package struct Transfer: Decodable {
    package let direction, path: String
    package let bytes, total: UInt64
    package var uploading: Bool { direction == "upload" }
    package var fraction: Double { total == 0 ? 0 : min(1, Double(bytes) / Double(total)) }
}

package struct PendingChange: Decodable, Identifiable {
    package let id: UInt64
    package let name, state: String
    package let blocked: String?
    package let bytes, time: UInt64
    package let cancellable: Bool?
    /// Drive can never apply this change. Only this device has its content.
    package let recovery: Bool?

    package var cancelTitle: String { recovery == true ? "Recover and remove" : "Cancel upload" }
    package var cancelQuestion: String { recovery == true ? "Remove this change?" : "Cancel this upload?" }
    package var cancelMessage: String {
        let effect = recovery == true
            ? "“\(name)” can’t be applied in Drive."
            : "“\(name)” and later changes that depend on it won’t reach Drive."
        return effect + " Contents that exist only on this device move to Recovered Files first."
    }

    package var explanation: String {
        switch blocked {
        case nil: return state
        case "quota_exceeded": return "Drive is full"
        case let code?: return code.replacingOccurrences(of: "_", with: " ")
        }
    }
}

package struct Activity: Decodable, Identifiable {
    package let id, time: Int64
    package let kind, path, detail: String
    package let bytes: Int64
    package var date: Date { Date(timeIntervalSince1970: Double(time) / 1000) }
}

package struct Issue: Decodable, Hashable {
    package let path, reason: String
}

package struct Review: Decodable, Identifiable {
    package let token: String
    package let paths: [String]
    package let count: Int
    package var id: String { token }
}

package struct Approval: Decodable {
    package let code, fingerprint: String
}

package struct ConnectedDevice: Decodable, Identifiable {
    package let id, label, clientId: String
    package let current: Bool
    package let recoveryUnavailable: Bool?
    /// Name the device. “This device” is the one in the user's hands. Tell the
    /// worker if the user saw this, so it can refuse an outdated decision.
    package var removalWarning: String? {
        guard recoveryUnavailable == true else { return nil }
        return "“\(title)” may be the only device that can open some app data. Your recovery key could not open it. Save a copy of that data before you remove “\(title)”."
    }
    package var title: String { label.isEmpty ? (clientId.isEmpty ? "Device" : clientId) : label }
    package var subtitle: String {
        let shortID = String(id.prefix(12))
        if current || clientId.isEmpty || clientId == "drive-web" || label.isEmpty { return shortID }
        return clientId + " · " + shortID
    }
}

package struct PairingRequest: Codable, Identifiable, Hashable {
    package let enrollmentId, code, fingerprint, requestedKey, preselect, clientId, namespace: String
    package let deviceLabel: String?
    package var id: String { enrollmentId }
    package var drive: Bool {
        clientId == "drive-web" && namespace == "org.fsync.drive" && requestedKey == "primary"
    }
    package func approvedFields() throws -> [String: Any] {
        ["request": try JSONSerialization.jsonObject(with: JSONEncoder().encode(self))]
    }
}

package struct DeviceList: Decodable {
    package let canCancelReset: Bool?
    package let known: [ConnectedDevice]
    package let requests: [PairingRequest]
    package let revoking: Bool
}

package struct Version: Decodable, Identifiable {
    package let id, name: String
    package let head: Bool
    package let size: UInt64
    package let modified: Int64?
}

package struct Trashed: Decodable, Identifiable {
    package let id, name: String
    package let folder, shortcut: Bool
}

package struct TrashDeletion: Decodable {
    package let confirmation: String
    package let count, shortcuts: Int
}

#if os(macOS)
package struct SyncLocation: Decodable, Identifiable {
    package let id, name: String
    package let binding: FolderIdentity
    package let paused: Bool
    package var folder: Bool { binding.only == nil }
    package var url: URL {
        let root = URL(fileURLWithPath: binding.path, isDirectory: true)
        return binding.only.map { root.appendingPathComponent($0, isDirectory: false) } ?? root
    }
    package func existing(_ item: Item? = nil) throws -> URL {
        let root = try binding.checkedRoot()
        if let item, item.top != id { throw DriveError.protocolError }
        if let name = binding.only {
            if let item, !item.topLevel || item.id != id { throw DriveError.protocolError }
            guard !name.contains("/"), name != ".", name != ".." else { throw DriveError.protocolError }
            let file = root.appendingPathComponent(name, isDirectory: false)
            try FinderFiles.validateFile(file, explicitlySelected: true)
            return file
        }
        guard let item, !item.topLevel else { return root }
        guard let slash = item.path.firstIndex(of: "/") else { throw DriveError.protocolError }
        return try FinderFiles.existing(String(item.path[item.path.index(after: slash)...]), under: root)
    }
}

package struct LocationPreview: Decodable {
    package let path: String
    package let folder: Bool
    package let files, folders, skipped: Int
    package let bytes: UInt64
}

#endif

package struct Status: Decodable {
    package let phase, state, label: String
    package let storage: StorageSettings?
    package let name, drive, api, provider, detail: String?
    package let unverified, local, hasProfile: Bool
    package let account, device, space, folder: String?
    #if os(macOS)
    package let binding: FolderIdentity?
    package let locations: [SyncLocation]?
    package let locationIssues: [String: String]?
    #endif
    package let selection: Selection?
    package let busy, paused, askBeforeDelete, realtime, online: Bool
    package let uploadRate, downloadRate, pendingBytes: UInt64
    package let verified, pending: Int
    package let lastGood, used, quota: UInt64?
    package let resetAt: UInt64?
    package var resetDate: Date? { resetAt.map { Date(timeIntervalSince1970: Double($0) / 1000) } }
    package let approval: Approval?
    package let enrollmentRevision: UInt64?
    package let finderRevision: UInt64?
    package let progress: Transfer?
    package let saving: Bool?
    package let issues: [Issue]
    package let queue: [PendingChange]
    /// Queued changes whose contents are being saved before they're dropped.
    package let cancelling: [UInt64]?
    /// Queued changes that exist only on this device while it can't send them.
    package let unsaved: Int?
    package let review: Review?

    package func isCancelling(_ change: PendingChange) -> Bool { cancelling?.contains(change.id) == true }

    /// Shown before a disconnect that can't wait for the queue.
    package var unsavedWarning: String? {
        guard let unsaved, unsaved > 0 else { return nil }
        let changes = unsaved == 1 ? "1 change hasn’t" : "\(unsaved) changes haven’t"
        return "\(changes) reached Drive. Drive first saves contents that exist only on this device to Recovered Files."
    }

    package var lastSync: Date? { lastGood.map { Date(timeIntervalSince1970: Double($0) / 1000) } }
    package var ready: Bool { phase == "ready" }
    #if os(macOS)
    package var pausedLocations: Int { locations?.filter(\.paused).count ?? 0 }
    #else
    private var pausedLocations: Int { 0 }
    #endif
    package var root: URL? { folder.map { URL(fileURLWithPath: $0, isDirectory: true) } }
    package var host: String? { drive.flatMap { URL(string: $0)?.host } }
    package var headline: String {
        guard ready else {
            switch phase {
            case "removed": return "Device removed"
            case "pairing": return "Waiting for approval"
            case "login" where hasProfile: return "Sign in again"
            case "starting", "opening": return "Opening Drive"
            default: return "Set up Drive"
            }
        }
        if resetAt != nil && state == "attention" { return "Account reset scheduled" }
        switch state {
        case "synced" where pausedLocations == 1: return "1 location paused"
        case "synced" where pausedLocations > 1: return "\(pausedLocations) locations paused"
        case "synced": return "Up to date"
        case "syncing": return progress.map { $0.uploading ? "Uploading" : "Downloading" } ?? "Syncing changes"
        case "checking": return "Checking for changes"
        case "offline": return "Working offline"
        case "paused": return "Sync paused"
        case "blocked": return "Changes blocked"
        case "update": return "Update required"
        case "review": return "Review deletions"
        default: return "Needs attention"
        }
    }
    package var explanation: String? {
        if let resetDate, ready {
            return "You’ll lose access to your files on \(resetDate.formatted(date: .abbreviated, time: .shortened)). Open Devices to cancel the reset."
        }
        if let detail { return detail }
        switch state {
        case "synced" where pausedLocations > 0: return "Other locations are up to date. Resume paused items in Synced locations."
        case "offline": return "Offline files stay available. Sync resumes when Drive reconnects."
        case "blocked": return "One or more changes couldn’t be sent. Check the queue, then try again."
        case "update": return "Install a newer version of Drive to continue syncing."
        case "paused": return "Local changes stay on this device until you resume."
        default: return nil
        }
    }
}

/// The worker's answer when it didn't disconnect, because this device had
/// changes that never reached Drive. The account is still in place.
package struct HeldChanges: Decodable, Equatable {
    package let saved, failed: Int
    package let reason: String?

    /// Something is still only in the queue, or Drive couldn't even read it.
    package var incomplete: Bool { failed > 0 || saved == 0 }
    package var title: String { incomplete ? "Some changes couldn’t be saved" : "Keep your unsent changes" }
    package var message: String {
        var parts: [String] = []
        if saved > 0 {
            parts.append("Drive saved the contents of \(saved == 1 ? "1 unsent change" : "\(saved) unsent changes") to Recovered Files. Copy what you need to another place, then disconnect again.")
        }
        if incomplete {
            let count = failed == 0 ? "changes that never reached Drive" : failed == 1 ? "1 unsent change" : "\(failed) unsent changes"
            parts.append("Drive couldn’t save \(count). If you disconnect anyway, you lose them.")
            if let reason { parts.append(reason) }
        }
        return parts.joined(separator: "\n\n")
    }
}

package struct Reply: Decodable {
    package let held: HeldChanges?
    package let publication: NativePublication?
    package let plan: NativeImport?
    package let review: NativeReview?
    #if os(macOS)
    package let finder: FinderReply?
    #endif
    package let url, node: String?
    package let unlocked: Bool?
    package let backup, code, fingerprint: String?
    package let groups: [Int]?
    package let token, name, text: String?
    package let rangeData: Data?
    #if os(macOS)
    package let selection: LocationPreview?
    #endif
    package let cancelled: Bool?
    package let cancellationRequested: Bool?
    package let versions: [Version]?
    package let items: [Trashed]?
    package let snapshot: String?
    package let deletion: TrashDeletion?
    package let devices: DeviceList?
    package let unrotated, withoutHolder, incomplete, unrecoverable: Int?
    package var recoveryWarning: String? {
        var details: [String] = []
        if (unrecoverable ?? 0) > 0 {
            details.append("Your recovery key could not open some app data. Keep any device that can still open it.")
        } else if (withoutHolder ?? 0) > 0 {
            details.append("No active device can update some app keys. Use account recovery to restore write access.")
        }
        if (unrotated ?? 0) > (withoutHolder ?? 0) {
            details.append("Some app keys will update when a device with access syncs.")
        }
        if (incomplete ?? 0) > 0 {
            details.append("Some spaces still need to update. Drive will try again on the next sync.")
        }
        return details.isEmpty ? nil : "Device removed. " + details.joined(separator: " ")
    }
    package let bytes: UInt64?
}

package enum DriveError: LocalizedError {
    case message(String)
    case closed
    case protocolError
    package var errorDescription: String? {
        switch self {
        case .message(let text): return text
        case .closed: return "The sync service stopped. Restart Drive to reconnect."
        case .protocolError: return "The app and its sync service don’t match. Install the complete Drive app."
        }
    }
}
