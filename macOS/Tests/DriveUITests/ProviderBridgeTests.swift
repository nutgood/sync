import DriveKit
@testable import DriveProvider
import FileProvider
import FinderKit
import Foundation
import XCTest
import UniformTypeIdentifiers

private final class FinderPage: NSObject, NSFileProviderEnumerationObserver {
    private var items: [ProviderItem] = []
    private var reply: CheckedContinuation<[ProviderItem], Error>?

    static func read(_ parent: NSFileProviderItemIdentifier, link: ProviderLink) async throws -> [ProviderItem] {
        let enumerator = try ProviderEnumerator(parent, link: link)
        defer { enumerator.invalidate() }
        let page = FinderPage()
        return try await withCheckedThrowingContinuation { result in
            page.reply = result
            enumerator.enumerateItems(for: page, startingAt: NSFileProviderPage(NSFileProviderPage.initialPageSortedByName as Data))
        }
    }
    func didEnumerate(_ batch: [NSFileProviderItem]) {
        items.append(contentsOf: batch.compactMap { $0 as? ProviderItem })
    }
    func finishEnumerating(upTo nextPage: NSFileProviderPage?) {
        XCTAssertNil(nextPage)
        reply?.resume(returning: items)
        reply = nil
    }
    func finishEnumeratingWithError(_ error: Error) {
        reply?.resume(throwing: error)
        reply = nil
    }
}

extension DriveUITests {
    /// Exercise the actual extension and its restricted XPC interface with
    /// real SDK data. Never add a system domain from the ordinary test suite.
    func exerciseFinderBridge(_ worker: Worker, root: URL, onlineOnly: String) async throws {
        let link = ProviderLink("test")
        let connection = NSXPCConnection(listenerEndpoint: try link.makeListenerEndpoint())
        let downloadsChanged = expectation(description: "File Provider signalled a materialization change")
        let host = FinderHost(worker, changed: { downloadsChanged.fulfill() })
        defer { host.invalidate(); connection.invalidate(); link.invalidate() }
        connection.exportedInterface = NSXPCInterface(with: DriveFinderHost.self)
        connection.remoteObjectInterface = NSXPCInterface(with: DriveFinderHandshake.self)
        connection.exportedObject = host
        connection.resume()
        let handshake = try XCTUnwrap(connection.remoteObjectProxy as? DriveFinderHandshake)
        let ready: Bool = await withCheckedContinuation { c in handshake.attach("test") { c.resume(returning: $0) } }
        XCTAssertTrue(ready)
        var page = FinderQuery("page")
        page.parent = FinderWire.root
        let listed = try await link.request(page)
        let file = try XCTUnwrap(listed.items?.first { $0.id == onlineOnly })
        XCTAssertEqual(file.name, "Outline.txt")
        let folder = root.appendingPathComponent("Provider", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: false)
        link.signalDownloads()
        await fulfillment(of: [downloadsChanged], timeout: 3)
        let top = try await FinderPage.read(.rootContainer, link: link)
        let shared = try XCTUnwrap(top.first { $0.filename == "Shared project" })
        XCTAssertTrue(shared.contentType.conforms(to: .folder))
        XCTAssertTrue(shared.capabilities.contains(.allowsContentEnumerating))
        XCTAssertFalse(shared.capabilities.contains(.allowsDeleting))
        XCTAssertTrue(shared.capabilities.contains(.allowsAddingSubItems))
        let children = try await FinderPage.read(shared.itemIdentifier, link: link)
        let research = try XCTUnwrap(children.first { $0.filename == "Research" })
        XCTAssertEqual(research.parentItemIdentifier, shared.itemIdentifier)
        let entries = try await FinderPage.read(research.itemIdentifier, link: link)
        let empty = try XCTUnwrap(entries.first { $0.filename == "Empty" })
        let none = try await FinderPage.read(empty.itemIdentifier, link: link)
        XCTAssertTrue(none.isEmpty)
        let doc = try XCTUnwrap(entries.first { $0.filename == "Launch plan.txt" })
        XCTAssertEqual(doc.record.document, true)
        XCTAssertEqual(doc.parentItemIdentifier, research.itemIdentifier)
        XCTAssertTrue(doc.contentType.conforms(to: .plainText))
        XCTAssertTrue(doc.capabilities.contains(.allowsWriting))
        let (bodyURL, loadedDoc) = try await ProviderFiles.fetch(doc.itemIdentifier, version: doc.itemVersion, to: folder,
                                                                link: link, progress: Progress(totalUnitCount: 1))
        XCTAssertEqual(try String(contentsOf: bodyURL, encoding: .utf8), "Book studio")
        XCTAssertEqual(loadedDoc.documentSize?.intValue, 11)
        try Data("Book studio on Friday".utf8).write(to: bodyURL, options: .atomic)
        var save = FinderQuery("write", node: doc.record.id)
        save.metadata = loadedDoc.record.metadata
        save.version = loadedDoc.record.version
        let saved = try await ProviderFiles.saveEdit(save, from: bodyURL, requestedName: doc.filename,
            failOnConflict: true, link: link, progress: Progress(totalUnitCount: 1))
        XCTAssertFalse(saved.refetch)
        XCTAssertEqual(saved.record.id, doc.record.id)
        XCTAssertTrue(saved.record.document == true)
        XCTAssertNotEqual(saved.record.version, doc.record.version)
        try FileManager.default.removeItem(at: bodyURL)
        let note = try XCTUnwrap(entries.first { $0.filename == "Field notes.txt" })
        XCTAssertEqual(note.parentItemIdentifier, research.itemIdentifier)
        let (noteURL, _) = try await ProviderFiles.fetch(note.itemIdentifier, version: note.itemVersion, to: folder,
                                                        link: link, progress: Progress(totalUnitCount: 1))
        XCTAssertEqual(try String(contentsOf: noteURL, encoding: .utf8), "Verified in the child space")
        try FileManager.default.removeItem(at: noteURL)
        let item = ProviderItem(file)
        let (url, loaded) = try await ProviderFiles.fetch(item.itemIdentifier, version: item.itemVersion, to: folder,
                                                          link: link, progress: Progress(totalUnitCount: 1))
        XCTAssertEqual(loaded.record, file)
        XCTAssertEqual(try String(contentsOf: url, encoding: .utf8), "Final draft")
        let content = Data("Saved by File Provider!!".utf8)
        XCTAssertEqual(content.count, 24)
        try content.write(to: url, options: .atomic)
        var edit = FinderQuery("write", node: file.id)
        edit.metadata = file.metadata
        edit.version = file.version
        let changed = try await ProviderFiles.save(edit, from: url, link: link, progress: Progress(totalUnitCount: 1))
        XCTAssertEqual(changed.record.id, onlineOnly)
        XCTAssertNotEqual(changed.record.version, file.version)
        var delta = FinderQuery("changes")
        delta.anchor = listed.anchor
        let batch = try await link.request(delta)
        XCTAssertTrue(batch.items?.contains { $0 == changed.record } == true)
        var pin = FinderQuery("pin")
        pin.nodes = [file.id]
        pin.on = true
        _ = try await link.request(pin)
        let refreshed = try await link.request(FinderQuery("item", node: file.id))
        XCTAssertTrue(try refreshed.requireItem().pinned)
        // The pin changed metadata only. An editor with the previous metadata
        // and current content must still be able to save without a conflict.
        var contentEdit = FinderQuery("write", node: file.id)
        contentEdit.version = changed.record.version
        contentEdit.metadata = changed.record.metadata
        let pinnedEdit = try await ProviderFiles.saveEdit(contentEdit, from: url, requestedName: "Outline.txt",
            failOnConflict: true, link: link, progress: Progress(totalUnitCount: 1))
        XCTAssertFalse(pinnedEdit.refetch)
        try Data("Both changes must survive".utf8).write(to: url, options: .atomic)
        do {
            _ = try await ProviderFiles.saveEdit(edit, from: url, requestedName: "New title.txt",
                failOnConflict: true, link: link, progress: Progress(totalUnitCount: 1))
            XCTFail("A stale write succeeded")
        } catch {
            XCTAssertEqual((error as NSError).code, NSFileProviderError.Code.localVersionConflictingWithServer.rawValue)
        }
        let conflict = try await ProviderFiles.saveEdit(edit, from: url, requestedName: "New title.txt",
            failOnConflict: false, link: link, progress: Progress(totalUnitCount: 1))
        XCTAssertTrue(conflict.refetch)
        XCTAssertEqual(conflict.record.id, file.id)
        let fresh = try await link.request(page)
        let copies = try XCTUnwrap(fresh.items).filter { $0.name.hasPrefix("New title (Mac conflict ") }
        XCTAssertEqual(copies.count, 1)
        XCTAssertEqual(copies.first?.size, 25)
        do {
            _ = try await ProviderFiles.fetch(item.itemIdentifier, version: item.itemVersion, to: folder,
                                               link: link, progress: Progress(totalUnitCount: 1))
            XCTFail("A stale version was materialized")
        } catch { XCTAssertEqual((error as NSError).code, NSFileProviderError.Code.versionNoLongerAvailable.rawValue) }
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: folder.path).count, 1)
    }
}
