import Foundation
#if os(macOS)
import AppKit
#endif
import Security
import SwiftUI
#if os(iOS) || os(macOS)
import UserNotifications
#endif

#if os(iOS)
private let appManagerPendingShareNotificationName = "fi.siriusbusiness.irischat.pending-share"
private let appManagerStorageUpdatedNotificationName = "fi.siriusbusiness.irischat.storage-updated"
#endif

struct StoredAccountBundle: Codable, Equatable {
    let ownerNsec: String?
    let ownerPubkeyHex: String
    let deviceNsec: String
    // Push subscription ownership is independent of chat identity approval.
    var mobilePushAuthNsec: String { ownerNsec ?? deviceNsec }
}

struct StoredPendingDeviceLink: Codable, Equatable {
    let deviceNsec: String
    let approvalBootstrapJson: String
}

struct StagedAttachment: Identifiable, Equatable, Sendable {
    let id = UUID()
    let path: String
    let filename: String
}

struct PendingShareAttachment: Codable, Equatable, Sendable {
    let path: String
    let filename: String
}

struct PendingShare: Codable, Identifiable, Equatable, Sendable {
    let id: String
    let text: String
    let attachments: [PendingShareAttachment]
    let suggestedChatId: String?
    let suggestedChatIds: [String]?
    let autoSend: Bool?
    let isForward: Bool?

    var isForwarding: Bool {
        isForward == true
    }

    // The extension and system suggestions can refer to "myself" without
    // publishing an account ID or addressing a previous account after logout.
    static let noteToSelfTarget = "iris:note-to-self"

    func suggestedTargetChatIds(for account: AccountSnapshot?) -> [String] {
        var seen = Set<String>()
        var result = [String]()
        for raw in (suggestedChatIds ?? []) + [suggestedChatId].compactMap({ $0 }) {
            var chatId = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            if chatId == Self.noteToSelfTarget {
                guard let account, account.authorizationState == .authorized else { continue }
                chatId = account.publicKeyHex
            }
            if chatId.isEmpty || seen.contains(chatId) {
                continue
            }
            seen.insert(chatId)
            result.append(chatId)
        }
        return result
    }

    var shouldAutoSend: Bool {
        autoSend == true
    }

    func withAutoSend(_ enabled: Bool) -> PendingShare {
        PendingShare(
            id: id,
            text: text,
            attachments: attachments,
            suggestedChatId: suggestedChatId,
            suggestedChatIds: suggestedChatIds,
            autoSend: autoSend == true || enabled,
            isForward: isForward
        )
    }

    func withAutoSendDisabled() -> PendingShare {
        PendingShare(
            id: id,
            text: text,
            attachments: attachments,
            suggestedChatId: suggestedChatId,
            suggestedChatIds: suggestedChatIds,
            autoSend: false,
            isForward: isForward
        )
    }
}

struct ClientDebugLogEntry: Sendable {
    let timestampSecs: UInt64
    let category: String
    let detail: String

    var jsonObject: [String: Any] {
        [
            "timestamp_secs": timestampSecs,
            "category": category,
            "detail": detail
        ]
    }
}

enum SecretStoreLoadResult<Value> {
    case found(Value)
    case missing
    case unavailable(OSStatus)
}

protocol AccountSecretStore {
    func load() -> StoredAccountBundle?
    func loadResult() -> SecretStoreLoadResult<StoredAccountBundle>
    func save(_ bundle: StoredAccountBundle)
    @discardableResult
    func saveResult(_ bundle: StoredAccountBundle) -> Bool
    @discardableResult
    func clear() -> Bool
}

extension AccountSecretStore {
    func loadResult() -> SecretStoreLoadResult<StoredAccountBundle> {
        if let bundle = load() {
            return .found(bundle)
        }
        return .missing
    }

    @discardableResult
    func saveResult(_ bundle: StoredAccountBundle) -> Bool {
        save(bundle)
        return true
    }
}

protocol PendingDeviceLinkSecretStore {
    func loadPendingDeviceLink() -> StoredPendingDeviceLink?
    func loadPendingDeviceLinkResult() -> SecretStoreLoadResult<StoredPendingDeviceLink>
    func savePendingDeviceLink(_ link: StoredPendingDeviceLink)
    @discardableResult
    func savePendingDeviceLinkResult(_ link: StoredPendingDeviceLink) -> Bool
    @discardableResult
    func clear() -> Bool
}

extension PendingDeviceLinkSecretStore {
    func loadPendingDeviceLinkResult() -> SecretStoreLoadResult<StoredPendingDeviceLink> {
        if let link = loadPendingDeviceLink() {
            return .found(link)
        }
        return .missing
    }

    @discardableResult
    func savePendingDeviceLinkResult(_ link: StoredPendingDeviceLink) -> Bool {
        savePendingDeviceLink(link)
        return true
    }
}

final class KeychainSecretStore: AccountSecretStore, PendingDeviceLinkSecretStore {
    private let service: String
    private let account: String
    private let accessGroup: String?
    private let accessibility: CFString?

#if os(iOS)
    private static let defaultAccessibility: CFString? = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
#else
    private static let defaultAccessibility: CFString? = nil
#endif

    init(
        service: String = "fi.siriusbusiness.irischat",
        account: String = "stored-account-bundle",
        accessGroup: String? = nil,
        accessibility: CFString? = KeychainSecretStore.defaultAccessibility
    ) {
        self.service = service
        self.account = account
        self.accessGroup = accessGroup
        self.accessibility = accessibility
    }

    private func baseQuery() -> [CFString: Any] {
        var query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: service,
            kSecAttrAccount: account,
        ]
        if let accessGroup, !accessGroup.isEmpty {
            // Most callers should omit this and let iOS use the first
            // keychain-access-groups entitlement. The app and notification
            // service extension share that default group.
            query[kSecAttrAccessGroup] = accessGroup
        }
        return query
    }

    private func loadValueResult<Value: Decodable>(_ type: Value.Type) -> SecretStoreLoadResult<Value> {
        var query = baseQuery()
        query[kSecReturnData] = true
        query[kSecMatchLimit] = kSecMatchLimitOne
        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        if status == errSecItemNotFound {
            return .missing
        }
        guard status == errSecSuccess, let data = item as? Data else {
            return .unavailable(status)
        }
        guard let decoded = try? JSONDecoder().decode(type, from: data) else {
            return .missing
        }
        return .found(decoded)
    }

    private func loadValue<Value: Decodable>(_ type: Value.Type) -> Value? {
        if case .found(let value) = loadValueResult(type) {
            return value
        }
        return nil
    }

    @discardableResult
    private func saveValue<Value: Encodable>(_ value: Value) -> Bool {
        guard let data = try? JSONEncoder().encode(value) else {
            return false
        }
        let query = baseQuery()
        var update: [CFString: Any] = [kSecValueData: data]
        if let accessibility {
            update[kSecAttrAccessible] = accessibility
        }
        let updateStatus = SecItemUpdate(query as CFDictionary, update as CFDictionary)
        if updateStatus == errSecSuccess {
            return true
        }
        guard updateStatus == errSecItemNotFound else {
            NSLog("Iris Chat keychain secret update failed: status=%d service=%@ account=%@", updateStatus, service, account)
            return false
        }

        var insert = query
        insert[kSecValueData] = data
        if let accessibility {
            insert[kSecAttrAccessible] = accessibility
        }
        let addStatus = SecItemAdd(insert as CFDictionary, nil)
        if addStatus == errSecSuccess {
            return true
        }
        if addStatus == errSecDuplicateItem {
            SecItemDelete(query as CFDictionary)
            let retryStatus = SecItemAdd(insert as CFDictionary, nil)
            if retryStatus == errSecSuccess {
                return true
            }
            NSLog("Iris Chat keychain secret retry insert failed: status=%d service=%@ account=%@", retryStatus, service, account)
            return false
        }
        NSLog("Iris Chat keychain secret insert failed: status=%d service=%@ account=%@", addStatus, service, account)
        return false
    }

    func load() -> StoredAccountBundle? {
        loadValue(StoredAccountBundle.self)
    }

    func loadResult() -> SecretStoreLoadResult<StoredAccountBundle> {
        loadValueResult(StoredAccountBundle.self)
    }

    func save(_ bundle: StoredAccountBundle) {
        _ = saveValue(bundle)
    }

    @discardableResult
    func saveResult(_ bundle: StoredAccountBundle) -> Bool {
        saveValue(bundle)
    }

    func loadPendingDeviceLink() -> StoredPendingDeviceLink? {
        loadValue(StoredPendingDeviceLink.self)
    }

    func loadPendingDeviceLinkResult() -> SecretStoreLoadResult<StoredPendingDeviceLink> {
        loadValueResult(StoredPendingDeviceLink.self)
    }

    func savePendingDeviceLink(_ link: StoredPendingDeviceLink) {
        _ = saveValue(link)
    }

    @discardableResult
    func savePendingDeviceLinkResult(_ link: StoredPendingDeviceLink) -> Bool {
        saveValue(link)
    }

    private func deletionQueries() -> [[CFString: Any]] {
        var queries = [baseQuery()]
        var synchronized = baseQuery()
        synchronized[kSecAttrSynchronizable] = kSecAttrSynchronizableAny
        queries.append(synchronized)
        return queries
    }

    @discardableResult
    func clear() -> Bool {
        var deletedAll = true
        for query in deletionQueries() {
            let status = SecItemDelete(query as CFDictionary)
            if status != errSecSuccess && status != errSecItemNotFound {
                deletedAll = false
                NSLog("Iris Chat keychain secret clear failed: status=%d service=%@ account=%@", status, service, account)
            }
        }
        var verify = baseQuery()
        verify[kSecMatchLimit] = kSecMatchLimitOne
        if SecItemCopyMatching(verify as CFDictionary, nil) != errSecItemNotFound {
            NSLog("Iris Chat keychain secret clear failed: item still readable service=%@ account=%@", service, account)
            return false
        }
        return deletedAll
    }
}

final class FileAccountSecretStore: AccountSecretStore, PendingDeviceLinkSecretStore {
    private let url: URL
    private let fileManager: FileManager

    init(url: URL, fileManager: FileManager = .default) {
        self.url = url
        self.fileManager = fileManager
    }

    private func loadValue<Value: Decodable>(_ type: Value.Type) -> Value? {
        guard let data = try? Data(contentsOf: url) else {
            return nil
        }
        return try? JSONDecoder().decode(type, from: data)
    }

    @discardableResult
    private func saveValue<Value: Encodable>(_ value: Value) -> Bool {
        guard let data = try? JSONEncoder().encode(value) else {
            return false
        }
        do {
            let parent = url.deletingLastPathComponent()
            try fileManager.createDirectory(
                at: parent,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            let tempURL = parent.appendingPathComponent(".\(url.lastPathComponent).tmp-\(UUID().uuidString)")
            let fd = open(tempURL.path, O_CREAT | O_EXCL | O_WRONLY, S_IRUSR | S_IWUSR)
            guard fd >= 0 else {
                throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno))
            }
            let writeOk: Bool = data.withUnsafeBytes { raw in
                guard let base = raw.baseAddress else { return true }
                var written = 0
                while written < data.count {
                    let n = write(fd, base.advanced(by: written), data.count - written)
                    if n <= 0 { return false }
                    written += n
                }
                return fsync(fd) == 0
            }
            close(fd)
            guard writeOk else {
                try? fileManager.removeItem(at: tempURL)
                throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno))
            }
            if rename(tempURL.path, url.path) != 0 {
                try? fileManager.removeItem(at: tempURL)
                throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno))
            }
            return true
        } catch {
            NSLog("Iris Chat file secret save failed: %@", "\(error)")
            return false
        }
    }

    func load() -> StoredAccountBundle? {
        loadValue(StoredAccountBundle.self)
    }

    func save(_ bundle: StoredAccountBundle) {
        _ = saveValue(bundle)
    }

    @discardableResult
    func saveResult(_ bundle: StoredAccountBundle) -> Bool {
        saveValue(bundle)
    }

    func loadPendingDeviceLink() -> StoredPendingDeviceLink? {
        loadValue(StoredPendingDeviceLink.self)
    }

    func savePendingDeviceLink(_ link: StoredPendingDeviceLink) {
        _ = saveValue(link)
    }

    @discardableResult
    func savePendingDeviceLinkResult(_ link: StoredPendingDeviceLink) -> Bool {
        saveValue(link)
    }

    @discardableResult
    func clear() -> Bool {
        do {
            try fileManager.removeItem(at: url)
        } catch let error as CocoaError where error.code == .fileNoSuchFile {
            return true
        } catch {
            NSLog("Iris Chat file secret clear failed: %@", "\(error)")
            return false
        }
        return !fileManager.fileExists(atPath: url.path)
    }
}

protocol RustAppClient: AnyObject {
    func state() -> AppState
    func userProfile(ownerPubkeyHex: String) -> UserProfileSnapshot
    func dispatch(action: AppAction) throws
    func acceptDirectFiles(chatId: String, transferId: String, destination: DirectFileDestination) throws
    func search(query: String, scopeChatId: String?, limit: UInt32) -> SearchResultSnapshot
    func chatSnapshot(chatId: String, limit: UInt32) -> CurrentChatSnapshot?
    func chatSnapshotBefore(chatId: String, beforeMessageId: String, limit: UInt32) -> CurrentChatSnapshot?
    func chatSnapshotAroundMessage(chatId: String, messageId: String, beforeLimit: UInt32, afterLimit: UInt32) -> CurrentChatSnapshot?
    func mutualGroups(ownerInput: String) -> [ChatThreadSnapshot]
    func exportSupportBundleJson() -> String
    func peerProfileDebug(ownerInput: String) -> PeerProfileDebugSnapshot?
    func prepareForSuspend()
    func prepareForSuspendAtEpoch(epoch: UInt64)
    func startupRestoreEpoch() -> UInt64?
    func cancelStartupRestore(epoch: UInt64)
    func setFipsBleEnabled(_ enabled: Bool, nearbyLanEnabled: Bool)
    func updateNearbyLanAdvertisement(_ advertisement: NearbyLanAdvertisement?)
    func pauseNearbyLanDiscovery()
    func resumeNearbyLanDiscovery()
    func shutdown() async
    func listenForUpdates(reconciler: AppReconciler)
}

extension RustAppClient {
    func userProfile(ownerPubkeyHex: String) -> UserProfileSnapshot {
        UserProfileSnapshot(ownerPubkeyHex: ownerPubkeyHex,
            name: presentPersonName(displayName: "", identity: ownerPubkeyHex, explicitName: nil),
            pictureUrl: nil, socialConnection: nil)
    }
    func setFipsBleEnabled(_ enabled: Bool, nearbyLanEnabled: Bool) {}
    func updateNearbyLanAdvertisement(_ advertisement: NearbyLanAdvertisement?) {}
    func pauseNearbyLanDiscovery() {}
    func resumeNearbyLanDiscovery() {}
}

final class LiveRustAppClient: RustAppClient {
    private let ffi: FfiApp
#if os(iOS)
    private var reviewDemoLinkActive = false

    func beginReviewDemoLink() -> FfiApp {
        reviewDemoLinkActive = true
        setFipsBleEnabled(false, nearbyLanEnabled: false)
        return ffi
    }

    func waitForFipsBleDisabled() async throws {
        try await fipsBle.disableAndWait()
    }

    func endReviewDemoLink() {
        reviewDemoLinkActive = false
        let snapshot = state()
        let nearbyEnabled = snapshot.account != nil && snapshot.preferences.nearbyEnabled
        setFipsBleEnabled(
            nearbyEnabled && snapshot.preferences.nearbyBluetoothEnabled,
            nearbyLanEnabled: nearbyEnabled && snapshot.preferences.nearbyLanEnabled
        )
    }
#endif
#if os(iOS) || os(macOS)
    private let fipsBle: IrisFipsBleLifecycle
    private let nearbyLan: AppleNearbyLanDiscovery
#endif

    init(dataDir: String, appVersion: String) {
        let app = FfiApp(dataDir: dataDir, keychainGroup: "", appVersion: appVersion)
        self.ffi = app
#if os(iOS) || os(macOS)
        self.fipsBle = IrisFipsBleLifecycle(
            shutdownCore: { app.shutdownSafely() },
            makeSession: { IrisFipsBleRuntime(app: app) }
        )
        self.nearbyLan = AppleNearbyLanDiscovery(
            setNativeActive: { active in
                app.setNativeLanDiscoveryActive(active: active)
            },
            reportPeer: { npub, addresses in
                app.reportNearbyLanPeer(npub: npub, addresses: addresses)
            },
            removePeer: { npub in
                app.removeNearbyLanPeer(npub: npub)
            }
        )
        self.nearbyLan.start()
        if let advert = app.nearbyLanAdvertisement() {
            self.nearbyLan.updateAdvertisement(advert)
        }
#endif
    }

    func state() -> AppState {
        ffi.stateSafely()
    }

    func userProfile(ownerPubkeyHex: String) -> UserProfileSnapshot {
        ffi.userProfile(ownerPubkeyHex: ownerPubkeyHex)
    }

    func acceptDirectFiles(chatId: String, transferId: String, destination: DirectFileDestination) throws {
        ffi.acceptDirectFiles(chatId: chatId, transferId: transferId, destination: destination)
    }

    func dispatch(action: AppAction) throws {
        try ffi.dispatchSafely(action: action)
    }

    func search(query: String, scopeChatId: String?, limit: UInt32) -> SearchResultSnapshot {
        ffi.searchSafely(query: query, scopeChatId: scopeChatId, limit: limit)
    }

    func chatSnapshot(chatId: String, limit: UInt32) -> CurrentChatSnapshot? {
        ffi.chatSnapshotSafely(chatId: chatId, limit: limit)
    }

    func chatSnapshotBefore(chatId: String, beforeMessageId: String, limit: UInt32) -> CurrentChatSnapshot? {
        ffi.chatSnapshotBeforeSafely(chatId: chatId, beforeMessageId: beforeMessageId, limit: limit)
    }

    func chatSnapshotAroundMessage(chatId: String, messageId: String, beforeLimit: UInt32, afterLimit: UInt32) -> CurrentChatSnapshot? {
        ffi.chatSnapshotAroundMessageSafely(
            chatId: chatId,
            messageId: messageId,
            beforeLimit: beforeLimit,
            afterLimit: afterLimit
        )
    }

    func mutualGroups(ownerInput: String) -> [ChatThreadSnapshot] {
        ffi.mutualGroupsSafely(ownerInput: ownerInput)
    }

    func exportSupportBundleJson() -> String {
        ffi.exportSupportBundleJsonSafely()
    }

    func peerProfileDebug(ownerInput: String) -> PeerProfileDebugSnapshot? {
        ffi.peerProfileDebugSafely(ownerInput: ownerInput)
    }

    func prepareForSuspend() {
        ffi.prepareForSuspendSafely()
    }

    func prepareForSuspendAtEpoch(epoch: UInt64) {
        ffi.prepareForSuspendAtEpochSafely(epoch: epoch)
    }

    func startupRestoreEpoch() -> UInt64? {
        ffi.startupRestoreEpochSafely()
    }

    func cancelStartupRestore(epoch: UInt64) {
        ffi.cancelStartupRestoreSafely(epoch: epoch)
    }

    func setFipsBleEnabled(_ enabled: Bool, nearbyLanEnabled: Bool) {
#if os(iOS)
        guard !enabled || !reviewDemoLinkActive else { return }
#endif
#if os(iOS) || os(macOS)
        fipsBle.setEnabled(enabled, nearbyLanEnabled: nearbyLanEnabled)
#endif
    }

    func updateNearbyLanAdvertisement(_ advertisement: NearbyLanAdvertisement?) {
#if os(iOS) || os(macOS)
        nearbyLan.updateAdvertisement(advertisement)
#endif
    }

    func pauseNearbyLanDiscovery() {
#if os(iOS) || os(macOS)
        nearbyLan.pause()
#endif
    }

    func resumeNearbyLanDiscovery() {
#if os(iOS) || os(macOS)
        nearbyLan.resume()
#endif
    }

#if os(iOS) || os(macOS)
    func fipsBleDebugSnapshot() -> IrisFipsBleDebugSnapshot? {
        fipsBle.debugSnapshot()
    }
#endif

    func shutdown() async {
#if os(iOS) || os(macOS)
        nearbyLan.stop()
        await fipsBle.shutdown()
#endif
        let app = ffi
        await Task.detached(priority: .userInitiated) { app.shutdownSafely() }.value
#if os(iOS) || os(macOS)
        await fipsBle.coreDidShutdown()
#endif
    }

    func listenForUpdates(reconciler: AppReconciler) {
        ffi.listenForUpdatesSafely(reconciler: reconciler)
    }
}

final class SuspendPreparationRunner: @unchecked Sendable {
    private let rust: RustAppClient
    private let startupEpoch: UInt64?

    init(rust: RustAppClient) {
        self.rust = rust
        // Capture before queuing the utility worker. A delayed background
        // request must never acquire the epoch of a later foreground restore.
        startupEpoch = rust.startupRestoreEpoch()
    }

    func prepareForSuspend() {
        if let startupEpoch {
            rust.prepareForSuspendAtEpoch(epoch: startupEpoch)
        } else {
            rust.prepareForSuspend()
        }
    }
}

private final class LocalRustDataResetRunner: @unchecked Sendable {
    private let directory: URL
    private let fileManager: FileManager

    init(directory: URL, fileManager: FileManager) {
        self.directory = directory
        self.fileManager = fileManager
    }

    func reset() {
        try? fileManager.removeItem(at: directory)
        try? fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        AppPaths.prepareDataDirForBackgroundNotificationReads(directory, fileManager: fileManager)
    }
}

private final class RustDispatchRunner: @unchecked Sendable {
    private let rust: RustAppClient

    init(rust: RustAppClient) {
        self.rust = rust
    }

    func dispatch(action: AppAction) throws {
        try rust.dispatch(action: action)
    }
}

private final class SupportBundleExportRunner: @unchecked Sendable {
    private let rust: RustAppClient

    init(rust: RustAppClient) {
        self.rust = rust
    }

    func export() -> String {
        rust.exportSupportBundleJson()
    }
}

private final class ChatPageLoadRunner: @unchecked Sendable {
    private let rust: RustAppClient

    init(rust: RustAppClient) {
        self.rust = rust
    }

    func search(query: String, scopeChatId: String?, limit: UInt32) -> SearchResultSnapshot {
        rust.search(query: query, scopeChatId: scopeChatId, limit: limit)
    }

    func latest(chatId: String, limit: UInt32) -> CurrentChatSnapshot? {
        rust.chatSnapshot(chatId: chatId, limit: limit)
    }

    func before(chatId: String, beforeMessageId: String, limit: UInt32) -> CurrentChatSnapshot? {
        rust.chatSnapshotBefore(chatId: chatId, beforeMessageId: beforeMessageId, limit: limit)
    }

    func around(
        chatId: String,
        messageId: String,
        beforeLimit: UInt32,
        afterLimit: UInt32
    ) -> CurrentChatSnapshot? {
        rust.chatSnapshotAroundMessage(
            chatId: chatId,
            messageId: messageId,
            beforeLimit: beforeLimit,
            afterLimit: afterLimit
        )
    }
}

/// Core profile queries wait for a reply. Serialize them away from the UI and
/// skip cancelled requests when newer screen updates supersede queued reads.
private actor ProfileReadRunner {
    private let rust: RustAppClient

    init(rust: RustAppClient) {
        self.rust = rust
    }

    func mutualGroups(ownerInput: String) -> [ChatThreadSnapshot] {
        guard !Task.isCancelled else { return [] }
        return rust.mutualGroups(ownerInput: ownerInput)
    }

    func peerProfileDebug(ownerInput: String) -> PeerProfileDebugSnapshot? {
        guard !Task.isCancelled else { return nil }
        return rust.peerProfileDebug(ownerInput: ownerInput)
    }
}

/// Trampoline so `AppPaths.appVersion(bundle:)` can call the FFI
/// `appVersion()` free function without name-resolving back to itself.
private func irisCoreAppVersion() -> String {
    appVersion()
}

enum AppPaths {
    static let appGroupIdentifier = "group.fi.siriusbusiness.irischat"

    static func appVersion(bundle: Bundle = .main) -> String {
        // The updater and About panel use the shared release tag, including
        // its same-day revision, rather than Apple's packed marketing version.
        let short = (bundle.infoDictionary?["CFBundleShortVersionString"] as? String).flatMap {
            $0.isEmpty ? nil : $0
        }
        if let short {
            return irisReleaseVersion(
                marketingVersion: short,
                buildVersion: bundle.infoDictionary?["CFBundleVersion"] as? String
            )
        }
        // Local dev builds skip release.env, so MARKETING_VERSION
        // substitutes to empty and the bundle plist carries no version.
        // Use the Rust crate's compiled-in version (build.rs falls back
        // to CARGO_PKG_VERSION) so the About panel still shows a real
        // number instead of a stale hardcoded fallback.
        return irisCoreAppVersion()
    }

    static func testRunId(environment: [String: String]) -> String? {
        if let runId = environment["IRIS_UI_TEST_RUN_ID"], !runId.isEmpty {
            return runId
        }
        if let sessionId = environment["XCTestSessionIdentifier"], !sessionId.isEmpty {
            return "xctest-\(sessionId)"
        }
        if let bundlePath = environment["XCTestBundlePath"], !bundlePath.isEmpty {
            return "xctest"
        }
        return nil
    }

    static func notificationsDisabledForAutomation(environment: [String: String]) -> Bool {
        if environment["IRIS_DISABLE_NOTIFICATIONS"] == "1" {
            return true
        }
        return testRunId(environment: environment) != nil &&
            environment["IRIS_ENABLE_NOTIFICATIONS_FOR_AUTOMATION"] != "1"
    }

    static func keychainService(environment: [String: String]) -> String {
        let base = "fi.siriusbusiness.irischat"
        guard let runId = testRunId(environment: environment) else {
            return base
        }
        return "\(base).\(runId)"
    }

    static func secretStore(
        dataDir: URL,
        fileManager: FileManager,
        environment: [String: String]
    ) -> AccountSecretStore {
        // On the iOS simulator, Keychain items written through
        // `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` do not
        // reliably survive a terminate+relaunch — the second launch
        // sees `errSecItemNotFound`, `restorePersistedSession()` skips
        // the bundle dispatch, and the app falls back to the welcome
        // screen. UI tests already opt in to the file-based store via
        // `IRIS_UI_TEST_BYPASS_KEYCHAIN`; honour it on every platform
        // so the relaunch flow is exercised the same way it is on
        // macOS.
        if testRunId(environment: environment) != nil || environment["IRIS_UI_TEST_BYPASS_KEYCHAIN"] == "1" {
            return FileAccountSecretStore(
                url: dataDir.appendingPathComponent("account-secret.json"),
                fileManager: fileManager
            )
        }
        return KeychainSecretStore(service: keychainService(environment: environment))
    }

    static func pendingDeviceLinkSecretStore(
        dataDir: URL,
        fileManager: FileManager,
        environment: [String: String]
    ) -> PendingDeviceLinkSecretStore {
        if testRunId(environment: environment) != nil || environment["IRIS_UI_TEST_BYPASS_KEYCHAIN"] == "1" {
            return FileAccountSecretStore(
                url: dataDir.appendingPathComponent("pending-device-link-secret.json"),
                fileManager: fileManager
            )
        }
        return KeychainSecretStore(
            service: keychainService(environment: environment),
            account: "pending-device-link"
        )
    }

    static func dataDir(fileManager: FileManager, environment: [String: String]) -> URL {
        if testRunId(environment: environment) != nil,
           let explicit = environment["IRIS_UI_TEST_DATA_DIR"]?.trimmingCharacters(in: .whitespacesAndNewlines),
           !explicit.isEmpty {
            return URL(fileURLWithPath: explicit, isDirectory: true)
        }
        let suffix = testRunId(environment: environment) ?? "iris-chat"
        let legacyBase = fileManager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!
        let legacy = legacyBase.appendingPathComponent(suffix, isDirectory: true)
        #if os(iOS)
            // Prefer the App Group container so the Notification
            // Service Extension reads the *same* persisted ratchet
            // state. Older installs lived in the per-app
            // `applicationSupportDirectory`, so on first launch with
            // this version migrate the legacy tree into the shared
            // container.
            if let shared = fileManager.containerURL(forSecurityApplicationGroupIdentifier: appGroupIdentifier) {
                let target = shared.appendingPathComponent(suffix, isDirectory: true)
                migrateLegacyDataDir(from: legacy, to: target, fileManager: fileManager)
                return target
            }
        #endif
        // macOS has no Notification Service Extension, so the App
        // Group adds nothing and triggers a "would like to access
        // data from other apps" privacy prompt at first launch.
        // Stay in `Application Support`.
        return legacy
    }

    private static func migrateLegacyDataDir(
        from legacy: URL,
        to target: URL,
        fileManager: FileManager
    ) {
        let targetExists = fileManager.fileExists(atPath: target.path)
        let legacyExists = fileManager.fileExists(atPath: legacy.path)
        guard legacyExists, !targetExists else {
            return
        }
        do {
            try fileManager.createDirectory(
                at: target.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            try fileManager.moveItem(at: legacy, to: target)
        } catch {
            // Best effort. If the move fails the user just appears
            // logged out and re-logs in; their key never left the
            // device.
        }
    }

    static func prepareDataDirForBackgroundNotificationReads(
        _ dataDir: URL,
        fileManager: FileManager
    ) {
#if os(iOS)
        setBackgroundReadableProtection(at: dataDir, fileManager: fileManager)
        guard let enumerator = fileManager.enumerator(
            at: dataDir,
            includingPropertiesForKeys: [.isRegularFileKey, .isDirectoryKey],
            options: []
        ) else {
            return
        }
        for case let url as URL in enumerator {
            setBackgroundReadableProtection(at: url, fileManager: fileManager)
        }
#endif
    }

#if os(iOS)
    private static func setBackgroundReadableProtection(at url: URL, fileManager: FileManager) {
        try? fileManager.setAttributes(
            [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
            ofItemAtPath: url.path
        )
    }
#endif
}

@MainActor
final class ToastCenter: ObservableObject {
    @Published var message: String?
    private var clearTask: Task<Void, Never>?

    func show(_ text: String, duration: TimeInterval = 3) {
        guard message != text else { return }
        message = text
        clearTask?.cancel()
        let pending = text
        clearTask = Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: UInt64(duration * 1_000_000_000))
            guard !Task.isCancelled, let self, self.message == pending else { return }
            self.message = nil
        }
    }
}

@MainActor
final class AppManager: ObservableObject {
    private static let activeChatSeenIdleLimit: TimeInterval = 5 * 60
    private static let maxClientDebugLogEntries = 50
    private static let dispatchFailureToast = "Action failed. Copy support bundle in Settings."
    private static let navigationOverrideTTL: TimeInterval = 10
    private static let chatPageSize = UInt32(ChatHistoryWindow.pageSize)
    private static let chatAroundBeforeLimit: UInt32 = 40
    private static let chatAroundAfterLimit: UInt32 = 40
    private static let chatSnapshotCacheLimit = 12
    private static let chatPageQueue = DispatchQueue(label: "fi.siriusbusiness.irischat.chat-pages", qos: .userInitiated)
    private static let searchQueue = DispatchQueue(label: "fi.siriusbusiness.irischat.search", qos: .userInitiated)
    private static let optimisticNavigationDispatchQueue = DispatchQueue(
        label: "fi.siriusbusiness.irischat.optimistic-navigation-dispatch",
        qos: .userInitiated
    )
    private static let supportBundleQueue = DispatchQueue(label: "fi.siriusbusiness.irischat.support-bundle", qos: .utility)

    @Published private(set) var state: AppState {
        didSet {
            if cachedSharingChats != nil && (oldValue.account != state.account || oldValue.chatList != state.chatList) {
                cachedSharingChats = nil
            }
            profiles.apply(state)
            recordInteractionState()
            notifyStateChangeWaiters()
        }
    }
    private var cachedSharingChats: [ChatThreadSnapshot]?
    var sharingChats: [ChatThreadSnapshot] {
        if let cachedSharingChats { return cachedSharingChats }
        let chats = shareTargetChats(account: state.account, chats: state.chatList)
        cachedSharingChats = chats
        return chats
    }
    let profiles = IrisProfileStore()
    let interactionTimingController: IrisInteractionTimingController
    var interactionTiming: IrisInteractionTiming? { interactionTimingController.timing }
    @Published private(set) var bootstrapInFlight = true
    @Published private(set) var pendingShare: PendingShare?
    @Published private(set) var appSceneIsActive = true
    private var appIsBackgrounded = false
    @Published private(set) var lastUserActivityAt = Date()
    /// Set when the user taps a hit in the search bar's Messages
    /// section — ChatScreen reads it on appear, scrolls the timeline
    /// to that message id, then clears via `consumePendingScroll()`.
    /// Stays nil for normal `openChat` taps so we don't re-scroll on
    /// every chat-open.
    @Published private(set) var pendingScrollMessageId: String?

    private var olderChatPageLoads = Set<String>()
    private var exhaustedOlderChatPages = Set<String>()
    private var aroundChatPageLoads = Set<String>()
    private var initialChatPageLoads = Set<String>()
    private var chatPageGeneration: UInt64 = 0
    private var chatPageRoute: Screen?
    private var chatPageAccountID: String?
    private var chatHistory = ChatHistoryWindow()
    private var chatSnapshotCache: [String: CurrentChatSnapshot] = [:]
    private var chatSnapshotCacheOrder: [String] = []
    private var lastSyncedDeviceLabelsKey: String?

    // Keeps user-driven navigation stable while queued Rust snapshots catch up.
    private struct PendingNavigationOverride {
        let stack: [Screen]
        let expiresAt: Date
    }

    // Domain-scoped sub-controllers — split out of the previous fat
    // ObservableObject so views that only care about toasts or the desktop
    // updater don't re-render on every relay event that publishes `state`.
    let toasts = ToastCenter()
    private let callMediaDispatch = IrisCallMediaDispatch()
    lazy var calls: IrisCallController = {
        return IrisCallController(
            dispatch: { [weak self] in self?.dispatch($0) },
            showError: { [weak self] in self?.showToast($0) },
            sendMedia: { [weak self] action, allowed in
                guard let self else { return }
                let runner = RustDispatchRunner(rust: self.rust)
                self.callMediaDispatch.send(action, allowed: allowed) { action in
#if DEBUG
                    if case .sendCallMedia(_, 1, _, _, _) = action { IrisCallAudioContinuityProbe.shared.event(.ffiAttempted) }
                    do {
                        try runner.dispatch(action: action)
                        if case .sendCallMedia(_, 1, _, _, _) = action { IrisCallAudioContinuityProbe.shared.event(.ffiReturned) }
                    } catch {
                        if case .sendCallMedia(_, 1, _, _, _) = action { IrisCallAudioContinuityProbe.shared.event(.ffiFailed) }
                    }
#else
                    try? runner.dispatch(action: action)
#endif
                }
            }
        )
    }()
#if os(iOS)
    let appStoreUpdates = AppStoreUpdateController()
#elseif os(macOS)
    let updates: DesktopUpdateController
#endif

    private var rust: RustAppClient
    private lazy var profileReadRunner = ProfileReadRunner(rust: rust)
    private let makeRustClient: () -> RustAppClient
    private let secretStore: AccountSecretStore
    private let pendingDeviceLinkSecretStore: PendingDeviceLinkSecretStore
    private let desktopNotifications: DesktopNotificationPosting
    private let dataDir: URL
    private let fileManager: FileManager
    private let pushNotificationResolver: MobilePushNotificationResolver
    private var notificationTapSequence: UInt64 = 0
    private let attachmentCache: IrisAttachmentCache
    private let sharedContainerOverride: URL?
    private var pendingNotificationTarget: (chatID: String, accountID: String)?
#if os(macOS)
    private let currentAppVersion: String
#endif
#if os(iOS) || os(macOS)
    let nearbyIris = IrisNearbyService()
#endif
#if os(iOS)
    private let mobilePushRuntime = MobilePushRuntime()
    private let callPushRuntime = CallPushRuntime()
    private var callPushToken: String?
    private let readNotificationCleanup = ReadNotificationCleanup()
    private let shareSuggestionDonor = ShareSuggestionDonor()
    private let shareSuggestionsExporter = ShareSuggestionsExporter(
        appGroupIdentifier: AppPaths.appGroupIdentifier
    )
    private var iosSideEffectGate = IosStateSideEffectGate()
    private let isUiTestRun: Bool
    @Published private(set) var isReviewDemo = false
    @Published private(set) var reviewDemoPreparing = false
    @Published private(set) var reviewDemoFailed = false
    private var reviewDemoTask: Task<Void, Never>?
    private var reviewDemoAttempted = false
#endif
    private lazy var pendingShares = IrisPendingShares(
        containerOverride: sharedContainerOverride,
        appGroupIdentifier: AppPaths.appGroupIdentifier,
        fileManager: fileManager
    )
    private var pendingShareReadTask: Task<Void, Never>?
    private var pendingShareRescanRequested = false
    private var consumedPendingShareIDs = Set<String>()
    @Published private var pendingShareSendTask: Task<Void, Never>?
    var isSendingPendingShare: Bool { pendingShareSendTask != nil }
    var multiRecipientUploadStartTimeout: TimeInterval = 5
    var multiRecipientUploadFinishTimeout: TimeInterval = 180
    private let outgoingAttachmentTracker = IrisOutgoingAttachmentTracker()
    private var pendingUploadCleanupPaths: [String] = []
    private var pendingDirectFileCleanupPaths: [String] = []
    private var multiRecipientProtectedPaths = Set<String>()
    private var stateChangeWaiters: [UUID: () -> Void] = [:]
    private var clientDebugLog: [ClientDebugLogEntry] = []
    private var lastRevApplied: UInt64
    private var reconciliationGeneration: UInt64 = 0
    private var pendingNavigationOverride: PendingNavigationOverride?
    private var backgroundSuspendPrepared = false
#if os(iOS)
    var beginSuspendBackgroundTask: (IrisStartupRestoreCancellation) -> IrisSuspendBackgroundTask = {
        IrisSuspendBackgroundTask(startupCancellation: $0)
    }
#endif
    private let startupLifecycle: IrisStartupLifecycle
    private var storedAccountBundle: StoredAccountBundle?
    // Startup updates can arrive before the credential lookup task runs.
    private var persistedRestoreInFlight = true
    private var deferredSecretStoreRestore = false
    private var recoveringFailedCoreForDeferredRestore = false
#if os(iOS)
    private var protectedDataObserver: NSObjectProtocol?
    private var callPushSuspendFallbackTask: Task<Void, Never>?
#endif
    private var automaticRevocationLogoutInFlight = false
    private var localResetInFlight = false
    private var pendingChatLinkAction: AppAction?
    // UI-test escape hatch: when IRIS_UI_TEST_SEED_PEER + IRIS_UI_TEST_SEED_COUNT
    // are set, AppManager auto-creates a chat with that peer once the account
    // is ready, then dispatches `count` outgoing messages back-to-back. Lets
    // tests build a long-chat scenario in milliseconds instead of paying the
    // ~15s/message tax of XCUITest's typeText loop.
    private struct PendingTestSeed {
        let peer: String
        let count: Int
        let daySplitIndex: Int?
    }
    private var pendingTestSeed: PendingTestSeed?
    private var seedTestMessagesDispatched = false
    private var pendingTestSeedCreateAttempts = 0
    private var pendingTestSeedRetryTask: Task<Void, Never>?
    private var uiTestSeedCount: Int?
    private var uiTestSeedDaySplitIndex: Int?
#if os(iOS) || os(macOS)
    private let screenshotFixture: ScreenshotFixture?
    private let screenshotFixtureReferenceDate: Date
    private let screenshotFixtureShowsNearbyTransportPeers: Bool
#endif
    private lazy var reconciler = UpdateBridge(owner: self, generation: reconciliationGeneration)
    init(
        rust: RustAppClient? = nil,
        secretStore: AccountSecretStore? = nil,
        pendingDeviceLinkSecretStore: PendingDeviceLinkSecretStore? = nil,
        desktopNotifications: DesktopNotificationPosting? = nil,
        dataDir: URL? = nil,
        fileManager: FileManager = .default,
        environment: [String: String] = ProcessInfo.processInfo.environment,
        appVersion: String = AppPaths.appVersion(),
        rustFactory: (() -> RustAppClient)? = nil,
        pushNotificationResolver: MobilePushNotificationResolver = MobilePushNotificationResolver(),
        startupActivityFactory: (() -> IrisStartupBackgroundActivity)? = nil,
        startupLifecycle: IrisStartupLifecycle? = nil
    ) {
        let startupActivity = startupActivityFactory?() ?? IrisStartupBackgroundActivity.live()
        self.startupLifecycle = startupLifecycle ?? IrisStartupLifecycle()
        self.interactionTimingController = IrisInteractionTimingController(environment: environment)
        self.fileManager = fileManager
        self.pushNotificationResolver = pushNotificationResolver
        self.sharedContainerOverride = environment["IRIS_SHARE_CONTAINER_DIR"]
            .flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0, isDirectory: true) }
        let resolvedDataDir = dataDir ?? AppPaths.dataDir(fileManager: fileManager, environment: environment)
        self.attachmentCache = IrisAttachmentCache(dataDir: resolvedDataDir, fileManager: fileManager)
        let resolvedSecretStore = secretStore ?? AppPaths.secretStore(
            dataDir: resolvedDataDir,
            fileManager: fileManager,
            environment: environment
        )
        let resolvedPendingDeviceLinkSecretStore = pendingDeviceLinkSecretStore
            ?? AppPaths.pendingDeviceLinkSecretStore(
                dataDir: resolvedDataDir,
                fileManager: fileManager,
                environment: environment
            )

        if environment["IRIS_UI_TEST_RESET"] == "1" {
            resolvedSecretStore.clear()
            resolvedPendingDeviceLinkSecretStore.clear()
            try? fileManager.removeItem(at: resolvedDataDir)
            UserDefaults.standard.removeObject(forKey: irisTermsAcceptedDefaultsKey)
        }
        if let peer = environment["IRIS_UI_TEST_SEED_PEER"]?.trimmingCharacters(in: .whitespacesAndNewlines),
           !peer.isEmpty,
           let count = environment["IRIS_UI_TEST_SEED_COUNT"].flatMap(Int.init),
           count > 0 {
            let daySplitIndex = environment["IRIS_UI_TEST_SEED_DAY_SPLIT_INDEX"].flatMap(Int.init)
            self.uiTestSeedCount = count
            self.uiTestSeedDaySplitIndex = daySplitIndex
            self.pendingTestSeed = PendingTestSeed(peer: peer, count: count, daySplitIndex: daySplitIndex)
        }
#if os(iOS) || os(macOS)
        self.screenshotFixture = ScreenshotFixture.configured(environment: environment)
        self.screenshotFixtureReferenceDate = Date()
        self.screenshotFixtureShowsNearbyTransportPeers =
            environment["IRIS_UI_TEST_NEARBY_TAPPABLE_FIRST_PEER_HEX"] != nil
#endif
        try? fileManager.createDirectory(at: resolvedDataDir, withIntermediateDirectories: true)
        AppPaths.prepareDataDirForBackgroundNotificationReads(resolvedDataDir, fileManager: fileManager)
#if os(iOS) && targetEnvironment(simulator)
        if let runId = environment["IRIS_UI_TEST_RUN_ID"]?.trimmingCharacters(in: .whitespacesAndNewlines),
           !runId.isEmpty,
           environment["IRIS_UI_TEST_DATA_DIR"] == nil,
           let shared = fileManager.containerURL(forSecurityApplicationGroupIdentifier: AppPaths.appGroupIdentifier) {
            try? Data(runId.utf8).write(
                to: shared.appendingPathComponent("ui-test-active-run-id.txt"),
                options: .atomic
            )
        }
#endif

        LaunchRecoveryDefaults.clear(userDefaults: .standard)
        let resolvedRustFactory: () -> RustAppClient
        if let rustFactory {
            resolvedRustFactory = rustFactory
        } else if let rust {
            resolvedRustFactory = { rust }
        } else {
            resolvedRustFactory = {
                LiveRustAppClient(dataDir: resolvedDataDir.path, appVersion: appVersion)
            }
        }
        let resolvedRust = rust ?? resolvedRustFactory()
        // Re-apply after Rust creates core.sqlite3/-wal/-shm so newly initialized
        // databases inherit background-readable protection before first suspend.
        AppPaths.prepareDataDirForBackgroundNotificationReads(resolvedDataDir, fileManager: fileManager)
        startupActivity.bindStartupRestore(to: resolvedRust)
        var initialState = resolvedRust.state()

        self.rust = resolvedRust
        self.makeRustClient = resolvedRustFactory
        self.secretStore = resolvedSecretStore
        self.pendingDeviceLinkSecretStore = resolvedPendingDeviceLinkSecretStore
#if os(iOS)
        self.isUiTestRun = AppPaths.testRunId(environment: environment) != nil
        self.desktopNotifications = desktopNotifications ?? NoopDesktopNotificationPoster()
#else
        self.desktopNotifications = desktopNotifications ?? SystemDesktopNotificationPoster(environment: environment)
#endif
        self.dataDir = resolvedDataDir
#if os(iOS)
        self.isReviewDemo = IosReviewDemo.isEnabled(in: resolvedDataDir)
        if IosReviewDemo.needsPreparation(in: resolvedDataDir), let live = resolvedRust as? LiveRustAppClient {
            _ = live.beginReviewDemoLink()
        }
#endif
#if os(macOS)
        self.currentAppVersion = appVersion
        self.updates = DesktopUpdateController(stateDir: resolvedDataDir)
#endif
        self.state = initialState
        self.lastRevApplied = initialState.rev
        if startupActivity.initiallyBackgrounded {
            appSceneIsActive = false
            appIsBackgrounded = true
        }
        syncDebugLogging(initialState.preferences.debugLoggingEnabled)
        let initialChat = initialState.currentChat
        syncChatPageScope(to: &initialState)
        if let initialChat, activeChatSnapshotID(in: initialState) == initialChat.chatId {
            let messages = chatHistory.replaceRecent(
                initialChat.messages, in: initialState.currentChat?.messages ?? []
            )
            initialState.currentChat?.messages = messages
        }
        self.state = initialState
        resolvedRust.listenForUpdates(reconciler: reconciler)
        if !initialState.busy.uploadingAttachment && !initialState.busy.sendingMessage {
            let startupStaging = IrisAttachmentStaging(
                dataDir: resolvedDataDir,
                fileManager: fileManager,
                tracker: outgoingAttachmentTracker
            )
            Task.detached(priority: .utility) {
                startupStaging.sweepOrphanedFiles()
            }
        }
        profiles.bind(resolvedRust)
        profiles.apply(initialState)
        let initialDeviceRevoked = initialState.account?.authorizationState == .revoked
        if !initialDeviceRevoked {
            syncCurrentDeviceLabelsIfNeeded(state: initialState)
        }
        if !initialDeviceRevoked, AppPaths.testRunId(environment: environment) == nil {
            syncStartupAtLoginPreference(initialState.preferences.startupAtLoginEnabled)
        }
#if os(iOS)
        syncShareSuggestionsIfNeeded()
#endif
#if os(iOS)
        calls.onBackgroundPushRecoveryEnded = { [weak self] in
            guard let self, self.appIsBackgrounded, self.state.call == nil else { return }
            self.appBackgrounded()
        }
        registerPendingShareObserver()
        if canProcessPendingShareNow {
            processPendingShareFilesIfNeeded()
        }
        protectedDataObserver = NotificationCenter.default.addObserver(
            forName: UIApplication.protectedDataDidBecomeAvailableNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.retryDeferredSecretStoreRestoreIfNeeded()
            }
        }
#endif

#if os(iOS) || os(macOS)
        if initialState.preferences.nearbyEnabled && initialState.preferences.nearbyBluetoothEnabled {
            resolvedRust.setFipsBleEnabled(
                initialState.account != nil,
                nearbyLanEnabled: initialState.preferences.nearbyLanEnabled
            )
            nearbyIris.setFipsBluetoothVisible(initialState.account != nil)
        }
        if initialState.preferences.nearbyEnabled && initialState.preferences.nearbyLanEnabled {
            nearbyIris.setFipsLanVisible(initialState.account != nil)
        }
#endif

        let shouldRestoreSession = !logoutIfCurrentDeviceRevoked(initialState)
        Task { [weak self] in
            guard let self else {
                startupActivity.finish()
                return
            }
            await self.completeStartup(startupActivity, restoreSession: shouldRestoreSession)
        }
        // A slow native restore is still a signed-in account being loaded.
        // Only its result (or missing secure inputs / dispatch failure) may
        // settle bootstrap; elapsed time must never expose a false login screen.

#if os(iOS) || os(macOS)
#if DEBUG
        if environment["IRIS_NEARBY_AUTOSTART"] == "1" {
            setNearbyBluetoothTransportVisible(true)
        }
#endif
#endif
#if os(iOS) || os(macOS)
        if let fixture = screenshotFixture {
            // Env-only escape hatch: makes the first fixture nearby
            // peer tappable for the e2e test that exercises
            // tap-peer → chat navigation. Unset for the regular
            // screenshot path so the modal still renders with every
            // peer disabled.
            let firstPeerOwnerHex = ProcessInfo.processInfo
                .environment["IRIS_UI_TEST_NEARBY_TAPPABLE_FIRST_PEER_HEX"]
            nearbyIris.applyScreenshotFixturePeers(
                peers: fixture.nearbyPeerSnapshots(firstPeerOwnerHex: firstPeerOwnerHex),
                bluetoothPeerIDs: fixture.nearbyBluetoothPeerIDs(),
                lanPeerIDs: fixture.nearbyLanPeerIDs()
            )
        }
#endif
        if pendingTestSeed != nil {
            schedulePendingTestSeedRetry()
        }
#if DEBUG && os(iOS)
        captureReceiveDiagnosticsIfRequested(manager: self, dataDir: resolvedDataDir, environment: environment)
#endif
#if os(macOS) && DEBUG
        if screenshotFixture != nil,
           AppPaths.testRunId(environment: environment) != nil,
           environment["IRIS_UI_TEST_SCREENSHOT_OUTPUT"] != nil {
            Task { @MainActor [weak self] in
                for _ in 0..<600 {
                    guard let self else { return }
                    if self.state.account != nil, !self.bootstrapInFlight {
                        self.dispatch(.openChat(chatId: "fx-chat-1"))
                        return
                    }
                    try? await Task.sleep(nanoseconds: 50_000_000)
                }
                NSLog("Marketing screenshot timed out waiting for isolated fixture window")
            }
        }
#endif
    }

    var activeScreen: Screen {
        state.router.screenStack.last ?? state.router.defaultScreen
    }

    var canNavigateBack: Bool {
        !state.router.screenStack.isEmpty
    }

    func isUserBlocked(_ userId: String) -> Bool {
        let normalized = Self.normalizedBlockedUserId(userId)
        guard !normalized.isEmpty else { return false }
        return state.preferences.blockedOwnerPubkeys.contains(normalized)
    }

    func setUserBlocked(_ userId: String, blocked: Bool) {
        let normalized = Self.normalizedBlockedUserId(userId)
        guard !normalized.isEmpty else { return }
        // Block list lives in the Rust core now (Signal-style): a
        // single source of truth that also drives the nostr + push
        // subscription filters and the local-ingest guard. The UI
        // toast still fires here so the user sees immediate feedback
        // before the state round-trip lands.
        if blocked, calls.call?.chatId == normalized { calls.end() }
        dispatch(.setUserBlocked(ownerPubkeyHex: normalized, blocked: blocked))
        showToast(blocked ? "User blocked" : "User unblocked")
    }

    func navigateBack() {
        let currentStack = state.router.screenStack
        guard !currentStack.isEmpty else {
            return
        }
        let nextStack = Array(currentStack.dropLast())
        navigateOptimistically(
            to: nextStack,
            action: .updateScreenStack(stack: nextStack),
            showsToastOnFailure: false
        )
    }

#if os(iOS)
    /// Deep-link from anywhere in the iOS UI to the Messaging page in
    /// the settings modal. Implemented via NotificationCenter so the
    /// originating view doesn't need to thread a binding to
    /// `IrisRoot`'s `showingSettingsSheet`.
    func openMessagingSettings() {
        NotificationCenter.default.post(
            name: irisOpenSettingsNotification,
            object: nil,
            userInfo: ["focus": SettingsFocusSection.messaging]
        )
    }
#endif

    func acceptDirectFiles(chatId: String, transferId: String, destination: DirectFileDestination) {
        do { try rust.acceptDirectFiles(chatId: chatId, transferId: transferId, destination: destination) }
        catch { showToast("Couldn’t receive files") }
    }

    func dispatch(_ action: AppAction) {
        if shouldBlockOutgoingAction(action) {
            if case .startCall = action { calls.startFailed() }
            showToast("User is blocked")
            return
        }
        recordInteractionAction(action)
#if os(iOS) || os(macOS)
        if interceptScreenshotFixtureAction(action) {
            return
        }
#endif
        if handleOptimisticNavigation(action) {
            return
        }
        dispatchToRust(action)
    }

#if os(iOS) || os(macOS)
    /// Routes UI taps that target a fixture chat (or write to one) past the
    /// Rust core, which has no record of these synthetic chats and would
    /// surface a dispatch-failed toast. The screen stack is still updated
    /// locally so navigation works in screenshot mode.
    private func interceptScreenshotFixtureAction(_ action: AppAction) -> Bool {
        guard let fixture = screenshotFixture else { return false }
        switch action {
        case .openChat(let chatId):
            let trimmed = chatId.trimmingCharacters(in: .whitespacesAndNewlines)
            guard fixture.chatIsFixture(trimmed) else { return false }
            pendingNavigationOverride = nil
            applyLocalScreenStack([.chat(chatId: trimmed)])
            state = fixture.applyTo(
                state: state,
                referenceDate: screenshotFixtureReferenceDate,
                showNearbyTransportPeers: screenshotFixtureShowsNearbyTransportPeers
            )
#if os(macOS) && DEBUG
            // Capture only a native window hosting this isolated fixture state.
            // WindowServer supplies the rounded alpha mask and window shadow.
            let environment = ProcessInfo.processInfo.environment
            if AppPaths.testRunId(environment: environment) != nil,
               let path = environment["IRIS_UI_TEST_SCREENSHOT_OUTPUT"] {
                let captureWindow = NSWindow(
                    contentRect: NSRect(x: 0, y: 0, width: 980, height: 700),
                    styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
                    backing: .buffered, defer: false
                )
                captureWindow.title = "Iris Chat"
                captureWindow.appearance = NSAppearance(named: .darkAqua)
                captureWindow.isReleasedWhenClosed = false
                captureWindow.contentView = NSHostingView(
                    rootView: RootView(manager: self).frame(minWidth: 980, minHeight: 640)
                )
                captureWindow.setFrameOrigin(NSPoint(x: -10000, y: -10000))
                captureWindow.orderFront(nil)
                captureWindow.displayIfNeeded()
                let windowID = captureWindow.windowNumber
                DispatchQueue.global().asyncAfter(deadline: .now() + 2) {
                    let capture = Process()
                    capture.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
                    capture.arguments = ["-x", "-l", String(windowID), "-t", "png", path]
                    do {
                        try capture.run()
                        capture.waitUntilExit()
                        NSLog("Marketing window capture exited %d", capture.terminationStatus)
                    } catch {
                        NSLog("Marketing window capture failed: %@", String(describing: error))
                    }
                    DispatchQueue.main.async {
                        captureWindow.close()
                    }
                }
            }
#endif
            return true
        case .pushScreen(.directChatInfo(let chatId)):
            guard fixture.chatIsFixture(chatId) else { return false }
            pendingNavigationOverride = nil
            var stack = state.router.screenStack
            let profile = Screen.directChatInfo(chatId: chatId)
            if stack.last != profile { stack.append(profile) }
            applyLocalScreenStack(stack)
            state = fixture.applyTo(
                state: state,
                referenceDate: screenshotFixtureReferenceDate,
                showNearbyTransportPeers: screenshotFixtureShowsNearbyTransportPeers
            )
            return true
        case .sendMessage(let chatId, _),
             .sendDisappearingMessage(let chatId, _, _),
             .sendAttachment(let chatId, _, _, _),
             .sendAttachments(let chatId, _, _),
             .sendTyping(let chatId),
             .stopTyping(let chatId),
             .deleteChat(let chatId),
             .setChatMuted(let chatId, _),
             .setChatMuteUntil(let chatId, _),
             .setChatPinned(let chatId, _),
             .setChatUnread(let chatId, _),
             .setChatMessageTtl(let chatId, _),
             .setContactNickname(let chatId, _),
             .setContactDetails(let chatId, _, _),
             .setChatDraft(let chatId, _),
             .setMessageRequestAccepted(let chatId),
             .toggleReaction(let chatId, _, _),
             .markMessagesSeen(let chatId, _),
             .sendReceipt(let chatId, _, _):
            return fixture.chatIsFixture(chatId)
        default:
            return false
        }
    }
#endif

    func mutualGroups(ownerInput: String) async -> [ChatThreadSnapshot] {
        await profileReadRunner.mutualGroups(ownerInput: ownerInput)
    }

    private static func normalizedBlockedUserId(_ input: String) -> String {
        let trimmed = input.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return "" }
        let hex = peerInputToHex(input: trimmed)
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
        if !hex.isEmpty {
            return hex
        }
        return normalizePeerInput(input: trimmed)
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased()
    }

    private func handleOptimisticNavigation(_ action: AppAction) -> Bool {
        switch action {
        case .createChat(let peerInput):
            let chatId = peerInputToHex(input: peerInput)
            guard state.account != nil, !chatId.isEmpty else { return false }
            navigateOptimistically(to: [.chat(chatId: chatId)], action: action)
            return true
        case .navigateBack:
            navigateBack()
            return true
        case .openChat(let chatId):
            let trimmed = chatId.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { return true }
            navigateOptimistically(
                to: [.chat(chatId: trimmed)],
                action: .openChat(chatId: trimmed)
            )
            return true
        case .pushScreen(let screen):
            guard let stack = optimisticPushScreenStack(
                hasAccount: state.account != nil,
                screenStack: state.router.screenStack,
                screen: screen
            ) else {
                dispatchToRust(action)
                return true
            }
            navigateOptimistically(to: stack, action: action)
            return true
        case .updateScreenStack(let stack):
            navigateOptimistically(
                to: stack,
                action: action,
                showsToastOnFailure: false
            )
            return true
        default:
            return false
        }
    }

    private func navigateOptimistically(
        to stack: [Screen],
        action: AppAction,
        showsToastOnFailure: Bool = true
    ) {
        pendingNavigationOverride = PendingNavigationOverride(
            stack: stack,
            expiresAt: Date().addingTimeInterval(Self.navigationOverrideTTL)
        )
        applyLocalScreenStack(stack)
        appendClientDebugLog(
            category: "navigation.optimistic",
            detail: "\(actionLogName(action)) stack=\(stack)"
        )
        loadInitialChatPageForActiveChat(in: stack)
        dispatchOptimisticNavigationToRust(
            action,
            showsToastOnFailure: showsToastOnFailure
        )
    }

    /// Open a chat and queue a scroll-to-message hop on first paint.
    /// Used by the search result rows so tapping a message hit lands
    /// the chat at that bubble instead of the bottom of the
    /// timeline.
    func openChatAtMessage(chatId: String, messageId: String) {
        let trimmedChat = chatId.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedMessage = messageId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedChat.isEmpty, !trimmedMessage.isEmpty else { return }
        pendingScrollMessageId = trimmedMessage
        dispatch(.openChat(chatId: trimmedChat))
        loadChatAroundMessage(chatId: trimmedChat, messageId: trimmedMessage)
    }

    /// Existing replies identify a message by its quoted text and author label.
    /// Scan local history one page at a time. Only the matching page enters the timeline.
    func revealQuotedMessage(_ quote: ReplyPreview, before replyID: String, in chatID: String) async -> Bool {
        guard !Task.isCancelled, activeChatID(in: state) == chatID,
              let current = state.currentChat, current.chatId == chatID,
              let index = current.messages.firstIndex(where: { $0.id == replyID }) else { return false }
        var lookup = ReplyQuoteLookup(quote: quote)
        if let id = lookup.match(in: current.messages[..<index]) {
            pendingScrollMessageId = id
            return true
        }

        let generation = chatPageGeneration
        let coreGeneration = reconciliationGeneration
        let runner = ChatPageLoadRunner(rust: rust)
        let size = Self.chatPageSize
        // Start directly before the reply. Previously opened search results can
        // leave gaps between the displayed messages even within one chat.
        var cursor = replyID
        var fallbackPage: CurrentChatSnapshot?
        while !Task.isCancelled {
            let before = cursor
            let page: CurrentChatSnapshot? = await withCheckedContinuation { continuation in
                Self.chatPageQueue.async {
                    continuation.resume(returning: runner.before(chatId: chatID, beforeMessageId: before, limit: size))
                }
            }
            guard !Task.isCancelled, generation == chatPageGeneration,
                  coreGeneration == reconciliationGeneration else { return false }
            guard let page, page.chatId == chatID else { break }
            let exact = lookup.match(in: page.messages[...])
            if let fallback = lookup.uniqueSnippetID, page.messages.contains(where: { $0.id == fallback }) {
                fallbackPage = page
            }
            let atStart = page.messages.isEmpty
            if let id = exact ?? (atStart ? lookup.uniqueSnippetID : nil) {
                if let matchPage = exact == nil ? fallbackPage : page {
                    mergeCurrentChatSnapshot(matchPage)
                }
                guard state.currentChat?.messages.contains(where: { $0.id == id }) == true else { break }
                pendingScrollMessageId = id
                return true
            }
            guard let first = page.messages.first, first.id != before else { break }
            cursor = first.id
        }
        if !Task.isCancelled { showToast("Original message unavailable") }
        return false
    }

    /// ChatScreen calls this after it's actually scrolled the
    /// timeline to the target — clears the one-shot so navigating
    /// away and back doesn't re-scroll to the same hit.
    func consumePendingScrollMessage() {
        if pendingScrollMessageId != nil {
            pendingScrollMessageId = nil
        }
    }

    /// Run a grouped contacts / groups / messages search against the
    /// Rust core. Database reads can wait behind writes during chat setup,
    /// so keep them off the rendering thread and the chat-page queue.
    func search(_ query: String, scopeChatId: String? = nil, limit: UInt32 = 50) async -> SearchResultSnapshot {
        let runner = ChatPageLoadRunner(rust: rust)
        let result: SearchResultSnapshot = await withCheckedContinuation { continuation in
            Self.searchQueue.async {
                continuation.resume(returning: runner.search(query: query, scopeChatId: scopeChatId, limit: limit))
            }
        }
        return result
    }

    private func loadInitialChatPageForActiveChat(in stack: [Screen]) {
        let chatId: String?
        switch stack.last {
        case .chat(let value), .directChatInfo(let value):
            chatId = value
        default:
            chatId = nil
        }
        guard let chatId else { return }
        loadInitialChatPage(chatId: chatId)
    }

    private func loadInitialChatPage(chatId: String) {
        let trimmedChat = chatId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !localResetInFlight, !trimmedChat.isEmpty, !initialChatPageLoads.contains(trimmedChat) else {
            return
        }
        initialChatPageLoads.insert(trimmedChat)
        let generation = chatPageGeneration
        let coreGeneration = reconciliationGeneration
        let runner = ChatPageLoadRunner(rust: rust)
        let pageSize = Self.chatPageSize
        Self.chatPageQueue.async { [weak self] in
            let page = runner.latest(chatId: trimmedChat, limit: pageSize)
            Task { @MainActor [weak self] in
                guard let self, self.chatPageGeneration == generation,
                      self.reconciliationGeneration == coreGeneration,
                      self.activeChatSnapshotID(in: self.state) == trimmedChat else { return }
                self.initialChatPageLoads.remove(trimmedChat)
                guard let page else { return }
                guard self.activeChatSnapshotID(in: self.state) == page.chatId else {
                    return
                }
                var nextState = self.state
                var current = self.state.currentChat ?? page
                current.messages = self.chatHistory.replaceLatestPage(page.messages, in: current.messages)
                nextState.currentChat = current
                self.state = nextState
                self.recordInteractionState(historyLoaded: true)
                self.rememberChatSnapshot(nextState.currentChat)
            }
        }
    }

    @discardableResult
    func loadOlderMessages(chatId: String, willMerge: @escaping () -> Void = {},
                           completion: @escaping (Bool) -> Void = { _ in }) -> Bool {
        let trimmedChat = chatId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !localResetInFlight, !trimmedChat.isEmpty,
              !exhaustedOlderChatPages.contains(trimmedChat),
              activeChatID(in: state) == trimmedChat,
              let current = state.currentChat,
              current.chatId == trimmedChat,
              let firstMessage = current.messages.first else {
            return false
        }
        if olderChatPageLoads.contains(trimmedChat) {
            return true
        }
        olderChatPageLoads.insert(trimmedChat)
        let generation = chatPageGeneration
        let coreGeneration = reconciliationGeneration
        let runner = ChatPageLoadRunner(rust: rust)
        let firstMessageId = firstMessage.id
        let pageSize = Self.chatPageSize
        Self.chatPageQueue.async { [weak self] in
            let page = runner.before(
                chatId: trimmedChat,
                beforeMessageId: firstMessageId,
                limit: pageSize
            )
            Task { @MainActor [weak self] in
                guard let self, self.chatPageGeneration == generation,
                      self.reconciliationGeneration == coreGeneration,
                      self.activeChatID(in: self.state) == trimmedChat else {
                    completion(false)
                    return
                }
                self.olderChatPageLoads.remove(trimmedChat)
                if page?.messages.isEmpty != false {
                    if page?.messages.isEmpty == true {
                        self.exhaustedOlderChatPages.insert(trimmedChat)
                    }
                    completion(false)
                    return
                }
                let loadedPage = page!
                if loadedPage.messages.count < Int(pageSize) {
                    self.exhaustedOlderChatPages.insert(trimmedChat)
                }
                willMerge()
                self.mergeCurrentChatSnapshot(loadedPage)
                completion(true)
            }
        }
        return true
    }

    func loadChatAroundMessage(chatId: String, messageId: String) {
        let trimmedChat = chatId.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedMessage = messageId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !localResetInFlight, !trimmedChat.isEmpty, !trimmedMessage.isEmpty,
              activeChatID(in: state) == trimmedChat else { return }
        if state.currentChat?.chatId == trimmedChat,
           state.currentChat?.messages.contains(where: { $0.id == trimmedMessage }) == true {
            return
        }
        let key = "\(trimmedChat)\u{1f}\(trimmedMessage)"
        guard !aroundChatPageLoads.contains(key) else { return }
        aroundChatPageLoads.insert(key)
        let generation = chatPageGeneration
        let coreGeneration = reconciliationGeneration
        let runner = ChatPageLoadRunner(rust: rust)
        let beforeLimit = Self.chatAroundBeforeLimit
        let afterLimit = Self.chatAroundAfterLimit
        Self.chatPageQueue.async { [weak self] in
            let page = runner.around(
                chatId: trimmedChat,
                messageId: trimmedMessage,
                beforeLimit: beforeLimit,
                afterLimit: afterLimit
            )
            Task { @MainActor [weak self] in
                guard let self, self.chatPageGeneration == generation,
                      self.reconciliationGeneration == coreGeneration,
                      self.activeChatID(in: self.state) == trimmedChat else { return }
                self.aroundChatPageLoads.remove(key)
                if let page {
                    self.mergeCurrentChatSnapshot(page)
                }
            }
        }
    }

    func handleChatLink(_ url: URL) {
        guard let action = IrisChatLinks.action(for: url) else { return }
        pendingChatLinkAction = action
        openPendingChatLinkIfReady()
    }

    private func openPendingChatLinkIfReady() {
        guard !bootstrapInFlight, !localResetInFlight,
              state.account?.authorizationState == .authorized,
              let action = pendingChatLinkAction else { return }
        pendingChatLinkAction = nil
        dispatchToRust(action)
    }

    func handleShareURL(_ url: URL) -> Bool {
        guard url.scheme?.lowercased() == "irischat",
              url.host?.lowercased() == "share",
              let shareID = url.pathComponents.dropFirst().first,
              !shareID.isEmpty, shareID != ".", shareID != "..", !shareID.contains("/") else {
            return false
        }
        let autoSend = URLComponents(url: url, resolvingAgainstBaseURL: false)?
            .queryItems?
            .first { $0.name == "send" }?
            .value == "1"
        loadPendingShare(id: shareID, autoSend: autoSend)
        return true
    }

    func clearPendingShare() {
        pendingShareSendTask?.cancel()
        pendingShareSendTask = nil
        pendingShareReadTask?.cancel()
        pendingShareReadTask = nil
        pendingShareRescanRequested = false
        if let pendingShare {
            removePendingShareFiles(for: pendingShare)
        }
        pendingShare = nil
    }

    func startForward(text: String) {
        let trimmed = formatForwardedMessage(text: text)
        guard !trimmed.isEmpty else {
            return
        }
        clearPendingShare()
        pendingShare = PendingShare(
            id: UUID().uuidString,
            text: trimmed,
            attachments: [],
            suggestedChatId: nil,
            suggestedChatIds: nil,
            autoSend: false,
            isForward: true
        )
    }

    func sendPendingShare(to chatId: String) {
        sendPendingShare(to: [chatId])
    }

    func sendPendingShare(to chatIds: [String]) {
        guard let share = pendingShare, pendingShareSendTask == nil else {
            return
        }
        let targets = uniqueTrimmedChatIds(chatIds)
        guard !targets.isEmpty else {
            return
        }
        guard !share.attachments.isEmpty else {
            finishSendingPendingShare(share, to: targets, stagedAttachments: [])
            return
        }
        let staging = IrisAttachmentStaging(
            dataDir: dataDir,
            fileManager: fileManager,
            tracker: outgoingAttachmentTracker
        )
        let generation = reconciliationGeneration
        pendingShareSendTask = Task { [weak self] in
            do {
                let attachments = try await staging.stageAsync(shared: share.attachments)
                guard let self, !Task.isCancelled, self.reconciliationGeneration == generation,
                      self.pendingShare?.id == share.id else {
                    await Task.detached(priority: .utility) { staging.discard(attachments) }.value
                    return
                }
#if os(iOS)
                if share.shouldAutoSend && !self.canProcessPendingShareNow {
                    self.pendingShareSendTask = nil
                    await Task.detached(priority: .utility) { staging.discard(attachments) }.value
                    return
                }
#endif
                if targets.count >= 2 && !attachments.isEmpty {
                    await self.finishSendingMultiRecipientAttachments(
                        share,
                        to: targets,
                        stagedAttachments: attachments,
                        generation: generation
                    )
                    if !Task.isCancelled && self.reconciliationGeneration == generation {
                        self.pendingShareSendTask = nil
                    }
                    return
                }
                self.pendingShareSendTask = nil
                self.finishSendingPendingShare(share, to: targets, stagedAttachments: attachments)
            } catch {
                guard let self, !Task.isCancelled, self.reconciliationGeneration == generation,
                      self.pendingShare?.id == share.id else { return }
                self.pendingShareSendTask = nil
                self.showToast("Attachment could not be opened")
#if os(iOS)
                if !share.isForwarding {
                    let inbox = self.pendingShares
                    Task { await inbox.writeResult(id: share.id, ok: false, error: "Attachment could not be opened.") }
                }
#endif
                if share.shouldAutoSend {
                    self.pendingShare = share.withAutoSendDisabled()
                }
            }
        }
    }

    private enum AttachmentUploadCycleResult {
        case succeeded
        case failed(String?)
        case cancelled
    }

    @MainActor
    private final class StateChangeWaiterBox {
        var resumed = false
        var timeoutTask: Task<Void, Never>?
    }

    private func notifyStateChangeWaiters() {
        guard !stateChangeWaiters.isEmpty else { return }
        let waiters = Array(stateChangeWaiters.values)
        stateChangeWaiters.removeAll()
        for waiter in waiters {
            waiter()
        }
    }

    private func waitForStateChange(until deadline: Date) async -> Bool {
        let remaining = deadline.timeIntervalSinceNow
        guard remaining > 0, !Task.isCancelled else { return false }
        let waiterID = UUID()
        let box = StateChangeWaiterBox()
        return await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                let finish: @MainActor (Bool) -> Void = { [weak self] changed in
                    guard !box.resumed else { return }
                    box.resumed = true
                    self?.stateChangeWaiters.removeValue(forKey: waiterID)
                    box.timeoutTask?.cancel()
                    box.timeoutTask = nil
                    continuation.resume(returning: changed)
                }
                self.stateChangeWaiters[waiterID] = {
                    finish(true)
                }
                box.timeoutTask = Task { @MainActor in
                    let clamped = min(max(remaining, 0), 3600)
                    try? await Task.sleep(nanoseconds: UInt64(clamped * 1_000_000_000))
                    finish(false)
                }
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.stateChangeWaiters.removeValue(forKey: waiterID)?()
            }
        }
    }

    private func waitForAttachmentUploadCycle(
        sinceRev: UInt64,
        previousToast: String?,
        shareID: String,
        generation: UInt64
    ) async -> AttachmentUploadCycleResult {
        func isStillValid() -> Bool {
            !Task.isCancelled
                && !localResetInFlight
                && reconciliationGeneration == generation
                && pendingShare?.id == shareID
        }

        let startDeadline = Date().addingTimeInterval(multiRecipientUploadStartTimeout)
        while !state.busy.uploadingAttachment {
            guard isStillValid() else { return .cancelled }
            if state.rev > sinceRev,
               let toast = state.toast,
               !toast.isEmpty,
               toast != previousToast || state.rev > sinceRev {
                return .failed(toast)
            }
            if Date() >= startDeadline {
                return .failed("Couldn’t send right now.")
            }
            _ = await waitForStateChange(until: startDeadline)
        }

        let finishDeadline = Date().addingTimeInterval(multiRecipientUploadFinishTimeout)
        while state.busy.uploadingAttachment {
            guard isStillValid() else { return .cancelled }
            if Date() >= finishDeadline {
                return .failed("Couldn’t finish sending right now.")
            }
            _ = await waitForStateChange(until: finishDeadline)
        }

        guard isStillValid() else { return .cancelled }
        if let toast = state.toast, !toast.isEmpty {
            return .failed(toast)
        }
        return .succeeded
    }

    private func finishSendingMultiRecipientAttachments(
        _ share: PendingShare,
        to targets: [String],
        stagedAttachments: [StagedAttachment],
        generation: UInt64
    ) async {
        let stagedPaths = stagedAttachments.map(\.path)
        for path in stagedPaths {
            multiRecipientProtectedPaths.insert(path)
        }
        defer {
            for path in stagedPaths {
                multiRecipientProtectedPaths.remove(path)
            }
            if state.busy.uploadingAttachment {
                enqueuePendingUploadCleanupPaths(stagedPaths)
            } else {
                let staging = IrisAttachmentStaging(
                    dataDir: dataDir,
                    fileManager: fileManager,
                    tracker: outgoingAttachmentTracker
                )
                Task.detached(priority: .utility) {
                    staging.discard(paths: stagedPaths)
                }
            }
        }

        let outgoing = stagedAttachments.map {
            OutgoingAttachment(filePath: $0.path, filename: $0.filename)
        }
        var allSucceeded = true
        var lastFailureMessage: String?

        for chatId in targets {
            guard !Task.isCancelled,
                  !localResetInFlight,
                  reconciliationGeneration == generation,
                  pendingShare?.id == share.id else {
                return
            }
            if state.busy.uploadingAttachment {
                let priorDeadline = Date().addingTimeInterval(multiRecipientUploadFinishTimeout)
                while state.busy.uploadingAttachment {
                    guard !Task.isCancelled,
                          !localResetInFlight,
                          reconciliationGeneration == generation,
                          pendingShare?.id == share.id else {
                        return
                    }
                    if Date() >= priorDeadline {
                        allSucceeded = false
                        lastFailureMessage = lastFailureMessage ?? "Couldn’t send right now."
                        break
                    }
                    _ = await waitForStateChange(until: priorDeadline)
                }
                if state.busy.uploadingAttachment {
                    break
                }
            }
            if shouldBlockOutgoingChat(chatId: chatId) {
                allSucceeded = false
                lastFailureMessage = lastFailureMessage ?? "User is blocked"
                continue
            }
            let revBefore = state.rev
            let toastBefore = state.toast
            guard dispatchToRust(
                .sendAttachments(
                    chatId: chatId,
                    attachments: outgoing,
                    caption: share.text
                )
            ) else {
                allSucceeded = false
                lastFailureMessage = lastFailureMessage ?? "Couldn’t send right now."
                continue
            }
            switch await waitForAttachmentUploadCycle(
                sinceRev: revBefore,
                previousToast: toastBefore,
                shareID: share.id,
                generation: generation
            ) {
            case .succeeded:
                continue
            case .failed(let message):
                allSucceeded = false
                if lastFailureMessage == nil {
                    lastFailureMessage = message
                }
            case .cancelled:
                return
            }
            if state.busy.uploadingAttachment {
                break
            }
        }

        guard !Task.isCancelled,
              !localResetInFlight,
              reconciliationGeneration == generation,
              pendingShare?.id == share.id else {
            return
        }
        dispatch(.openChat(chatId: targets[0]))
        guard allSucceeded else {
            let errorMessage = lastFailureMessage ?? "Couldn’t send right now."
            showToast(errorMessage)
#if os(iOS)
            if !share.isForwarding {
                let inbox = pendingShares
                Task { await inbox.writeResult(id: share.id, ok: false, error: errorMessage) }
            }
#endif
            if share.shouldAutoSend {
                pendingShare = share.withAutoSendDisabled()
            }
            return
        }
#if os(iOS)
        if !share.isForwarding {
            let inbox = pendingShares
            Task { await inbox.writeResult(id: share.id, ok: true, error: nil) }
        }
        shareSuggestionDonor.donateSelectedChats(resolvedShareSuggestionChats(
            sharingChats.filter { targets.contains($0.chatId) }, ownChatId: state.account?.publicKeyHex
        ) { profiles[$0] })
#endif
        removePendingShareFiles(for: share)
        pendingShare = nil
    }

    private func finishSendingPendingShare(_ share: PendingShare, to targets: [String], stagedAttachments: [StagedAttachment]) {
        var dispatchedAll = true
        var dispatchedAnyAttachment = false
        for chatId in targets {
            if shouldBlockOutgoingChat(chatId: chatId) {
                dispatchedAll = false
                continue
            }
            if stagedAttachments.isEmpty {
                dispatchedAll = dispatchToRust(.sendMessage(chatId: chatId, text: share.text)) && dispatchedAll
            } else {
                let dispatched = dispatchToRust(
                    .sendAttachments(
                        chatId: chatId,
                        attachments: stagedAttachments.map {
                            OutgoingAttachment(filePath: $0.path, filename: $0.filename)
                        },
                        caption: share.text
                    )
                )
                dispatchedAnyAttachment = dispatchedAnyAttachment || dispatched
                dispatchedAll = dispatched && dispatchedAll
            }
        }
        if !dispatchedAnyAttachment && !stagedAttachments.isEmpty {
            let staging = IrisAttachmentStaging(
                dataDir: dataDir,
                fileManager: fileManager,
                tracker: outgoingAttachmentTracker
            )
            Task.detached(priority: .utility) {
                staging.discard(stagedAttachments)
            }
        }
        dispatch(.openChat(chatId: targets[0]))
        guard dispatchedAll else {
#if os(iOS)
            if !share.isForwarding {
                let inbox = pendingShares
                Task { await inbox.writeResult(id: share.id, ok: false, error: "Couldn’t send right now.") }
            }
#endif
            if share.shouldAutoSend {
                pendingShare = share.withAutoSendDisabled()
            }
            return
        }
#if os(iOS)
        if !share.isForwarding {
            let inbox = pendingShares
            Task { await inbox.writeResult(id: share.id, ok: true, error: nil) }
        }
        shareSuggestionDonor.donateSelectedChats(resolvedShareSuggestionChats(
            sharingChats.filter { targets.contains($0.chatId) }, ownChatId: state.account?.publicKeyHex
        ) { profiles[$0] })
#endif
        removePendingShareFiles(for: share)
        pendingShare = nil
    }

    private func uniqueTrimmedChatIds(_ chatIds: [String]) -> [String] {
        var seen = Set<String>()
        var result = [String]()
        for raw in chatIds {
            let chatId = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            if chatId.isEmpty || seen.contains(chatId) {
                continue
            }
            seen.insert(chatId)
            result.append(chatId)
        }
        return result
    }

    private func loadPendingShare(id: String, autoSend: Bool = false) {
        pendingShareReadTask?.cancel()
        readPendingShare(id: id, autoSend: autoSend)
    }

    private func processPendingShareFilesIfNeeded() {
        guard pendingShare == nil else {
            processPendingShareIfReady()
            return
        }
        guard pendingShareReadTask == nil else {
            pendingShareRescanRequested = true
            return
        }
        readPendingShare()
    }

    private func readPendingShare(id: String? = nil, autoSend: Bool = false) {
        let inbox = pendingShares
        let generation = reconciliationGeneration
        let consumedIDs = consumedPendingShareIDs
        pendingShareReadTask = Task { [weak self] in
            let share: PendingShare?
            if let id {
                share = try? await inbox.load(id: id)
            } else {
                share = await inbox.next(excluding: consumedIDs)
            }
            guard let self, !Task.isCancelled, generation == self.reconciliationGeneration else { return }
            self.pendingShareReadTask = nil
            let rescan = self.pendingShareRescanRequested
            self.pendingShareRescanRequested = false
            // A share URL and the extension notification can announce the same
            // file. A read already in flight must not resurrect a completed send.
            if let share, self.consumedPendingShareIDs.contains(share.id) { return }
            if let share, id != nil || self.pendingShare == nil {
                self.pendingShareSendTask?.cancel()
                self.pendingShareSendTask = nil
                self.pendingShare = share.withAutoSend(autoSend)
                self.dispatchToRust(.updateScreenStack(stack: []))
                self.processPendingShareIfReady()
            } else if id != nil {
                self.showToast("Sharing unavailable")
            } else if rescan {
                self.processPendingShareFilesIfNeeded()
            }
        }
    }

#if os(iOS)
    private var canProcessPendingShareNow: Bool {
        if appSceneIsActive { return true }
        if let call = calls.call ?? state.call, call.phase != "ended" { return true }
        return false
    }
#endif

    private func processPendingShareIfReady() {
#if os(iOS)
        // The share extension can notify a suspended app. Foregrounding opens
        // attachment storage before retrying this same inbox entry.
        guard canProcessPendingShareNow else { return }
#endif
        guard let share = pendingShare,
              share.shouldAutoSend,
              state.account?.authorizationState == .authorized else {
            return
        }
        sendPendingShare(to: share.suggestedTargetChatIds(for: state.account))
    }

    private func removePendingShareFiles(for share: PendingShare) {
        consumedPendingShareIDs.insert(share.id)
        let inbox = pendingShares
        Task { [weak self] in
            await inbox.remove(share)
            self?.processPendingShareFilesIfNeeded()
        }
    }

#if os(iOS)
    func setCallPushToken(_ token: String?) {
        callPushToken = token
        callPushRuntime.sync(state: state, ownerNsec: storedAccountBundle?.mobilePushAuthNsec, token: token)
    }

    func receiveCallPush(userInfo: [AnyHashable: Any], completion: @escaping () -> Void) {
        let payload = serializedPushPayload(userInfo: userInfo)
        let bundle = storedAccountBundle ?? secretStore.load()
        let invite = payload.flatMap { payload in
            bundle.flatMap { resolveCallPushInvite(dataDir: dataDir.path,
                deviceNsec: $0.deviceNsec, payloadJson: payload) }
        }
        // Cold first calls allow at most two seconds to retrieve their signed
        // setup message. Report promptly even when authentication is unavailable.
        calls.receivePushInvite(invite, completion: completion)
        guard let payload else { return }
        backgroundSuspendPrepared = false
        dispatchToRust(.ingestMobilePushPayload(payloadJson: payload), showsToastOnFailure: false)
        if state.preferences.nearbyEnabled && state.preferences.nearbyLanEnabled {
            nearbyIris.setFipsLanVisible(true)
        }
        if appIsBackgrounded {
            callPushSuspendFallbackTask?.cancel()
            callPushSuspendFallbackTask = Task { [weak self] in
                do { try await Task.sleep(nanoseconds: 6_000_000_000) } catch { return }
                guard let self, self.appIsBackgrounded,
                      self.state.call == nil, self.calls.call == nil else { return }
                self.callPushSuspendFallbackTask = nil
                self.appBackgrounded()
            }
        }
    }

    func receiveBackgroundPush(
        userInfo: [AnyHashable: Any],
        applicationState: UIApplication.State? = nil
    ) async -> UIBackgroundFetchResult {
        // A silent push can cold-launch without a scene/background transition.
        // Record UIKit's state so the callback still drains and pauses the core.
        if (applicationState ?? UIApplication.shared.applicationState) == .background {
            appSceneIsActive = false
            appIsBackgrounded = true
        }
        let result = await ingestBackgroundPush(userInfo: userInfo)
        if appIsBackgrounded {
            // Every push can queue new writes after an earlier suspension.
            // Keep the system fetch allowance until this push's barrier returns.
            backgroundSuspendPrepared = false
            await prepareForBackground()?.value
        }
        return result
    }

    private func ingestBackgroundPush(userInfo: [AnyHashable: Any]) async -> UIBackgroundFetchResult {
        guard let payload = serializedPushPayload(userInfo: userInfo) else { return .noData }
        let priorRevision = state.rev
        dispatchToRust(.ingestMobilePushPayload(payloadJson: payload), showsToastOnFailure: false)
        // Dispatch is queued on the core worker. Keep the background lease alive
        // while startup/ingestion applies the authenticated read state.
        for _ in 0..<100 {
            if state.rev > priorRevision && state.account != nil { break }
            try? await Task.sleep(nanoseconds: 200_000_000)
            if Task.isCancelled { break }
        }
        if let bundle = storedAccountBundle ?? secretStore.load() {
            await readNotificationCleanup.dismissRead(dataDir: dataDir.path, bundle: bundle)
        }
        return state.rev > priorRevision ? .newData : .noData
    }

    func foregroundPushPresentationOptions(
        content: UNNotificationContent
    ) async -> UNNotificationPresentationOptions {
        let userInfo = content.userInfo
        if let accountID = userInfo["iris_account_id"] as? String, accountID != currentNotificationAccountID { return [] }
        if userInfo[foregroundDecryptedPushMarkerKey] as? Bool == true {
            if let payloadJson = serializedPushPayload(content: content),
               shouldBlockPushNotification(payloadJson: payloadJson) {
                return []
            }
            return [.banner, .sound, .list]
        }
        if isGenericIrisFallback(content: content) && !hasPushEventPayload(userInfo: userInfo) {
            return []
        }
        let generation = reconciliationGeneration
        let accountID = currentNotificationAccountID
        let resolved = await resolvePushNotification(content: content)
        guard generation == reconciliationGeneration,
              accountID == currentNotificationAccountID else { return [] }
        guard let resolution = resolved else {
            return fallbackForegroundPushPresentationOptions(content: content)
        }
        guard resolution.shouldShow else {
            return []
        }
        if shouldBlockPushNotification(payloadJson: resolution.payloadJson) {
            return []
        }
        await postForegroundDecryptedPush(resolution: resolution, accountID: currentNotificationAccountID)
        return []
    }

    func foregroundPushPresentationOptions(
        userInfo: [AnyHashable: Any]
    ) async -> UNNotificationPresentationOptions {
        if let accountID = userInfo["iris_account_id"] as? String, accountID != currentNotificationAccountID { return [] }
        if userInfo[foregroundDecryptedPushMarkerKey] as? Bool == true {
            if let payloadJson = serializedPushPayload(userInfo: userInfo),
               shouldBlockPushNotification(payloadJson: payloadJson) {
                return []
            }
            return [.banner, .sound, .list]
        }
        let generation = reconciliationGeneration
        let accountID = currentNotificationAccountID
        let resolved = await resolvePushNotification(userInfo: userInfo)
        guard generation == reconciliationGeneration,
              accountID == currentNotificationAccountID else { return [] }
        guard let resolution = resolved else {
            return fallbackForegroundPushPresentationOptions(userInfo: userInfo)
        }
        guard resolution.shouldShow else {
            return []
        }
        if shouldBlockPushNotification(payloadJson: resolution.payloadJson) {
            return []
        }
        await postForegroundDecryptedPush(resolution: resolution, accountID: currentNotificationAccountID)
        return []
    }

    func shouldSuppressPushNotification(userInfo: [AnyHashable: Any]) async -> Bool {
        guard let resolution = await resolvePushNotification(userInfo: userInfo) else {
            return false
        }
        guard resolution.shouldShow else {
            return true
        }
        return shouldBlockPushNotification(payloadJson: resolution.payloadJson)
    }

    func handlePushNotificationTap(userInfo: [AnyHashable: Any]) {
        let accountID = userInfo["iris_account_id"] as? String
        guard !localResetInFlight,
              accountID == nil || accountID == currentNotificationAccountID,
              let payloadJson = serializedPushPayload(userInfo: userInfo) else { return }
        notificationTapSequence &+= 1
        let sequence = notificationTapSequence
        let generation = reconciliationGeneration
        let directChatID = chatID(fromPushPayloadJson: payloadJson)
        // Let the live core ingest immediately, including while restoring. The
        // preview reader can then find its result without blocking navigation.
        dispatchToRust(.ingestMobilePushPayload(payloadJson: payloadJson), showsToastOnFailure: false)
        if userInfo[foregroundDecryptedPushMarkerKey] as? Bool == true,
           let directChatID, !directChatID.isEmpty {
            handleNotificationTap(chatID: directChatID, accountID: accountID)
            return
        }
        Task { [weak self] in
            guard let self, generation == self.reconciliationGeneration,
                  sequence == self.notificationTapSequence else { return }
            let resolution = await self.resolvePushNotification(payloadJson: payloadJson)
            guard !self.localResetInFlight,
                  generation == self.reconciliationGeneration,
                  sequence == self.notificationTapSequence,
                  accountID == nil || accountID == self.currentNotificationAccountID else { return }
            let resolvedChatID = resolution.flatMap { chatID(fromPushPayloadJson: $0.payloadJson) }
            guard let chatID = resolvedChatID ?? directChatID, !chatID.isEmpty else { return }
            self.handleNotificationTap(chatID: chatID, accountID: accountID)
        }
    }

    private func resolvePushNotification(userInfo: [AnyHashable: Any]) async -> MobilePushNotificationResolution? {
        guard let payloadJson = serializedPushPayload(userInfo: userInfo) else { return nil }
        dispatchToRust(.ingestMobilePushPayload(payloadJson: payloadJson), showsToastOnFailure: false)
        return await resolvePushNotification(payloadJson: payloadJson)
    }

    private func resolvePushNotification(content: UNNotificationContent) async -> MobilePushNotificationResolution? {
        guard let payloadJson = serializedPushPayload(content: content) else { return nil }
        dispatchToRust(.ingestMobilePushPayload(payloadJson: payloadJson), showsToastOnFailure: false)
        return await resolvePushNotification(payloadJson: payloadJson)
    }

    private func resolvePushNotification(payloadJson: String) async -> MobilePushNotificationResolution? {
        guard !localResetInFlight else { return nil }
        let generation = reconciliationGeneration
        let accountID = currentNotificationAccountID
        let bundle = storedAccountBundle ?? secretStore.load()
        let resolution = await pushNotificationResolver.resolve(
            dataDir: dataDir.path, bundle: bundle, payloadJson: payloadJson
        )
        guard !Task.isCancelled, !localResetInFlight,
              generation == reconciliationGeneration,
              accountID == currentNotificationAccountID else { return nil }
        return resolution
    }

    private func fallbackForegroundPushPresentationOptions(
        userInfo: [AnyHashable: Any]
    ) -> UNNotificationPresentationOptions {
        isOpaqueEncryptedPush(userInfo: userInfo) ? [] : [.banner, .sound, .list]
    }

    private func fallbackForegroundPushPresentationOptions(
        content: UNNotificationContent
    ) -> UNNotificationPresentationOptions {
        isOpaqueEncryptedPush(userInfo: content.userInfo) || isGenericIrisFallback(content: content)
            ? []
            : [.banner, .sound, .list]
    }

    private func postForegroundDecryptedPush(
        resolution: MobilePushNotificationResolution, accountID: String?
    ) async {
        guard let accountID, accountID == currentNotificationAccountID else { return }
        guard !AppPaths.notificationsDisabledForAutomation(
            environment: ProcessInfo.processInfo.environment
        ) else {
            return
        }
#if targetEnvironment(simulator)
        return
#else
#if os(iOS)
        guard !isUiTestRun,
              AppPaths.testRunId(environment: ProcessInfo.processInfo.environment) == nil else {
            return
        }
#endif
        let content = UNMutableNotificationContent()
        content.title = resolution.title.isEmpty ? "Iris Chat" : resolution.title
        content.body = resolution.body
        content.sound = .default
        content.userInfo = foregroundDecryptedPushUserInfo(from: resolution.payloadJson)
        content.userInfo["iris_account_id"] = accountID
        let request = UNNotificationRequest(
            identifier: UUID().uuidString,
            content: content,
            trigger: nil
        )
        try? await UNUserNotificationCenter.current().add(request)
        if accountID != currentNotificationAccountID {
            UNUserNotificationCenter.current().removePendingNotificationRequests(withIdentifiers: [request.identifier])
            UNUserNotificationCenter.current().removeDeliveredNotifications(withIdentifiers: [request.identifier])
        }
#endif
    }

    private func isPushChatOpen(_ chatID: String) -> Bool {
        let openChatIDs = [
            currentScreenChatID,
            state.currentChat?.chatId
        ].compactMap { $0 }

        return openChatIDs.contains { openChatID in
            pushChatID(openChatID, matches: chatID)
        }
    }

    private func isPushChatMuted(_ chatID: String) -> Bool {
        state.chatList.contains { chat in
            chat.isMuted && pushChatID(chat.chatId, matches: chatID)
        }
    }

    private func isPushChatBlocked(_ chatID: String) -> Bool {
        let trimmed = chatID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !trimmed.lowercased().hasPrefix(mobilePushGroupChatPrefix) else {
            return false
        }
        return isUserBlocked(trimmed)
    }

    private func shouldBlockPushNotification(payloadJson: String) -> Bool {
        chatIDs(fromPushPayloadJson: payloadJson).contains { chatID in
            isPushChatOpen(chatID) || isPushChatMuted(chatID) || isPushChatBlocked(chatID)
        }
    }

    private var currentScreenChatID: String? {
        guard case .chat(let chatID) = activeScreen else {
            return nil
        }
        return chatID
    }

    private func pushChatID(_ openChatID: String, matches pushChatID: String) -> Bool {
        let open = openChatID.trimmingCharacters(in: .whitespacesAndNewlines)
        let push = pushChatID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !open.isEmpty, !push.isEmpty else {
            return false
        }
        if open.caseInsensitiveCompare(push) == .orderedSame {
            return true
        }
        if open.lowercased().hasPrefix(mobilePushGroupChatPrefix) {
            let openGroupID = String(open.dropFirst(mobilePushGroupChatPrefix.count))
            return openGroupID.caseInsensitiveCompare(push) == .orderedSame
        }
        if push.lowercased().hasPrefix(mobilePushGroupChatPrefix) {
            let pushGroupID = String(push.dropFirst(mobilePushGroupChatPrefix.count))
            return open.caseInsensitiveCompare(pushGroupID) == .orderedSame
        }
        return false
    }
#endif

    private var currentNotificationAccountID: String? {
        state.account?.publicKeyHex ?? secretStore.load()?.ownerPubkeyHex
    }

    func handleNotificationTap(chatID: String, accountID: String? = nil) {
        let chatID = chatID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !localResetInFlight, !chatID.isEmpty,
              let currentAccountID = currentNotificationAccountID,
              accountID == nil || accountID == currentAccountID else { return }
        pendingNotificationTarget = (chatID, currentAccountID)
        openPendingNotificationChatIfReady()
    }

    private func openPendingNotificationChatIfReady() {
        guard !localResetInFlight, state.account?.authorizationState == .authorized,
              let target = pendingNotificationTarget else { return }
        pendingNotificationTarget = nil
        guard target.accountID == state.account?.publicKeyHex else { return }
        dispatch(.openChat(chatId: target.chatID))
    }

    func setStartupAtLoginEnabled(_ enabled: Bool) {
        do {
            try PlatformStartupAtLogin.setEnabled(enabled)
            dispatchToRust(.setStartupAtLoginEnabled(enabled: enabled))
        } catch {
            showToast("Startup setting unavailable")
        }
    }

    func setNearbyBluetoothEnabled(_ enabled: Bool) {
#if os(iOS) || os(macOS)
        let canStartTransport = state.preferences.nearbyEnabled
        setNearbyBluetoothTransportVisible(enabled && canStartTransport)
        dispatchToRust(.setNearbyBluetoothEnabled(enabled: enabled))
#endif
    }

    func setNearbyLanEnabled(_ enabled: Bool) {
#if os(iOS) || os(macOS)
        let canStartTransport = state.preferences.nearbyEnabled
        nearbyIris.setFipsLanVisible(enabled && canStartTransport && state.account != nil)
        dispatchToRust(.setNearbyLanEnabled(enabled: enabled))
#endif
    }

    func setNearbyEnabled(_ enabled: Bool) {
#if os(iOS) || os(macOS)
        if !enabled {
            setNearbyBluetoothTransportVisible(false)
            nearbyIris.setFipsLanVisible(false)
        }
#endif
        dispatchToRust(.setNearbyEnabled(enabled: enabled))
    }

    deinit {
#if os(iOS)
        if let protectedDataObserver {
            NotificationCenter.default.removeObserver(protectedDataObserver)
        }
        let center = CFNotificationCenterGetDarwinNotifyCenter()
        let observer = Unmanaged.passUnretained(self).toOpaque()
        CFNotificationCenterRemoveObserver(
            center,
            observer,
            CFNotificationName(appManagerPendingShareNotificationName as CFString),
            nil
        )
        CFNotificationCenterRemoveObserver(
            center,
            observer,
            CFNotificationName(appManagerStorageUpdatedNotificationName as CFString),
            nil
        )
#endif
    }

#if os(iOS)
    private func registerPendingShareObserver() {
        let center = CFNotificationCenterGetDarwinNotifyCenter()
        let observer = Unmanaged.passUnretained(self).toOpaque()
        CFNotificationCenterAddObserver(
            center,
            observer,
            { _, observer, _, _, _ in
                guard let observer else { return }
                let manager = Unmanaged<AppManager>
                    .fromOpaque(observer)
                    .takeUnretainedValue()
                Task { @MainActor in
                    if manager.canProcessPendingShareNow {
                        manager.processPendingShareFilesIfNeeded()
                    }
                }
            },
            appManagerPendingShareNotificationName as CFString,
            nil,
            .deliverImmediately
        )
        CFNotificationCenterAddObserver(
            center,
            observer,
            { _, observer, _, _, _ in
                guard let observer else { return }
                let manager = Unmanaged<AppManager>
                    .fromOpaque(observer)
                    .takeUnretainedValue()
                Task { @MainActor in
                    if manager.canProcessPendingShareNow {
                        manager.dispatchToRust(.appForegrounded)
                    }
                }
            },
            appManagerStorageUpdatedNotificationName as CFString,
            nil,
            .deliverImmediately
        )
    }
#endif

    func appForegrounded() {
        appSceneIsActive = true
        appIsBackgrounded = false
        recordUserActivity()
        backgroundSuspendPrepared = false
#if os(iOS)
        callPushSuspendFallbackTask?.cancel()
        callPushSuspendFallbackTask = nil
#endif
        retryDeferredSecretStoreRestoreIfNeeded()
#if os(iOS)
        rust.resumeNearbyLanDiscovery()
#endif
        dispatchToRust(.appForegrounded)
#if os(macOS)
        updates.runStartupCheckIfNeeded()
#endif
#if os(iOS) || os(macOS)
        if state.preferences.nearbyEnabled,
           state.preferences.nearbyBluetoothEnabled {
            setNearbyBluetoothTransportVisible(true)
        }
        if state.preferences.nearbyEnabled,
           state.preferences.nearbyLanEnabled {
            nearbyIris.setFipsLanVisible(state.account != nil)
        }
#if os(iOS)
        iosSideEffectGate.resetMobilePush()
        syncMobilePushIfNeeded(state: state)
        processPendingShareFilesIfNeeded()
#endif
        // App activation is not a read acknowledgement. Read-state cleanup
        // dismisses only messages read here or on a linked device.
#endif
    }

#if os(iOS)
    func apnsTokenUpdated() {
        iosSideEffectGate.resetMobilePush()
        syncMobilePushIfNeeded(state: state)
    }
#endif

    func appInactive() {
        appSceneIsActive = false
    }

#if os(macOS)
    func trimMemoryForHide() {
        ChatAttachmentPreviewImageCache.removeAll()
        IrisStagedThumbnailCache.removeAll()
    }
#endif

    @discardableResult
    func appBackgrounded() -> Task<Void, Never>? {
        let enteredBackground = !appIsBackgrounded
        appSceneIsActive = false
        appIsBackgrounded = true
        if enteredBackground {
            startupLifecycle.backgrounded(nativeRestoringObserved: state.busy.restoringSession)
        }
        dispatchToRust(.appBackgrounded)
#if os(iOS)
        return prepareForBackground()
#else
        return nil
#endif
    }

#if os(iOS)
    func resumeBluetoothRestoration() {
        appSceneIsActive = false
        appIsBackgrounded = true
        dispatchToRust(.appBackgrounded)
        let allowance = beginStartupAwareBackgroundTask()
        Task { [weak self] in
            // Secure-input restore runs asynchronously. Give it a bounded launch
            // window, then flush even when iOS never creates a visible scene.
            for _ in 0..<50 {
                guard let self, self.appIsBackgrounded, self.bootstrapInFlight else { break }
                try? await Task.sleep(nanoseconds: 100_000_000)
            }
            if let self, self.appIsBackgrounded {
                await self.prepareForBackground()?.value
            }
            allowance.finish()
        }
    }

    @discardableResult
    private func prepareForBackground(force: Bool = false) -> Task<Void, Never>? {
        // CallKit + background audio keep the active local connection alive.
        // Suspending FIPS here would cut off a call when the phone locks.
        if let call = calls.call ?? state.call, call.phase != "ended" { return nil }
        guard force || !backgroundSuspendPrepared else { return nil }
        backgroundSuspendPrepared = true
        let backgroundTask = beginStartupAwareBackgroundTask()

        // CoreBluetooth owns background scanning and retained connections.
        // Each delivered callback grants a bounded core/storage wake.
        if nearbyIris.isLanVisible {
            nearbyIris.setFipsLanVisible(false)
        }
        rust.pauseNearbyLanDiscovery()

        let runner = SuspendPreparationRunner(rust: rust)
        return Task { [weak self] in
            await withCheckedContinuation { continuation in
                DispatchQueue.global(qos: .utility).async {
                    runner.prepareForSuspend()
                    continuation.resume()
                }
            }
            // Unlock can enqueue AppForegrounded before this background worker
            // reaches Rust. Resume again after the late flush when still visible.
            if let self, !self.appIsBackgrounded || (self.calls.call != nil && self.calls.call?.phase != "ended") {
                self.dispatchToRust(.appForegrounded)
            }
            backgroundTask.finish()
        }
    }

    private func beginStartupAwareBackgroundTask() -> IrisSuspendBackgroundTask {
        let cancellation = IrisStartupRestoreCancellation()
        cancellation.bind(to: rust)
        let allowance = beginSuspendBackgroundTask(cancellation)
        if appIsBackgrounded && !allowance.isActive { cancellation.expire() }
        return allowance
    }
#endif

    func recordUserActivity() {
        let now = Date()
        guard !canMarkActiveChatSeen || now.timeIntervalSince(lastUserActivityAt) >= 5 else {
            return
        }
        lastUserActivityAt = now
    }

    var canMarkActiveChatSeen: Bool {
        appSceneIsActive &&
            Date().timeIntervalSince(lastUserActivityAt) <= Self.activeChatSeenIdleLimit
    }

    var seenEligibilityToken: String {
        [
            appSceneIsActive ? "active" : "inactive",
            String(Int(lastUserActivityAt.timeIntervalSince1970))
        ].joined(separator: ":")
    }


    private func syncStartupAtLoginPreference(_ enabled: Bool) {
        guard PlatformStartupAtLogin.isSupported else {
            return
        }
        try? PlatformStartupAtLogin.setEnabled(enabled)
    }

    func createAccount(name: String) {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
#if os(iOS)
        if IosReviewDemo.matches(trimmed), state.account == nil {
            do {
                try IosReviewDemo.enable(in: dataDir)
                isReviewDemo = true
                _ = (rust as? LiveRustAppClient)?.beginReviewDemoLink()
                dispatchToRust(.createAccount(name: IosReviewDemo.profileName))
            } catch {
                showToast("Could not prepare demo profile.")
            }
            return
        }
#endif
        dispatchToRust(.createAccount(name: trimmed))
    }

#if os(iOS)
    func retryReviewDemo() {
        reviewDemoAttempted = false
        startReviewDemoIfNeeded()
    }

    private func startReviewDemoIfNeeded() {
        guard isReviewDemo, state.account != nil, !reviewDemoAttempted,
              IosReviewDemo.needsPreparation(in: dataDir),
              let live = rust as? LiveRustAppClient else { return }
        reviewDemoAttempted = true
        reviewDemoPreparing = true
        reviewDemoFailed = false
        let ffi = live.beginReviewDemoLink()
        let directory = dataDir
        let generation = reconciliationGeneration
        reviewDemoTask = Task { [weak self] in
            let preparation = Task.detached(priority: .userInitiated) {
                try await live.waitForFipsBleDisabled()
                try Task.checkCancellation()
                try await IosReviewDemo.populate(primary: ffi, directory: directory)
            }
            let result = await withTaskCancellationHandler {
                await preparation.result
            } onCancel: { preparation.cancel() }
            guard let self, generation == self.reconciliationGeneration, !Task.isCancelled else { return }
            live.endReviewDemoLink()
            self.reviewDemoPreparing = false
            if case .failure = result { self.reviewDemoFailed = true }
            self.reviewDemoTask = nil
            if self.reviewDemoFailed { self.showToast("Demo setup failed. Tap Retry.") }
        }
    }
#endif

    func updateProfileMetadata(name: String, pictureURL: String?, about: String?) {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return
        }
        let trimmedPictureURL = pictureURL?.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedAbout = about?.trimmingCharacters(in: .whitespacesAndNewlines)
        dispatchToRust(.updateProfileMetadata(
            name: trimmed,
            pictureUrl: trimmedPictureURL?.isEmpty == false ? trimmedPictureURL : nil,
            about: trimmedAbout?.isEmpty == false ? trimmedAbout : nil
        ))
    }

    func deleteProfileAndLocalData() {
        guard dispatchToRust(.deleteProfileMetadata) else {
            return
        }
        Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 1_000_000_000)
            self?.logout()
        }
    }

    func restoreSession(ownerNsec: String) {
        let trimmed = ownerNsec.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            showToast("Invalid key.")
            return
        }
        dispatchToRust(.restoreSession(ownerNsec: trimmed))
    }

    func startLinkedDevice(ownerInput: String) {
        dispatchToRust(.startLinkedDevice(ownerInput: ownerInput.trimmingCharacters(in: .whitespacesAndNewlines)))
    }

    func addAuthorizedDevice(deviceInput: String, includeMessageHistory: Bool) {
        let trimmed = deviceInput.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return
        }
        dispatchToRust(.addAuthorizedDeviceWithHistory(
            deviceInput: trimmed,
            includeMessageHistory: includeMessageHistory
        ))
    }

    func removeAuthorizedDevice(devicePubkeyHex: String) {
        let trimmed = devicePubkeyHex.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            return
        }
        dispatchToRust(.removeAuthorizedDevice(devicePubkeyHex: trimmed))
    }

    func copyToClipboard(_ value: String) {
        PlatformClipboard.setString(value)
        showToast("Copied")
    }

    func showAttachmentOpenError() {
        showToast("Attachment could not be opened")
    }

    func showSecretExportUnavailable() {
        showToast("Key unavailable")
    }

    func downloadAttachment(_ attachment: MessageAttachmentSnapshot) async -> Data? {
        let key = IrisAttachmentCache.attachmentKey(nhash: attachment.nhash, filename: attachment.filename)
        if let cached = await attachmentCache.data(for: key) {
            return cached
        }
#if os(iOS)
        if isReviewDemo, attachment.nhash == IosReviewDemo.audioHash,
           attachment.filename == IosReviewDemo.audioFilename,
           let data = await IosReviewDemo.bundledAudio() {
            _ = try? await attachmentCache.store(data, for: key)
            return data
        }
#endif
        guard !Task.isCancelled,
              let data = await downloadHashtreeBytes(nhash: attachment.nhash) else { return nil }
        _ = try? await attachmentCache.store(data, for: key)
        return data
    }

    func previewAudioAttachment(_ attachment: MessageAttachmentSnapshot) async -> Data? {
        let key = IrisAttachmentCache.attachmentKey(nhash: attachment.nhash, filename: attachment.filename)
        // Cached audio and the bundled review sample require no network permission.
        if let cached = await attachmentCache.data(for: key) { return cached }
#if os(iOS)
        if isReviewDemo, attachment.nhash == IosReviewDemo.audioHash {
            return await downloadAttachment(attachment)
        }
#endif
        guard IrisAudioDownloads.shared.allowsPreview, !Task.isCancelled else { return nil }
        let data = await IrisAudioPreviewDownloader.shared.download(nhash: attachment.nhash)
        guard let data, !Task.isCancelled else { return nil }
        _ = try? await attachmentCache.store(data, for: key)
        return data
    }

    /// Resolves an `htree://` profile picture (or any nhash) using the same
    /// disk-backed cache that chat attachments use, without making the UI
    /// executor wait on disk reads, writes, or eviction scans.
    func resolveHashtreePictureBytes(nhash: String) async -> Data? {
        let trimmed = nhash.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let key = IrisAttachmentCache.pictureKey(nhash: trimmed)
        if let data = await attachmentCache.data(for: key) {
            return data
        }
        guard !Task.isCancelled, let data = await downloadHashtreeBytes(nhash: trimmed) else {
            return nil
        }
        // Cache is best-effort; return the downloaded bytes even if storage fails.
        _ = try? await attachmentCache.store(data, for: key)
        return data
    }

    func downloadHashtreeBytes(nhash: String) async -> Data? {
        return await Task.detached(priority: .userInitiated) { () -> Data? in
            let result = downloadHashtreeAttachment(nhash: nhash)
            guard let encoded = result.dataBase64, !encoded.isEmpty else { return nil }
            return Data(base64Encoded: encoded)
        }.value
    }

    func openAttachment(_ attachment: MessageAttachmentSnapshot) async {
        guard let data = await downloadAttachment(attachment) else {
            showAttachmentOpenError()
            return
        }

        do {
            let key = IrisAttachmentCache.attachmentKey(nhash: attachment.nhash, filename: attachment.filename)
            let url = try await attachmentCache.store(data, for: key)
            guard PlatformDocumentOpener.open(url) else {
                showAttachmentOpenError()
                return
            }
        } catch {
            showAttachmentOpenError()
        }
    }

    func sendAttachments(chatId: String, attachments: [StagedAttachment], caption: String) {
        let trimmedChatId = chatId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedChatId.isEmpty, !attachments.isEmpty else {
            return
        }
        guard !shouldBlockOutgoingChat(chatId: trimmedChatId) else {
            showToast("User is blocked")
            return
        }
        dispatchToRust(
            .sendAttachments(
                chatId: trimmedChatId,
                attachments: attachments.map {
                    OutgoingAttachment(filePath: $0.path, filename: $0.filename)
                },
                caption: caption.trimmingCharacters(in: .whitespacesAndNewlines)
            )
        )
    }

    func updateGroupPicture(groupId: String, loadFile: () async -> URL?) async {
        guard let staged = await stageGroupPicture(loadFile: loadFile) else { return }
        dispatchToRust(.updateGroupPicture(
            groupId: groupId,
            filePath: staged.path,
            filename: staged.filename
        ))
    }

    func stageGroupPicture(loadFile: () async -> URL?) async -> StagedAttachment? {
        do {
            let staged = try await stageOutgoingAttachmentsAsync(convertUnsupportedPhotos: true) {
                guard let url = await loadFile() else { return [] }
                return [url]
            }
            return staged.first
        } catch is CancellationError {
            return nil
        } catch {
            showToast("Image could not be opened")
            return nil
        }
    }

    func createGroup(name: String, memberInputs: [String], picture: StagedAttachment?) {
        let trimmedName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let members = memberInputs
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        guard !trimmedName.isEmpty else {
            return
        }

        if let picture {
            dispatchToRust(.createGroupWithPicture(
                name: trimmedName,
                memberInputs: members,
                pictureFilePath: picture.path,
                pictureFilename: picture.filename
            ))
        } else {
            dispatchToRust(.createGroup(name: trimmedName, memberInputs: members))
        }
    }

    func setGroupAdmin(groupId: String, ownerPubkeyHex: String, isAdmin: Bool) {
        dispatchToRust(.setGroupAdmin(
            groupId: groupId,
            ownerPubkeyHex: ownerPubkeyHex,
            isAdmin: isAdmin
        ))
    }

    func uploadProfilePicture(loadFile: () async -> URL?) async {
        guard let staged = await stageGroupPicture(loadFile: loadFile) else { return }
        dispatchToRust(.uploadProfilePicture(filePath: staged.path))
    }

    func stageOutgoingAttachmentsAsync(
        _ sourceURLs: [URL],
        convertUnsupportedPhotos: Bool = false
    ) async throws -> [StagedAttachment] {
        try await stageOutgoingAttachmentsAsync(convertUnsupportedPhotos: convertUnsupportedPhotos) { sourceURLs }
    }

    func stageOutgoingAttachmentsAsync(
        convertUnsupportedPhotos: Bool = false,
        _ loadSourceURLs: () async -> [URL]
    ) async throws -> [StagedAttachment] {
        let generation = reconciliationGeneration
        try Task.checkCancellation()
        let sourceURLs = await loadSourceURLs()
        let files = fileManager
        var handedOffToStaging = false
        defer {
            if !handedOffToStaging {
                let urlsToClean = sourceURLs
                Task.detached(priority: .utility) {
                    irisRemoveTemporaryPickURLs(urlsToClean, fileManager: files)
                }
            }
        }
        try Task.checkCancellation()
        guard generation == reconciliationGeneration else { throw CancellationError() }
        handedOffToStaging = true
        let staged: [StagedAttachment]
        do {
            staged = try await IrisAttachmentStaging(
                dataDir: dataDir,
                fileManager: fileManager,
                tracker: outgoingAttachmentTracker
            ).stageAsync(sourceURLs, convertUnsupportedPhotos: convertUnsupportedPhotos)
        } catch {
            try Task.checkCancellation()
            guard generation == reconciliationGeneration else { throw CancellationError() }
            throw error
        }
        guard !Task.isCancelled, generation == reconciliationGeneration else {
            await discardOutgoingAttachments(staged)
            throw CancellationError()
        }
        return staged
    }

    func discardOutgoingAttachments(_ attachments: [StagedAttachment]) async {
        let staging = IrisAttachmentStaging(
            dataDir: dataDir,
            fileManager: fileManager,
            tracker: outgoingAttachmentTracker
        )
        await Task.detached(priority: .utility) { staging.discard(attachments) }.value
    }

    func supportBundleJson() -> String {
        Self.supportBundleJsonWithClientLog(
            rustJson: rust.exportSupportBundleJson(),
            clientDebugLog: supportClientDebugLog
        )
    }

    func supportBundleJsonAsync() async -> String {
        let runner = SupportBundleExportRunner(rust: rust)
        let clientLog = supportClientDebugLog
        return await withCheckedContinuation { continuation in
            Self.supportBundleQueue.async {
                let rustJson = runner.export()
                let mergedJson = Self.supportBundleJsonWithClientLog(
                    rustJson: rustJson,
                    clientDebugLog: clientLog
                )
                continuation.resume(returning: mergedJson)
            }
        }
    }

    private var supportClientDebugLog: [ClientDebugLogEntry] {
#if os(macOS)
        clientDebugLog + updates.diagnostics
#else
        clientDebugLog
#endif
    }

    func peerProfileDebug(ownerInput: String) async -> PeerProfileDebugSnapshot? {
        await profileReadRunner.peerProfileDebug(ownerInput: ownerInput)
    }

    func exportOwnerNsec() -> String? {
        secretStore.load()?.ownerNsec
    }

    func resetAppState() {
        logout()
    }

    func buildSummaryText() -> String {
        // Show the shared release tag recovered from bundle metadata and the
        // core's Git revision. A locally built core may carry its crate version
        // instead of the app release version.
        let version = AppPaths.appVersion()
        let coreSummary = buildSummary()
        if let openParen = coreSummary.lastIndex(of: "("),
           let closeParen = coreSummary.lastIndex(of: ")"),
           openParen < closeParen {
            let sha = coreSummary[coreSummary.index(after: openParen)..<closeParen]
            if !sha.isEmpty {
                return "\(version) (\(sha))"
            }
        }
        return version
    }

    func relaySetIdText() -> String {
        relaySetId()
    }

    func trustedTestBuildEnabled() -> Bool {
        isTrustedTestBuild()
    }

    func logout() {
        logout(completionNotice: nil)
    }

    private func logout(completionNotice: String?) {
        guard !localResetInFlight else { return }
        pendingChatLinkAction = nil
#if os(iOS)
        guard !reviewDemoPreparing else { showToast("Please wait for demo setup."); return }
        reviewDemoTask?.cancel()
        reviewDemoTask = nil
#endif
        // Logout ownership stays in Rust. The shell clears native secrets and local files only.
        automaticRevocationLogoutInFlight = true
        pendingShareSendTask?.cancel()
        pendingShareSendTask = nil
        // Startup snapshots can lack the account during restore. Logout is the
        // deterministic boundary for clearing deferred notification navigation.
        pendingNotificationTarget = nil
        notificationTapSequence &+= 1
        pendingShareReadTask?.cancel()
        pendingShareReadTask = nil
        pendingShareRescanRequested = false
#if os(iOS)
        callPushRuntime.unregister(state: state, ownerNsec: (storedAccountBundle ?? secretStore.load())?.mobilePushAuthNsec)
        mobilePushRuntime.unregisterStoredSubscription(state: state, ownerNsec: (storedAccountBundle ?? secretStore.load())?.mobilePushAuthNsec)
#endif
        guard secretStore.clear(), pendingDeviceLinkSecretStore.clear() else {
            automaticRevocationLogoutInFlight = false
            showToast("Could not clear secret key.")
            return
        }
        desktopNotifications.clear()
#if os(iOS)
        if !AppPaths.notificationsDisabledForAutomation(environment: ProcessInfo.processInfo.environment) {
            UNUserNotificationCenter.current().removeAllPendingNotificationRequests()
            UNUserNotificationCenter.current().removeAllDeliveredNotifications()
        }
#endif
#if os(iOS)
        isReviewDemo = false
        reviewDemoAttempted = false
        reviewDemoFailed = false
#endif
        dispatchToRust(.logout)
        storedAccountBundle = nil
        replaceRustCoreAfterLocalReset(completionNotice: completionNotice)
    }

    private func replaceRustCoreAfterLocalReset(completionNotice: String?) {
        guard !localResetInFlight else { return }
        localResetInFlight = true
        bootstrapInFlight = true
        // Invalidate old snapshots and in-flight attachment work before yielding
        // to bridge/core shutdown, not after the replacement has been created.
        reconciliationGeneration &+= 1
        notifyStateChangeWaiters()
        pendingUploadCleanupPaths.removeAll()
        pendingDirectFileCleanupPaths.removeAll()
        multiRecipientProtectedPaths.removeAll()
        outgoingAttachmentTracker.removeAll()
        callMediaDispatch.invalidate()
        let generation = reconciliationGeneration
        let previousRust = rust
        let files = LocalRustDataResetRunner(directory: dataDir, fileManager: fileManager)
        pendingNavigationOverride = nil
        olderChatPageLoads.removeAll()
        exhaustedOlderChatPages.removeAll()
        aroundChatPageLoads.removeAll()
        initialChatPageLoads.removeAll()
        chatHistory = ChatHistoryWindow()
        chatSnapshotCache.removeAll()
        chatSnapshotCacheOrder.removeAll()
        persistedRestoreInFlight = false
        deferredSecretStoreRestore = false
        recoveringFailedCoreForDeferredRestore = false
        startupLifecycle.restoreCancelled(
            backgrounded: appIsBackgrounded, nativeRestoringObserved: state.busy.restoringSession
        )
        lastSyncedDeviceLabelsKey = nil
        Task {
            await previousRust.shutdown()
            // A preview may still have an old account's database open. Drain
            // those reads before deleting its files or creating the next core.
            await pushNotificationResolver.waitUntilIdle()
            await Task.detached(priority: .userInitiated) { files.reset() }.value
            let nextRust = makeRustClient()
            AppPaths.prepareDataDirForBackgroundNotificationReads(dataDir, fileManager: fileManager)
            let nextReconciler = UpdateBridge(owner: self, generation: generation)
            reconciler = nextReconciler
            rust = nextRust
            profiles.bind(nextRust)
            profileReadRunner = ProfileReadRunner(rust: nextRust)
            nextRust.listenForUpdates(reconciler: nextReconciler)
            localResetInFlight = false
            applyFullState(nextRust.state(), force: true)
            automaticRevocationLogoutInFlight = false
            if state.account == nil, let completionNotice {
                showToast(completionNotice)
            }
        }
    }

    private func syncCurrentDeviceLabelsIfNeeded(state: AppState) {
        let currentDevice = state.deviceRoster?.devices.first(where: \.isCurrentDevice)
        let savedName = nonEmptyLabel(currentDevice?.deviceLabel)
        let deviceLabel = savedName.flatMap { ["linked device", "this device", "unnamed device"].contains($0.lowercased()) ? nil : $0 } ?? PlatformDeviceLabels.currentDeviceLabel
        let clientLabel = PlatformDeviceLabels.currentClientLabel
        let key = "\(deviceLabel)\u{1F}\(clientLabel)"
        guard key != lastSyncedDeviceLabelsKey else { return }
        lastSyncedDeviceLabelsKey = key
        if !dispatchToRust(
            .setCurrentDeviceLabels(deviceLabel: deviceLabel, clientLabel: clientLabel),
            showsToastOnFailure: false
        ) {
            lastSyncedDeviceLabelsKey = nil
        }
    }

    private func nonEmptyLabel(_ value: String?) -> String? {
        let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed?.isEmpty == false ? trimmed : nil
    }

#if os(iOS)
    private func syncShareSuggestionsIfNeeded() {
        // Direct-chat rows resolve profiles separately from chat snapshots. Use
        // that same source here, including profile-only revisions.
        let chats = resolvedShareSuggestionChats(sharingChats, ownChatId: state.account?.publicKeyHex) { profiles[$0] }
        guard iosSideEffectGate.shouldSyncShareSuggestions(chatList: chats) else {
            return
        }
        shareSuggestionsExporter.export(chats: chats, manager: self) { [weak self] avatars in
            self?.shareSuggestionDonor.syncRecentChats(chats, avatars: avatars)
        }
    }

    private func syncMobilePushIfNeeded(state: AppState) {
        guard !AppPaths.notificationsDisabledForAutomation(
            environment: ProcessInfo.processInfo.environment
        ) else {
            iosSideEffectGate.resetMobilePush()
            return
        }
        guard nonEmptyTrimmedString(state.mobilePush.ownerPubkeyHex) != nil else {
            iosSideEffectGate.resetMobilePush()
            return
        }
        let ownerNsec = storedAccountBundle?.mobilePushAuthNsec
        callPushRuntime.sync(state: state, ownerNsec: ownerNsec, token: callPushToken)
        guard iosSideEffectGate.shouldSyncMobilePush(state: state, ownerNsec: ownerNsec) else {
            return
        }
        mobilePushRuntime.sync(state: state, ownerNsec: ownerNsec)
    }

    private func syncIosStateSideEffects(for state: AppState) {
        syncShareSuggestionsIfNeeded()
        syncMobilePushIfNeeded(state: state)
        if let bundle = storedAccountBundle {
            readNotificationCleanup.schedule(dataDir: dataDir.path, bundle: bundle)
        }
    }
#endif

    func apply(update: AppUpdate, generation: UInt64) {
        guard generation == reconciliationGeneration else {
            return
        }
        switch update {
        case .callMedia(let id, let kind, let sequence, let timestamp, let key, let data):
            calls.receiveMedia(callID: id, kind: kind, sequence: sequence, timestampUs: timestamp, keyFrame: key, data: Data(data))
        case .groupCallMedia:
            break
        case .persistAccountBundle(_, let ownerNsec, let ownerPubkeyHex, let deviceNsec):
            // Secure persistence is a shell side effect and must be applied even if snapshot revs race.
            let bundle = StoredAccountBundle(
                ownerNsec: ownerNsec,
                ownerPubkeyHex: ownerPubkeyHex,
                deviceNsec: deviceNsec
            )
            let saved = secretStore.saveResult(bundle)
            storedAccountBundle = bundle
            if saved {
                pendingDeviceLinkSecretStore.clear()
            } else {
                appendClientDebugLog(category: "session.secret_store", detail: "persist_bundle_failed")
                showToast("Could not save sign-in credentials on this device.")
            }
#if os(iOS)
            syncMobilePushIfNeeded(state: state)
#endif
        case .persistPendingDeviceLink(let deviceNsec, let approvalBootstrapJson):
            let saved = pendingDeviceLinkSecretStore.savePendingDeviceLinkResult(StoredPendingDeviceLink(
                deviceNsec: deviceNsec,
                approvalBootstrapJson: approvalBootstrapJson
            ))
            if !saved {
                appendClientDebugLog(category: "session.secret_store", detail: "persist_pending_link_failed")
            }
        case .clearPendingDeviceLink:
            pendingDeviceLinkSecretStore.clear()
        case .signerLoginSignEvent(let requestId, _, _):
            dispatch(.cancelSignerLogin(requestId: requestId))
        case .nearbyPublishedEvent(let eventID, let kind, let createdAtSecs, let eventJson):
            _ = eventID
            _ = kind
            _ = createdAtSecs
            _ = eventJson
        case .nearbyPeersChanged(let snapshot, let bluetoothPeerIds, let lanPeerIds):
#if os(iOS) || os(macOS)
            guard screenshotFixture == nil else {
                return
            }
#endif
            nearbyIris.applyFipsPeerSnapshot(
                snapshot,
                bluetoothPeerIds: bluetoothPeerIds,
                lanPeerIds: lanPeerIds
            )
        case .nearbyLanAdvertisementChanged(let advertisement):
            rust.updateNearbyLanAdvertisement(advertisement)
        case .fullState(let nextState):
            applyFullState(nextState)
        }
    }

    private func applyFullState(_ nextState: AppState, force: Bool = false) {
        // Rust owns authoritative state. The shell only accepts the newest full snapshot,
        // except after a local reset where a freshly-bound core legitimately starts at rev 0.
        guard force || nextState.rev > lastRevApplied else {
            return
        }
        let oldState = state
        let visibilityChanged = oldState.messageVisibilityRevision != nextState.messageVisibilityRevision
        if oldState.account?.publicKeyHex != nextState.account?.publicKeyHex || visibilityChanged {
            pendingNavigationOverride = nil
            chatSnapshotCache.removeAll()
            chatSnapshotCacheOrder.removeAll()
        }
        var reconciledState = stateByReconcilingPendingNavigation(nextState)
        syncChatPageScope(to: &reconciledState, force: visibilityChanged)
        if let rawChat = nextState.currentChat,
           activeChatSnapshotID(in: reconciledState) == rawChat.chatId,
           reconciledState.currentChat?.chatId == rawChat.chatId {
            var chat = rawChat
            chat.messages = chatHistory.replaceRecent(
                rawChat.messages, in: !visibilityChanged && oldState.currentChat?.chatId == rawChat.chatId
                    ? oldState.currentChat!.messages : []
            )
            reconciledState.currentChat = chat
        }
#if os(iOS)
        reconciledState = stateByApplyingUiTestSeedDaySplit(reconciledState)
#endif
        reconciledState = stateByApplyingScreenshotFixture(reconciledState)
        lastRevApplied = nextState.rev
        syncDebugLogging(reconciledState.preferences.debugLoggingEnabled)
        state = reconciledState
        if oldState.busy.uploadingAttachment && !reconciledState.busy.uploadingAttachment {
            cleanupCompletedOutgoingAttachments(from: &pendingUploadCleanupPaths)
        }
        if oldState.busy.sendingMessage && !reconciledState.busy.sendingMessage {
            cleanupCompletedOutgoingAttachments(from: &pendingDirectFileCleanupPaths)
        }
        if nextState.currentChat?.chatId == reconciledState.currentChat?.chatId {
            recordInteractionState(historyLoaded: true)
        }
        calls.update(reconciledState.call,
                     preferences: reconciledState.account == nil ? nil : reconciledState.preferences,
                     error: reconciledState.toast, accountID: reconciledState.account?.publicKeyHex)
#if os(iOS)
        if reconciledState.call != nil, reconciledState.call?.phase != "ended" {
            callPushSuspendFallbackTask?.cancel()
            callPushSuspendFallbackTask = nil
        }
        if appIsBackgrounded, oldState.call != nil,
           reconciledState.call == nil || reconciledState.call?.phase == "ended" {
            appBackgrounded()
        }
#endif
        if logoutIfCurrentDeviceRevoked(reconciledState) {
            return
        }
        openPendingNotificationChatIfReady()
        postDesktopNotifications(from: oldState, to: reconciledState)
        syncCurrentDeviceLabelsIfNeeded(state: reconciledState)
        rememberCurrentChatIfPresent()
#if os(iOS) || os(macOS)
        syncNearbyBluetoothPreference(from: oldState, to: reconciledState)
        syncNearbyLanPreference(from: oldState, to: reconciledState)
#endif
#if os(iOS)
        syncIosStateSideEffects(for: reconciledState)
#endif
        settleBootstrapIfNeeded(with: reconciledState)
        openPendingChatLinkIfReady()
        if let toast = reconciledState.toast, !toast.isEmpty {
            showToast(toast)
        }
        runPendingTestSeedIfNeeded()
        processPendingShareIfReady()
#if os(iOS)
        startReviewDemoIfNeeded()
#endif
    }

    @discardableResult
    private func logoutIfCurrentDeviceRevoked(_ nextState: AppState) -> Bool {
        guard nextState.account?.authorizationState == .revoked,
              !automaticRevocationLogoutInFlight else {
            return false
        }
        automaticRevocationLogoutInFlight = true
        logout(completionNotice: "This device was removed. You’ve been logged out.")
        return true
    }

    private func runPendingTestSeedIfNeeded() {
        guard let seed = pendingTestSeed else { return }
        guard state.account != nil else {
            schedulePendingTestSeedRetry()
            return
        }
        let seedChatId = state.currentChat?.chatId ?? state.chatList.first?.chatId
        if seedChatId == nil {
            let normalized = normalizePeerInput(input: seed.peer == "self" ? state.account?.publicKeyHex ?? "" : seed.peer)
            guard !normalized.isEmpty, isValidPeerInput(input: normalized) else {
                pendingTestSeed = nil
                return
            }
            if pendingTestSeedCreateAttempts < 5 {
                pendingTestSeedCreateAttempts += 1
                dispatchToRust(.createChat(peerInput: normalized))
            }
            schedulePendingTestSeedRetry()
            return
        }
        guard !seedTestMessagesDispatched, let chatId = seedChatId else {
            schedulePendingTestSeedRetry()
            return
        }
        pendingTestSeedRetryTask?.cancel()
        pendingTestSeedRetryTask = nil
        seedTestMessagesDispatched = true
        for i in 1...seed.count {
            let label: String
            if i == 1 {
                label = "FIRST_SCROLL_SENTINEL"
            } else if i == seed.count {
                label = "LAST_SCROLL_SENTINEL"
            } else {
                label = "seed-msg-\(i)"
            }
            let body = ScreenshotFixture.seedMessageBody(label: label, index: i)
            dispatchToRust(.sendMessage(chatId: chatId, text: body))
        }
        // Return to the chat list so the test reopens an existing, populated chat.
        dispatch(.updateScreenStack(stack: []))
        pendingTestSeed = nil
    }

    private func schedulePendingTestSeedRetry() {
        guard pendingTestSeed != nil else { return }
        pendingTestSeedRetryTask?.cancel()
        pendingTestSeedRetryTask = Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 300_000_000)
            guard !Task.isCancelled else { return }
            self?.runPendingTestSeedIfNeeded()
        }
    }

#if os(iOS) || os(macOS)
    private func stateByApplyingScreenshotFixture(_ source: AppState) -> AppState {
        guard let fixture = screenshotFixture else { return source }
        // Rust has no record of fixture chats, so every Rust-driven state
        // update clears the screen stack — that would yank the user back
        // to the chat list mid-screenshot. Pin the current local stack
        // when it terminates in a fixture chat.
        var pinned = source
        let active = state.router.screenStack.last
        let fixtureChatID: String? = switch active {
        case .chat(let id), .directChatInfo(let id): id
        default: nil
        }
        if let chatId = fixtureChatID, fixture.chatIsFixture(chatId), source.router.screenStack.last != active {
            pinned.router = Router(
                defaultScreen: source.router.defaultScreen,
                screenStack: state.router.screenStack
            )
        }
        return fixture.applyTo(
            state: pinned,
            referenceDate: screenshotFixtureReferenceDate,
            showNearbyTransportPeers: screenshotFixtureShowsNearbyTransportPeers
        )
    }

#endif

#if os(iOS)
    private func stateByApplyingUiTestSeedDaySplit(_ source: AppState) -> AppState {
        guard isUiTestRun,
              let splitIndex = uiTestSeedDaySplitIndex,
              splitIndex > 0,
              var currentChat = source.currentChat else {
            return source
        }

        let calendar = Calendar.current
        let todayStart = calendar.startOfDay(for: Date())
        let yesterdayStart = calendar.date(byAdding: .day, value: -1, to: todayStart)
            ?? todayStart.addingTimeInterval(-86_400)
        var changed = false

        for index in currentChat.messages.indices {
            guard let ordinal = uiTestSeedOrdinal(from: currentChat.messages[index].body) else {
                continue
            }
            let dayStart = ordinal <= splitIndex ? yesterdayStart : todayStart
            let timestamp = dayStart.addingTimeInterval(TimeInterval(ordinal))
            currentChat.messages[index].createdAtSecs = UInt64(max(0, timestamp.timeIntervalSince1970))
            changed = true
        }

        guard changed else { return source }
        currentChat.messages.sort(by: chatMessagePrecedes)
        var next = source
        next.currentChat = currentChat
        return next
    }

    private func uiTestSeedOrdinal(from body: String) -> Int? {
        if body.hasPrefix("FIRST_SCROLL_SENTINEL") {
            return 1
        }
        if body.hasPrefix("LAST_SCROLL_SENTINEL") {
            return uiTestSeedCount
        }
        guard body.hasPrefix("seed-msg-") else {
            return nil
        }
        let suffix = body.dropFirst("seed-msg-".count)
        let digits = suffix.prefix { $0.isNumber }
        return Int(digits)
    }
#endif

    func completeStartup(_ activity: IrisStartupBackgroundActivity, restoreSession: Bool = true) async {
        defer { activity.finish() }
        guard !localResetInFlight else { return }
        activity.cancelIfBackgroundAllowanceUnavailable(backgrounded: appIsBackgrounded || activity.isBackgrounded)
        let restoreQueued = restoreSession && restorePersistedSession()
#if os(iOS)
        if activity.isBackgrounded {
            appSceneIsActive = false
            appIsBackgrounded = true
        }
        if appIsBackgrounded {
            dispatchToRust(.appBackgrounded)
            // Restore dispatch synchronously enqueues on the same native FIFO as
            // suspend. Only this later barrier covers the restore, not an earlier
            // scene flush, an account snapshot, or the loading-screen timeout.
            await prepareForBackground(force: restoreQueued)?.value
        }
#else
        _ = restoreQueued
#endif
    }

    private var rustCoreStartupFailed: Bool {
        state.account == nil && !(state.toast?.isEmpty ?? true)
    }

    private func handleFailedRustCoreDuringRestore(allowRecovery: Bool) -> Bool {
        guard rustCoreStartupFailed else { return false }
        if allowRecovery {
            recoverFailedRustClientForDeferredRestore()
            return true
        }
#if os(iOS)
        if !UIApplication.shared.isProtectedDataAvailable {
            deferredSecretStoreRestore = true
            persistedRestoreInFlight = false
            bootstrapInFlight = true
            appendClientDebugLog(
                category: "session.restore",
                detail: "core_startup_failed_while_protected_data_unavailable"
            )
            return true
        }
#endif
        // Startup already failed in Rust (e.g. locked data directory). Settle
        // bootstrap immediately so the error toast is visible instead of
        // hanging on the loading overlay forever.
        deferredSecretStoreRestore = false
        persistedRestoreInFlight = false
        bootstrapInFlight = false
        if let toast = state.toast, !toast.isEmpty {
            showToast(toast)
        }
        return true
    }

    func retryDeferredSecretStoreRestoreIfNeeded() {
        guard deferredSecretStoreRestore,
              !localResetInFlight,
              !recoveringFailedCoreForDeferredRestore,
              state.account == nil else {
            return
        }
        _ = restorePersistedSession(allowCoreRecoveryOnDispatchFailure: true)
    }

    private func recoverFailedRustClientForDeferredRestore() {
        guard !localResetInFlight, !recoveringFailedCoreForDeferredRestore else { return }
        recoveringFailedCoreForDeferredRestore = true
        deferredSecretStoreRestore = true
        persistedRestoreInFlight = false
        bootstrapInFlight = true
        reconciliationGeneration &+= 1
        let generation = reconciliationGeneration
        let previousRust = rust
        appendClientDebugLog(
            category: "session.restore",
            detail: "recreating_core_after_protected_data"
        )
        Task {
            await previousRust.shutdown()
            guard !localResetInFlight, generation == reconciliationGeneration else {
                recoveringFailedCoreForDeferredRestore = false
                return
            }
            let nextRust = makeRustClient()
            AppPaths.prepareDataDirForBackgroundNotificationReads(dataDir, fileManager: fileManager)
            let nextReconciler = UpdateBridge(owner: self, generation: generation)
            reconciler = nextReconciler
            rust = nextRust
            profiles.bind(nextRust)
            profileReadRunner = ProfileReadRunner(rust: nextRust)
            nextRust.listenForUpdates(reconciler: nextReconciler)
            recoveringFailedCoreForDeferredRestore = false
            applyFullState(nextRust.state(), force: true)
            if !appIsBackgrounded {
                dispatchToRust(.appForegrounded)
            }
            _ = restorePersistedSession(allowCoreRecoveryOnDispatchFailure: false)
        }
    }

    private func restorePersistedSession(allowCoreRecoveryOnDispatchFailure: Bool = false) -> Bool {
        guard !localResetInFlight else { return false }
        // Native restore only rehydrates secure inputs. Rust rebuilds the authoritative app state.
        let pendingLinkResult = pendingDeviceLinkSecretStore.loadPendingDeviceLinkResult()
        let storedBundleResult = secretStore.loadResult()

        switch pendingLinkResult {
        case .found(let link):
            // If this exact pending link already completed and saved its account
            // bundle before a crash prevented clearing the pending entry, clean
            // up the stale entry and restore the signed-in account directly.
            if case .found(let existingBundle) = storedBundleResult,
               existingBundle.deviceNsec == link.deviceNsec {
                pendingDeviceLinkSecretStore.clear()
            } else {
                if handleFailedRustCoreDuringRestore(allowRecovery: allowCoreRecoveryOnDispatchFailure) {
                    return false
                }
                deferredSecretStoreRestore = false
                persistedRestoreInFlight = true
                let dispatched = dispatchToRust(.restorePendingDeviceLink(
                    deviceNsec: link.deviceNsec,
                    approvalBootstrapJson: link.approvalBootstrapJson
                ))
                if !dispatched && allowCoreRecoveryOnDispatchFailure {
                    recoverFailedRustClientForDeferredRestore()
                    return false
                }
                startupLifecycle.restoreDispatchFinished(
                    dispatched: dispatched, backgrounded: appIsBackgrounded,
                    nativeRestoringObserved: state.busy.restoringSession
                )
                if !dispatched {
                    persistedRestoreInFlight = false
                    bootstrapInFlight = false
                }
                return dispatched
            }
        case .unavailable(let status):
            deferredSecretStoreRestore = true
            persistedRestoreInFlight = false
            bootstrapInFlight = true
            appendClientDebugLog(
                category: "session.restore",
                detail: "pending_link_unavailable=\(status)"
            )
            return false
        case .missing:
            break
        }
        let bundle: StoredAccountBundle
        switch storedBundleResult {
        case .found(let loaded):
            if handleFailedRustCoreDuringRestore(allowRecovery: allowCoreRecoveryOnDispatchFailure) {
                return false
            }
            deferredSecretStoreRestore = false
            bundle = loaded
        case .unavailable(let status):
            deferredSecretStoreRestore = true
            persistedRestoreInFlight = false
            bootstrapInFlight = true
            appendClientDebugLog(
                category: "session.restore",
                detail: "stored_bundle_unavailable=\(status)"
            )
            return false
        case .missing:
            deferredSecretStoreRestore = false
            storedAccountBundle = nil
            persistedRestoreInFlight = false
            bootstrapInFlight = false
            if let toast = state.toast, !toast.isEmpty {
                showToast(toast)
            }
            appendClientDebugLog(category: "session.restore", detail: "stored_bundle_loaded=false")
            return false
        }
        appendClientDebugLog(
            category: "session.restore",
            detail: "stored_bundle_loaded=true has_owner_nsec=\(bundle.ownerNsec?.isEmpty == false)"
        )
        _ = secretStore.saveResult(bundle)
        storedAccountBundle = bundle
        persistedRestoreInFlight = true
        let dispatched = dispatchToRust(
            .restoreAccountBundle(
                ownerNsec: bundle.ownerNsec,
                ownerPubkeyHex: bundle.ownerPubkeyHex,
                deviceNsec: bundle.deviceNsec
            )
        )
        if !dispatched && allowCoreRecoveryOnDispatchFailure {
            recoverFailedRustClientForDeferredRestore()
            return false
        }
        startupLifecycle.restoreDispatchFinished(
            dispatched: dispatched, backgrounded: appIsBackgrounded,
            nativeRestoringObserved: state.busy.restoringSession
        )
        if !dispatched {
            appendClientDebugLog(category: "session.restore", detail: "dispatch=false")
            persistedRestoreInFlight = false
            bootstrapInFlight = false
        } else {
            appendClientDebugLog(category: "session.restore", detail: "dispatch=true")
        }
        return dispatched
    }

    private func settleBootstrapIfNeeded(with nextState: AppState) {
        guard !localResetInFlight else { return }
        guard !deferredSecretStoreRestore else { return }
        guard persistedRestoreInFlight else {
            bootstrapInFlight = false
            return
        }
        // An idle, logged-out snapshot may predate the queued restore. Wait for
        // a result, not just busy=false: the bridge can coalesce the busy state.
        let restoredAccount = nextState.account != nil
        let finishedWithoutAccount = !nextState.busy.restoringSession
            && (nextState.linkDevice != nil || nextState.toast?.isEmpty == false)
        guard restoredAccount || finishedWithoutAccount else { return }
        persistedRestoreInFlight = false
        bootstrapInFlight = false
        startupLifecycle.restoreResultObserved(
            backgrounded: appIsBackgrounded, nativeRestoringObserved: nextState.busy.restoringSession
        )
    }

    private func stateByReconcilingPendingNavigation(_ nextState: AppState) -> AppState {
        guard let pending = pendingNavigationOverride else {
            return nextState
        }
        if pendingNavigationSettled(
            hasAccount: nextState.account != nil,
            pendingStack: pending.stack,
            coreStack: nextState.router.screenStack,
            expired: Date() >= pending.expiresAt
        ) {
            pendingNavigationOverride = nil
            return nextState
        }
        return stateByApplyingLocalScreenStack(pending.stack, to: nextState)
    }

    private func mergeCurrentChatSnapshot(_ page: CurrentChatSnapshot) {
        guard activeChatID(in: state) == page.chatId,
              var current = state.currentChat, current.chatId == page.chatId else { return }
        current.messages = chatHistory.addPage(page.messages, to: current.messages)
        var nextState = state
        nextState.currentChat = current
        state = nextState
        rememberChatSnapshot(current)
    }

    private func syncChatPageScope(to nextState: inout AppState, force: Bool = false) {
        let route = nextState.router.screenStack.last ?? nextState.router.defaultScreen
        let accountID = nextState.account?.publicKeyHex
        guard force || route != chatPageRoute || accountID != chatPageAccountID else { return }
        chatPageGeneration &+= 1
        chatPageRoute = route
        chatPageAccountID = accountID
        initialChatPageLoads.removeAll()
        olderChatPageLoads.removeAll()
        aroundChatPageLoads.removeAll()
        exhaustedOlderChatPages.removeAll()
        if var chat = nextState.currentChat {
            chat.messages = Array(chat.messages.suffix(ChatHistoryWindow.pageSize))
            nextState.currentChat = chat
        }
        chatHistory = ChatHistoryWindow(recent: nextState.currentChat?.messages ?? [])
    }

    private func chatMessagePrecedes(_ lhs: ChatMessageSnapshot, _ rhs: ChatMessageSnapshot) -> Bool {
        if lhs.createdAtSecs != rhs.createdAtSecs {
            return lhs.createdAtSecs < rhs.createdAtSecs
        }
        let lhsNumeric = UInt64(lhs.id)
        let rhsNumeric = UInt64(rhs.id)
        switch (lhsNumeric, rhsNumeric) {
        case let (lhs?, rhs?) where lhs != rhs:
            return lhs < rhs
        case (.some, .none):
            return true
        case (.none, .some):
            return false
        default:
            return lhs.id < rhs.id
        }
    }

    private func applyLocalScreenStack(_ stack: [Screen]) {
        var nextState = stateByApplyingLocalScreenStack(stack, to: state)
        syncChatPageScope(to: &nextState)
        state = nextState
    }

    private func stateByApplyingLocalScreenStack(_ stack: [Screen], to baseState: AppState) -> AppState {
        var nextState = baseState
        nextState.router = Router(defaultScreen: nextState.router.defaultScreen, screenStack: stack)
        let activeScreen = stack.last ?? nextState.router.defaultScreen
        switch activeScreen {
        case .chat(let chatId), .directChatInfo(let chatId):
            if nextState.currentChat?.chatId != chatId {
                nextState.currentChat = cachedChatSnapshot(chatId: chatId)
            } else {
                rememberChatSnapshot(nextState.currentChat)
            }
            nextState.groupDetails = nil
        case .groupDetails(let groupId):
            let groupChatId = "group:\(groupId)"
            if nextState.currentChat?.chatId != groupChatId {
                nextState.currentChat = cachedChatSnapshot(chatId: groupChatId)
            }
            if nextState.groupDetails?.groupId != groupId {
                nextState.groupDetails = nil
            }
        default:
            nextState.currentChat = nil
            nextState.groupDetails = nil
        }
        return nextState
    }

    private func cachedChatSnapshot(chatId: String) -> CurrentChatSnapshot? {
        guard let snapshot = chatSnapshotCache[chatId] else { return nil }
        touchCachedChatSnapshot(chatId)
        return snapshot
    }

    private func rememberCurrentChatIfPresent() {
        rememberChatSnapshot(state.currentChat)
    }

    private func rememberChatSnapshot(_ snapshot: CurrentChatSnapshot?) {
        guard var snapshot else { return }
        // Keep all loaded history in the active chat, but reopening starts at
        // the latest page. Caching every browsed page makes the eager timeline
        // lay out the whole history again before the fresh page read returns.
        if snapshot.messages.count > Int(Self.chatPageSize) {
            snapshot.messages = Array(snapshot.messages.suffix(Int(Self.chatPageSize)))
        }
        chatSnapshotCache[snapshot.chatId] = snapshot
        touchCachedChatSnapshot(snapshot.chatId)
        while chatSnapshotCacheOrder.count > Self.chatSnapshotCacheLimit {
            let evicted = chatSnapshotCacheOrder.removeFirst()
            chatSnapshotCache.removeValue(forKey: evicted)
        }
    }

    private func touchCachedChatSnapshot(_ chatId: String) {
        chatSnapshotCacheOrder.removeAll { $0 == chatId }
        chatSnapshotCacheOrder.append(chatId)
    }

#if os(iOS) || os(macOS)
    private func syncNearbyBluetoothPreference(from oldState: AppState, to nextState: AppState) {
        let wasVisible = oldState.preferences.nearbyEnabled && oldState.preferences.nearbyBluetoothEnabled
        let shouldBeVisible = nextState.account != nil && nextState.preferences.nearbyEnabled && nextState.preferences.nearbyBluetoothEnabled
        if shouldBeVisible {
            setNearbyBluetoothTransportVisible(
                true, nearbyLanEnabled: nextState.preferences.nearbyLanEnabled
            )
        } else if wasVisible || nearbyIris.isVisible {
            setNearbyBluetoothTransportVisible(false)
        }
    }

    private func setNearbyBluetoothTransportVisible(_ enabled: Bool, nearbyLanEnabled: Bool? = nil) {
        nearbyIris.setFipsBluetoothVisible(enabled && state.account != nil)
        rust.setFipsBleEnabled(
            enabled && state.account != nil,
            nearbyLanEnabled: nearbyLanEnabled ?? state.preferences.nearbyLanEnabled
        )
    }

    func fipsBleDebugSnapshot() -> IrisFipsBleDebugSnapshot? {
        (rust as? LiveRustAppClient)?.fipsBleDebugSnapshot()
    }

    private func syncNearbyLanPreference(from oldState: AppState, to nextState: AppState) {
        let wasVisible = oldState.preferences.nearbyEnabled && oldState.preferences.nearbyLanEnabled
        let shouldBeVisible = nextState.account != nil && nextState.preferences.nearbyEnabled && nextState.preferences.nearbyLanEnabled
        if shouldBeVisible {
            nearbyIris.setFipsLanVisible(true)
        } else if wasVisible || nearbyIris.isLanVisible {
            nearbyIris.setFipsLanVisible(false)
        }
    }
#endif

    @discardableResult
    private func dispatchToRust(
        _ action: AppAction,
        showsToastOnFailure: Bool = true,
        preservesPendingNavigation: Bool = false
    ) -> Bool {
        guard !localResetInFlight else { return false }
        if !preservesPendingNavigation, actionClearsPendingNavigation(action) {
            pendingNavigationOverride = nil
        }
        do {
            try rust.dispatch(action: action)
            trackDispatchedOutgoingAttachments(for: action)
            return true
        } catch {
            handleDispatchFailure(action: action, error: error, showsToast: showsToastOnFailure)
            return false
        }
    }

    private func isOutgoingAttachmentPath(_ path: String) -> Bool {
        let outgoingRoot = dataDir
            .appendingPathComponent("attachments", isDirectory: true)
            .appendingPathComponent("outgoing", isDirectory: true)
            .standardizedFileURL.resolvingSymlinksInPath().path
        let candidate = URL(fileURLWithPath: path)
            .standardizedFileURL.resolvingSymlinksInPath().path
        return candidate.hasPrefix(outgoingRoot + "/")
    }

    private func enqueuePendingUploadCleanupPaths(_ paths: [String]) {
        for path in paths where isOutgoingAttachmentPath(path) && !multiRecipientProtectedPaths.contains(path) {
            if !pendingUploadCleanupPaths.contains(path) {
                pendingUploadCleanupPaths.append(path)
            }
        }
    }

    private func trackDispatchedOutgoingAttachments(for action: AppAction) {
        switch action {
        case .sendAttachments(_, let attachments, _):
            enqueuePendingUploadCleanupPaths(attachments.map(\.filePath))
        case .sendAttachment(_, let filePath, _, _),
             .uploadProfilePicture(let filePath),
             .updateGroupPicture(_, let filePath, _),
             .createGroupWithPicture(_, _, let filePath, _):
            enqueuePendingUploadCleanupPaths([filePath])
        case .sendDirectFiles(_, let attachments, _):
            for path in attachments.map(\.filePath) where isOutgoingAttachmentPath(path) {
                if !pendingDirectFileCleanupPaths.contains(path) {
                    pendingDirectFileCleanupPaths.append(path)
                }
            }
        default:
            break
        }
    }

    private func cleanupCompletedOutgoingAttachments(from queue: inout [String]) {
        guard !queue.isEmpty else { return }
        let remaining = queue.filter { multiRecipientProtectedPaths.contains($0) }
        let removable = queue.filter { !multiRecipientProtectedPaths.contains($0) }
        queue = remaining
        guard !removable.isEmpty else { return }
        let staging = IrisAttachmentStaging(
            dataDir: dataDir,
            fileManager: fileManager,
            tracker: outgoingAttachmentTracker
        )
        Task.detached(priority: .utility) {
            staging.discard(paths: removable)
        }
    }

    private func dispatchOptimisticNavigationToRust(
        _ action: AppAction,
        showsToastOnFailure: Bool
    ) {
        guard !localResetInFlight else { return }
        let runner = RustDispatchRunner(rust: rust)
        Self.optimisticNavigationDispatchQueue.async { [weak self] in
            do {
                try runner.dispatch(action: action)
            } catch {
                Task { @MainActor [weak self] in
                    self?.pendingNavigationOverride = nil
                    self?.handleDispatchFailure(
                        action: action,
                        error: error,
                        showsToast: showsToastOnFailure
                    )
                }
            }
        }
    }

    private func handleDispatchFailure(action: AppAction, error: Error, showsToast: Bool) {
        logDispatchFailure(action: action, error: error)
        if case .startCall = action { calls.startFailed() }
        if showsToast {
            showToast(Self.dispatchFailureToast)
        }
    }

    private func actionClearsPendingNavigation(_ action: AppAction) -> Bool {
        switch action {
        case .openChat,
             .pushScreen,
             .updateScreenStack,
             .navigateBack,
             .createChat,
             .createGroup,
             .createGroupWithPicture,
             .acceptInvite,
             .logout,
             .restoreSession,
             .restoreAccountBundle:
            return true
        default:
            return false
        }
    }

    private func logDispatchFailure(action: AppAction, error: Error) {
        let actionName = actionLogName(action)
        let message = "Iris Chat FFI dispatch failed (\(actionName)): \(error)"
        appendClientDebugLog(category: "ffi.dispatch.failed", detail: "\(actionName): \(error)")
        irisDebugLog("%@", message)
#if DEBUG
        print(message)
#endif
    }

    private func appendClientDebugLog(category: String, detail: String) {
        clientDebugLog.append(
            ClientDebugLogEntry(
                timestampSecs: UInt64(Date().timeIntervalSince1970),
                category: category,
                detail: detail
            )
        )
        let excessCount = clientDebugLog.count - Self.maxClientDebugLogEntries
        if excessCount > 0 {
            clientDebugLog.removeFirst(excessCount)
        }
    }

    nonisolated private static func supportBundleJsonWithClientLog(
        rustJson: String,
        clientDebugLog: [ClientDebugLogEntry]
    ) -> String {
        let mergedClientLog = clientDebugLog.map(\.jsonObject) + irisClientDebugLogObjects()
        guard !mergedClientLog.isEmpty,
              let data = rustJson.data(using: .utf8),
              var object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return rustJson
        }
        object["client_log"] = mergedClientLog
        guard let mergedData = try? JSONSerialization.data(
            withJSONObject: object,
            options: [.prettyPrinted, .sortedKeys]
        ) else {
            return rustJson
        }
        return String(data: mergedData, encoding: .utf8) ?? rustJson
    }

    private func actionLogName(_ action: AppAction) -> String {
        if let label = Mirror(reflecting: action).children.first?.label {
            return label
        }
        let description = String(describing: action)
        if let payloadStart = description.firstIndex(of: "(") {
            return String(description[..<payloadStart])
        }
        return description
    }

    private func showToast(_ text: String) {
        toasts.show(text)
    }

    private func postDesktopNotifications(from oldState: AppState, to nextState: AppState) {
        guard let accountID = nextState.account?.publicKeyHex else { return }
        desktopNotifications.clearRead(accountID: accountID, dataDir: dataDir.path,
            fullyReadChatIDs: Set(nextState.chatList.filter { $0.unreadCount == 0 }.map(\.chatId)))
        guard oldState.account?.publicKeyHex == accountID else { return }
        let candidates = decidePendingNotifications(
            previousChats: oldState.chatList,
            nextChats: nextState.chatList,
            preferences: nextState.preferences,
            appForeground: appSceneIsActive,
            openChatId: routerOpenChatId(router: nextState.router)
        )
        let playSound = nextState.preferences.desktopNotificationSoundEnabled
        for candidate in candidates {
            desktopNotifications.post(accountID: accountID, chatID: candidate.chatId, messageID: candidate.messageId, dataDir: dataDir.path, title: candidate.title, body: candidate.body, playSound: playSound)
        }
    }

    private func activeChatID(in state: AppState) -> String? {
        let screen = state.router.screenStack.last ?? state.router.defaultScreen
        guard case .chat(let chatID) = screen else {
            return nil
        }
        return chatID
    }

    private func activeChatSnapshotID(in state: AppState) -> String? {
        let screen = state.router.screenStack.last ?? state.router.defaultScreen
        switch screen {
        case .chat(let chatID), .directChatInfo(let chatID):
            return chatID
        default:
            return nil
        }
    }

    private func appChatID(_ openChatID: String, matches candidateChatID: String) -> Bool {
        let groupPrefix = "group:"
        let open = openChatID.trimmingCharacters(in: .whitespacesAndNewlines)
        let candidate = candidateChatID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !open.isEmpty, !candidate.isEmpty else {
            return false
        }
        if open.caseInsensitiveCompare(candidate) == .orderedSame {
            return true
        }
        if open.lowercased().hasPrefix(groupPrefix) {
            let openGroupID = String(open.dropFirst(groupPrefix.count))
            return openGroupID.caseInsensitiveCompare(candidate) == .orderedSame
        }
        if candidate.lowercased().hasPrefix(groupPrefix) {
            let candidateGroupID = String(candidate.dropFirst(groupPrefix.count))
            return open.caseInsensitiveCompare(candidateGroupID) == .orderedSame
        }
        return false
    }

}


#if os(iOS)
private let foregroundDecryptedPushMarkerKey = "iris_foreground_decrypted_push"
private let encryptedMobilePushOuterKind = 1060
private let mobilePushGroupChatPrefix = "group:"
private let encryptedMobilePushPayloadKeys = [
    "event",
    "outer_event",
    "outer_event_json",
    "nostr_event",
    "nostr_event_json",
]

private func serializedPushPayload(userInfo: [AnyHashable: Any]) -> String? {
    serializedPushPayload(dictionary: pushPayloadDictionary(userInfo: userInfo))
}

private func serializedPushPayload(content: UNNotificationContent) -> String? {
    var dict = pushPayloadDictionary(userInfo: content.userInfo)
    if !dict.keys.contains("title") {
        dict["title"] = content.title
    }
    if !dict.keys.contains("body") {
        dict["body"] = content.body
    }
    return serializedPushPayload(dictionary: dict)
}

private func pushPayloadDictionary(userInfo: [AnyHashable: Any]) -> [String: Any] {
    var dict: [String: Any] = [:]
    for (key, value) in userInfo {
        guard let key = key as? String else {
            continue
        }
        dict[key] = value
    }
    return dict
}

private func serializedPushPayload(dictionary dict: [String: Any]) -> String? {
    guard JSONSerialization.isValidJSONObject(dict),
          let data = try? JSONSerialization.data(withJSONObject: dict),
          let json = String(data: data, encoding: .utf8) else {
        return nil
    }
    return json
}

private func isOpaqueEncryptedPush(userInfo: [AnyHashable: Any]) -> Bool {
    encryptedMobilePushPayloadKeys.contains { key in
        pushEventKind(userInfo[key]) == encryptedMobilePushOuterKind
    }
}

private func hasPushEventPayload(userInfo: [AnyHashable: Any]) -> Bool {
    encryptedMobilePushPayloadKeys.contains { userInfo[$0] != nil } ||
        userInfo["inner_event_json"] != nil ||
        userInfo["inner_event"] != nil
}

private func isGenericIrisFallback(content: UNNotificationContent) -> Bool {
    let title = content.title.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    let body = content.body.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    let genericBody = body.isEmpty || body == "new activity" || body == "new message"
    let genericTitle = title.isEmpty ||
        title == "iris chat" ||
        title == "new activity" ||
        title == "new message" ||
        title == "someone" ||
        title.hasPrefix("dm by ")
    return genericTitle && genericBody
}

private func pushEventKind(_ value: Any?) -> Int? {
    if let dict = value as? [String: Any] {
        return normalizedPushInt(dict["kind"])
    }
    if let dict = value as? [AnyHashable: Any] {
        return normalizedPushInt(dict["kind"])
    }
    if let string = value as? String,
       let data = string.data(using: .utf8),
       let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
        return normalizedPushInt(object["kind"])
    }
    return nil
}

private func normalizedPushInt(_ value: Any?) -> Int? {
    if let intValue = value as? Int {
        return intValue
    }
    if let number = value as? NSNumber {
        return number.intValue
    }
    if let string = value as? String {
        return Int(string.trimmingCharacters(in: .whitespacesAndNewlines))
    }
    return nil
}

private func foregroundDecryptedPushUserInfo(from payloadJson: String) -> [AnyHashable: Any] {
    guard let data = payloadJson.data(using: .utf8),
          var object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
        return [foregroundDecryptedPushMarkerKey: true]
    }
    object[foregroundDecryptedPushMarkerKey] = true
    return object
}

private func chatID(fromPushPayloadJson payloadJson: String) -> String? {
    chatIDs(fromPushPayloadJson: payloadJson).first
}

private func chatIDs(fromPushPayloadJson payloadJson: String) -> [String] {
    guard let data = payloadJson.data(using: .utf8),
          let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
        return []
    }
    var seen = Set<String>()
    var result: [String] = []

    func append(_ raw: String?) {
        guard let candidate = raw?.trimmingCharacters(in: .whitespacesAndNewlines),
              !candidate.isEmpty else {
            return
        }
        let key = candidate.lowercased()
        guard seen.insert(key).inserted else {
            return
        }
        result.append(candidate)
    }

    func appendGroup(_ raw: String?) {
        guard let groupID = raw?.trimmingCharacters(in: .whitespacesAndNewlines),
              !groupID.isEmpty else {
            return
        }
        if groupID.lowercased().hasPrefix(mobilePushGroupChatPrefix) {
            append(groupID)
        } else {
            append("\(mobilePushGroupChatPrefix)\(groupID)")
        }
    }

    [
        "chat_id",
        "chatId",
        "conversation_id",
        "conversationId",
        "thread_id",
        "threadId"
    ].forEach { key in
        append(normalizedPushString(object[key]))
    }
    [
        "group_id",
        "groupId",
        "group_chat_id",
        "groupChatId"
    ].forEach { key in
        appendGroup(normalizedPushString(object[key]))
    }
    ["sender_pubkey", "senderPubkey", "author_pubkey", "authorPubkey"].forEach { key in
        append(normalizedPushString(object[key]))
    }

    return result
}

private func normalizedPushString(_ value: Any?) -> String? {
    guard let string = value as? String else {
        return nil
    }
    let trimmed = string.trimmingCharacters(in: .whitespacesAndNewlines)
    return trimmed.isEmpty ? nil : trimmed
}
#endif
