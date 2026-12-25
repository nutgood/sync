import AppKit
import DriveKit
@testable import DriveUI
import SwiftUI
import ScreenCaptureKit
import XCTest

@MainActor
final class DriveUITests: XCTestCase {
    private func decode<T: Decodable>(_ payload: Any, as type: T.Type) throws -> T {
        try JSONDecoder().decode(type, from: JSONSerialization.data(withJSONObject: payload))
    }

    private func example(phase: String = "ready") throws -> DriveModel {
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
                "available": true, "local": local, "selected": local, "conflict": false, "starred": [1,6,7].contains(i),
            ]
            rows.append(row)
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

    func testNativeViews() async throws {
        _ = NSApplication.shared
        let connected = try example()
        try await render(MainWindow().environmentObject(connected), name: "browser", width: 1020, height: 648)
        try await render(DriveMenu().environmentObject(connected), name: "menu", width: 356, height: 469)
        try await render(MainWindow().environmentObject(try example(phase: "server")), name: "setup", width: 858, height: 556)
        try await render(ChooseFiles(initial: connected.status!.selection!) { _ in true }
            .environmentObject(connected), name: "folders", width: 505, height: 544)
        let brief = try XCTUnwrap(connected.library.byID["7"])
        try await render(Organize(item: brief, action: .move, revision: connected.library.workerRevision)
            .environmentObject(connected), name: "move", width: 490, height: 430)
        try await render(MainWindow().environmentObject(connected),
                         name: "dark", width: 1020, height: 648, appearance: .darkAqua)
    }

    func render<Content: View>(_ content: Content, name: String, width: CGFloat, height: CGFloat,
                               appearance: NSAppearance.Name = .aqua) async throws {
        let frame = NSRect(x: 0, y: 0, width: width, height: height)
        let host = NSHostingView(rootView: content.frame(width: width, height: height)
            .background(Color(nsColor: .windowBackgroundColor)))
        let window = NSWindow(contentRect: frame, styleMask: [.titled, .resizable, .closable],
                              backing: .buffered, defer: false)
        window.appearance = NSAppearance(named: appearance)
        host.appearance = window.appearance
        window.isReleasedWhenClosed = false
        window.title = "Drive"
        window.contentView = host
        defer { window.close() }
        window.setContentSize(frame.size)
        let realWindow = ProcessInfo.processInfo.environment["DRIVE_CAPTURE_WINDOW"] == "1"
            && CGPreflightScreenCaptureAccess()
        if realWindow { window.orderBack(nil) }
        window.layoutIfNeeded()
        window.displayIfNeeded()
        try await Task.sleep(for: .milliseconds(400))
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(host.effectiveAppearance.bestMatch(from: [.aqua, .darkAqua]), appearance)
        XCTAssertGreaterThanOrEqual(host.bounds.width, width - 2)
        guard let folder = ProcessInfo.processInfo.environment["DRIVE_SNAPSHOT_DIR"] else { return }
        let destination = URL(fileURLWithPath: folder).appendingPathComponent(name + ".png")
        if realWindow, let image = try? await capture(window) {
            try image.write(to: destination)
            return
        }
        let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: bitmap)
        let data = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
        XCTAssertGreaterThan(data.count, 2000)
        try data.write(to: destination)
    }

    // A view cache cannot reproduce window-server effects like the selected
    // row in the sidebar. Only ever request the test's own window by ID.
    private func capture(_ window: NSWindow) async throws -> Data? {
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        guard let own = content.windows.first(where: {
            $0.windowID == CGWindowID(window.windowNumber) &&
                $0.owningApplication?.processID == ProcessInfo.processInfo.processIdentifier
        }) else { return nil }
        let configuration = SCStreamConfiguration()
        configuration.width = Int(window.frame.width * 2)
        configuration.height = Int(window.frame.height * 2)
        configuration.showsCursor = false
        configuration.ignoreShadowsSingleWindow = true
        let image = try await SCScreenshotManager.captureImage(contentFilter: SCContentFilter(desktopIndependentWindow: own),
                                                              configuration: configuration)
        return NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:])
    }
}
