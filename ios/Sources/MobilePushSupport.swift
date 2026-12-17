#if os(iOS)
import Foundation
import UIKit
import PushKit
import UserNotifications

@MainActor
final class IrisPushAppDelegate: NSObject, UIApplicationDelegate, UNUserNotificationCenterDelegate, PKPushRegistryDelegate {
    let manager = AppManager()
    private var callPushRegistry: PKPushRegistry?

    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        if application.applicationState == .background,
           launchOptions?[.bluetoothCentrals] != nil || launchOptions?[.bluetoothPeripherals] != nil {
            manager.resumeBluetoothRestoration()
        }
        guard !AppPaths.notificationsDisabledForAutomation(
            environment: ProcessInfo.processInfo.environment
        ) else {
            return true
        }
#if targetEnvironment(simulator)
        return true
#else
        let registry = PKPushRegistry(queue: .main)
        registry.delegate = self
        registry.desiredPushTypes = [.voIP]
        callPushRegistry = registry
        let center = UNUserNotificationCenter.current()
        center.delegate = self
        if ProcessInfo.processInfo.environment["IRIS_REQUEST_NOTIFICATION_PERMISSION_FOR_AUTOMATION"] == "1" {
            Task {
                _ = try? await center.requestAuthorization(options: [.alert, .badge, .sound])
            }
        }
        return true
#endif
    }

    func pushRegistry(_ registry: PKPushRegistry, didUpdate pushCredentials: PKPushCredentials, for type: PKPushType) {
        guard type == .voIP else { return }
        manager.setCallPushToken(pushCredentials.token.map { String(format: "%02x", $0) }.joined())
    }

    func pushRegistry(_ registry: PKPushRegistry, didInvalidatePushTokenFor type: PKPushType) {
        if type == .voIP { manager.setCallPushToken(nil) }
    }

    func pushRegistry(_ registry: PKPushRegistry, didReceiveIncomingPushWith payload: PKPushPayload,
                      for type: PKPushType, completion: @escaping () -> Void) {
        guard type == .voIP else { completion(); return }
        manager.receiveCallPush(userInfo: payload.dictionaryPayload, completion: completion)
    }

    func application(
        _ application: UIApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        MobilePushTokenCenter.shared.setApnsToken(deviceToken.map { String(format: "%02x", $0) }.joined())
        manager.apnsTokenUpdated()
    }

    func application(
        _ application: UIApplication,
        didFailToRegisterForRemoteNotificationsWithError error: Error
    ) {
        MobilePushTokenCenter.shared.setApnsToken(nil)
    }

    func application(
        _ application: UIApplication,
        didReceiveRemoteNotification userInfo: [AnyHashable: Any]
    ) async -> UIBackgroundFetchResult {
        await manager.receiveBackgroundPush(userInfo: userInfo)
    }

    func applicationDidEnterBackground(_ application: UIApplication) {
        manager.appBackgrounded()
    }

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification
    ) async -> UNNotificationPresentationOptions {
        MobilePushDeliveryProbe.recordIfArmed()
        return await manager.foregroundPushPresentationOptions(
            content: notification.request.content
        )
    }

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse
    ) async {
        manager.handlePushNotificationTap(userInfo: response.notification.request.content.userInfo)
    }
}

@MainActor
final class MobilePushTokenCenter {
    static let shared = MobilePushTokenCenter()

    private var apnsToken: String?
    private struct Waiter {
        let continuation: CheckedContinuation<String?, Never>
        let timeout: Task<Void, Never>
    }
    private var waiters: [UUID: Waiter] = [:]

    func setApnsToken(_ token: String?) {
        let normalized = token?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
        apnsToken = normalized
        let pending = waiters
        waiters.removeAll()
        for waiter in pending.values {
            waiter.timeout.cancel()
            waiter.continuation.resume(returning: normalized)
        }
    }

    func currentApnsToken() -> String? {
        apnsToken
    }

    func waitForApnsToken(timeoutNanoseconds: UInt64) async -> String? {
        guard !Task.isCancelled else { return nil }
        if let apnsToken {
            return apnsToken
        }
        let id = UUID()
        return await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                guard !Task.isCancelled else {
                    continuation.resume(returning: nil)
                    return
                }
                let timeout = Task { [weak self] in
                    do {
                        try await Task.sleep(nanoseconds: timeoutNanoseconds)
                    } catch {
                        return
                    }
                    self?.finishWaiting(id: id, token: nil)
                }
                waiters[id] = Waiter(continuation: continuation, timeout: timeout)
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.finishWaiting(id: id, token: nil)
            }
        }
    }

    private func finishWaiting(id: UUID, token: String?) {
        guard let waiter = waiters.removeValue(forKey: id) else { return }
        waiter.timeout.cancel()
        waiter.continuation.resume(returning: token)
    }
}

final class MobilePushRuntime {
    private let userDefaults: UserDefaults
    private let urlSession: URLSession
    private var confirmedSyncSignature: String?
    private var inFlightSyncSignature: String?
    private var currentSyncTask: Task<Void, Never>?

    init(userDefaults: UserDefaults = .standard, urlSession: URLSession = .shared) {
        self.userDefaults = userDefaults
        self.urlSession = urlSession
    }

    @MainActor
    func sync(state: AppState, ownerNsec: String?) {
        guard !AppPaths.notificationsDisabledForAutomation(
            environment: ProcessInfo.processInfo.environment
        ) else {
            return
        }
#if targetEnvironment(simulator)
        return
#else
        let owner = state.mobilePush.ownerPubkeyHex?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
        let ownerSecret = ownerNsec?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
        let authors = state.mobilePush.messageAuthorPubkeys
        let delayedAuthors = state.mobilePush.delayedMessageAuthors
        let backgroundAuthors = state.mobilePush.backgroundMessageAuthorPubkeys
        let inviteResponses = state.mobilePush.inviteResponsePubkeys
        let enabled = state.preferences.desktopNotificationsEnabled
        let userServerOverride = state.preferences.mobilePushServerUrl.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
        let serverOverride = userServerOverride ?? mobilePushBuildServerOverride
        let signature = [
            enabled ? "1" : "0",
            owner ?? "",
            ownerSecret == nil ? "0" : "1",
            authors.joined(separator: ","),
            delayedAuthors.map { "\($0.authorPubkey):\($0.sinceSecs)" }.joined(separator: ","),
            backgroundAuthors.joined(separator: ","),
            inviteResponses.joined(separator: ","),
            serverOverride ?? "",
        ].joined(separator: "|")

        guard signature != confirmedSyncSignature, signature != inFlightSyncSignature else {
            return
        }
        inFlightSyncSignature = signature
        currentSyncTask?.cancel()
        currentSyncTask = Task { [weak self] in
            guard let self else { return }
            let succeeded = await self.sync(
                enabled: enabled,
                ownerNsec: ownerSecret,
                messageAuthorPubkeys: authors,
                delayedMessageAuthors: delayedAuthors,
                backgroundMessageAuthorPubkeys: backgroundAuthors,
                inviteResponsePubkeys: inviteResponses,
                serverOverride: serverOverride
            )
            await MainActor.run {
                if self.inFlightSyncSignature == signature {
                    self.inFlightSyncSignature = nil
                    if succeeded && !Task.isCancelled {
                        self.confirmedSyncSignature = signature
                    }
                }
            }
        }
#endif
    }

    @MainActor
    func unregisterStoredSubscription(state: AppState, ownerNsec: String?) {
        let storageKey = mobilePushSubscriptionIdKey(platformKey: "ios")
        let userServerOverride = state.preferences.mobilePushServerUrl.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
        let serverOverride = userServerOverride ?? mobilePushBuildServerOverride
        let ownerSecret = ownerNsec?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
        confirmedSyncSignature = nil
        inFlightSyncSignature = nil
        currentSyncTask?.cancel()
        currentSyncTask = Task { [weak self] in
            _ = await self?.disableStoredSubscription(
                ownerNsec: ownerSecret,
                storageKey: storageKey,
                serverOverride: serverOverride
            )
        }
    }

    private func sync(
        enabled: Bool,
        ownerNsec: String?,
        messageAuthorPubkeys: [String],
        delayedMessageAuthors: [MobilePushDelayedAuthor],
        backgroundMessageAuthorPubkeys: [String],
        inviteResponsePubkeys: [String],
        serverOverride: String?
    ) async -> Bool {
        let storageKey = mobilePushSubscriptionIdKey(platformKey: "ios")
        guard enabled,
              let ownerNsec,
              !messageAuthorPubkeys.isEmpty || !inviteResponsePubkeys.isEmpty || !delayedMessageAuthors.isEmpty else {
            return await disableStoredSubscription(ownerNsec: ownerNsec, storageKey: storageKey, serverOverride: serverOverride)
        }

        guard let token = await requestApnsToken() else {
            return false
        }

        let storedId = userDefaults.string(forKey: storageKey)?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
        let existingId = await resolveExistingSubscriptionId(
            ownerNsec: ownerNsec,
            pushToken: token,
            storedId: storedId,
            serverOverride: serverOverride
        )
        if let existingId,
           await updateSubscription(
               ownerNsec: ownerNsec,
               subscriptionId: existingId,
               pushToken: token,
               messageAuthorPubkeys: messageAuthorPubkeys,
               delayedMessageAuthors: delayedMessageAuthors,
               backgroundMessageAuthorPubkeys: backgroundMessageAuthorPubkeys,
               inviteResponsePubkeys: inviteResponsePubkeys,
               storageKey: storageKey,
               serverOverride: serverOverride
           ) {
            return true
        }

        return await createSubscription(
            ownerNsec: ownerNsec,
            pushToken: token,
            messageAuthorPubkeys: messageAuthorPubkeys,
            delayedMessageAuthors: delayedMessageAuthors,
            backgroundMessageAuthorPubkeys: backgroundMessageAuthorPubkeys,
            inviteResponsePubkeys: inviteResponsePubkeys,
            storageKey: storageKey,
            serverOverride: serverOverride
        )
    }

    private func requestApnsToken() async -> String? {
#if targetEnvironment(simulator)
        return nil
#else
        guard !AppPaths.notificationsDisabledForAutomation(
            environment: ProcessInfo.processInfo.environment
        ) else {
            return nil
        }
        let center = UNUserNotificationCenter.current()
        let settings = await center.notificationSettings()
        var status = settings.authorizationStatus
        if status == .notDetermined {
            do {
                let options: UNAuthorizationOptions = [.alert, .badge, .sound]
                let granted = try await center.requestAuthorization(options: options)
                status = granted ? .authorized : .denied
            } catch {
                return nil
            }
        }
        guard status == .authorized || status == .provisional || status == .ephemeral else {
            return nil
        }

        await MainActor.run {
            UIApplication.shared.registerForRemoteNotifications()
        }
        if let token = await MainActor.run(body: {
            MobilePushTokenCenter.shared.currentApnsToken()
        }) {
            return token
        }
        return await MobilePushTokenCenter.shared.waitForApnsToken(timeoutNanoseconds: 15_000_000_000)
#endif
    }

    private func resolveExistingSubscriptionId(
        ownerNsec: String,
        pushToken: String,
        storedId: String?,
        serverOverride: String?
    ) async -> String? {
        guard let request = buildMobilePushListSubscriptionsRequest(
            ownerNsec: ownerNsec,
            platformKey: "ios",
            isRelease: isMobilePushReleaseBuild,
            serverUrlOverride: serverOverride
        ) else {
            return storedId
        }
        guard let data = await perform(request).data else {
            return storedId
        }
        guard let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return storedId
        }
        if let storedId, object[storedId] != nil {
            return storedId
        }
        for (subscriptionId, value) in object {
            guard let subscription = value as? [String: Any],
                  let tokens = subscription["apns_tokens"] as? [String],
                  tokens.contains(pushToken) else {
                continue
            }
            return subscriptionId
        }
        return nil
    }

    private func updateSubscription(
        ownerNsec: String,
        subscriptionId: String,
        pushToken: String,
        messageAuthorPubkeys: [String],
        delayedMessageAuthors: [MobilePushDelayedAuthor],
        backgroundMessageAuthorPubkeys: [String],
        inviteResponsePubkeys: [String],
        storageKey: String,
        serverOverride: String?
    ) async -> Bool {
        guard let request = buildMobilePushUpdateSubscriptionRequest(
            ownerNsec: ownerNsec,
            subscriptionId: subscriptionId,
            platformKey: "ios",
            pushToken: pushToken,
            apnsTopic: Bundle.main.bundleIdentifier,
            messageAuthorPubkeys: messageAuthorPubkeys,
            backgroundMessageAuthorPubkeys: backgroundMessageAuthorPubkeys,
            inviteResponsePubkeys: inviteResponsePubkeys,
            isRelease: isMobilePushReleaseBuild,
            serverUrlOverride: serverOverride,
            delayedMessageAuthors: delayedMessageAuthors
        ) else {
            return false
        }
        let response = await perform(request)
        if response.isSuccess {
            userDefaults.set(subscriptionId, forKey: storageKey)
            return true
        }
        if response.statusCode == 404 {
            userDefaults.removeObject(forKey: storageKey)
        }
        return false
    }

    private func createSubscription(
        ownerNsec: String,
        pushToken: String,
        messageAuthorPubkeys: [String],
        delayedMessageAuthors: [MobilePushDelayedAuthor],
        backgroundMessageAuthorPubkeys: [String],
        inviteResponsePubkeys: [String],
        storageKey: String,
        serverOverride: String?
    ) async -> Bool {
        guard let request = buildMobilePushCreateSubscriptionRequest(
            ownerNsec: ownerNsec,
            platformKey: "ios",
            pushToken: pushToken,
            apnsTopic: Bundle.main.bundleIdentifier,
            messageAuthorPubkeys: messageAuthorPubkeys,
            backgroundMessageAuthorPubkeys: backgroundMessageAuthorPubkeys,
            inviteResponsePubkeys: inviteResponsePubkeys,
            isRelease: isMobilePushReleaseBuild,
            serverUrlOverride: serverOverride,
            delayedMessageAuthors: delayedMessageAuthors
        ) else {
            return false
        }
        let response = await perform(request)
        guard response.isSuccess,
              let data = response.data,
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let id = object["id"] as? String,
              !id.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return false
        }
        userDefaults.set(id, forKey: storageKey)
        return true
    }

    private func disableStoredSubscription(ownerNsec: String?, storageKey: String, serverOverride: String?) async -> Bool {
        guard let storedId = userDefaults.string(forKey: storageKey)?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty else {
            return true
        }
        guard let ownerNsec,
              let request = buildMobilePushDeleteSubscriptionRequest(
                  ownerNsec: ownerNsec,
                  subscriptionId: storedId,
                  platformKey: "ios",
                  isRelease: isMobilePushReleaseBuild,
                  serverUrlOverride: serverOverride
              ) else {
            userDefaults.removeObject(forKey: storageKey)
            return true
        }
        let response = await perform(request)
        if response.isSuccess || response.statusCode == 404 {
            userDefaults.removeObject(forKey: storageKey)
            return true
        }
        return false
    }

    private func supportsTimedFilters(_ subscriptionUrl: String) async -> Bool {
        guard let base = subscriptionUrl.components(separatedBy: "/subscriptions").first,
              let url = URL(string: base + "/info"),
              let (data, response) = try? await urlSession.data(from: url),
              let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return false }
        return object["supports_timed_filters"] as? Bool == true
    }

    private func perform(_ original: MobilePushSubscriptionRequest) async -> MobilePushHTTPResponse {
        var request = original
        if let conservative = mobilePushRequestWithoutTimedFilters(request: original),
           !(await supportsTimedFilters(original.url)) {
            NSLog("Notification server needs an update for automatic background unmute; muted chats remain silent until app refresh")
            request = conservative
        }
        guard let url = URL(string: request.url) else {
            return MobilePushHTTPResponse(statusCode: 0, data: nil)
        }
        var urlRequest = URLRequest(url: url)
        urlRequest.httpMethod = request.method
        urlRequest.setValue("application/json", forHTTPHeaderField: "accept")
        urlRequest.setValue(request.authorizationHeader, forHTTPHeaderField: "authorization")
        if let body = request.bodyJson {
            urlRequest.setValue("application/json", forHTTPHeaderField: "content-type")
            urlRequest.httpBody = Data(body.utf8)
        }
        do {
            let (data, response) = try await urlSession.data(for: urlRequest)
            let statusCode = (response as? HTTPURLResponse)?.statusCode ?? 0
            return MobilePushHTTPResponse(statusCode: statusCode, data: data)
        } catch {
            return MobilePushHTTPResponse(statusCode: 0, data: nil)
        }
    }
}

private struct MobilePushHTTPResponse {
    let statusCode: Int
    let data: Data?

    var isSuccess: Bool {
        (200..<300).contains(statusCode)
    }
}

private var isMobilePushReleaseBuild: Bool {
#if DEBUG
    false
#else
    true
#endif
}

private var mobilePushBuildServerOverride: String? {
    ProcessInfo.processInfo.environment["IRIS_NOTIFICATION_SERVER_URL"]?.trimmingCharacters(in: .whitespacesAndNewlines).nilIfEmpty
}

private extension String {
    var nilIfEmpty: String? {
        isEmpty ? nil : self
    }
}
#endif
