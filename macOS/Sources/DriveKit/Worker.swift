import Darwin
import Foundation

package enum Event {
    case status(Status)
    case activity([Activity])
    case library(Library)
}

private enum Packet {
    case event(Event)
    case reply(UInt64, Result<Reply, Error>)
}

/// Decode line-delimited JSON on the reader queue. Assemble the directory off
/// the main thread and publish only complete snapshots, including empty ones.
private struct Reader {
    private struct Envelope: Decodable {
        let event: String?
        let id: UInt64?
        let result: Reply?
        let error: String?
    }
    private struct Activities: Decodable { let items: [Activity] }
    private struct Page: Decodable {
        let first, last: Bool
        let revision: UInt64
        let items: [Item]
    }
    private let decoder = JSONDecoder()
    private var pages: [Item]?

    mutating func read(_ data: Data) throws -> Packet? {
        let envelope = try decoder.decode(Envelope.self, from: data)
        switch envelope.event {
        case "status": return .event(.status(try decoder.decode(Status.self, from: data)))
        case "activity": return .event(.activity(try decoder.decode(Activities.self, from: data).items))
        case "library":
            let page = try decoder.decode(Page.self, from: data)
            if page.first { pages = [] }
            guard pages != nil else { throw DriveError.protocolError }
            pages?.append(contentsOf: page.items)
            if page.last, let all = pages {
                pages = nil
                return .event(.library(Library(all, workerRevision: page.revision)))
            }
            return nil
        case nil:
            guard let id = envelope.id else { throw DriveError.protocolError }
            if let error = envelope.error { return .reply(id, .failure(DriveError.message(error))) }
            if let result = envelope.result { return .reply(id, .success(result)) }
            throw DriveError.protocolError
        default: throw DriveError.protocolError
        }
    }
}

/// A time limit that only counts while the process can run. A locked phone or
/// a sleeping Mac also stops the worker, so that time says nothing about it.
package enum ActiveTime {
    package static func wait<C: Clock>(_ limit: Duration, step: Duration = .seconds(5),
                                       clock: C) async throws where C.Duration == Duration {
        var remaining = limit
        while remaining > .zero {
            let tick = min(step, remaining)
            let start = clock.now
            try await clock.sleep(until: start.advanced(by: tick), tolerance: nil)
            // Waking far too late means the process was suspended meanwhile.
            if start.duration(to: clock.now) < tick + step { remaining -= tick }
        }
    }
}

@MainActor
package final class Worker {
    #if os(iOS)
    private let sink: FileHandle
    #else
    private let process = Process()
    private let input = Pipe()
    private let output = Pipe()
    private var sink: FileHandle { input.fileHandleForWriting }
    #endif
    private let writer = DispatchQueue(label: "org.fsync.drive.input")
    private var waiting: [UInt64: CheckedContinuation<Reply, Error>] = [:]
    private var timers: [UInt64: Task<Void, Never>] = [:]
    private var nextID: UInt64 = 0
    /// These can move or copy whole files. A slow one is still working.
    private static let unlimited: Set<String> = ["download", "upload", "copyEntry", "previewLocation", "addLocation",
                                                 "finder", "cancelUpload", "disconnect"]
    package var replyLimit = Duration.seconds(90)
    private var closed = false
    private var quitting = false
    private var inputClosed = false
    private var exitWaiters: [CheckedContinuation<Void, Never>] = []
    package var receive: ((Event) -> Void)?
    package var stopped: ((Error) -> Void)?

    #if os(iOS)
    package init(directory: URL) throws {
        let line = try JSONEncoder().encode(directory.path) + Data([10])
        guard line.count <= 16 * 1024 else { throw DriveError.protocolError }
        let fd = fsync_drive_ios_open_v1()
        guard fd >= 0 else { throw DriveError.closed }
        sink = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        let readFD = Darwin.dup(fd)
        guard readFD >= 0 else { throw DriveError.closed }
        let source = FileHandle(fileDescriptor: readFD, closeOnDealloc: true)
        try sink.write(contentsOf: line)
        listen(source)
    }
    #else
    package init(executable: URL, directory: URL) throws {
        process.executableURL = executable
        process.arguments = [directory.path]
        process.standardInput = input
        process.standardOutput = output
        process.standardError = FileHandle.nullDevice
        try process.run()
        _ = fcntl(input.fileHandleForWriting.fileDescriptor, F_SETNOSIGPIPE, 1)
        listen(output.fileHandleForReading)
    }
    #endif

    private func listen(_ source: FileHandle) {
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            var reader = Reader()
            var buffer = Data()
            do {
                // Foundation read(upToCount:) may wait for a full buffer or
                // EOF on pipes. A reply is often just a few dozen bytes.
                var bytes = [UInt8](repeating: 0, count: 65536)
                while true {
                    let count = bytes.withUnsafeMutableBytes { dst in
                        Darwin.read(source.fileDescriptor, dst.baseAddress, dst.count)
                    }
                    if count == -1 && errno == EINTR { continue }
                    guard count > 0 else { break }
                    buffer.append(contentsOf: bytes.prefix(count))
                    while let end = buffer.firstIndex(of: 10) {
                        let line = buffer[..<end]
                        guard line.count <= 16 << 20 else { throw DriveError.protocolError }
                        if let packet = try reader.read(line) {
                            DispatchQueue.main.async { [weak self] in self?.accept(packet) }
                        }
                        buffer.removeSubrange(...end)
                    }
                    if buffer.count > 16 << 20 { throw DriveError.protocolError }
                }
                DispatchQueue.main.async { [weak self] in self?.finish(DriveError.closed) }
            } catch {
                DispatchQueue.main.async { [weak self] in self?.finish(DriveError.protocolError) }
            }
        }
    }

    private func accept(_ packet: Packet) {
        guard !closed else { return }
        switch packet {
        case .event(let event): receive?(event)
        case .reply(let id, let result):
            timers.removeValue(forKey: id)?.cancel()
            waiting.removeValue(forKey: id)?.resume(with: result)
        }
    }

    private func finish(_ error: Error) {
        guard !closed else { return }
        closed = true
        closePipe()
        for timer in timers.values { timer.cancel() }
        timers.removeAll()
        for waiter in waiting.values { waiter.resume(throwing: error) }
        waiting.removeAll()
        for waiter in exitWaiters { waiter.resume() }
        exitWaiters.removeAll()
        if !quitting { stopped?(error) }
    }

    @discardableResult
    package func call(_ action: String, _ fields: [String: Any] = [:]) async throws -> Reply {
        guard !closed, !quitting else { throw DriveError.closed }
        nextID += 1
        let id = nextID
        var request = fields
        request["action"] = action
        request["id"] = id
        // Convert nested Codable arguments before sending the single command.
        if let selection = fields["selection"] as? Selection {
            request["selection"] = try JSONSerialization.jsonObject(with: JSONEncoder().encode(selection))
        }
        let line = try JSONSerialization.data(withJSONObject: request) + Data([10])
        guard line.count <= 1024 * 1024 else { throw DriveError.message("Choose fewer folders at once.") }
        let sink = self.sink
        let limit = replyLimit
        return try await withCheckedThrowingContinuation { continuation in
            waiting[id] = continuation
            if !Self.unlimited.contains(action) {
                timers[id] = Task { [weak self] in
                    do { try await ActiveTime.wait(limit, clock: ContinuousClock()) } catch { return }
                    self?.timers.removeValue(forKey: id)
                    self?.waiting.removeValue(forKey: id)?.resume(throwing:
                        DriveError.message("Drive hasn’t answered. Check the current state before trying again."))
                }
            }
            writer.async { [weak self] in
                do { try sink.write(contentsOf: line) }
                catch { DispatchQueue.main.async { [weak self] in self?.finish(DriveError.closed) } }
            }
        }
    }

    private func closePipe() {
        guard !inputClosed else { return }
        inputClosed = true
        let sink = self.sink
        writer.async {
            #if os(iOS)
            // The reader has a separate descriptor for the same socket.
            // Signal EOF while continuing to receive the shutdown response.
            if sink.fileDescriptor >= 0 { _ = Darwin.shutdown(sink.fileDescriptor, SHUT_WR) }
            #endif
            try? sink.close()
        }
    }

    package func stop() {
        quitting = true
        closePipe()
    }

    package func waitForExit() async {
        stop()
        if !closed {
            await withCheckedContinuation { continuation in
                exitWaiters.append(continuation)
                #if os(macOS)
                DispatchQueue.main.asyncAfter(deadline: .now() + 5) { [weak self] in
                    guard let self, !self.closed, self.process.isRunning else { return }
                    self.process.terminate()
                }
                #endif
            }
        }
        #if os(macOS)
        let child = process
        await Task.detached { child.waitUntilExit() }.value
        #endif
    }
}
