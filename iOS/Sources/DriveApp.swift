import SwiftUI

@main
struct DriveApp: App {
    @Environment(\.scenePhase) private var phase
    @State private var drive = DriveStore()

    init() { PrivacyCover.shared.start() }

    var body: some Scene {
        WindowGroup {
            ZStack {
                if drive.status?.ready == true {
                    DriveBrowser()
                } else {
                    SignIn()
                }
            }
            // Present from the root. A session that ends replaces the browser
            // and would take an open editor with it.
            .sheet(item: $drive.presentation) { request in
                FileSheet(panel: request.panel, parent: request.parent)
            }
            .driveErrors()
            .environment(drive)
            .tint(.driveBlue)
            .task {
                await drive.start()
                #if DRIVE_TEST && targetEnvironment(simulator)
                await Simulation.exercise(drive)
                #endif
            }
            .onChange(of: phase) { _, phase in
                if phase == .active { drive.resume() } else { drive.drafts.store() }
            }
        }
    }
}

extension Color {
    static let driveBlue = Color(uiColor: UIColor { traits in
        traits.userInterfaceStyle == .dark
            ? UIColor(red: 0.42, green: 0.67, blue: 1, alpha: 1)
            : UIColor(red: 0.14, green: 0.34, blue: 0.87, alpha: 1)
    })
}

private struct DriveAlerts: ViewModifier {
    @Environment(DriveStore.self) private var drive
    func body(content: Content) -> some View {
        content.alert("Drive", isPresented: Binding(
            get: { drive.error != nil }, set: { if !$0 { drive.error = nil } }
        )) { Button("OK", role: .cancel) {} } message: { Text(drive.error ?? "") }
    }
}

extension View {
    func driveErrors() -> some View { modifier(DriveAlerts()) }
}

func fileSize(_ value: UInt64) -> String {
    ByteCountFormatter.string(fromByteCount: Int64(clamping: value), countStyle: .file)
}
