import AVKit
import SwiftUI
import UniformTypeIdentifiers

extension Item {
    var mediaType: UTType? {
        guard file, available, !document, !conflict, version != nil, size > 0,
              size <= UInt64(Int64.max), !(selected && local) else { return nil }
        // Only self-contained formats. Playlists and network references
        // must never turn into requests for other files on the user's behalf.
        let ext = (name as NSString).pathExtension.lowercased()
        guard ["mp4", "m4v", "mov", "mp3", "m4a", "wav", "aac"].contains(ext) else { return nil }
        return UTType(filenameExtension: ext)
    }
}

/// The only URL AVFoundation sees is a per-player, opaque local identifier.
/// Neither a signed server URL nor a decryption key leaves the Sync worker.
@MainActor
final class Playback: NSObject, @preconcurrency AVAssetResourceLoaderDelegate {
    let player: AVPlayer
    private let asset: AVURLAsset
    private let file: Item
    private let version: String
    private let type: UTType
    private let drive: DriveStore
    private let url: URL
    private var stopped = false
    private var active: [ObjectIdentifier: Task<Void, Never>] = [:]
    private var tickets: [ObjectIdentifier: String] = [:]
    private var observation: NSKeyValueObservation?
    var failed: (() -> Void)?

    init?(drive: DriveStore, file: Item) {
        guard let version = file.version, let type = file.mediaType,
              let url = URL(string: "drive-stream://media/" + UUID().uuidString + "." +
                            (file.name as NSString).pathExtension.lowercased()) else { return nil }
        self.url = url
        self.drive = drive
        self.file = file
        self.type = type
        self.version = version
        asset = AVURLAsset(url: url, options: [
            AVURLAssetReferenceRestrictionsKey: AVAssetReferenceRestrictions.forbidAll.rawValue
        ])
        player = AVPlayer()
        super.init()
        asset.resourceLoader.setDelegate(self, queue: .main)
        let item = AVPlayerItem(asset: asset)
        item.preferredForwardBufferDuration = 5
        observation = item.observe(\.status, options: [.new]) { [weak self] item, _ in
            if item.status == .failed {
                Task { @MainActor [weak self] in self?.failed?() }
            }
        }
        player.replaceCurrentItem(with: item)
    }

    func stop() {
        guard !stopped else { return }
        stopped = true
        observation = nil
        failed = nil
        player.pause()
        player.replaceCurrentItem(with: nil)
        asset.resourceLoader.setDelegate(nil, queue: nil)
        for id in Array(active.keys) { cancel(id) }
    }

    private func cancel(_ id: ObjectIdentifier) {
        active.removeValue(forKey: id)?.cancel()
        if let ticket = tickets.removeValue(forKey: id) {
            drive.send("cancelRange", ["ticket": ticket])
        }
    }

    func resourceLoader(_ resourceLoader: AVAssetResourceLoader,
                        didCancel request: AVAssetResourceLoadingRequest) {
        cancel(ObjectIdentifier(request))
    }

    func resourceLoader(_ resourceLoader: AVAssetResourceLoader,
                        shouldWaitForLoadingOfRequestedResource request: AVAssetResourceLoadingRequest) -> Bool {
        guard !stopped, request.request.url == url else { return false }
        let size = Int64(file.size)
        if let info = request.contentInformationRequest {
            info.contentType = type.identifier
            info.contentLength = size
            info.isByteRangeAccessSupported = true
        }
        guard let data = request.dataRequest else {
            request.finishLoading()
            return true
        }
        let id = ObjectIdentifier(request)
        let start = data.requestedOffset
        guard active.count < 4, active[id] == nil, start >= 0,
              start <= size, data.requestedLength >= 0 else { return false }
        let length = data.requestsAllDataToEndOfResource
            ? size - start : min(Int64(data.requestedLength), size - start)
        active[id] = Task { [weak self] in
            guard let self else { return }
            defer { active[id] = nil; tickets[id] = nil }
            do {
                var cursor = max(data.currentOffset, start)
                let stop = start + length
                while cursor < stop {
                    try Task.checkCancellation()
                    guard !request.isCancelled, !stopped else { return }
                    let take = min(stop - cursor, 1024 * 1024)
                    let ticket = UUID().uuidString
                    tickets[id] = ticket
                    let reply = try await drive.request("readRange", [
                        "ticket": ticket, "node": file.id, "version": version,
                        "offset": cursor, "length": take
                    ])
                    tickets[id] = nil
                    try Task.checkCancellation()
                    guard !request.isCancelled, !stopped else { return }
                    guard let bytes = reply.rangeData, bytes.count == Int(take) else {
                        throw DriveError.protocolError
                    }
                    #if DRIVE_TEST && targetEnvironment(simulator)
                    Simulation.mediaBytes += bytes.count
                    if cursor > size * 4 / 5 { Simulation.didReadTail = true }
                    #endif
                    data.respond(with: bytes)
                    cursor += take
                    await Task.yield()
                }
                if !request.isCancelled && !stopped { request.finishLoading() }
            } catch {
                if !request.isCancelled && !stopped { request.finishLoading(with: error) }
            }
        }
        return true
    }
}

struct MediaPreview: View {
    let item: Item
    @Environment(DriveStore.self) private var drive
    @State private var playback: Playback?
    @State private var failed = false
    @State private var fullFile = false

    private var changed: Bool {
        let current = drive.library.byID[item.id]
        return current?.available != true || current?.version != item.version
    }

    var body: some View {
        Group {
            if changed {
                ContentUnavailableView("File changed", systemImage: "arrow.clockwise",
                    description: Text("Close this preview and open the latest version."))
            } else if fullFile {
                DownloadPreview(item: item)
            } else {
                VStack(spacing: 18) {
                    if let playback, !failed {
                        VideoPlayer(player: playback.player)
                    } else if failed {
                        ContentUnavailableView("Can’t play this format", systemImage: "film",
                            description: Text("Check your connection or open the full file in another app."))
                        Button("Try again") { start() }
                    } else { ProgressView("Opening…") }
                    Button("Download and share", systemImage: "square.and.arrow.up") {
                        stop()
                        fullFile = true
                    }.padding(.bottom)
                }
            }
        }
        .navigationTitle(item.name)
        .navigationBarTitleDisplayMode(.inline)
        .onAppear { if !fullFile && !changed { start() } }
        .onChange(of: changed) { if changed { stop() } }
        .onDisappear { stop() }
    }

    private func start() {
        stop()
        guard let session = Playback(drive: drive, file: item) else { failed = true; return }
        failed = false
        playback = session
        session.failed = { failed = true; stop() }
        #if DRIVE_TEST && targetEnvironment(simulator)
        Simulation.player = session.player
        #endif
        session.player.play()
    }

    private func stop() {
        playback?.stop()
        playback = nil
    }
}
