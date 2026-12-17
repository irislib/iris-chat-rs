import Foundation

final class IrisOutgoingAttachmentTracker: @unchecked Sendable {
    private let lock = NSLock()
    private var protectedPaths = Set<String>()

    private static func normalize(_ path: String) -> String {
        URL(fileURLWithPath: path).standardizedFileURL.resolvingSymlinksInPath().path
    }

    func protect(_ path: String) {
        let normalized = Self.normalize(path)
        lock.withLock {
            protectedPaths.insert(normalized)
        }
    }

    func protect(_ paths: [String]) {
        guard !paths.isEmpty else { return }
        let normalized = paths.map(Self.normalize)
        lock.withLock {
            for path in normalized {
                protectedPaths.insert(path)
            }
        }
    }

    func release(_ path: String) {
        let normalized = Self.normalize(path)
        lock.withLock {
            protectedPaths.remove(normalized)
        }
    }

    func release(_ paths: [String]) {
        guard !paths.isEmpty else { return }
        let normalized = paths.map(Self.normalize)
        lock.withLock {
            for path in normalized {
                protectedPaths.remove(path)
            }
        }
    }

    func isProtected(_ path: String) -> Bool {
        let normalized = Self.normalize(path)
        return lock.withLock {
            protectedPaths.contains(normalized)
        }
    }

    func removeAll() {
        lock.withLock {
            protectedPaths.removeAll()
        }
    }
}

func irisIsTemporaryPickURL(
    _ url: URL,
    temporaryDirectory: URL = FileManager.default.temporaryDirectory
) -> Bool {
    guard url.isFileURL else { return false }
    let standardizedTemp = temporaryDirectory.standardizedFileURL.resolvingSymlinksInPath()
    let parent = url.deletingLastPathComponent().standardizedFileURL.resolvingSymlinksInPath()
    guard parent.deletingLastPathComponent() == standardizedTemp else { return false }
    let dirName = parent.lastPathComponent
    return (dirName.hasPrefix("iris-") && dirName.hasSuffix("-picks"))
        || dirName == "iris-media-imports"
}

func irisRemoveTemporaryPickURLs(
    _ urls: [URL],
    fileManager: FileManager = .default,
    temporaryDirectory: URL? = nil
) {
    let tempDir = temporaryDirectory ?? fileManager.temporaryDirectory
    for url in urls where irisIsTemporaryPickURL(url, temporaryDirectory: tempDir) {
        try? fileManager.removeItem(at: url)
    }
}

// FileManager's filesystem operations are thread-safe. AppManager supplies a
// manager without a delegate; injected test probes are configured before handoff.
// This immutable wrapper never mutates that manager, and each copy has its own
// destination. Older Foundation SDKs do not declare FileManager Sendable.
struct IrisAttachmentStaging: @unchecked Sendable {
    let dataDir: URL
    let fileManager: FileManager
    let tracker: IrisOutgoingAttachmentTracker?

    init(
        dataDir: URL,
        fileManager: FileManager,
        tracker: IrisOutgoingAttachmentTracker? = nil
    ) {
        self.dataDir = dataDir
        self.fileManager = fileManager
        self.tracker = tracker
    }

    private struct Source: Sendable {
        let url: URL
        let sharedFilename: String?
        let convertUnsupportedPhotos: Bool
    }

    func stage(_ url: URL, convertUnsupportedPhotos: Bool = false) throws -> StagedAttachment {
        try stage(Source(url: url, sharedFilename: nil, convertUnsupportedPhotos: convertUnsupportedPhotos))
    }

    private func stage(_ input: Source) throws -> StagedAttachment {
        let sourceURL = input.url
        defer {
            if irisIsTemporaryPickURL(sourceURL, temporaryDirectory: fileManager.temporaryDirectory) {
                try? fileManager.removeItem(at: sourceURL)
            }
        }
        let accessed = sourceURL.startAccessingSecurityScopedResource()
        defer { if accessed { sourceURL.stopAccessingSecurityScopedResource() } }
        guard sourceURL.isFileURL,
              try sourceURL.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile == true else {
            throw CocoaError(.fileReadUnsupportedScheme)
        }
        let directory = dataDir.appendingPathComponent("attachments", isDirectory: true)
            .appendingPathComponent("outgoing", isDirectory: true)
        try fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        let sharedName = (input.sharedFilename ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let filename = sharedName.isEmpty
            ? sourceURL.lastPathComponent.trimmingCharacters(in: .whitespacesAndNewlines)
            : (sharedName as NSString).lastPathComponent
        var displayName = filename.isEmpty ? "attachment" : filename
        let photo = input.convertUnsupportedPhotos
            ? try irisSharedPhotoForConversion(at: sourceURL, filename: displayName)
            : nil
        if photo != nil {
            let baseName = (displayName as NSString).deletingPathExtension
            displayName = (baseName.isEmpty ? "photo" : baseName) + ".jpg"
        }
        let destination = directory.appendingPathComponent("\(UUID().uuidString)-\(displayName)")
        guard !fileManager.fileExists(atPath: destination.path) else {
            throw CocoaError(.fileWriteFileExists)
        }
        tracker?.protect(destination.path)
        do {
            if let photo {
                try irisWriteSharedPhoto(photo, to: destination)
            } else {
                try fileManager.copyItem(at: sourceURL, to: destination)
            }
            return StagedAttachment(path: destination.path, filename: displayName)
        } catch {
            tracker?.release(destination.path)
            try? fileManager.removeItem(at: destination)
            throw error
        }
    }

    func stage(
        _ sourceURLs: [URL],
        checkingCancellation: Bool = false,
        convertUnsupportedPhotos: Bool = false
    ) throws -> [StagedAttachment] {
        try stage(
            sourceURLs.map { Source(url: $0, sharedFilename: nil, convertUnsupportedPhotos: convertUnsupportedPhotos) },
            checkingCancellation: checkingCancellation
        )
    }

    private func stage(_ sources: [Source], checkingCancellation: Bool) throws -> [StagedAttachment] {
        var staged: [StagedAttachment] = []
        do {
            for source in sources {
                if checkingCancellation { try Task.checkCancellation() }
                staged.append(try stage(source))
            }
            if checkingCancellation { try Task.checkCancellation() }
            return staged
        } catch {
            irisRemoveTemporaryPickURLs(sources.map(\.url), fileManager: fileManager)
            discard(staged)
            throw error
        }
    }

    func stageAsync(_ sourceURLs: [URL], convertUnsupportedPhotos: Bool = false) async throws -> [StagedAttachment] {
        try await stageAsync(
            sourceURLs.map { Source(url: $0, sharedFilename: nil, convertUnsupportedPhotos: convertUnsupportedPhotos) }
        )
    }

    func stageAsync(shared attachments: [PendingShareAttachment]) async throws -> [StagedAttachment] {
        try await stageAsync(
            attachments.map {
                Source(url: URL(fileURLWithPath: $0.path), sharedFilename: $0.filename, convertUnsupportedPhotos: true)
            }
        )
    }

    private func stageAsync(_ sources: [Source]) async throws -> [StagedAttachment] {
        let work = Task.detached(priority: .userInitiated) {
            try stage(sources, checkingCancellation: true)
        }
        return try await withTaskCancellationHandler {
            let staged = try await work.value
            guard !Task.isCancelled else {
                await Task.detached(priority: .utility) { discard(staged) }.value
                throw CancellationError()
            }
            return staged
        } onCancel: {
            work.cancel()
        }
    }

    func discard(_ attachments: [StagedAttachment]) {
        discard(paths: attachments.map(\.path))
    }

    func discard(paths: [String]) {
        for path in paths {
            tracker?.release(path)
            try? fileManager.removeItem(at: URL(fileURLWithPath: path))
        }
    }

    func sweepOrphanedFiles(temporaryDirectory: URL? = nil) {
        let tempDir = temporaryDirectory ?? fileManager.temporaryDirectory
        let outgoingDir = dataDir
            .appendingPathComponent("attachments", isDirectory: true)
            .appendingPathComponent("outgoing", isDirectory: true)
        sweepContents(of: outgoingDir)

        for tempSubdir in ["iris-direct-file-exports", "iris-media-imports", "iris-image-viewer"] {
            sweepContents(of: tempDir.appendingPathComponent(tempSubdir, isDirectory: true))
        }

        if let entries = try? fileManager.contentsOfDirectory(
            at: tempDir,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        ) {
            for entry in entries {
                let name = entry.lastPathComponent
                guard name.hasPrefix("iris-") && name.hasSuffix("-picks") else { continue }
                sweepContents(of: entry)
            }
        }
    }

    private func sweepContents(of directory: URL) {
        guard let entries = try? fileManager.contentsOfDirectory(
            at: directory,
            includingPropertiesForKeys: nil,
            options: []
        ) else {
            return
        }
        for entry in entries {
            guard tracker?.isProtected(entry.path) != true else { continue }
            try? fileManager.removeItem(at: entry)
        }
    }
}
