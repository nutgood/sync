import DriveKit
@testable import DriveProvider
import FileProvider
import FinderKit
import Foundation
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
