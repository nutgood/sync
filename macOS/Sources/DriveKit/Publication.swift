import Foundation

/// The committed tree and the separate copy published by a native pool can
/// be at different revisions. Never present the latter as device sync state.
package struct NativePublication: Decodable, Sendable, Equatable {
    package enum Layout: String, Decodable, Sendable { case managed, native }
    package enum Phase: String, Decodable, Sendable {
        case managed, pending, published, paused, failed
        case awaitingApproval = "awaiting_approval"
    }

    package let spaceID: String
    package let confidentiality: SpacePrivacy
    package let layout: Layout
    package let head: UInt64
    package let published: UInt64?
    package let state: Phase
    package let reason: String?
    package let source: String?
    private let permission: Bool
    private let checkedMS: UInt64?

    private enum CodingKeys: String, CodingKey {
        case spaceID = "space_id", checkedMS = "checked_ms", permission = "can_activate"
        case source = "import"
        case confidentiality, layout, head, published, state, reason
    }

    package var checked: Date? {
        checkedMS.map { Date(timeIntervalSince1970: Double($0) / 1_000) }
    }

    package var canApprove: Bool {
        layout == .native && confidentiality == .plaintext && permission &&
            (state == .awaitingApproval || state == .paused)
    }

    package var label: String {
        if canApprove { return source == nil ? "Review access" : "Review import" }
        switch state {
        case .managed: return "Managed"
        case .awaitingApproval: return "Waiting for owner"
        case .pending: return "Publishing"
        case .published: return published == head ? "Published" : "Publishing"
        case .paused: return "Publication paused"
        case .failed: return "Publication delayed"
        }
    }

    /// Only submit the source we showed the owner. The helper resolves
    /// the projected root again, then the SDK checks the exact source ticket.
    package func approvalFields(root: String, plan: NativeImport?) throws -> [String: Any] {
        guard canApprove, plan?.name == source else { throw DriveError.protocolError }
        var result: [String: Any] = ["node": root, "space": spaceID]
        if let plan {
            guard plan.spaceID == spaceID else { throw DriveError.protocolError }
            result["plan"] = try JSONSerialization.jsonObject(with: JSONEncoder().encode(plan))
        }
        return result
    }
}

package struct NativeImport: Codable, Sendable, Equatable {
    package let spaceID, name: String
    package let files, folders, bytes: UInt64
    private let ticket: String

    private enum CodingKeys: String, CodingKey {
        case spaceID = "space_id"
        case name, files, folders, bytes, ticket
    }
}
