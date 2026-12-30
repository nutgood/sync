import AppKit
import UniformTypeIdentifiers
import DriveKit
import SwiftUI

private struct WelcomePanel: View {
    let step: Int
    @EnvironmentObject private var model: DriveModel
    @Environment(\.colorScheme) private var scheme
    var body: some View {
        ZStack {
            LinearGradient(colors: scheme == .dark
                ? [Color(red: 0.09, green: 0.14, blue: 0.23), Color(red: 0.09, green: 0.19, blue: 0.34)]
                : [Color(red: 0.96, green: 0.98, blue: 1), Color(red: 0.85, green: 0.91, blue: 1)],
                           startPoint: .topLeading, endPoint: .bottomTrailing)
            Canvas { context, size in
                let w = size.width, h = size.height
                for n in 0..<13 {
                    let d = CGFloat(n) / 12
                    var line = Path()
                    line.move(to: CGPoint(x: -12, y: h * (0.27 + d * 0.13)))
                    line.addCurve(to: CGPoint(x: w + 15, y: h * (0.06 + 0.23 * d)),
                                  control1: CGPoint(x: w * 0.32, y: h * (0.12 + 0.45 * d)),
                                  control2: CGPoint(x: w * 0.6, y: h * (0.63 - 0.36 * d)))
                    context.stroke(line, with: .color(.blue.opacity(0.105)), lineWidth: 1)
                }
            }
            VStack(spacing: 0) {
                Spacer()
                DriveMark().frame(width: 104, height: 104)
                    .shadow(color: .blue.opacity(0.16), radius: 14, y: 9)
                Text("Drive").font(.system(size: 33, weight: .bold, design: .rounded)).padding(.top, 10)
                Spacer()
                VStack(alignment: .leading, spacing: 18) {
                    ForEach(Array(["Connect your account", "Set up access", "Choose files"].enumerated()), id: \.offset) { n, text in
                        HStack(spacing: 10) {
                            ZStack {
                                Circle().fill(n <= step ? Color.accentColor : .secondary.opacity(0.12))
                                if n < step { Image(systemName: "checkmark").foregroundStyle(.white) }
                                else { Text("\(n + 1)").foregroundStyle(n <= step ? Color.white : .secondary) }
                            }.frame(width: 22, height: 22).font(.caption.bold())
                            Text(text).fontWeight(n == step ? .semibold : .regular)
                                .foregroundStyle(n == step ? .primary : .secondary)
                        }
                    }
                }
                Spacer()
                Group {
                    if model.status?.phase == "storage" {
                        PrivacyBadge(mode: .plaintext)
                    } else if step == 2, let privacy = model.status?.storage?.confidentiality {
                        PrivacyBadge(mode: privacy)
                    } else {
                        Label("Drive for Mac", systemImage: "laptopcomputer")
                    }
                }.font(.caption).foregroundStyle(.secondary).padding(.bottom, 28)
            }
        }
        .frame(width: 265)
        .ignoresSafeArea()
    }
}

struct SetupView: View {
    @EnvironmentObject private var model: DriveModel
    private var step: Int {
        switch model.status?.phase {
        case "folder": return 2
        case "storage", "pairing", "device", "restricted": return 1
        default: return 0
        }
    }

    var body: some View {
        HStack(spacing: 0) {
            WelcomePanel(step: step)
            GeometryReader { proxy in
                ScrollView {
                    VStack(alignment: .leading, spacing: 18) {
                        if let problem = model.offlineError {
                            SectionTitle(title: "Drive couldn’t open", detail: problem)
                            Button("Try again") { Task { await model.start() } }.buttonStyle(.borderedProminent)
                        } else if model.disconnected {
                            SectionTitle(title: "You’re signed out", detail: "Your Finder files are still on this Mac. Changes here no longer sync to your account.")
                            Button("Connect an account") { Task { await model.start() } }.buttonStyle(.borderedProminent)
                        } else if let status = model.status {
                            switch status.phase {
                            case "server": ServerStep()
                            case "login": AccountStep(status: status)
                            case "storage": StorageStep(status: status)
                            case "device": UnlockStep()
                            case "pairing": ApprovalStep(status: status)
                            case "folder": FolderStep()
                            case "restricted":
                                SectionTitle(title: "Full access required", detail: "This Mac needs your primary key to sync My Drive. Disconnect, then approve it as a Drive device.")
                            case "removed":
                                SectionTitle(title: "Device removed", detail: "This Mac no longer has access. Files already in Finder remain here. Disconnect to start again.")
                            default:
                                ProgressView("Opening Drive…").frame(maxWidth: .infinity)
                            }
                            if let detail = status.detail {
                                Notice(text: detail)
                                if status.phase == "opening" { Button("Try again") { model.send("retry") } }
                            }
                            if status.hasProfile && ["login", "storage", "device", "pairing", "removed", "restricted", "folder", "opening"].contains(status.phase) {
                                Button("Disconnect this account") {
                                    Task {
                                        await model.checkUnsentChanges()
                                        model.disconnectPrompt = true
                                    }
                                }
                                .buttonStyle(.link).foregroundStyle(.secondary).disabled(model.authorizing || model.blocked)
                                if model.disconnecting { ProgressView("Disconnecting…").controlSize(.small) }
                                RecoveredFilesButton().buttonStyle(.link).foregroundStyle(.secondary)
                            }
                        } else {
                            ProgressView("Opening Drive…").frame(maxWidth: .infinity)
                        }
                        ErrorBanner()
                    }
                    .frame(maxWidth: 420, alignment: .leading)
                    .padding(.horizontal, 42).padding(.vertical, 32)
                    .frame(maxWidth: .infinity, minHeight: proxy.size.height)
                }
                .scrollBounceBehavior(.basedOnSize)
            }
        }
        .frame(minWidth: 740, minHeight: 530)
        .background(Color(nsColor: .windowBackgroundColor))
        .toolbarBackground(.hidden, for: .windowToolbar)
    }
}

private struct Prominent: View {
    @EnvironmentObject var model: DriveModel
    let label: String
    let action: () -> Void
    var body: some View {
        Button(action: action) {
            HStack {
                if model.blocked { ProgressView().controlSize(.small) }
                Text(label).fontWeight(.medium)
            }
            .frame(maxWidth: .infinity)
        }
        .keyboardShortcut(.defaultAction)
        .controlSize(.large)
        .buttonStyle(.borderedProminent)
        .disabled(model.blocked)
    }
}

private struct ServerStep: View {
    @State private var address = ""
    @State private var api = ""
    @State private var advanced = false
    @EnvironmentObject private var model: DriveModel
    @FocusState private var focused: Bool

    var body: some View {
        SectionTitle(title: "Connect to Drive", detail: "Enter the address you use to open Drive in your browser.")
        VStack(alignment: .leading, spacing: 7) {
            Text("Drive address").fontWeight(.medium)
            TextField("Drive address", text: $address, prompt: Text(verbatim: "https://drive.example.org"))
                .autocorrectionDisabled().focused($focused).controlSize(.large)
                .accessibilityLabel("Drive address")
        }
        DisclosureGroup("Advanced", isExpanded: $advanced) {
            VStack(alignment: .leading, spacing: 6) {
                TextField("Sync API address", text: $api, prompt: Text(verbatim: "https://sync.example.org"))
                    .autocorrectionDisabled()
                Text("Optional. Drive usually finds the Sync API automatically.").font(.caption).foregroundStyle(.secondary)
            }.padding(.top, 6)
        }
        Prominent(label: "Continue") {
            model.error = nil
            model.send("inspect", ["drive": address, "api": advanced ? api : ""])
        }
        .disabled(address.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        .onAppear { focused = true }
        Text("Use an existing account. If you’re new to Drive, open your invitation in a browser first.")
            .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
    }
}

private struct AccountStep: View {
    let status: Status
    @EnvironmentObject private var model: DriveModel
    @State private var user = ""
    @State private var password = ""
    @State private var useLocal = false

    var body: some View {
        if !status.hasProfile && !model.authorizing {
            Button { model.error = nil; model.send("back") } label: {
                Label("Change server", systemImage: "chevron.left")
            }.buttonStyle(.link)
        }
        SectionTitle(title: status.hasProfile ? "Sign in again" : "Sign in to Drive",
                     detail: status.drive ?? "")
        if status.api != status.drive, let api = status.api {
            Label("Sync service at \(api)", systemImage: "network").font(.callout).foregroundStyle(.secondary)
                .textSelection(.enabled)
        }
        if model.authorizing {
            HStack { ProgressView().controlSize(.small); Text("Finish signing in through your browser.") }
            Text("Choose “Open Drive for Mac” on the return page. If that option is missing, check that your server is running a version of Drive with Mac sign-in.")
                .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            Button("Cancel sign-in") { model.cancelLogin() }
        } else if let provider = status.provider, !useLocal {
            Prominent(label: "Continue with \(provider)") { model.error = nil; model.signIn() }
            if status.local { Button("Use a password") { useLocal = true }.buttonStyle(.link) }
        } else if status.local {
            VStack(spacing: 10) {
                TextField("Username", text: $user).textContentType(.username)
                SecureField("Password", text: $password).textContentType(.password)
            }.controlSize(.large)
            Prominent(label: "Sign in") {
                model.error = nil
                model.send("password", ["username": user, "password": password])
                password = ""
            }.disabled(user.isEmpty || password.isEmpty)
            if let provider = status.provider {
                Button("Use \(provider)") { password = ""; useLocal = false }.buttonStyle(.link)
            }
        }
    }
}

private struct StorageStep: View {
    let status: Status
    @EnvironmentObject private var model: DriveModel
    var body: some View {
        SectionTitle(title: "Open My Drive", detail: "This drive is server-readable. The operator and anyone with storage access can read file names, contents and version history.")
        if let host = status.host {
            Label(host, systemImage: "server.rack").font(.headline)
        }
        if status.storage?.readableLogin == true && status.storage?.allowEncrypted == true {
            Text("Your encrypted spaces stay locked. You can unlock them separately on this Mac.").foregroundStyle(.secondary)
        }
        Prominent(label: "Open server-readable drive") { model.send("openReadable") }
    }
}

private struct UnlockStep: View {
    @EnvironmentObject private var model: DriveModel
    @State private var recovery = false
    @State private var key = ""
    var body: some View {
        if recovery {
            SectionTitle(title: "Use a recovery key", detail: "Enter the complete key beginning with FSMK1, or select the recovery file you saved when you set up Drive.")
            SecureField("FSMK1-…", text: $key).controlSize(.large).accessibilityLabel("Recovery key")
            Button("Choose recovery file…") {
                let panel = NSOpenPanel()
                panel.allowedContentTypes = [.plainText]
                if panel.runModal() == .OK, let url = panel.url {
                    do {
                        let handle = try FileHandle(forReadingFrom: url)
                        defer { try? handle.close() }
                        let data = try handle.read(upToCount: 8193) ?? Data()
                        guard data.count <= 8192, let text = String(data: data, encoding: .utf8),
                              let line = text.split(whereSeparator: \.isNewline).first, line.hasPrefix("FSMK1-")
                        else { throw DriveError.message("Choose a Drive recovery text file.") }
                        key = String(line)
                    } catch { model.error = error.localizedDescription }
                }
            }
            Prominent(label: "Unlock Drive") {
                model.error = nil
                model.send("recover", ["key": key])
                key = ""
            }.disabled(key.isEmpty)
            Button("Pair with another device") { key = ""; recovery = false }.buttonStyle(.link)
        } else {
            SectionTitle(title: "Approve this Mac", detail: "Use a browser that’s already signed in to Drive to give this Mac access to your account.")
            Label("You’ll compare a pairing code and a fingerprint on both devices.", systemImage: "laptopcomputer.and.iphone")
                .foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            Prominent(label: "Pair with another device") { model.error = nil; model.send("pair") }
            Button("Use a recovery key instead") { recovery = true }.buttonStyle(.link)
        }
    }
}

private struct ApprovalStep: View {
    let status: Status
    @EnvironmentObject private var model: DriveModel
    var body: some View {
        SectionTitle(title: "Confirm both values", detail: "In Drive on your other device, open Devices. Only approve \(status.label) if both values match.")
        if let approval = status.approval {
            VStack(alignment: .leading, spacing: 10) {
                Text("Pairing code").font(.callout).foregroundStyle(.secondary)
                Text(approval.code).font(.system(size: 24, weight: .semibold, design: .monospaced))
                Divider()
                Text("Fingerprint").font(.callout).foregroundStyle(.secondary)
                Text(approval.fingerprint).font(.system(.body, design: .monospaced)).fixedSize(horizontal: false, vertical: true)
            }
            .padding(16).background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 14))
        }
        HStack {
            ProgressView().controlSize(.small)
            Text("Waiting for approval…")
            Spacer()
            Button("Cancel") { model.send("cancelPair") }.disabled(model.blocked)
        }
    }
}

private struct FolderStep: View {
    @EnvironmentObject private var model: DriveModel
    @State private var folder = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Drive", isDirectory: true)
    @State private var selection = Selection(all: false)
    @State private var choose = false
    private var mirrorAll: Bool { selection.all && selection.exceptions.isEmpty }
    var body: some View {
        SectionTitle(title: "Set up Finder", detail: "Drive adds an on-demand location in Finder when the extension is enabled. Choose a separate folder for files you always want on this Mac.")
        GroupBox {
            HStack {
                ItemIcon(name: "Drive", kind: "folder", size: 32)
                Text(Format.shortPath(folder.path)).truncationMode(.middle).lineLimit(1).help(folder.path)
                Spacer()
                Button("Choose…") {
                    let panel = NSOpenPanel()
                    panel.message = "Choose an empty folder, or create a new one for Drive."
                    panel.canChooseFiles = false
                    panel.canChooseDirectories = true
                    panel.canCreateDirectories = true
                    panel.directoryURL = folder.deletingLastPathComponent()
                    if panel.runModal() == .OK, let url = panel.url { folder = url }
                }
            }.padding(7)
        }
        Picker("Files to keep on this Mac", selection: Binding(
            get: { mirrorAll },
            set: { selection = Selection(all: $0) }
        )) {
            Text("Choose what to keep").tag(false)
            Text("All files and new folders").tag(true)
        }.pickerStyle(.radioGroup)
        if !mirrorAll {
            let count = model.library.roots.filter { selection.includes($0.id) }.count
            Button(count == 0 ? "Choose files and folders…" : "Edit selection (\(count))…") { choose = true }
            if selection.all {
                Text("New items added from other devices will also sync to this Mac.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            } else if count == 0 {
                Text("The offline folder starts empty. Anything you add there syncs to My Drive.")
                    .font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
        }
        Prominent(label: "Open Drive") {
            model.error = nil
            model.send("configure", ["path": folder.path, "selection": selection])
        }
        .sheet(isPresented: $choose) {
            ChooseFiles(initial: selection) { next in selection = next; return true }
        }
        Label("Finder copies are regular files. Anyone with access to this Mac account can read them.", systemImage: "internaldrive")
            .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
    }
}
