import AppKit
import Darwin
import DriveKit
import FileProvider
import Foundation

/// Only built into the test app. The normal package and CI have no route
/// to this domain, no user credentials and no Launch Services side effects.
@main
@MainActor
struct Probe {
    struct Fixture: Decodable {
        let drive, user, password, recovery: String
    }

    static func main() async {
        _ = NSApplication.shared.setActivationPolicy(.prohibited)
        guard let bundle = Bundle.main.bundleIdentifier,
              bundle.hasPrefix("org.fsync.probe."),
              UUID(uuidString: String(bundle.dropFirst("org.fsync.probe.".count))) != nil,
              CommandLine.arguments.count == 2 else { exit(2) }
        let name = "Drive test " + String(bundle.suffix(8))
        let id = NSFileProviderDomainIdentifier(bundle)
        do {
            if CommandLine.arguments[1] == "--cleanup" {
                try await cleanup(id, name)
                return
            }
            let fixture = URL(fileURLWithPath: CommandLine.arguments[1])
            let account = try JSONDecoder().decode(Fixture.self, from: Data(contentsOf: fixture))
            guard account.drive.hasPrefix("http://127.0.0.1:"), account.user == "studio",
                  fixture.lastPathComponent == "fixture.json" else { exit(2) }
            let base = fixture.deletingLastPathComponent()
            let worker = try Worker(
                executable: Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers/drive-desktop"),
                directory: base.appendingPathComponent("FinderProfile"))
            let domain = FinderDomain(id: bundle, name: name, worker: worker)
            var failure: Error?
            do {
                try await run(account, base, worker, domain, name: name)
            } catch { failure = error }
            domain.stop()
            await worker.waitForExit()
            try await cleanup(id, name)
            if let failure { throw failure }
        } catch {
            let info = error as NSError
            print("Finder probe failed: \(FinderDomain.diagnostic(error)) \(info.localizedDescription)")
            exit(1)
        }
    }

    static func cleanup(_ id: NSFileProviderDomainIdentifier, _ name: String) async throws {
        if let domain = try await NSFileProviderManager.domains().first(where: { $0.identifier == id }) {
            guard domain.displayName == name else { throw DriveError.protocolError }
            _ = try await NSFileProviderManager.remove(domain, mode: .removeAll)
        }
        guard try await !NSFileProviderManager.domains().contains(where: { $0.identifier == id }) else {
            throw DriveError.message("Probe removal failed")
        }
        print("Verified no temporary domain remains")
    }

    static func wait(_ step: String, reason: () -> String? = { nil }, _ ready: () throws -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(48)
        while try !ready() {
            if ContinuousClock.now >= deadline {
                let detail = reason().map { " (\($0))" } ?? ""
                throw DriveError.message("Timed out at " + step + detail)
            }
            try await Task.sleep(for: .milliseconds(200))
        }
        print(step)
    }

    static func run(_ account: Fixture, _ base: URL, _ worker: Worker, _ domain: FinderDomain,
                    name: String) async throws {
        var library = Library()
        var ready = false
        worker.receive = { event in
            switch event {
            case .status(let state):
                ready = state.state == "synced"
                domain.update(state)
            case .library(let list): library = list
            case .activity: break
            }
        }
        let key = Data((0..<32).map { _ in UInt8.random(in: 0...255) })
        try await worker.call("unlock", ["key": key.hexadecimal, "label": "Finder test"])
        try await worker.call("inspect", ["drive": account.drive])
        try await worker.call("password", ["username": account.user, "password": account.password])
        try await worker.call("recover", ["key": account.recovery])
        try await worker.call("configure", ["path": base.appendingPathComponent("Mirror").path,
                                             "selection": Selection(all: false)])
        try await wait("Online-only fixture ready") { ready && library.roots.count == 7 }
        guard let note = library.roots.first(where: { $0.name == "Field notes.md" }),
              let large = library.roots.first(where: { $0.name == "Reference.bin" }),
              !note.local, !large.local else { throw DriveError.protocolError }
        domain.connect()
        var prompted = false
        var lastProblem: String?
        try await wait("System File Provider connected", reason: {
            domain.state.needsApproval ? "Waiting for approval of \(name)" : lastProblem
        }) {
            // FinderDomain retries transient failures, including the first
            // connection after approval. Keep the diagnosis if time runs out.
            if let problem = domain.state.problem { lastProblem = problem }
            // A fresh extension can start disabled. FinderDomain observes the
            // system notification when the user enables it in Settings.
            if domain.state.needsApproval && !prompted {
                prompted = true
                let message = "Waiting for you to enable \(name) under File Providers in System Settings.\n"
                FileHandle.standardError.write(Data(message.utf8))
            }
            return domain.state.connected
        }
        let root = try await domain.url(for: Item.root)
        let noteURL = root.appendingPathComponent(note.name)
        let largeURL = root.appendingPathComponent(large.name)
        let expected = Set(library.roots.map(\.name))
        try await Task.detached {
            let names = try FileManager.default.contentsOfDirectory(atPath: root.path)
            guard expected.isSubset(of: Set(names)) else { throw DriveError.message("Incomplete root listing") }
            var info = stat()
            guard lstat(largeURL.path, &info) == 0, info.st_blocks == 0 || info.st_flags & UInt32(SF_DATALESS) != 0 else {
                throw DriveError.message("Listing hydrated the large file unexpectedly")
            }
            guard try String(contentsOf: noteURL, encoding: .utf8) == "Updated on the first device" else {
                throw DriveError.message("Unexpected fetched contents")
            }
        }.value
        print("All seven entries listed, original bytes fetched on open")
        try await domain.download(large.id)
        try await Task.detached {
            let deadline = ContinuousClock.now + .seconds(35)
            var info = stat()
            repeat {
                if lstat(largeURL.path, &info) == 0, info.st_flags & UInt32(SF_DATALESS) == 0, info.st_blocks > 0 { break }
                try await Task.sleep(for: .milliseconds(300))
            } while ContinuousClock.now < deadline
            guard info.st_blocks > 0, info.st_flags & UInt32(SF_DATALESS) == 0,
                  try Data(contentsOf: largeURL) == Data(contentsOf: base.appendingPathComponent("original.bin")) else {
                throw DriveError.message("Download Now did not materialize the original bytes")
            }
            try Data("Edited by the system provider".utf8).write(to: noteURL)
        }.value
        print("Download Now verified")
        try await wait("Finder edit published") { ready && library.byID[note.id]?.version != note.version }
        // The system holds this write back after the extension refuses it.
        // Only signalErrorResolved releases it promptly.
        guard let costs = library.roots.first(where: { $0.name == "Costs.csv" }) else { throw DriveError.protocolError }
        let costsURL = root.appendingPathComponent(costs.name)
        try await worker.call("pause", ["on": true])
        try await Task.detached {
            try Data("Saved while Drive was paused".utf8).write(to: costsURL)
        }.value
        try await Task.sleep(for: .seconds(4))
        guard library.byID[costs.id]?.version == costs.version else { throw DriveError.message("Drive uploaded while paused") }
        try await worker.call("pause", ["on": false])
        try await wait("Finder edit released on resume") { ready && library.byID[costs.id]?.version != costs.version }
    }
}
