import DriveKit
@testable import DriveProvider
import FileProvider
import FinderKit
import Foundation
import XCTest

extension DriveUITests {
    /// Exercise the actual extension and its restricted XPC interface with
    /// real SDK data. Never add a system domain from the ordinary test suite.
    func exerciseFinderBridge(_ worker: Worker, root: URL, onlineOnly: String) async throws {
        let link = ProviderLink("test")
        let connection = NSXPCConnection(listenerEndpoint: try link.makeListenerEndpoint())
        let host = FinderHost(worker)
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
