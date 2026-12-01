import Foundation

/// Serializes cache I/O away from the UI executor, including directory scans
/// during eviction. Attachment and profile-picture keys retain the on-disk format.
actor IrisAttachmentCache {
    private let directory: URL
    private let fileManager: FileManager
    private let limitBytes: Int

    init(dataDir: URL, fileManager: FileManager = .default, limitBytes: Int = 128 * 1024 * 1024) {
        self.directory = dataDir
            .appendingPathComponent("attachments", isDirectory: true)
            .appendingPathComponent("downloaded", isDirectory: true)
        self.fileManager = fileManager
        self.limitBytes = limitBytes
    }

    nonisolated static func attachmentKey(nhash: String, filename: String) -> String {
        "\(safeFilename(nhash))-\(safeFilename(filename))"
    }

    nonisolated static func pictureKey(nhash: String) -> String {
        "picture-\(safeFilename(nhash))"
    }

    private nonisolated static func isBidiOrControl(_ scalar: Unicode.Scalar) -> Bool {
        let v = scalar.value
        return v < 0x20
            || v == 0x7F
            || (v >= 0x80 && v <= 0x9F)
            || v == 0x061C
            || v == 0x200E
            || v == 0x200F
            || (v >= 0x202A && v <= 0x202E)
            || (v >= 0x2066 && v <= 0x2069)
    }

    private nonisolated static func safeFilename(_ value: String) -> String {
        let filtered = String(value.unicodeScalars.filter { !isBidiOrControl($0) })
        let pieces = filtered.components(separatedBy: CharacterSet(charactersIn: "/\\:"))
            .joined(separator: "-")
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .trimmingCharacters(in: CharacterSet(charactersIn: "."))
        return pieces.isEmpty ? "attachment" : pieces
    }

    func data(for key: String) -> Data? {
        let url = directory.appendingPathComponent(key)
        guard let size = try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize,
              size <= 64 * 1024 * 1024,
              let data = try? Data(contentsOf: url) else { return nil }
        try? fileManager.setAttributes([.modificationDate: Date()], ofItemAtPath: url.path)
        return data
    }

    /// Cached blobs are content-addressed, so an existing file can be reused
    /// when opening an attachment instead of rewriting it and rescanning the cache.
    func store(_ data: Data, for key: String) throws -> URL {
        let destination = directory.appendingPathComponent(key)
        if fileManager.fileExists(atPath: destination.path) {
            try? fileManager.setAttributes([.modificationDate: Date()], ofItemAtPath: destination.path)
            return destination
        }
        try fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        try data.write(to: destination, options: [.atomic])
        #if os(macOS)
        Self.applyQuarantineAttribute(to: destination)
        #endif
        try prune(protecting: destination)
        return destination
    }

    #if os(macOS)
    private nonisolated static func applyQuarantineAttribute(to url: URL) {
        let value = "0081;\(String(Int(Date().timeIntervalSince1970), radix: 16));Iris Chat;"
        value.withCString { cValue in
            url.path.withCString { cPath in
                _ = setxattr(cPath, "com.apple.quarantine", cValue, strlen(cValue), 0, 0)
            }
        }
    }
    #endif

    private func prune(protecting protectedURL: URL) throws {
        let resourceKeys: Set<URLResourceKey> = [.contentModificationDateKey, .fileSizeKey, .isRegularFileKey]
        let files = try fileManager.contentsOfDirectory(
            at: directory,
            includingPropertiesForKeys: Array(resourceKeys),
            options: [.skipsHiddenFiles]
        )
        var cachedFiles: [(url: URL, modified: Date, size: Int)] = []
        var totalSize = 0
        for file in files {
            let values = try file.resourceValues(forKeys: resourceKeys)
            guard values.isRegularFile == true else { continue }
            let size = values.fileSize ?? 0
            totalSize += size
            cachedFiles.append((file, values.contentModificationDate ?? .distantPast, size))
        }
        guard totalSize > limitBytes else { return }
        let protectedPath = protectedURL.standardizedFileURL.path
        for file in cachedFiles.sorted(by: { $0.modified < $1.modified }) {
            guard file.url.standardizedFileURL.path != protectedPath else { continue }
            do {
                try fileManager.removeItem(at: file.url)
                totalSize -= file.size
            } catch {
                continue
            }
            if totalSize <= limitBytes { break }
        }
    }
}
