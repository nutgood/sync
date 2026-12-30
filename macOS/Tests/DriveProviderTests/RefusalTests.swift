import Darwin
import DriveKit
@testable import DriveProvider
import FileProvider
import FinderKit
import Foundation
import UniformTypeIdentifiers
import XCTest

private final class Counter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    var value: Int { lock.withLock { count } }
    func add() { lock.withLock { count += 1 } }
}

private final class PendingItem: NSObject, NSFileProviderItem {
    let itemIdentifier: NSFileProviderItemIdentifier
    let parentItemIdentifier = NSFileProviderItemIdentifier.rootContainer
    let filename = "Draft.txt"
    let contentType = UTType.plainText
    let isUploaded: Bool
    init(_ id: NSFileProviderItemIdentifier, uploaded: Bool) {
        itemIdentifier = id
        isUploaded = uploaded
    }
}

private final class PendingFiles: NSObject, NSFileProviderEnumerator {
    let batches: [[PendingItem]]
    var invalidated = false
    init(_ batches: [PendingItem]...) { self.batches = batches }
    func invalidate() { invalidated = true }
    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        let index = page.rawValue.first.map(Int.init) ?? 0
        guard index < batches.count else {
            observer.finishEnumeratingWithError(CocoaError(.fileReadUnknown))
            return
        }
        observer.didEnumerate(batches[index])
        let last = index + 1 == batches.count
        observer.finishEnumerating(upTo: last ? nil : NSFileProviderPage(Data([UInt8(index + 1)])))
    }
}

private final class RefusingSession: ProviderSession {
    let fault: String
    var operations: [String] = []
    init(_ fault: String) { self.fault = fault }
    func send(_ query: FinderQuery, file: FileHandle?, progress: Progress?) async throws -> FinderReply {
        operations.append(query.op)
        let reply = try JSONDecoder().decode(FinderReply.self, from: Data("{\"fault\":\"\(fault)\"}".utf8))
        try reply.validate()
        return reply
    }
}

/// Passes requests to the app without a connection in between. A descriptor
/// that can't be written stands for a full disk or an interrupted copy.
private final class DirectSession: ProviderSession {
    let host: FinderHost
    var readOnly = false
    var operations: [String] = []
    init(_ host: FinderHost) { self.host = host }
    func send(_ query: FinderQuery, file: FileHandle?, progress: Progress?) async throws -> FinderReply {
        operations.append(query.op)
        let request = try JSONEncoder().encode(query)
        let target = readOnly && file != nil ? FileHandle(forReadingAtPath: "/etc/hosts") : file
        let data: Data = await withCheckedContinuation { c in
            host.perform(UUID().uuidString, request: request, file: target) { c.resume(returning: $0) }
        }
        let reply = try JSONDecoder().decode(FinderReply.self, from: data)
        try reply.validate()
        return reply
    }
}

@MainActor
final class RefusalTests: XCTestCase {
    private var folder = URL(fileURLWithPath: "/")
    private let helper = #"""
    #!/bin/sh
    cd "$1" || exit 2
    while IFS= read -r line; do
        id=${line##*'"id":'}
        id=${id%%[!0-9]*}
        case $line in *'"file":"'*)
            file=${line##*'"file":"'}
            [ ! -e contents ] || cp contents "$(printf '%s' "${file%%'"'*}" | sed 's,\\/,/,g')";;
        esac
        if [ -e broken ]; then printf '{"id":%s,"error":"Not now."}\n' "$id"
        else printf '{"id":%s,"result":{"finder":%s}}\n' "$id" "$(cat answer)"; fi
    done
    """#

    override func setUp() async throws {
        folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: false)
        let script = folder.appendingPathComponent("helper")
        try Data((helper + "\n").utf8).write(to: script)
        try FileManager.default.setAttributes([.posixPermissions: 0o700], ofItemAtPath: script.path)
    }

    override func tearDown() async throws { try? FileManager.default.removeItem(at: folder) }

    func testOnlyRequestsHeldBackByTheSystemAreReported() async throws {
        let worker = try Worker(executable: folder.appendingPathComponent("helper"), directory: folder)
        let refused = Counter()
        let keys = Counter()
        let resolved = Counter()
        let host = FinderHost(worker, outcome: { result in
            switch result {
            case .serverUnavailable: refused.add()
            case .keyUnavailable: keys.add()
            case .resolved: resolved.add()
            }
        })
        let request = try JSONEncoder().encode(FinderQuery("anchor"))
        @MainActor
        func ask(_ ticket: String = UUID().uuidString, cancel: Bool = false) async -> String {
            let reply: Data = await withCheckedContinuation { c in
                host.perform(ticket, request: request, file: nil) { c.resume(returning: $0) }
                // Worker.call needs the main actor, so its reply cannot
                // arrive before Finder cancels this request.
                if cancel { host.cancel(ticket) }
            }
            // The report follows the reply.
            try? await Task.sleep(for: .milliseconds(100))
            return String(decoding: reply, as: UTF8.self)
        }
        func answer(_ text: String) throws {
            try Data(text.utf8).write(to: folder.appendingPathComponent("answer"), options: .atomic)
        }
        for (text, total) in [(#"{"anchor":"a"}"#, 0), (#"{"fault":"stale"}"#, 0), (#"{"fault":"encoding"}"#, 0),
                              (#"{"fault":"diskFull"}"#, 0), (#"{"fault":"account"}"#, 0), (#"{"fault":"key"}"#, 0),
                              (#"{"fault":"missing"}"#, 0), (#"{"fault":"unavailable"}"#, 1),
                              (#"{"fault":"cancelled"}"#, 2)] {
            try answer(text)
            let reply = await ask()
            XCTAssertEqual(refused.value, total, text)
            XCTAssertEqual(reply, text)
        }
        XCTAssertEqual(keys.value, 1)
        // Success, stale version, bad encoding, a full disk and a missing
        // item are final. The other replies need the app or system to act.
        XCTAssertEqual(resolved.value, 5)
        // The same reply as a pause, but Finder cancelled the work itself.
        let cancelled = await ask(cancel: true)
        XCTAssertEqual(cancelled, #"{"fault":"cancelled"}"#)
        XCTAssertEqual(resolved.value, 6)
        XCTAssertEqual(refused.value, 2)
        try Data().write(to: folder.appendingPathComponent("broken"))
        let failed = await ask()
        XCTAssertTrue(failed.contains("unavailable"))
        XCTAssertEqual(refused.value, 3)
        let invalid = await ask("not a ticket")
        XCTAssertTrue(invalid.contains("unavailable"))
        XCTAssertEqual(refused.value, 4)
        host.invalidate()
        await worker.waitForExit()
    }

    func testCapacityAndKeyErrorsKeepTheirMeaning() throws {
        for code in [ENOSPC, EDQUOT] {
            let posix = NSError(domain: NSPOSIXErrorDomain, code: Int(code))
            let wrapped = NSError(domain: NSCocoaErrorDomain, code: CocoaError.Code.fileWriteUnknown.rawValue,
                                  userInfo: [NSUnderlyingErrorKey: posix])
            XCTAssertTrue(FinderWire.diskFull(posix))
            XCTAssertTrue(FinderWire.diskFull(wrapped))
            XCTAssertEqual((FinderWire.failure(wrapped) as? CocoaError)?.code, .fileWriteOutOfSpace)
        }
        XCTAssertTrue(FinderWire.diskFull(CocoaError(.fileWriteOutOfSpace)))
        XCTAssertFalse(FinderWire.diskFull(CocoaError(.fileWriteNoPermission)))
        let disk = try JSONDecoder().decode(FinderReply.self, from: Data(#"{"fault":"diskFull"}"#.utf8))
        XCTAssertThrowsError(try disk.validate()) {
            XCTAssertEqual(($0 as? CocoaError)?.code, .fileWriteOutOfSpace)
        }
        let key = try JSONDecoder().decode(FinderReply.self, from: Data(#"{"fault":"key"}"#.utf8))
        XCTAssertThrowsError(try key.validate()) {
            XCTAssertEqual(($0 as? NSFileProviderError)?.code, .notAuthenticated)
        }
    }

    /// The helper has the whole file by then, Finder doesn't.
    func testAFailedCopyIsNeverReportedAsDelivered() async throws {
        let id = String(repeating: "a", count: 32)
        let record = "{\"id\":\"\(id)\",\"parent\":\"\(FinderWire.root)\",\"name\":\"Plan.md\",\"folder\":false,"
            + "\"size\":12,\"version\":\"v1\",\"metadata\":\"m\",\"pinned\":false,\"readOnly\":false}"
        try Data("From the web".utf8).write(to: folder.appendingPathComponent("contents"))
        try Data("{\"item\":\(record),\"bytes\":12,\"receipt\":\"r1\"}".utf8)
            .write(to: folder.appendingPathComponent("answer"))
        let worker = try Worker(executable: folder.appendingPathComponent("helper"), directory: folder)
        let host = FinderHost(worker)
        let session = DirectSession(host)
        let target = folder.appendingPathComponent("Finder", isDirectory: true)
        try FileManager.default.createDirectory(at: target, withIntermediateDirectories: false)
        func fetch() async throws -> (URL, ProviderItem) {
            try await ProviderFiles.fetch(NSFileProviderItemIdentifier(id), version: nil, to: target,
                                          link: session, progress: Progress(totalUnitCount: 1))
        }
        session.readOnly = true
        do {
            _ = try await fetch()
            XCTFail("A failed copy was accepted")
        } catch { XCTAssertEqual((error as? NSFileProviderError)?.code, .serverUnreachable) }
        XCTAssertEqual(session.operations, ["fetch"])
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: target.path), [])
        session.readOnly = false
        let (url, item) = try await fetch()
        XCTAssertEqual(try Data(contentsOf: url), Data("From the web".utf8))
        await ProviderFiles.received(item, link: session)
        XCTAssertEqual(session.operations, ["fetch", "fetch", "deliver", "received"])
        host.invalidate()
        await worker.waitForExit()
    }

    func testUnusableTextIsExplainedAndNeverCopied() async throws {
        let url = folder.appendingPathComponent("Notes.txt")
        try Data([0x63, 0xE9]).write(to: url)
        for (fault, code) in [("encoding", CocoaError.Code.fileWriteInapplicableStringEncoding), ("size", .fileReadTooLarge)] {
            let session = RefusingSession(fault)
            var query = FinderQuery("write", node: String(repeating: "a", count: 32))
            query.version = "v1"
            do {
                _ = try await ProviderFiles.saveEdit(query, from: url, requestedName: "Notes.txt", failOnConflict: false,
                                                     link: session, progress: Progress(totalUnitCount: 1))
                XCTFail("Accepted \(fault)")
            } catch {
                let shown = FinderWire.failure(error)
                XCTAssertEqual((shown as? CocoaError)?.code, code)
                XCTAssertTrue(shown.localizedDescription.contains("Save it as"))
            }
            XCTAssertEqual(session.operations, ["write"])
        }
    }

    func testPendingDownloadsAreNotUnsentChanges() async throws {
        let known = NSFileProviderItemIdentifier(String(repeating: "a", count: 32))
        let download = PendingItem(known, uploaded: true)
        let edit = PendingItem(known, uploaded: false)
        let local = PendingItem(NSFileProviderItemIdentifier("local"), uploaded: false)
        let empty = PendingFiles([])
        let none = try await FinderPending.unsent(empty)
        XCTAssertFalse(none)
        XCTAssertTrue(empty.invalidated)
        let downloads = try await FinderPending.unsent(PendingFiles([download], [download]))
        XCTAssertFalse(downloads)
        let later = try await FinderPending.unsent(PendingFiles([download], [edit]))
        XCTAssertTrue(later)
        let unnamed = try await FinderPending.unsent(PendingFiles([local]))
        XCTAssertTrue(unnamed)
        do {
            _ = try await FinderPending.unsent(PendingFiles())
            XCTFail("A failed listing was taken as an answer")
        } catch {}
    }
}
