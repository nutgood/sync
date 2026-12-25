import AppKit
import AuthenticationServices
import DriveKit

/// Run the identity provider in the system browser with its existing cookies.
/// All validation and redemption happen in the worker that started the flow.
@MainActor
final class BrowserLogin: NSObject, ASWebAuthenticationPresentationContextProviding {
    private var session: ASWebAuthenticationSession?
    private var attempt: UUID?

    func launch(_ url: URL, complete: @escaping (Result<URL, Error>?) -> Void) {
        cancel()
        let id = UUID()
        attempt = id
        let flow = ASWebAuthenticationSession(url: url, callbackURLScheme: "org.fsync.drive.mac") { [weak self] result, error in
            Task { @MainActor in
                guard let self, self.attempt == id else { return }
                self.session = nil
                self.attempt = nil
                if let result { complete(.success(result)) }
                else if (error as? ASWebAuthenticationSessionError)?.code == .canceledLogin { complete(nil) }
                else { complete(.failure(DriveError.message("The browser couldn’t finish signing in. Try again."))) }
            }
        }
        session = flow
        flow.presentationContextProvider = self
        if !flow.start() {
            attempt = nil
            session = nil
            complete(.failure(DriveError.message("Couldn’t open the sign-in window.")))
        }
    }

    func cancel() {
        attempt = nil
        session?.cancel()
        session = nil
    }

    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        NSApp.keyWindow ?? NSApp.mainWindow ?? ASPresentationAnchor()
    }
}
