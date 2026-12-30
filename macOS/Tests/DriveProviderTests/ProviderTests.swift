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
    var queries: [FinderQuery] = []
    var operations: [String] { queries.map(\.op) }
    var body = Data()
    init(_ replies: String...) { self.replies = replies }
    func send(_ query: FinderQuery, file: FileHandle?, progress: Progress?) async throws -> FinderReply {
        queries.append(query)
        if query.downloads { try file?.write(contentsOf: body) }
        let reply = try JSONDecoder().decode(FinderReply.self, from: Data(replies.removeFirst().utf8))
        try reply.validate()
        return reply
    }
}

/// Answers in order, repeats the last answer and keeps what was asked.
private final class ScriptedHost: NSObject, DriveFinderHost, @unchecked Sendable {
    private let lock = NSLock()
    private var asked: [FinderQuery] = []
    private var answers: [Data]
    var queries: [FinderQuery] { lock.withLock { asked } }
    init(_ answers: [String]) { self.answers = answers.map { Data($0.utf8) } }
    convenience init(_ answer: String) { self.init([answer]) }
    func perform(_ ticket: String, request: Data, file: FileHandle?, reply: @escaping (Data) -> Void) {
        let answer = lock.withLock {
            if let query = try? JSONDecoder().decode(FinderQuery.self, from: request) { asked.append(query) }
            return answers.count > 1 ? answers.removeFirst() : answers[0]
        }
        reply(answer)
    }
    func cancel(_ ticket: String) {}
    func materializedItemsChanged() {}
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

    func testANewItemNamesItsSourceUnlessItIsImportedAgain() throws {
        let item = NewItem("a.txt", .plainText)
        let query = try ProviderFiles.creation(of: item, hasContents: true)
        XCTAssertEqual(query.source, "new")
        let again = try ProviderFiles.creation(of: item, hasContents: true, options: .mayAlreadyExist)
        XCTAssertNil(again.source)
        // An app from before the update ignores the field.
        let sent = try JSONSerialization.jsonObject(with: JSONEncoder().encode(again)) as? [String: Any]
        XCTAssertNil(sent?["source"])
        XCTAssertNil(sent?["receipt"])
    }

    /// Drive may only take a repeated create for the same file until the
    /// system has its reply.
    func testACreateIsConfirmedOnceTheSystemHasIt() async throws {
        let record = String(decoding: try JSONEncoder().encode(sampleRecord()), as: UTF8.self)
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try Data("Draft".utf8).write(to: url)
        defer { try? FileManager.default.removeItem(at: url) }
        let created = "{\"item\":\(record),\"receipt\":\"created\"}"
        let cases: [(replies: [String], expected: [String])] = [
            ([created, "{}"], ["create", "received"]),
            ([created, #"{"fault":"unavailable"}"#], ["create", "received"]),
            (["{\"item\":\(record)}"], ["create"]),
        ]
        for (replies, expected) in cases {
            let link = ProviderLink("scripted")
            let host = ScriptedHost(replies)
            let connection = NSXPCConnection(listenerEndpoint: try link.makeListenerEndpoint())
            defer { connection.invalidate(); link.invalidate() }
            connection.exportedInterface = NSXPCInterface(with: DriveFinderHost.self)
            connection.remoteObjectInterface = NSXPCInterface(with: DriveFinderHandshake.self)
            connection.exportedObject = host
            connection.resume()
            let handshake = try XCTUnwrap(connection.remoteObjectProxy as? DriveFinderHandshake)
            let ready: Bool = await withCheckedContinuation { c in handshake.attach("scripted") { c.resume(returning: $0) } }
            XCTAssertTrue(ready)
            let provider = DriveFileProvider(link: link)
            var progress: Progress?
            // What Drive was asked by the time the system got its answer.
            let before: [String] = await withCheckedContinuation { c in
                progress = provider.createItem(basedOn: NewItem("Plan.md", .plainText), fields: .contents, contents: url,
                                               options: [], request: NSFileProviderRequest()) { item, _, _, error in
                    XCTAssertNotNil(item)
                    XCTAssertNil(error)
                    c.resume(returning: host.queries.map(\.op))
                }
            }
            XCTAssertEqual(before, ["create"])
            let deadline = ContinuousClock.now + .seconds(5)
            while progress?.isFinished != true, ContinuousClock.now < deadline {
                try await Task.sleep(for: .milliseconds(10))
            }
            XCTAssertEqual(host.queries.map(\.op), expected)
            XCTAssertEqual(host.queries.first?.source, "new")
            if expected.count > 1 {
                XCTAssertEqual(host.queries.last?.node, id)
                XCTAssertEqual(host.queries.last?.receipt, "created")
            }
        }
    }

    func testOnlyACompleteDownloadIsConfirmed() async throws {
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: folder) }
        let record = String(decoding: try JSONEncoder().encode(sampleRecord()), as: UTF8.self)
        let version = ProviderItem(try sampleRecord()).itemVersion
        func fetch(_ session: ScriptedSession, _ body: String) async throws -> (URL, ProviderItem) {
            session.body = Data(body.utf8)
            return try await ProviderFiles.fetch(NSFileProviderItemIdentifier(id), version: version, to: folder,
                                                 link: session, progress: Progress(totalUnitCount: 1))
        }
        let answer = "{\"item\":\(record),\"receipt\":\"r1\"}"
        let unavailable = #"{"fault":"unavailable"}"#
        let short = ScriptedSession(answer)
        let refused = ScriptedSession(answer, unavailable)
        for (session, body, operations) in [(short, "From the", ["fetch"]), (refused, "From the web", ["fetch", "deliver"])] {
            do {
                _ = try await fetch(session, body)
                XCTFail("An incomplete download was accepted")
            } catch {}
            XCTAssertEqual(session.operations, operations)
            XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: folder.path), [])
        }
        // Losing the confirmation is harmless, so it never fails a download.
        for last in ["{}", unavailable] {
            let session = ScriptedSession(answer, "{}", last)
            let (url, item) = try await fetch(session, "From the web")
            XCTAssertEqual(session.operations, ["fetch", "deliver"])
            XCTAssertEqual(session.queries[0].confirm, true)
            XCTAssertEqual(try Data(contentsOf: url), Data("From the web".utf8))
            await ProviderFiles.received(item, link: session)
            XCTAssertEqual(session.operations, ["fetch", "deliver", "received"])
            XCTAssertEqual(session.queries.dropFirst().map(\.receipt), ["r1", "r1"])
            XCTAssertEqual(session.queries.map(\.node), [id, id, id])
            try FileManager.default.removeItem(at: url)
        }
        // Drive asks for nothing if it has nothing to note.
        let plain = ScriptedSession("{\"item\":\(record)}")
        let (_, item) = try await fetch(plain, "From the web")
        await ProviderFiles.received(item, link: plain)
        XCTAssertEqual(plain.operations, ["fetch"])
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

    /// Without the download, macOS would take the contents on this Mac for the
    /// newer version, and the next save would replace someone else's edit.
    func testEveryReplyPassesOnThatADownloadIsNeeded() async throws {
        let record = String(decoding: try JSONEncoder().encode(sampleRecord()), as: UTF8.self)
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try Data("Draft".utf8).write(to: url)
        defer { try? FileManager.default.removeItem(at: url) }
        let version = String(repeating: "0f", count: 32)
        let base = NSFileProviderItemVersion(contentVersion: Data(version.utf8), metadataVersion: Data("meta".utf8))
        let item = ProviderItem(try sampleRecord())
        for refetch in [true, false] {
            let link = ProviderLink("scripted")
            let host = ScriptedHost("{\"item\":\(record),\"refetch\":\(refetch)}")
            let connection = NSXPCConnection(listenerEndpoint: try link.makeListenerEndpoint())
            defer { connection.invalidate(); link.invalidate() }
            connection.exportedInterface = NSXPCInterface(with: DriveFinderHost.self)
            connection.remoteObjectInterface = NSXPCInterface(with: DriveFinderHandshake.self)
            connection.exportedObject = host
            connection.resume()
            let handshake = try XCTUnwrap(connection.remoteObjectProxy as? DriveFinderHandshake)
            let ready: Bool = await withCheckedContinuation { c in handshake.attach("scripted") { c.resume(returning: $0) } }
            XCTAssertTrue(ready)
            let provider = DriveFileProvider(link: link)
            let created: Bool = await withCheckedContinuation { c in
                _ = provider.createItem(basedOn: NewItem("Plan.md", .plainText), fields: .contents, contents: url,
                                        options: [], request: NSFileProviderRequest()) { item, _, download, error in
                    XCTAssertNotNil(item)
                    XCTAssertNil(error)
                    c.resume(returning: download)
                }
            }
            XCTAssertEqual(created, refetch)
            for fields: NSFileProviderItemFields in [.contents, .filename, .tagData] {
                let changed: Bool = await withCheckedContinuation { c in
                    _ = provider.modifyItem(item, baseVersion: base, changedFields: fields,
                                            contents: fields == .contents ? url : nil, options: [],
                                            request: NSFileProviderRequest()) { item, _, download, error in
                        XCTAssertNotNil(item)
                        XCTAssertNil(error)
                        c.resume(returning: download)
                    }
                }
                XCTAssertEqual(changed, refetch)
            }
            XCTAssertEqual(host.queries.map(\.op), ["create", "write", "move", "item"])
            XCTAssertEqual(host.queries.dropFirst().map(\.version), [version, version, version])
        }
    }

    func testAFolderHasNoContentsToCompare() throws {
        XCTAssertNil(ProviderFiles.held(NSFileProviderItemVersion(contentVersion: Data("folder".utf8), metadataVersion: Data())))
        XCTAssertNil(ProviderFiles.held(NSFileProviderItemVersion(contentVersion: Data([0xFF]), metadataVersion: Data())))
    }

    func testARepeatedConflictUsesTheSameCopy() async throws {
        let record = String(decoding: try JSONEncoder().encode(sampleRecord()), as: UTF8.self)
        let current = "{\"item\":\(record)}"
        let stale = #"{"fault":"stale"}"#
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: url) }
        func save(_ text: String, _ version: String, _ session: ScriptedSession) async throws -> ProviderItem {
            try Data(text.utf8).write(to: url)
            var query = FinderQuery("write", node: id)
            query.version = version
            return try await ProviderFiles.saveEdit(query, from: url, requestedName: "Plan.md", failOnConflict: false,
                                                    link: session, progress: Progress(totalUnitCount: 1))
        }
        func name(_ text: String, _ version: String) async throws -> String {
            let session = ScriptedSession(stale, current, current)
            let original = try await save(text, version, session)
            XCTAssertTrue(original.refetch)
            XCTAssertEqual(session.operations, ["write", "item", "create"])
            XCTAssertEqual(session.queries[1].version, version)
            return try XCTUnwrap(session.queries[2].name)
        }
        // The copy arrives in Drive, its reply doesn't.
        let lost = ScriptedSession(stale, current, #"{"fault":"unavailable"}"#)
        do {
            _ = try await save("My edit", "v1", lost)
            XCTFail("A lost reply was taken for success")
        } catch { XCTAssertEqual((error as? NSFileProviderError)?.code, .serverUnreachable) }
        let first = try XCTUnwrap(lost.queries.last?.name)
        XCTAssertNotNil(first.wholeMatch(of: #/Plan \(Mac conflict [0-9A-F]{8}\)\.md/#), first)
        let again = try await name("My edit", "v1")
        XCTAssertEqual(again, first)
        // Another edit, or the same one of another version, is a new conflict.
        let longer = try await name("My edit, longer", "v1")
        let later = try await name("My edit", "v2")
        XCTAssertEqual(Set([first, longer, later]).count, 3)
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
