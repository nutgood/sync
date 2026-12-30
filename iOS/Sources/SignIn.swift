import AuthenticationServices
import SwiftUI
import UniformTypeIdentifiers

struct SignIn: View {
    @Environment(DriveStore.self) private var drive
    @Environment(\.webAuthenticationSession) private var browser
    @State private var address = ""
    @State private var api = ""
    @State private var advanced = false
    @State private var user = ""
    @State private var password = ""
    @State private var local = false
    @State private var recovery = ""
    @State private var useKey = false
    @State private var importing = false
    @State private var submitting = false
    @State private var forget = false
    @State private var recovering = false

    private var phase: String { drive.status?.phase ?? "starting" }
    private var title: String {
        if drive.startError != nil { return "Drive couldn’t open" }
        switch phase {
        case "server": return "Connect to Drive"
        case "login": return drive.status?.hasProfile == true ? "Sign in again" : "Welcome to Drive"
        case "storage": return "Open My Drive"
        case "device": return useKey ? "Recover your account" : "Add this device"
        case "pairing": return "Approve this device"
        case "removed": return "Device removed"
        case "restricted": return "Full access required"
        default: return "Opening Drive"
        }
    }

    var body: some View {
        NavigationStack {
            GeometryReader { geometry in
              ScrollView {
                VStack(spacing: 24) {
                    Image("Mark").resizable().scaledToFit().frame(width: 80, height: 80)
                        .accessibilityHidden(true)
                    VStack(spacing: 8) {
                        Text(title).font(.largeTitle.bold())
                        if let host = drive.status?.host {
                            Label(host, systemImage: "server.rack")
                                .font(.subheadline).foregroundStyle(.secondary)
                        }
                    }
                    if let failure = drive.startError {
                        Text(failure)
                        Button("Try again") { Task { await drive.start() } }
                    } else if let status = drive.status {
                        step(status)
                    } else { ProgressView() }
                    if submitting { ProgressView() }
                    if drive.disconnecting { ProgressView("Disconnecting…") }
                    if let warning = drive.status?.unsavedWarning {
                        Text(warning).font(.subheadline).foregroundStyle(.secondary)
                    }
                    // Keep the file name and the text itself off this screen.
                    if drive.draft?.edited == true {
                        VStack(spacing: 10) {
                            Text("Drive kept the text you hadn’t saved.")
                                .font(.subheadline).foregroundStyle(.secondary)
                            Button("Review unsaved text", systemImage: "doc.text") { drive.reviewDraft() }
                                .buttonStyle(.bordered)
                        }
                    } else if drive.drafts.waiting && phase == "login" {
                        Text("Drive kept the text you hadn’t saved. Sign in again to open it.")
                            .font(.subheadline).foregroundStyle(.secondary)
                    }
                    // Disconnecting deletes these copies, and this screen is
                    // the only way to reach them. Skip it while Drive opens.
                    if drive.status?.hasProfile == true, !drive.starting, drive.recovered != .empty {
                        VStack(spacing: 10) {
                            Text(drive.recovered == .present
                                 ? "Recovered Files exist only on this device. Save copies before you disconnect."
                                 : "Drive couldn’t check Recovered Files. They may have copies that exist only on this device.")
                                .font(.subheadline).foregroundStyle(.secondary)
                            Button("Open Recovered Files", systemImage: "arrow.uturn.backward.circle") { recovering = true }
                                .buttonStyle(.bordered)
                        }
                    }
                }
                .multilineTextAlignment(.center)
                .frame(maxWidth: 420)
                .padding(.horizontal, 26)
                .padding(.vertical, 30)
                .frame(maxWidth: .infinity, minHeight: geometry.size.height)
                .disabled(submitting)
              }
              .scrollBounceBehavior(.basedOnSize)
              .scrollDismissesKeyboard(.interactively)
            }
            .background {
                LinearGradient(colors: [.driveBlue.opacity(0.12), Color(uiColor: .systemGroupedBackground)],
                               startPoint: .top, endPoint: .center).ignoresSafeArea()
            }
            .toolbar {
                if let status = drive.status {
                    if status.phase == "login" && !status.hasProfile {
                        ToolbarItem(placement: .topBarLeading) {
                            Button("Change server", systemImage: "chevron.left") {
                                password = ""; user = ""; local = false
                                drive.send("back")
                            }.disabled(submitting)
                        }
                    } else if status.hasProfile {
                        ToolbarItem(placement: .topBarTrailing) {
                            Button("Disconnect") { forget = true }.disabled(submitting || drive.disconnecting)
                        }
                    }
                }
            }
        }
        .confirmDisconnect($forget)
        .sheet(isPresented: $recovering) {
            NavigationStack {
                RecoveredFilesView(path: [])
                    .navigationDestination(for: BrowserRoute.self) { route in
                        if case .recovered(let path) = route { RecoveredFilesView(path: path) }
                    }
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) { Button("Close") { recovering = false } }
                    }
            }.driveErrors()
        }
        .task(id: phase) {
            if phase == "folder" { await drive.prepareOfflineDirectory() }
        }
        .fileImporter(isPresented: $importing, allowedContentTypes: [.plainText]) { result in
            do {
                let file = try result.get()
                let access = file.startAccessingSecurityScopedResource()
                defer { if access { file.stopAccessingSecurityScopedResource() } }
                let handle = try FileHandle(forReadingFrom: file)
                defer { try? handle.close() }
                guard let bytes = try handle.read(upToCount: 8193), bytes.count <= 8192,
                      let text = String(data: bytes, encoding: .utf8),
                      let line = text.split(whereSeparator: \.isNewline).first,
                      line.hasPrefix("FSMK1-") else { throw DriveError.message("Choose the recovery file you saved from Drive.") }
                recovery = String(line)
            } catch { drive.error = error.localizedDescription }
        }
    }

    @ViewBuilder
    private func step(_ status: Status) -> some View {
        switch phase {
        case "server":
            Text("Enter the address you use to open Drive in your browser.")
                .foregroundStyle(.secondary)
            VStack(spacing: 12) {
                TextField("https://drive.example.com", text: $address)
                    .accessibilityLabel("Drive web address").addressField()
                if advanced {
                    TextField("https://sync.example.com", text: $api)
                        .accessibilityLabel("Sync API address").addressField()
                }
                Button(advanced ? "Discover Sync automatically" : "Use a separate Sync address") {
                    withAnimation { advanced.toggle() }
                }.font(.subheadline)
            }
            primary("Continue", enabled: !address.isEmpty && (!advanced || !api.isEmpty)) {
                await drive.run("inspect", ["drive": address, "api": advanced ? api : ""])
            }
        case "login":
            if let provider = status.provider, !local {
                Text("Sign in through \(provider) to connect this device. Your browser will open to verify your account.")
                    .foregroundStyle(.secondary)
                primary("Continue with \(provider)") { await authorize() }
                if status.local { Button("Use a local account") { local = true } }
            } else {
                VStack(spacing: 12) {
                    TextField("Username", text: $user).textContentType(.username).accountField()
                    SecureField("Password", text: $password).textContentType(.password).accountField()
                }
                primary("Sign in", enabled: !user.isEmpty && !password.isEmpty) {
                    let input = password
                    password = ""
                    await drive.run("password", ["username": user, "password": input])
                }
                if let provider = status.provider {
                    Button("Use \(provider)") { password = ""; local = false }
                }
            }
        case "storage":
            PrivacyBox(mode: .plaintext)
            if status.storage?.readableLogin == true && status.storage?.allowEncrypted == true {
                Text("Encrypted spaces stay locked until you unlock them separately.")
                    .font(.subheadline).foregroundStyle(.secondary)
            }
            primary("Open server-readable drive") { await drive.run("openReadable") }
        case "device":
            if useKey {
                Text("Paste the first line of your saved recovery key or open the file.")
                SecureField("FSMK1-…", text: $recovery).accountField()
                Button("Choose recovery file", systemImage: "doc") { importing = true }
                primary("Recover account", enabled: !recovery.isEmpty) {
                    let input = recovery
                    recovery = ""
                    await drive.run("recover", ["key": input])
                }
                Button("Pair with another device") { recovery = ""; useKey = false }
            } else {
                Text("Approve this device from Drive on another device, or use your recovery file.")
                    .foregroundStyle(.secondary)
                primary("Pair with another device") { await drive.run("pair") }
                Button("Use a recovery key") { useKey = true }
            }
        case "pairing":
            if let approval = status.approval {
                Verification(code: approval.code, fingerprint: approval.fingerprint)
            } else { ProgressView("Waiting for the request…") }
            Button("Cancel request") { drive.send("cancelPair") }
        case "restricted":
            Text("This device needs the primary key to open My Drive. Disconnect and enroll it again with full access.")
        case "removed":
            Text("Another device removed this one. Disconnect before signing in again.")
        default:
            if let detail = status.detail { Text(detail).foregroundStyle(.secondary) }
            ProgressView()
            if phase == "opening" { Button("Retry") { drive.send("retry") } }
            if phase == "folder", !submitting {
                Button("Set up offline files") { Task { await drive.prepareOfflineDirectory() } }
            }
        }
    }

    private func primary(_ title: String, enabled: Bool = true, perform: @escaping @MainActor () async -> Void) -> some View {
        Button {
            submitting = true
            Task {
                defer { submitting = false }
                await perform()
            }
        } label: {
            Text(title).frame(maxWidth: .infinity).padding(.vertical, 3)
        }
        .buttonStyle(.borderedProminent).controlSize(.large).disabled(!enabled)
    }

    private func authorize() async {
        guard let start = await drive.run("beginOidc")?.url, let url = URL(string: start) else { return }
        do {
            let result = try await browser.authenticate(
                using: url, callback: .customScheme("org.fsync.drive.ios"), additionalHeaderFields: [:]
            )
            await drive.run("finishOidc", ["callback": result.absoluteString])
        } catch let auth as ASWebAuthenticationSessionError where auth.code == .canceledLogin {
            return
        } catch {
            drive.error = "The browser couldn’t finish signing in. Try again."
        }
    }
}

struct PrivacyBox: View {
    let mode: SpacePrivacy
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(mode.name, systemImage: mode.icon).font(.headline)
                .foregroundStyle(mode == .e2ee ? Color.driveBlue : .orange)
            Text(mode.detail).font(.subheadline).foregroundStyle(.secondary)
        }.multilineTextAlignment(.leading).frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct Verification: View {
    let code: String
    let fingerprint: String
    var body: some View {
        VStack(spacing: 14) {
            Text("Open Devices in Drive on another device. Approve only if both values match.")
            Text(code).monospaced().font(.title.bold()).textSelection(.enabled)
            Text(fingerprint).font(.callout.monospaced()).textSelection(.enabled)
        }
        .multilineTextAlignment(.center)
    }
}

private struct DisconnectDialog: ViewModifier {
    @Environment(DriveStore.self) private var drive
    @Binding var presented: Bool
    @State private var held: HeldChanges?

    private var message: String {
        var parts = ["Drive will remove the account, its keys and its offline copies from this device. Your files stay on the server."]
        if let warning = drive.status?.unsavedWarning { parts.append(warning) }
        if drive.drafts.unsaved { parts.append("Your unsaved text will be lost.") }
        switch drive.recovered {
        case .empty: break
        case .present: parts.append("Recovered Files will be deleted, and only this device has them. Save copies first.")
        case .unreadable: parts.append("Drive couldn’t check Recovered Files. Any copies there will be deleted.")
        }
        return parts.joined(separator: " ")
    }

    func body(content: Content) -> some View {
        content
            .confirmationDialog("Disconnect this device?", isPresented: $presented, titleVisibility: .visible) {
                Button("Disconnect", role: .destructive) { leave() }
            } message: { Text(message) }
            .alert(held?.title ?? "", isPresented: Binding(get: { held != nil }, set: { if !$0 { held = nil } }),
                   presenting: held) { result in
                if result.incomplete { Button("Disconnect anyway", role: .destructive) { leave(discard: true) } }
                Button(result.incomplete ? "Not now" : "OK", role: .cancel) {}
            } message: { result in
                Text(result.message)
            }
    }

    private func leave(discard: Bool = false) {
        Task { held = await drive.disconnect(discard: discard) }
    }
}

extension View {
    func confirmDisconnect(_ presented: Binding<Bool>) -> some View {
        modifier(DisconnectDialog(presented: presented))
    }
    fileprivate func accountField() -> some View {
        textInputAutocapitalization(.never).autocorrectionDisabled()
            .multilineTextAlignment(.leading).padding(16)
            .background(Color(uiColor: .secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 16))
    }
    fileprivate func addressField() -> some View {
        keyboardType(.URL).textContentType(.URL).accountField()
    }
}
