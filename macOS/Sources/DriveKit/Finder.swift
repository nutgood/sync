import CoreServices
import Darwin
import Foundation

/// FSEvents are hints. The worker always reopens the original directory by
/// identity and performs a full reconciliation, including after missed events.
@MainActor
package final class FolderWatch {
    private var stream: FSEventStreamRef?
    private var directoryEvents: DispatchSourceFileSystemObject?
    private var pending: DispatchWorkItem?
    private let changed: () -> Void

    package init(root: URL, changed: @escaping () -> Void) throws {
        self.changed = changed
        let path = root.path
        // Direct vnode notifications do not depend on fseventsd catching up
        // with activity elsewhere on the volume. FSEvents covers descendants.
        let fd = Darwin.open(path, O_EVTONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW)
        if fd >= 0 {
            let source = DispatchSource.makeFileSystemObjectSource(
                fileDescriptor: fd, eventMask: [.write, .extend, .delete, .rename, .revoke], queue: .main)
            source.setEventHandler { [weak self] in self?.signal() }
            source.setCancelHandler { Darwin.close(fd) }
            directoryEvents = source
            source.resume()
        }
        var context = FSEventStreamContext(version: 0, info: Unmanaged.passUnretained(self).toOpaque(),
                                           retain: nil, release: nil, copyDescription: nil)
        let flags = FSEventStreamCreateFlags(kFSEventStreamCreateFlagFileEvents | kFSEventStreamCreateFlagWatchRoot)
        let callback: FSEventStreamCallback = { _, info, count, paths, flags, _ in
            guard let info else { return }
            let object = Unmanaged<FolderWatch>.fromOpaque(info).takeUnretainedValue()
            let names = paths.assumingMemoryBound(to: UnsafePointer<CChar>.self)
            MainActor.assumeIsolated {
                for i in 0..<count {
                    let path = String(cString: names[i])
                    let mustScan = flags[i] & FSEventStreamEventFlags(
                        kFSEventStreamEventFlagMustScanSubDirs | kFSEventStreamEventFlagRootChanged
                    ) != 0
                    if !mustScan && (path.contains("/.drive-local/") || path.hasSuffix("/.DS_Store")) {
                        continue
                    }
                    object.signal()
                    break
                }
            }
        }
        guard let stream = FSEventStreamCreate(nil, callback, &context, [path] as CFArray,
                                                FSEventStreamEventId(kFSEventStreamEventIdSinceNow), 0.4, flags)
        else { throw Self.unavailable }
        FSEventStreamSetDispatchQueue(stream, DispatchQueue.main)
        guard FSEventStreamStart(stream) else {
            FSEventStreamInvalidate(stream)
            FSEventStreamRelease(stream)
            throw Self.unavailable
        }
        self.stream = stream
    }

    private static let unavailable = DriveError.message(
        "Finder notifications are unavailable. Drive will keep checking the folder periodically."
    )

    private func signal() {
        // Continuous editing or a long copy must not postpone scans forever.
        guard pending == nil else { return }
        let work = DispatchWorkItem { [weak self] in
            self?.pending = nil
            self?.changed()
        }
        pending = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.25, execute: work)
    }

    deinit {
        directoryEvents?.cancel()
        pending?.cancel()
        if let stream {
            FSEventStreamStop(stream)
            FSEventStreamInvalidate(stream)
            FSEventStreamRelease(stream)
        }
    }
}

package enum FinderFiles {
    private static let missing = DriveError.message("This file moved or changed. Sync Drive and try again.")

    /// Never turn a display path from a peer into an absolute path or follow
    /// Finder aliases and links when opening a copy from the file browser.
    package static func existing(_ path: String, under root: URL) throws -> URL {
        var url = root
        guard !path.isEmpty, path.utf8.count <= 3000, root.isFileURL else { throw missing }
        let keys: Set<URLResourceKey> = [.isSymbolicLinkKey, .isAliasFileKey, .isDirectoryKey, .isRegularFileKey]
        let info = try root.resourceValues(forKeys: keys)
        guard info.isSymbolicLink != true, info.isDirectory == true else { throw missing }
        for component in path.components(separatedBy: "/") {
            guard !component.isEmpty, !component.hasPrefix("."), !component.contains(":"),
                  !component.contains("\\"), component.rangeOfCharacter(from: .controlCharacters) == nil
            else { throw missing }
            url.appendPathComponent(component)
            let info = try url.resourceValues(forKeys: keys)
            guard info.isAliasFile != true, info.isSymbolicLink != true,
                  info.isRegularFile == true || info.isDirectory == true else { throw missing }
        }
        return url
    }

    package static func validateFile(_ source: URL) throws {
        let name = source.lastPathComponent
        guard source.isFileURL, !name.isEmpty, name.utf8.count <= 255, !name.hasPrefix("."),
              !name.hasPrefix("~$"), !name.contains(":"), !name.contains("\\"),
              !name.hasSuffix(".download"), !name.hasSuffix(".crdownload"),
              name.rangeOfCharacter(from: .controlCharacters) == nil
        else { throw DriveError.message("Choose a file with a name Drive can sync.") }
        let properties = try source.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .isAliasFileKey])
        guard properties.isRegularFile == true, properties.isSymbolicLink != true, properties.isAliasFile != true else {
            throw DriveError.message("Choose regular files to import. Copy folders into Drive using Finder.")
        }
    }

    /// Stage a copy under a hidden name on the destination volume. A failed
    /// copy never becomes visible to the worker. Never overwrite a local edit.
    package static func copy(_ source: URL, into directory: URL) throws -> URL {
        try validateFile(source)
        guard directory.isFileURL else { throw missing }
        let fm = FileManager.default
        let name = source.lastPathComponent
        let target = directory.appendingPathComponent(name)
        let staging = directory.appendingPathComponent(".drive-import-" + UUID().uuidString)
        guard !fm.fileExists(atPath: target.path) else {
            throw DriveError.message("“\(name)” already exists. Rename the copy or replace it in Finder.")
        }
        defer { try? fm.removeItem(at: staging) }
        try fm.copyItem(at: source, to: staging)
        try fm.moveItem(at: staging, to: target)
        return target
    }
}
