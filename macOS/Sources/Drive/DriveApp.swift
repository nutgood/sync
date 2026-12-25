import AppKit
import DriveUI
import SwiftUI

@MainActor
private final class Delegate: NSObject, NSApplicationDelegate {
    weak var model: DriveModel?

    func start(_ session: DriveModel) async {
        // Login items may launch with only the menu extra visible. Opening
        // the window later must not start a second worker.
        guard model == nil else { return }
        model = session
        await session.start()
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard let model else { return .terminateNow }
        Task {
            await model.stop()
            sender.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }
}

@main
@MainActor
struct DriveApp: App {
    @NSApplicationDelegateAdaptor(Delegate.self) private var delegate
    @StateObject private var model = DriveModel()

    var body: some Scene {
        Window("Drive", id: "drive") {
            MainWindow()
                .environmentObject(model)
                .task { await delegate.start(model) }
                .onOpenURL { model.openURL($0) }
        }
        .defaultSize(width: 1000, height: 650)
        .windowResizability(.contentMinSize)
        .commands { AppCommands(model: model) }

        MenuBarExtra {
            DriveMenu().environmentObject(model)
        } label: {
            MenuIcon().environmentObject(model)
                .task { await delegate.start(model) }
        }.menuBarExtraStyle(.window)

        Settings { SettingsView().environmentObject(model) }
    }
}
