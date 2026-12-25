import AppKit
import DriveKit
@testable import DriveUI
import SwiftUI
import XCTest

@MainActor
final class DriveUITests: XCTestCase {
    private func decode<T: Decodable>(_ payload: Any, as type: T.Type) throws -> T {
        try JSONDecoder().decode(type, from: JSONSerialization.data(withJSONObject: payload))
    }

    private func example(phase: String = "ready", mixed: Bool = false, locations: [[String: Any]] = []) throws -> DriveModel {
        let model = DriveModel()
        let now = Int(Date().timeIntervalSince1970 * 1000)
        let status: [String: Any] = [
            "phase": phase, "state": "synced", "label": "Drive for Mac · Studio", "local": true,
            "unverified": false, "hasProfile": phase == "ready", "online": true, "realtime": true,
            "busy": false, "paused": false, "askBeforeDelete": true, "name": "alex@example.org",
            "drive": "https://drive.example.org", "api": "https://sync.example.org", "provider": "Northwind",
            "selection": ["all": false, "exceptions": ["0", "1", "5", "6"]],
            "uploadRate": 0, "downloadRate": 0, "pendingBytes": 0, "verified": 156,
            "pending": 0, "lastGood": now - 12000, "used": 18500000000, "quota": 100000000000,
            "issues": [], "queue": [],
            "locations": locations,
            "storage": ["confidentiality": mixed ? "plaintext" : "e2ee", "allowPlaintext": mixed,
                        "plaintextOnly": phase == "storage", "allowEncrypted": true, "readableLogin": mixed, "unlocking": false] as [String: Any],
        ]
        model.receive(.status(try decode(status, as: Status.self)))
        let names = ["Archive", "Design", "Studio recordings", "Trip photos", "Annual report.pdf",
                     "Budget.xlsx", "Field notes.md", "Project brief.docx", "Rooftop.mov", "Sunset.jpg"]
        var rows = [[String: Any]]()
        for (i, name) in names.enumerated() {
            let local = [0, 1, 5, 6].contains(i)
            let row: [String: Any] = [
                "id": String(i), "top": String(i), "parent": Item.root, "path": name,
                "kind": i < 4 ? "folder" : "file", "size": [0,0,0,0,5100411,84231,4135,380333,270040011,3781624][i],
                "modified": now - [21,40,1200,4000,8,50,10,123,3000,12560][i] * 60000,
                "confidentiality": mixed ? "plaintext" : "e2ee",
                "available": true, "local": local, "selected": local, "conflict": false, "starred": [1,6,7].contains(i),
            ]
            rows.append(row)
        }
        if mixed {
            for (space, mode) in [("Vault", "e2ee"), ("Family library", "plaintext")] {
                rows.append(["id":space,"top":space,"parent":Item.root,"path":space,
                             "share":space,"spaceRoot":true,"kind":"folder","size":0,
                             "available":true,"local":false,"selected":false,"conflict":false,
                             "starred":false,"confidentiality":mode])
            }
            rows.append(["id":"note","top":"Vault","parent":"Vault","path":"Vault/Research notes.txt",
                         "share":"Vault","kind":"document","size":712,"version":"revision","available":true,
                         "local":false,"selected":false,"conflict":false,"starred":false,"confidentiality":"e2ee"])
        }
        let events: [[String: Any]] = [
            ["id": 1, "time": now - 10000, "path": "Field notes.md", "detail": "", "kind": "download", "bytes": 4135],
            ["id": 2, "time": now - 600000, "path": "Budget.xlsx", "detail": "", "kind": "download", "bytes": 84231],
            ["id": 3, "time": now - 750000, "path": "Design/Launch artwork.png", "detail": "", "kind": "download", "bytes": 2717911],
        ]
        model.receive(.library(Library(try decode(rows, as: [Item].self))))
        model.receive(.activity(try decode(events, as: [Activity].self)))
        return model
    }

    func testNavigationAndSelection() async throws {
        let model = try example()
        model.search = "Photo"
        model.selected = "6"
        XCTAssertEqual(model.chosen?.name, "Field notes.md")
        model.go(.drive, folder: "1")
        XCTAssertNil(model.chosen)
        XCTAssertEqual(model.current?.name, "Design")
        XCTAssertTrue(model.search.isEmpty)
        model.receive(.library(Library()))
        XCTAssertEqual(model.parent, Item.root)
        model.go(.favorites)
        XCTAssertFalse(model.canImport)
    }

    func testStorageAndVaultNavigation() async throws {
        _ = NSApplication.shared
        let model = try example(mixed: true)
        XCTAssertEqual(model.status?.storage?.choices, [.e2ee, .plaintext])
        XCTAssertEqual(model.library.roots.count, 10)
        XCTAssertEqual(model.library.folders(in: Item.root).filter(\.ownedSpace).count, 2)
        try await renderWindow(MainWindow().environmentObject(model), name:"spaces", width:1080, height:685)
        model.go(.drive, folder:"Vault")
        XCTAssertEqual(model.current?.confidentiality, .e2ee)
        XCTAssertEqual(model.browserItems().map(\.name), ["Research notes.txt"])
        try await renderWindow(MainWindow().environmentObject(model), name:"vault", width:1040, height:640, appearance:.darkAqua)
        try await render(NewSpace().environmentObject(model), name:"new-space", width:490, height:440)
        let initial = try example(phase:"storage",mixed:true)
        XCTAssertEqual(initial.status?.storage?.choices, [.plaintext])
        try await renderWindow(MainWindow().environmentObject(initial), name:"readable-login", width:898, height:588)
    }

    func testExternalPublicationStates() async throws {
        _ = NSApplication.shared
        let plan = try decode(["space_id":"reports", "name":"Studio archive", "files":124, "folders":9,
                               "bytes":5_730_111_040, "ticket":"synthetic"], as: NativeImport.self)
        let owner = try decode(["space_id":"reports","layout":"native","confidentiality":"plaintext",
                                "state":"awaiting_approval","head":0,"can_activate":true,"import":"Studio archive"],
                               as: NativePublication.self)
        let pending = try decode(["space_id":"vault","layout":"native","confidentiality":"e2ee",
                                  "state":"pending","head":49,"published":47,"can_activate":false,
                                  "checked_ms":1_797_985_080_000], as: NativePublication.self)
        XCTAssertEqual(owner.label, "Review import")
        XCTAssertEqual(pending.label, "Publishing")
        XCTAssertFalse(pending.canApprove)
        try await render(NativeFilesDetails(name:"My Drive", status:owner, plan:plan,
                                            close:{}, reload:{}, approve:{}),
                         name:"external-import", width:478, height:445)
        try await render(NativeFilesDetails(name:"Vault", status:pending, plan:nil,
                                            close:{}, reload:{}, approve:{}),
                         name:"external-vault", width:478, height:410, appearance:.darkAqua)
    }

    func testDriveWindow() async throws {
        _ = NSApplication.shared
        try await renderWindow(MainWindow().environmentObject(try example()), name: "browser", width: 1020, height: 648)
    }

    func testFinderSettings() async throws {
        _ = NSApplication.shared
        let model = try example()
        var state = FinderDomain.State()
        state.userEnabled = true
        state.channelReady = true
        let settings = Form { FinderSettings(state: state, removeFinder: .constant(false)) }
            .formStyle(.grouped).environmentObject(model)
        try await render(settings, name: "finder-settings", width: 510, height: 228)
        try await render(settings, name: "finder-settings-dark", width: 510, height: 228, appearance: .darkAqua)
        state.userEnabled = false
        let waiting = Form { FinderSettings(state: state, removeFinder: .constant(false)) }
            .formStyle(.grouped).environmentObject(model)
        try await render(waiting, name: "finder-enable", width: 510, height: 274)
        try await render(waiting, name: "finder-enable-dark", width: 510, height: 274, appearance: .darkAqua)
    }

    func testDriveWindowDark() async throws {
        _ = NSApplication.shared
        try await renderWindow(MainWindow().environmentObject(try example()),
                         name: "dark", width: 1020, height: 648, appearance: .darkAqua)
    }

    func testWindowSizes() async throws {
        _ = NSApplication.shared
        try await renderWindow(MainWindow().environmentObject(try example()), name: "compact", width: 780, height: 550)
        try await renderWindow(MainWindow().environmentObject(try example()), name: "wide", width: 1280, height: 760)
    }

    func testMenu() async throws {
        _ = NSApplication.shared
        try await render(DriveMenu().environmentObject(try example()), name: "menu", width: 356, height: 469)
        try await render(DriveMenu().environmentObject(try example()), name: "menu-dark", width: 356, height: 469, appearance: .darkAqua)
    }

    func testSyncInPlace() async throws {
        let paths: [[String: Any]] = [
            ["path": "/Users/Alex/Documents/Design", "inode": 101, "marker": "example", "external": true],
            ["path": "/Users/Alex/Projects/Studio", "only": "Budget.xlsx", "inode": 102, "marker": "example", "external": true],
            ["path": "/Volumes/Fieldwork/Studio recordings", "inode": 103, "marker": "example", "external": true],
        ]
        let model = try example(locations: [
            ["id": "1", "name": "Design", "binding": paths[0], "paused": false],
            ["id": "5", "name": "Budget.xlsx", "binding": paths[1], "paused": false],
            ["id": "2", "name": "Studio recordings", "binding": paths[2], "paused": true],
        ])
        let link = try XCTUnwrap(model.status?.locations?[1])
        XCTAssertEqual(model.status?.headline, "1 location paused")
        XCTAssertFalse(link.folder)
        XCTAssertEqual(link.url.path, "/Users/Alex/Projects/Studio/Budget.xlsx")
        model.go(.locations)
        try await renderWindow(MainWindow().environmentObject(model), name: "locations", width: 1020, height: 648)
        try await renderWindow(MainWindow().environmentObject(model), name: "locations-dark", width: 830, height: 600, appearance: .darkAqua)
        let preview = try decode(["path": "/Users/Alex/Documents/Contracts", "folder": true, "files": 32,
                                  "folders": 4, "skipped": 0, "bytes": 12342102] as [String: Any], as: LocationPreview.self)
        try await render(LocationSheet(selection: preview, token: "example", name: "Contracts")
            .environmentObject(model), name: "location-preview", width: 460, height: 413)
    }

    func testConnectionForm() async throws {
        _ = NSApplication.shared
        try await renderWindow(MainWindow().environmentObject(try example(phase: "server")), name: "setup", width: 858, height: 556)
    }

    func testOfflineSelection() async throws {
        _ = NSApplication.shared
        let connected = try example()
        try await render(ChooseFiles(initial: connected.status!.selection!) { _ in true }
            .environmentObject(connected), name: "folders", width: 505, height: 544)
    }

    func testMoveFolderPicker() async throws {
        _ = NSApplication.shared
        let connected = try example()
        let brief = try XCTUnwrap(connected.library.byID["7"])
        try await render(Organize(item: brief, action: .move, revision: connected.library.workerRevision)
            .environmentObject(connected), name: "move", width: 490, height: 430)
    }

    func testReviewDeviceRequest() async throws {
        let values = [
            "enrollmentId": "pending", "deviceLabel": "Travel laptop", "requestedKey": "primary",
            "clientId": "drive-web", "namespace": "org.fsync.drive", "preselect": "own",
            "code": "123456", "fingerprint": "ABCDEF23",
        ]
        let request = try decode(values, as: PairingRequest.self)
        XCTAssertTrue(request.drive)
        XCTAssertEqual(try request.approvedFields()["request"] as? [String: String], values)
        var another = values
        another["requestedKey"] = "own"
        XCTAssertFalse(try decode(another, as: PairingRequest.self).drive)
        try await render(RequestRow(request: request) { _ in }.padding(20),
                         name: "pair", width: 518, height: 260)
        try await render(RequestRow(request: request) { _ in }.padding(20),
                         name: "pair-dark", width: 518, height: 260, appearance: .darkAqua)
    }

    func renderWindow<Content: View>(_ content: Content, name: String, width: CGFloat, height: CGFloat,
                                     appearance: NSAppearance.Name = .aqua) async throws {
        try await render(content, name: name, width: width, height: height,
                         appearance: appearance, includeFrame: true)
    }

    func render<Content: View>(_ content: Content, name: String, width: CGFloat, height: CGFloat,
                               appearance: NSAppearance.Name = .aqua, includeFrame: Bool = false) async throws {
        let frame = NSRect(x: 0, y: 0, width: width, height: height)
        let host = NSHostingView(rootView: content.environment(\.controlActiveState, .key)
            .frame(width: width, height: height)
            .background(Color(nsColor: .windowBackgroundColor)))
        // Let SwiftUI install the same title, search field and toolbar items
        // as the app's Window scene. Keep panels and menus content-only.
        host.sceneBridgingOptions = includeFrame ? [.title, .toolbars] : []
        let window = NSWindow(contentRect: frame, styleMask: [.titled, .resizable, .closable, .miniaturizable],
                              backing: .buffered, defer: false)
        window.toolbarStyle = .unified
        window.appearance = NSAppearance(named: appearance)
        host.appearance = window.appearance
        window.isReleasedWhenClosed = false
        window.title = "Drive"
        window.contentView = host
        defer { window.close() }
        window.setContentSize(frame.size)
        window.layoutIfNeeded()
        window.displayIfNeeded()
        try await Task.sleep(for: .milliseconds(400))
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(host.effectiveAppearance.bestMatch(from: [.aqua, .darkAqua]), appearance)
        XCTAssertGreaterThanOrEqual(host.bounds.width, width - 2)
        XCTAssertFalse(window.isVisible)
        let capture: NSView = includeFrame ? try XCTUnwrap(host.superview) : host
        if includeFrame {
            XCTAssertGreaterThan(capture.bounds.height, host.bounds.height)
            if name == "browser" || name == "dark" {
                XCTAssertFalse(try XCTUnwrap(window.toolbar).items.isEmpty)
            }
        }
        guard let folder = ProcessInfo.processInfo.environment["DRIVE_SNAPSHOT_DIR"] else { return }
        let destination = URL(fileURLWithPath: folder).appendingPathComponent(name + ".png")
        let bitmap = try XCTUnwrap(capture.bitmapImageRepForCachingDisplay(in: capture.bounds))
        capture.cacheDisplay(in: capture.bounds, to: bitmap)
        XCTAssertFalse(window.isVisible)
        let data = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
        XCTAssertGreaterThan(data.count, 2000)
        try data.write(to: destination)
    }
}
