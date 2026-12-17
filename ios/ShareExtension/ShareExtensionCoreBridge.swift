import Foundation
import Security

let shareExtensionAppGroupIdentifier = "group.fi.siriusbusiness.irischat"
let shareExtensionPendingShareNotificationName = "fi.siriusbusiness.irischat.pending-share"
let shareExtensionStorageUpdatedNotificationName = "fi.siriusbusiness.irischat.storage-updated"
let shareExtensionNoteToSelfTarget = "iris:note-to-self"

private let shareExtensionKeychainService = "fi.siriusbusiness.irischat"
private let shareExtensionKeychainAccount = "stored-account-bundle"

struct StoredShareAttachment: Codable {
    let path: String
    let filename: String
}

struct StoredSharePayload: Codable {
    let id: String
    let text: String
    let attachments: [StoredShareAttachment]
    let suggestedChatId: String?
    let suggestedChatIds: [String]?
    let autoSend: Bool?
}

struct ShareAccountBundle: Decodable {
    let ownerNsec: String?
    let ownerPubkeyHex: String
    let deviceNsec: String
}

struct ShareExtensionSession {
    let dataDir: URL
    let account: ShareAccountBundle
}

struct ShareSendAttachmentInput: Encodable {
    let filePath: String
    let filename: String

    enum CodingKeys: String, CodingKey {
        case filePath = "file_path"
        case filename
    }
}

struct ShareSendRequestPayload: Encodable {
    let dataDir: String
    let ownerNsec: String?
    let ownerPubkeyHex: String
    let deviceNsec: String
    let chatIds: [String]
    let text: String
    let attachments: [ShareSendAttachmentInput]
    let retryEventIds: [String]

    enum CodingKeys: String, CodingKey {
        case dataDir = "data_dir"
        case ownerNsec = "owner_nsec"
        case ownerPubkeyHex = "owner_pubkey_hex"
        case deviceNsec = "device_nsec"
        case chatIds = "chat_ids"
        case text
        case attachments
        case retryEventIds = "retry_event_ids"
    }
}

enum ShareSendStatus: String, Decodable {
    case sent
    case appActive = "app_active"
    case cancelled
    case failed
}

struct ShareSendResult {
    let status: ShareSendStatus
    let error: String?
    let retryEventIds: [String]
    let activeChatId: String?
}

struct ShareHandoffResult: Codable {
    let ok: Bool
    let error: String?
}

private struct DecodedShareSendResponse: Decodable {
    let status: String
    let error: String?
    let retryEventIds: [String]?
    let activeChatId: String?

    enum CodingKeys: String, CodingKey {
        case status
        case error
        case retryEventIds = "retry_event_ids"
        case activeChatId = "active_chat_id"
    }
}

private typealias ShareSendProgressC = @convention(c) (
    UnsafeRawPointer?, UnsafePointer<CChar>?, UInt64, UInt64
) -> Void

private typealias ShareSendCancelC = @convention(c) (
    UnsafeRawPointer?
) -> Bool

@_silgen_name("iris_share_extension_send_json")
private func iris_share_extension_send_json(
    _ requestJson: UnsafePointer<CChar>,
    _ context: UnsafeRawPointer?,
    _ onProgress: ShareSendProgressC?,
    _ isCancelled: ShareSendCancelC?
) -> UnsafeMutablePointer<CChar>?

@_silgen_name("iris_share_extension_free_string")
private func iris_share_extension_free_string(_ ptr: UnsafeMutablePointer<CChar>?)

private func shareSendProgressTrampoline(
    _ context: UnsafeRawPointer?,
    _ phasePtr: UnsafePointer<CChar>?,
    _ bytesDone: UInt64,
    _ bytesTotal: UInt64
) {
    guard let context else { return }
    let handle = Unmanaged<ShareExtensionSendHandle>.fromOpaque(context).takeUnretainedValue()
    let phase = phasePtr.map { String(cString: $0) } ?? "sending"
    handle.reportProgress(phase: phase, bytesDone: bytesDone, bytesTotal: bytesTotal)
}

private func shareSendCancelTrampoline(_ context: UnsafeRawPointer?) -> Bool {
    guard let context else { return false }
    let handle = Unmanaged<ShareExtensionSendHandle>.fromOpaque(context).takeUnretainedValue()
    return handle.isCancelled
}

/// Thread-safe handle bridging cancellation and upload/send progress callbacks
/// between Swift UI code and the blocking `iris_share_extension_send_json` call.
final class ShareExtensionSendHandle: @unchecked Sendable {
    private let lock = NSLock()
    private var cancelled = false
    private let onProgress: ((String, UInt64, UInt64) -> Void)?

    init(onProgress: ((String, UInt64, UInt64) -> Void)? = nil) {
        self.onProgress = onProgress
    }

    var isCancelled: Bool {
        lock.lock()
        defer { lock.unlock() }
        return cancelled
    }

    func cancel() {
        lock.lock()
        cancelled = true
        lock.unlock()
    }

    fileprivate func reportProgress(phase: String, bytesDone: UInt64, bytesTotal: UInt64) {
        guard !isCancelled else { return }
        onProgress?(phase, bytesDone, bytesTotal)
    }

    func send(_ request: ShareSendRequestPayload) async -> ShareSendResult {
        await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                let result = self.sendBlocking(request)
                continuation.resume(returning: result)
            }
        }
    }

    private func sendBlocking(_ request: ShareSendRequestPayload) -> ShareSendResult {
        guard let encoded = try? JSONEncoder().encode(request),
              let requestJson = String(data: encoded, encoding: .utf8) else {
            return ShareSendResult(
                status: .failed,
                error: "Couldn’t prepare this share.",
                retryEventIds: request.retryEventIds,
                activeChatId: nil
            )
        }
        return withExtendedLifetime(self) {
            let context = Unmanaged.passUnretained(self).toOpaque()
            let rawPtr = requestJson.withCString { cStr in
                iris_share_extension_send_json(
                    cStr,
                    context,
                    shareSendProgressTrampoline,
                    shareSendCancelTrampoline
                )
            }
            return decodeShareSendResult(rawPtr, fallbackRetryIds: request.retryEventIds)
        }
    }
}

private func decodeShareSendResult(
    _ rawPtr: UnsafeMutablePointer<CChar>?,
    fallbackRetryIds: [String]
) -> ShareSendResult {
    guard let rawPtr else {
        return ShareSendResult(
            status: .failed,
            error: "Couldn’t send right now.",
            retryEventIds: fallbackRetryIds,
            activeChatId: nil
        )
    }
    defer { iris_share_extension_free_string(rawPtr) }
    let jsonString = String(cString: rawPtr)
    guard let data = jsonString.data(using: .utf8),
          let decoded = try? JSONDecoder().decode(DecodedShareSendResponse.self, from: data),
          let status = ShareSendStatus(rawValue: decoded.status) else {
        return ShareSendResult(
            status: .failed,
            error: "Couldn’t send right now.",
            retryEventIds: fallbackRetryIds,
            activeChatId: nil
        )
    }
    return ShareSendResult(
        status: status,
        error: decoded.error,
        retryEventIds: decoded.retryEventIds ?? [],
        activeChatId: decoded.activeChatId
    )
}

func loadShareExtensionSession() -> ShareExtensionSession? {
    let fm = FileManager.default
    guard let container = fm.containerURL(
        forSecurityApplicationGroupIdentifier: shareExtensionAppGroupIdentifier
    ) else {
        return nil
    }
    #if targetEnvironment(simulator)
    let runIdURL = container.appendingPathComponent("ui-test-active-run-id.txt")
    if let runIdRaw = try? String(contentsOf: runIdURL, encoding: .utf8) {
        let runId = runIdRaw.trimmingCharacters(in: .whitespacesAndNewlines)
        if !runId.isEmpty {
            let testDir = container.appendingPathComponent(runId, isDirectory: true)
            let secretURL = testDir.appendingPathComponent("account-secret.json")
            if let data = try? Data(contentsOf: secretURL),
               let bundle = try? JSONDecoder().decode(ShareAccountBundle.self, from: data) {
                return ShareExtensionSession(dataDir: testDir, account: bundle)
            }
        }
    }
    #endif

    let query: [CFString: Any] = [
        kSecClass: kSecClassGenericPassword,
        kSecAttrService: shareExtensionKeychainService,
        kSecAttrAccount: shareExtensionKeychainAccount,
        kSecReturnData: true,
        kSecMatchLimit: kSecMatchLimitOne,
    ]
    var item: CFTypeRef?
    let status = SecItemCopyMatching(query as CFDictionary, &item)
    guard status == errSecSuccess,
          let data = item as? Data,
          let bundle = try? JSONDecoder().decode(ShareAccountBundle.self, from: data) else {
        return nil
    }
    return ShareExtensionSession(
        dataDir: container.appendingPathComponent("iris-chat", isDirectory: true),
        account: bundle
    )
}

func resolveShareTargetChatIds(_ rawChatIds: [String], ownerPubkeyHex: String) -> [String] {
    var seen = Set<String>()
    var resolved: [String] = []
    for raw in rawChatIds {
        var chatId = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if chatId == shareExtensionNoteToSelfTarget {
            chatId = ownerPubkeyHex
        }
        if chatId.isEmpty || seen.contains(chatId) {
            continue
        }
        seen.insert(chatId)
        resolved.append(chatId)
    }
    return resolved
}

struct PreparedShareAttachments {
    let inputs: [ShareSendAttachmentInput]
    let tempDirectory: URL?

    func cleanup() {
        if let tempDirectory {
            try? FileManager.default.removeItem(at: tempDirectory)
        }
    }
}

func prepareShareAttachmentsForDirectSend(_ attachments: [StoredShareAttachment]) throws -> PreparedShareAttachments {
    guard !attachments.isEmpty else {
        return PreparedShareAttachments(inputs: [], tempDirectory: nil)
    }
    let fm = FileManager.default
    let tempDir = fm.temporaryDirectory.appendingPathComponent("iris-share-prepared-\(UUID().uuidString)", isDirectory: true)
    var createdTempDir = false
    var inputs: [ShareSendAttachmentInput] = []
    do {
        for attachment in attachments {
            try autoreleasepool {
                let sourceURL = URL(fileURLWithPath: attachment.path)
                let displayName = attachment.filename.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    ? sourceURL.lastPathComponent
                    : (attachment.filename as NSString).lastPathComponent
                if let photo = try irisSharedPhotoForConversion(at: sourceURL, filename: displayName) {
                    if !createdTempDir {
                        try fm.createDirectory(at: tempDir, withIntermediateDirectories: true)
                        createdTempDir = true
                    }
                    let baseName = (displayName as NSString).deletingPathExtension
                    let convertedName = (baseName.isEmpty ? "photo" : baseName) + ".jpg"
                    let destination = uniquePreparedURL(in: tempDir, filename: convertedName)
                    try irisWriteSharedPhoto(
                        photo,
                        to: destination,
                        maxPixelDimension: irisShareExtensionMaxPhotoDimension
                    )
                    inputs.append(ShareSendAttachmentInput(filePath: destination.path, filename: convertedName))
                } else {
                    inputs.append(ShareSendAttachmentInput(filePath: attachment.path, filename: displayName))
                }
            }
        }
        return PreparedShareAttachments(inputs: inputs, tempDirectory: createdTempDir ? tempDir : nil)
    } catch {
        if createdTempDir {
            try? fm.removeItem(at: tempDir)
        }
        throw error
    }
}

private func uniquePreparedURL(in directory: URL, filename: String) -> URL {
    let base = (filename as NSString).deletingPathExtension
    let ext = (filename as NSString).pathExtension
    var candidate = directory.appendingPathComponent(filename)
    var index = 2
    while FileManager.default.fileExists(atPath: candidate.path) {
        let suffix = ext.isEmpty ? "-\(index)" : "-\(index).\(ext)"
        candidate = directory.appendingPathComponent("\(base)\(suffix)")
        index += 1
    }
    return candidate
}

func postShareExtensionDarwinNotification(_ name: String) {
    CFNotificationCenterPostNotification(
        CFNotificationCenterGetDarwinNotifyCenter(),
        CFNotificationName(name as CFString),
        nil,
        nil,
        true
    )
}

/// Hands off a share to an already-awake main app (e.g., iPad Split View or an
/// active call) and waits briefly for the app to confirm completion.
func handOffShareToActiveApp(
    payload: StoredSharePayload,
    draftFiles: URL?,
    isCancelled: @escaping @Sendable () -> Bool
) async -> ShareHandoffResult? {
    let fm = FileManager.default
    guard let container = fm.containerURL(
        forSecurityApplicationGroupIdentifier: shareExtensionAppGroupIdentifier
    ) else {
        return ShareHandoffResult(ok: false, error: "Couldn’t send right now.")
    }
    let inbox = container.appendingPathComponent("pending-shares", isDirectory: true)
    let resultsDir = container.appendingPathComponent("pending-share-results", isDirectory: true)
    let payloadURL = inbox.appendingPathComponent(payload.id).appendingPathExtension("json")
    let stagedFilesDir = inbox.appendingPathComponent("\(payload.id)-files", isDirectory: true)
    let resultURL = resultsDir.appendingPathComponent(payload.id).appendingPathExtension("json")

    do {
        try fm.createDirectory(at: inbox, withIntermediateDirectories: true)
        try? fm.removeItem(at: resultURL)
        try? fm.removeItem(at: stagedFilesDir)
        if let draftFiles, fm.fileExists(atPath: draftFiles.path) {
            try fm.copyItem(at: draftFiles, to: stagedFilesDir)
        }
        let handoffPayload = StoredSharePayload(
            id: payload.id,
            text: payload.text,
            attachments: payload.attachments.map {
                StoredShareAttachment(
                    path: stagedFilesDir.appendingPathComponent($0.filename).path,
                    filename: $0.filename
                )
            },
            suggestedChatId: payload.suggestedChatId,
            suggestedChatIds: payload.suggestedChatIds,
            autoSend: true
        )
        try JSONEncoder().encode(handoffPayload).write(to: payloadURL, options: .atomic)
    } catch {
        try? fm.removeItem(at: stagedFilesDir)
        try? fm.removeItem(at: payloadURL)
        return ShareHandoffResult(ok: false, error: "Couldn’t send right now.")
    }

    postShareExtensionDarwinNotification(shareExtensionPendingShareNotificationName)

    let deadline = Date().addingTimeInterval(20)
    while Date() < deadline {
        if isCancelled() || Task.isCancelled {
            if fm.fileExists(atPath: payloadURL.path) {
                try? fm.removeItem(at: payloadURL)
                try? fm.removeItem(at: stagedFilesDir)
            }
            try? fm.removeItem(at: resultURL)
            return nil
        }
        if let data = try? Data(contentsOf: resultURL),
           let result = try? JSONDecoder().decode(ShareHandoffResult.self, from: data) {
            try? fm.removeItem(at: resultURL)
            return result
        }
        try? await Task.sleep(nanoseconds: 100_000_000)
    }

    // If the main app already consumed the pending share payload, it accepted
    // delivery; otherwise clean up the unconsumed handoff so retry can proceed.
    if !fm.fileExists(atPath: payloadURL.path) {
        return ShareHandoffResult(ok: true, error: nil)
    }
    try? fm.removeItem(at: payloadURL)
    try? fm.removeItem(at: stagedFilesDir)
    return ShareHandoffResult(ok: false, error: "Couldn’t finish sending right now.")
}
