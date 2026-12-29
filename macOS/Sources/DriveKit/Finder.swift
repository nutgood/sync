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
    private let selectedFile: String?

    package init(root: URL, file: String? = nil, changed: @escaping () -> Void) throws {
        self.changed = changed
        selectedFile = file.map { root.appendingPathComponent($0).path }
        let path = root.path
        // Direct vnode notifications do not depend on fseventsd catching up
        // with activity elsewhere on the volume. FSEvents covers descendants.
        let fd = file == nil ? Darwin.open(path, O_EVTONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW) : -1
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
                    if !mustScan, let selected = object.selectedFile, path != selected { continue }
                    if !mustScan && (path.contains("/.drive-local/") || path.contains("/.drive-local-") || path.hasSuffix("/.DS_Store")) {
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

/// The same path can refer to a new directory after a move or disk change.
/// Verify the worker's saved identity before opening or copying Finder files.
package struct FolderIdentity: Decodable, Sendable {
    package let path: String
    package let only: String?
    let external: Bool?
    let inode: UInt64
    let marker: String

    package func checkedRoot(recovered: Bool = false) throws -> URL {
        let root = URL(fileURLWithPath: path, isDirectory: true)
        let privateName = external == true ? ".drive-local-" + marker.prefix(12) : ".drive-local"
        let folder = root.appendingPathComponent(privateName, isDirectory: true)
        let identity = folder.appendingPathComponent("identity")
        let missing = DriveError.message("Reconnect the original Drive folder using Locate moved folder in Settings.")
        func metadata(_ url: URL, _ type: FileAttributeType) throws -> [FileAttributeKey: Any] {
            guard let result = try? FileManager.default.attributesOfItem(atPath: url.path),
                  result[.type] as? FileAttributeType == type else { throw missing }
            return result
        }
        let info = try metadata(root, .typeDirectory)
        guard (info[.systemFileNumber] as? NSNumber)?.uint64Value == inode else { throw missing }
        _ = try metadata(folder, .typeDirectory)
        let file = try metadata(identity, .typeRegular)
        guard file[.referenceCount] as? Int == 1, marker.utf8.count == 48,
              let handle = try? FileHandle(forReadingFrom: identity) else { throw missing }
        defer { try? handle.close() }
        guard try handle.read(upToCount: 49) == Data(marker.utf8) else { throw missing }
        if recovered {
            let result = folder.appendingPathComponent("Recovered", isDirectory: true)
            _ = try metadata(result, .typeDirectory)
            return result
        }
        return root
    }
}

/// A destination chosen in a save panel, which asks before replacing a file.
/// The helper never overwrites, so download next to an existing file and swap
/// it in only after every byte has arrived.
package struct SavedCopy {
    package let download: URL
    private let destination: URL
    private let staging: URL?

    package init(_ destination: URL, protecting data: URL? = nil) throws {
        self.destination = destination
        let fm = FileManager.default
        guard let info = try? fm.attributesOfItem(atPath: destination.path) else {
            download = destination
            staging = nil
            return
        }
        guard info[.type] as? FileAttributeType == .typeRegular else {
            throw DriveError.message("Drive can only replace a regular file. Choose a new name for your copy.")
        }
        if let data {
            let parent = destination.deletingLastPathComponent().resolvingSymlinksInPath().path + "/"
            guard !parent.hasPrefix(data.resolvingSymlinksInPath().path + "/") else {
                throw DriveError.message("Choose a folder outside Drive’s application data.")
            }
        }
        let folder = try fm.url(for: .itemReplacementDirectory, in: .userDomainMask,
                                appropriateFor: destination, create: true)
        staging = folder
        download = folder.appendingPathComponent(destination.lastPathComponent)
    }

    package func commit() throws {
        guard staging != nil else { return }
        let fm = FileManager.default
        if fm.fileExists(atPath: destination.path) {
            _ = try fm.replaceItemAt(destination, withItemAt: download, options: .usingNewMetadataOnly)
        } else {
            try fm.moveItem(at: download, to: destination)
        }
    }

    package func discard() {
        if let staging { try? FileManager.default.removeItem(at: staging) }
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

    package static func validateFile(_ source: URL, explicitlySelected: Bool = false) throws {
        let name = source.lastPathComponent
        guard source.isFileURL, !name.isEmpty, name.utf8.count <= 255, explicitlySelected || !name.hasPrefix("."),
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
