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

/// The server's check of an offered source. It continues without this app,
/// and opening the window again joins the same run.
package struct NativeReview: Decodable, Sendable, Equatable {
    package enum Phase: String, Decodable, Sendable { case running, interrupted, ready, failed, cancelled }
    package struct Skipped: Decodable, Sendable, Equatable {
        package let name: String
        package let count: UInt64
    }

    package let spaceID, name, id: String
    package let state: Phase
    package let files, folders, bytes: UInt64
    package let skipped: [Skipped]
    package let plan: NativeImport?
    package let reason: String?

    private enum CodingKeys: String, CodingKey {
        case spaceID = "space_id"
        case name, id, state, files, folders, bytes, skipped, plan, reason
    }

    package var found: String {
        "\(files.formatted()) files, \(folders.formatted()) folders so far"
    }

    /// Fixed names used by file servers and other apps, never a path.
    package var leftOut: String? {
        guard !skipped.isEmpty else { return nil }
        let names = skipped.map { "\($0.name) (\($0.count.formatted()))" }
        return "Left out: \(names.joined(separator: ", ")). These items stay in the original folder."
    }

    /// Follow the check until it ends. A short interruption does not discard
    /// a long listing. Cancelling the task leaves the server's check running.
    @MainActor
    package static func follow(
        root: String, space: String, source: String, restart: Bool,
        call: @MainActor (String, [String: Any]) async throws -> Reply,
        progress: @MainActor (NativeReview) -> Void
    ) async throws -> NativeImport {
        var action: String? = restart ? "restart" : "start"
        var started = false
        var failures = 0
        while true {
            var fields: [String: Any] = ["node": root, "space": space]
            if let action { fields["command"] = ["action": action] }
            do {
                guard let review = try await call("importReview", fields).review,
                      review.spaceID == space, review.name == source else { throw DriveError.protocolError }
                try Task.checkCancellation()
                started = true
                failures = 0
                progress(review)
                switch review.state {
                case .ready:
                    guard let plan = review.plan, plan.spaceID == space, plan.name == source else {
                        throw DriveError.protocolError
                    }
                    return plan
                case .failed, .cancelled:
                    throw Ended(message: review.reason ?? "The check stopped. Check again to continue.")
                case .interrupted: action = "start"
                case .running: action = nil
                }
            } catch let error as Ended {
                throw DriveError.message(error.message)
            } catch {
                try Task.checkCancellation()
                failures += 1
                if !started || failures > 5 { throw error }
            }
            try await Task.sleep(for: .seconds(failures == 0 ? 1 : 2))
        }
    }

    private struct Ended: Error { let message: String }
}
