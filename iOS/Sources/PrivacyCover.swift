import UIKit

/// Hides decrypted contents in the app switcher. A SwiftUI overlay ends at
/// its own presentation, so sheets, previews and share panels would stay
/// visible above it. A window above all of them covers every presentation.
@MainActor
final class PrivacyCover: NSObject {
    static let shared = PrivacyCover()
    private var window: UIWindow?
    private var started = false

    func start() {
        guard !started else { return }
        started = true
        // These arrive synchronously, before the system takes its snapshot.
        let center = NotificationCenter.default
        center.addObserver(self, selector: #selector(cover(_:)), name: UIScene.willDeactivateNotification, object: nil)
        center.addObserver(self, selector: #selector(cover(_:)), name: UIScene.didEnterBackgroundNotification, object: nil)
        center.addObserver(self, selector: #selector(uncover), name: UIScene.didActivateNotification, object: nil)
        center.addObserver(self, selector: #selector(uncover), name: UIScene.didDisconnectNotification, object: nil)
    }

    @objc private func cover(_ notification: Notification) {
        guard window == nil, let scene = notification.object as? UIWindowScene else { return }
        let mark = UIImageView(image: UIImage(named: "Mark"))
        mark.contentMode = .scaleAspectFit
        mark.translatesAutoresizingMaskIntoConstraints = false
        let controller = UIViewController()
        controller.view.backgroundColor = .systemBackground
        controller.view.accessibilityViewIsModal = true
        controller.view.addSubview(mark)
        NSLayoutConstraint.activate([
            mark.centerXAnchor.constraint(equalTo: controller.view.centerXAnchor),
            mark.centerYAnchor.constraint(equalTo: controller.view.centerYAnchor),
            mark.widthAnchor.constraint(equalToConstant: 68),
            mark.heightAnchor.constraint(equalToConstant: 68),
        ])
        let cover = UIWindow(windowScene: scene)
        cover.windowLevel = .alert + 1
        cover.rootViewController = controller
        // Show it without making it key, so an editor keeps its focus.
        cover.isHidden = false
        cover.layoutIfNeeded()
        window = cover
    }

    @objc private func uncover() {
        window?.isHidden = true
        window = nil
    }
}
