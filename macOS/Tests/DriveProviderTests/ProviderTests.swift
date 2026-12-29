import DriveKit
@testable import DriveProvider
import FileProvider
import FinderKit
import Foundation
import UniformTypeIdentifiers
import XCTest

private let id = String(repeating: "a", count: 32)
private func sampleRecord(folder: Bool = false, pinned: Bool = false) throws -> FinderRecord {
    let fields: [String: Any] = ["id": id, "parent": FinderWire.root, "name": "Online.txt",
        "folder": folder, "size": 12, "version": "v1", "metadata": "meta", "pinned": pinned, "readOnly": false]
    return try JSONDecoder().decode(FinderRecord.self, from: JSONSerialization.data(withJSONObject: fields))
}

private final class ExampleHost: NSObject, DriveFinderHost {
    func perform(_ ticket: String, request: Data, file: FileHandle?, reply: @escaping (Data) -> Void) {
        do {
            let query = try JSONDecoder().decode(FinderQuery.self, from: request)
            if query.downloads {
                guard let file else { throw DriveError.protocolError }
                try file.write(contentsOf: Data("From the web".utf8))
            } else if query.writesBytes {
                guard let file, try file.readToEnd() == Data("From the web".utf8) else { throw DriveError.protocolError }
            }
            let item = try JSONEncoder().encode(sampleRecord())
            reply(Data("{\"item\":".utf8) + item + Data("}".utf8))
        } catch { reply(Data(#"{"fault":"unavailable"}"#.utf8)) }
    }
    func cancel(_ ticket: String) {}
    func materializedItemsChanged() {}
}

final class ProviderTests: XCTestCase {
    func testMetadata() throws {
        let item = ProviderItem(try sampleRecord())
        XCTAssertEqual(item.itemIdentifier.rawValue, id)
        XCTAssertEqual(item.parentItemIdentifier, .rootContainer)
        XCTAssertEqual(item.itemVersion.contentVersion, Data("v1".utf8))
        XCTAssertEqual(item.contentPolicy, .downloadLazily)
        XCTAssertEqual(item.namespacePolicy, .inherited)
        let pinned = ProviderItem(try sampleRecord(folder: true, pinned: true))
        XCTAssertEqual(pinned.contentPolicy, .downloadEagerlyAndKeepDownloaded)
        XCTAssertEqual(pinned.namespacePolicy, .materializeEagerly)
        XCTAssertTrue(item.capabilities.contains(.allowsWriting))
        XCTAssertThrowsError(try FinderWire.node(.workingSet))
        XCTAssertEqual(try FinderWire.node(.rootContainer), FinderWire.root)
        let failed = try JSONDecoder().decode(FinderReply.self, from: Data(#"{"fault":"stale"}"#.utf8))
        XCTAssertThrowsError(try failed.validate())
    }

    func testRestrictedServiceAndDescriptorTransfer() async throws {
        let link = ProviderLink("disposable")
        let connection = NSXPCConnection(listenerEndpoint: try link.makeListenerEndpoint())
        defer { connection.invalidate(); link.invalidate() }
        XCTAssertTrue(link.isRestricted)
        connection.exportedInterface = NSXPCInterface(with: DriveFinderHost.self)
        connection.remoteObjectInterface = NSXPCInterface(with: DriveFinderHandshake.self)
        connection.exportedObject = ExampleHost()
        connection.resume()
        let handshake = try XCTUnwrap(connection.remoteObjectProxy as? DriveFinderHandshake)
        let foreign: Bool = await withCheckedContinuation { c in handshake.attach("other") { c.resume(returning: $0) } }
        XCTAssertFalse(foreign)
        let ready: Bool = await withCheckedContinuation { c in handshake.attach("disposable") { c.resume(returning: $0) } }
        XCTAssertTrue(ready)
        let temp = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: temp, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: temp) }
        let value = try await link.request(FinderQuery("item", node: id))
        let before = ProviderItem(try value.requireItem())
        XCTAssertTrue(try FileManager.default.contentsOfDirectory(atPath: temp.path).isEmpty)
        let (url, file) = try await ProviderFiles.fetch(before.itemIdentifier, version: before.itemVersion,
                                                       to: temp, link: link, progress: Progress(totalUnitCount: 1))
        XCTAssertEqual(try Data(contentsOf: url), Data("From the web".utf8))
        XCTAssertEqual(file.record, before.record)
        let upload = try await ProviderFiles.save(FinderQuery("write", node: id), from: url,
                                                   link: link, progress: Progress(totalUnitCount: 1))
        XCTAssertEqual(upload.record, file.record)
    }
}

/// Exercise the reversed File Provider protocol with no user domain. The
/// enumerator supplies IDs only. A scan must never request file contents.
private final class LocalFiles: NSObject, NSFileProviderEnumerator {
    let sample: ProviderItem
    var initial = true
    var evict = false
    var hang = false
    var more = false
    var stale = false
    var failed = false
    var pages = 0
    var invalidated = 0
    let first = NSFileProviderSyncAnchor(Data([1]))
    let second = NSFileProviderSyncAnchor(Data([2]))

    init(_ item: ProviderItem) { sample = item }
    func invalidate() { invalidated += 1 }
    func currentSyncAnchor(completionHandler: @escaping @Sendable (NSFileProviderSyncAnchor?) -> Void) {
        if !hang { completionHandler(first) }
    }
    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        pages += 1
        if failed { observer.finishEnumeratingWithError(CocoaError(.fileReadUnknown)); return }
        if page.rawValue.isEmpty {
            observer.finishEnumerating(upTo: NSFileProviderPage(Data([9])))
        } else {
            XCTAssertEqual(page.rawValue, Data([9]))
            if initial { observer.didEnumerate([sample]) }
            observer.finishEnumerating(upTo: nil)
        }
    }
    func enumerateChanges(for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        if stale || failed {
            stale = false
            observer.finishEnumeratingWithError(NSFileProviderError(.syncAnchorExpired))
        } else if anchor == first {
            observer.finishEnumeratingChanges(upTo: second, moreComing: more)
        } else {
            if evict { observer.didDeleteItems(withIdentifiers: [sample.itemIdentifier]) }
            else { observer.didUpdate([sample]) }
            observer.finishEnumeratingChanges(upTo: second, moreComing: false)
        }
    }
}

extension ProviderTests {
    func testFinderDownloadsFollowOpenEvictionAndExpiredAnchors() async throws {
        let local = LocalFiles(ProviderItem(try sampleRecord()))
        var downloads = FinderDownloads()
        try await downloads.refresh(local)
        XCTAssertEqual(downloads.identifiers, [id])
        XCTAssertEqual(local.pages, 2)
        local.evict = true
        try await downloads.refresh(local)
        XCTAssertTrue(downloads.identifiers.isEmpty)
        local.evict = false
        try await downloads.refresh(local)
        XCTAssertEqual(downloads.identifiers, [id])
        XCTAssertEqual(local.pages, 2)
        local.failed = true
        do {
            try await downloads.refresh(local)
            XCTFail("Partial state was accepted")
        } catch { XCTAssertEqual(downloads.identifiers, [id]) }
        local.failed = false
        local.initial = false
        local.stale = true
        try await downloads.refresh(local)
        XCTAssertTrue(downloads.identifiers.isEmpty)
        XCTAssertEqual(local.invalidated, 5)
        local.more = true
        var catchup = FinderDownloads()
        try await catchup.refresh(local)
        XCTAssertEqual(catchup.identifiers, [id])
        local.hang = true
        let stalled = Task {
            var retry = FinderDownloads()
            try await retry.refresh(local)
        }
        try await Task.sleep(for: .milliseconds(30))
        stalled.cancel()
        do {
            try await stalled.value
            XCTFail("Cancelled scan succeeded")
        } catch is CancellationError {}
    }
}

private final class NewItem: NSObject, NSFileProviderItem {
    let itemIdentifier = NSFileProviderItemIdentifier("new")
    let parentItemIdentifier = NSFileProviderItemIdentifier.rootContainer
    let filename: String
    let contentType: UTType
    let documentSize: NSNumber?
    init(_ name: String, _ type: UTType, size: NSNumber? = nil) {
        filename = name
        contentType = type
        documentSize = size
    }
}

private final class ScriptedSession: ProviderSession {
    var replies: [String]
    var operations: [String] = []
    init(_ replies: String...) { self.replies = replies }
    func send(_ query: FinderQuery, file: FileHandle?, progress: Progress?) async throws -> FinderReply {
        operations.append(query.op)
        let reply = try JSONDecoder().decode(FinderReply.self, from: Data(replies.removeFirst().utf8))
        try reply.validate()
        return reply
    }
}

private final class PausedHost: NSObject, DriveFinderHost {
    func perform(_ ticket: String, request: Data, file: FileHandle?, reply: @escaping (Data) -> Void) {
        reply(Data(#"{"fault":"cancelled"}"#.utf8))
    }
    func cancel(_ ticket: String) {}
    func materializedItemsChanged() {}
}

extension ProviderTests {
    func testNewItemsNeverBecomeEmptyFilesByMistake() throws {
        let directories: [(String, UTType)] = [("Letters", .folder), ("Letters.rtfd", .rtfd), ("Tool.app", .applicationBundle)]
        for (name, type) in directories {
            let query = try ProviderFiles.creation(of: NewItem(name, type), hasContents: false)
            XCTAssertEqual(query.folder, true, name)
            XCTAssertFalse(query.writesBytes)
            XCTAssertEqual(query.parent, FinderWire.root)
            // Never drop contents by creating an empty folder in their place.
            XCTAssertThrowsError(try ProviderFiles.creation(of: NewItem(name, type), hasContents: true))
        }
        XCTAssertEqual(try ProviderFiles.creation(of: NewItem("a.txt", .plainText), hasContents: true).folder, false)
        XCTAssertEqual(try ProviderFiles.creation(of: NewItem("a.txt", .plainText, size: 0), hasContents: false).folder, false)
        for item in [NewItem("a.txt", .plainText), NewItem("a.txt", .plainText, size: 12), NewItem("Link", .symbolicLink, size: 0)] {
            XCTAssertThrowsError(try ProviderFiles.creation(of: item, hasContents: false))
        }
    }

    func testIgnoredNamesStayOnThisMac() throws {
        for name in [".DS_Store", ".git", "~$Budget.xlsx", "Icon\r", "Movie.crdownload", "Movie.download"] {
            XCTAssertThrowsError(try ProviderFiles.creation(of: NewItem(name, .data), hasContents: true)) { error in
                XCTAssertEqual((error as? NSFileProviderError)?.code, .excludedFromSync, name)
            }
        }
        for name in ["Budget~$.xlsx", "Icon", "download", "a.b"] { XCTAssertFalse(FinderWire.excluded(name), name) }
    }

    func testStaleDeletionIsRejectedWithTheCurrentItem() async throws {
        let base = ProviderItem(try sampleRecord(folder: true)).itemVersion
        let identifier = NSFileProviderItemIdentifier(id)
        func delete(_ session: ScriptedSession) async throws {
            try await ProviderFiles.delete(identifier, base: base, link: session, progress: Progress(totalUnitCount: 1))
        }
        let record = String(decoding: try JSONEncoder().encode(sampleRecord(folder: true)), as: UTF8.self)
        let changed = ScriptedSession(#"{"fault":"stale"}"#, "{\"item\":\(record)}")
        do {
            try await delete(changed)
            XCTFail("A stale deletion succeeded")
        } catch {
            let error = error as NSError
            XCTAssertEqual(error.domain, NSFileProviderErrorDomain)
            XCTAssertEqual(error.code, NSFileProviderError.Code.deletionRejected.rawValue)
            XCTAssertEqual((error.userInfo[NSFileProviderErrorItemKey] as? ProviderItem)?.record.id, id)
        }
        XCTAssertEqual(changed.operations, ["delete", "item"])
        // Another device already removed it.
        try await delete(ScriptedSession(#"{"fault":"stale"}"#, #"{"fault":"missing"}"#))
        let current = ScriptedSession("{}")
        try await delete(current)
        XCTAssertEqual(current.operations, ["delete"])
    }

    func testPausingDriveIsNotReportedAsASystemCancellation() async throws {
        let link = ProviderLink("paused")
        let connection = NSXPCConnection(listenerEndpoint: try link.makeListenerEndpoint())
        defer { connection.invalidate(); link.invalidate() }
        connection.exportedInterface = NSXPCInterface(with: DriveFinderHost.self)
        connection.remoteObjectInterface = NSXPCInterface(with: DriveFinderHandshake.self)
        connection.exportedObject = PausedHost()
        connection.resume()
        let handshake = try XCTUnwrap(connection.remoteObjectProxy as? DriveFinderHandshake)
        let ready: Bool = await withCheckedContinuation { c in handshake.attach("paused") { c.resume(returning: $0) } }
        XCTAssertTrue(ready)
        do {
            _ = try await link.request(FinderQuery("item", node: id))
            XCTFail("A cancelled request succeeded")
        } catch { XCTAssertEqual((error as? NSFileProviderError)?.code, .serverUnreachable) }
    }
}
