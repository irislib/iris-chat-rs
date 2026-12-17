import AVFoundation
import SwiftUI
#if os(iOS)
import CallKit
#elseif os(macOS)
import AppKit
#endif

@MainActor
struct IrisCallPermissions {
    var status: (AVMediaType) -> AVAuthorizationStatus = { AVCaptureDevice.authorizationStatus(for: $0) }
    var request: (AVMediaType) async -> Bool = { await AVCaptureDevice.requestAccess(for: $0) }

    func error(video: Bool) async -> String? {
        // Device discovery can stall the main thread. The media engine opens
        // capture hardware on its own queue after the call is answered.
        for type in video ? [AVMediaType.audio, .video] : [.audio] {
            switch status(type) {
            case .authorized:
                continue
            case .notDetermined:
                if await request(type) { continue }
            default:
                break
            }
            return type == .audio
                ? "Allow microphone access in Settings to call."
                : "Allow camera access in Settings for video calls."
        }
        return nil
    }
}

#if os(iOS)
protocol IrisCallSystemCallReporting: AnyObject {
    func reportNewIncomingCall(with uuid: UUID, update: CXCallUpdate, completion: @escaping (Error?) -> Void)
    func reportCall(with uuid: UUID, updated update: CXCallUpdate)
    func reportCall(with uuid: UUID, endedAt dateEnded: Date?, reason endedReason: CXCallEndedReason)
    func reportOutgoingCall(with uuid: UUID, connectedAt dateConnected: Date?)
}

private final class IrisCallKitReporter: IrisCallSystemCallReporting {
    private let provider: CXProvider
    init(_ provider: CXProvider) { self.provider = provider }
    func reportNewIncomingCall(with uuid: UUID, update: CXCallUpdate, completion: @escaping (Error?) -> Void) {
        provider.reportNewIncomingCall(with: uuid, update: update, completion: completion)
    }
    func reportCall(with uuid: UUID, updated update: CXCallUpdate) {
        provider.reportCall(with: uuid, updated: update)
    }
    func reportCall(with uuid: UUID, endedAt dateEnded: Date?, reason endedReason: CXCallEndedReason) {
        provider.reportCall(with: uuid, endedAt: dateEnded, reason: endedReason)
    }
    func reportOutgoingCall(with uuid: UUID, connectedAt dateConnected: Date?) {
        provider.reportOutgoingCall(with: uuid, connectedAt: dateConnected)
    }
}
#endif

@MainActor
final class IrisCallController: NSObject, ObservableObject {
    nonisolated let localSurface = IrisCallVideoSurface()
    nonisolated let remoteSurface = IrisCallVideoSurface()
    @Published private(set) var quality = IrisCallQuality.automatic
    @Published private(set) var customKilobits = 2_000
#if os(iOS)
    @Published private(set) var audioRoute = IrisCallAudioRoute()
    @Published private(set) var canFlipCamera = IrisCallCamera.canFlipCamera
    private let audioRouting: IrisCallAudioRouting?
#endif
    @Published private(set) var presentedCall: CallSnapshot?
    @Published private(set) var startingVideo: Bool?
    @Published private(set) var localCameraMirrored = true
    private var dismissalTask: Task<Void, Never>?
    private(set) var call: CallSnapshot?
    private let dispatch: (AppAction) -> Void
    private let sendMedia: ((AppAction, @escaping () -> Bool) -> Void)?
    private nonisolated let sendGate = IrisCallSendGate()
    private nonisolated let outgoing = IrisCallMediaHandoff<(AppAction, () -> Bool)>()
    private nonisolated let mediaNow: () -> TimeInterval
    private let showError: (String) -> Void
    private var audioActive = true
    private var toneAudioReady = true
    private var mediaCallID: String?
    private var endingCallID: String?
    private var pendingMuted: Bool?
    private var pendingVideo: Bool?
    private var permissionRequestID: UUID?
    private var callPreferences: PreferencesSnapshot?
    private var startDispatched = false
    private let tones: IrisCallTones?
    private let permissionAccess: IrisCallPermissions
    private let mediaForTesting: IrisCallMediaHandling?
#if os(macOS)
    private let desktopAlerts = IrisDesktopCallAlerts()
    lazy var screenSharing: IrisCallScreenShareSession = {
        let media = self.media
        return IrisCallScreenShareSession(capture: IrisMacScreenShare(), changeVideo: { [weak self] id, video, screen in
            media.setScreenSharing(screen)
            guard let self, self.call?.callId == id, self.call?.phase == "connected", self.endingCallID != id else { return }
            self.pendingVideo = video
            self.updateHardware()
            self.dispatch(.setCallVideoEnabled(enabled: video))
        }, frame: { id, pixel, timestamp in
            media.captureScreenFrame(callID: id, pixel: pixel, timestamp: timestamp)
        }, changed: { [weak self] in self?.objectWillChange.send() }, error: { [weak self] in self?.showError($0) })
    }()

    func chooseScreenShare() {
        guard let call, endingCallID != call.callId else { return }
        screenSharing.choose(callID: call.callId, connected: call.phase == "connected",
                             videoCapable: call.videoCapable, camera: pendingVideo ?? call.video)
    }

    lazy var audioDevices = IrisMacCallAudioDevices { [weak self] selection, completion in
        guard let self else { completion(false); return }
        self.media.setAudioDevices(selection) { [weak self] succeeded in
            Task { @MainActor in
                if !succeeded { self?.showError("Couldn’t change the audio device.") }
                completion(succeeded)
            }
        }
    }

    lazy var cameraDevices = IrisMacCallCameraDevices { [weak self] id, completion in
        guard let self else { completion(false); return }
        self.media.setCameraDevice(id) { [weak self] succeeded in
            Task { @MainActor in
                if !succeeded { self?.showError("Couldn’t change the camera.") }
                completion(succeeded)
            }
        }
    }
#endif
    private lazy var media: IrisCallMediaHandling = {
        if let mediaForTesting { return mediaForTesting }
        let engine = IrisCallMediaEngine(
            send: { [weak self] id, kind, timestamp, key, data, captureAllowed in
                self?.sendCapturedMedia(callID: id, kind: kind, timestampUs: timestamp,
                                        keyFrame: key, data: data, captureAllowed: captureAllowed)
            },
            frame: { [localSurface, remoteSurface] id, local, pixel in
                (local ? localSurface : remoteSurface).present(pixel, callID: id)
            },
            connectionChanged: { [weak self] id, connected in
                Task { @MainActor in
                    guard let self, self.call?.callId == id, self.endingCallID != id else { return }
                    self.dispatch(.setCallMediaConnected(callId: id, connected: connected))
                }
            },
            requestKeyFrame: { [weak self] id in
                Task { @MainActor in
                    guard let self, self.call?.callId == id, self.endingCallID != id else { return }
                    self.dispatch(.requestCallKeyFrame(callId: id))
                }
            },
            failed: { [weak self] id, message in
                Task { @MainActor in
                    guard let self, self.call?.callId == id, self.endingCallID != id else { return }
                    self.showError(message)
                    self.end()
                }
            }
        )
        engine.cameraMirrored = { [weak self] mirrored in
            Task { @MainActor in self?.localCameraMirrored = mirrored }
        }
#if os(macOS)
        engine.screenShareFailed = { [weak self] id in
            Task { @MainActor in
                guard let self, self.call?.callId == id, self.screenSharing.isSharing else { return }
                self.screenSharing.stop()
                self.showError("Couldn’t share the screen.")
            }
        }
#endif
        return engine
    }()
#if os(iOS)
    var onBackgroundPushRecoveryEnded: (() -> Void)?
    private var pendingPushCallID: String?
    private var pushRecoveryTask: Task<Void, Never>?
    private var pushReportCompletion: (() -> Void)?
    private var provider: CXProvider?
    private var systemCallReporter: IrisCallSystemCallReporting?
    private let systemCalls = CXCallController()
    private var systemCallID: UUID?
    private var systemCallCoreID: String?
    private var systemOutgoing = false
    private var systemConnected = false
    private var answerWithVoice = false
    private var fallbackAudioSessionActive = false
#endif

    init(dispatch: @escaping (AppAction) -> Void,
         showError: @escaping (String) -> Void,
         sendMedia: ((AppAction, @escaping () -> Bool) -> Void)? = nil,
         mediaForTesting: IrisCallMediaHandling? = nil,
         tonesForTesting: IrisCallTones? = nil,
         permissionAccess: IrisCallPermissions? = nil,
         mediaNow: @escaping () -> TimeInterval = { ProcessInfo.processInfo.systemUptime }) {
        self.dispatch = dispatch
        self.showError = showError
        self.sendMedia = sendMedia
        self.mediaNow = mediaNow
        self.mediaForTesting = mediaForTesting
        self.tones = tonesForTesting ?? (mediaForTesting == nil ? IrisCallTones() : nil)
        self.permissionAccess = permissionAccess ?? IrisCallPermissions()
#if os(iOS)
        self.audioRouting = mediaForTesting == nil ? IrisCallAudioRouting() : nil
#endif
        super.init()
#if os(iOS)
        audioRouting?.onChange = { [weak self] in self?.audioRoute = $0 }
        audioRouting?.refresh()
#endif
#if os(iOS) && !targetEnvironment(simulator)
        guard mediaForTesting == nil else { return }
        let configuration = CXProviderConfiguration()
        configuration.supportsVideo = true
        configuration.supportedHandleTypes = [.generic]
        configuration.maximumCallsPerCallGroup = 1
        configuration.includesCallsInRecents = false
        let provider = CXProvider(configuration: configuration)
        provider.setDelegate(self, queue: .main)
        self.provider = provider
        self.systemCallReporter = IrisCallKitReporter(provider)
        audioActive = false
        toneAudioReady = false
#endif
    }

    nonisolated func sendCapturedMedia(callID id: String, kind: UInt8, timestampUs timestamp: UInt64,
                                     keyFrame key: Bool, data: Data, captureAllowed: @escaping () -> Bool) {
        let ticket = sendGate.permission(callID: id, kind: kind)
        let deadline = mediaNow() + 0.1
        let allowed = { [mediaNow] in
            let timely = mediaNow() < deadline
#if DEBUG
            if kind == 1, !timely { IrisCallAudioContinuityProbe.shared.event(.controllerDeadlineChecksExpired) }
#endif
            return timely && captureAllowed() && ticket()
        }
        guard allowed() else {
#if DEBUG
            if kind == 1 {
                IrisCallAudioContinuityProbe.shared.event(.controllerRejected)
            }
#endif
            return
        }
        let action = AppAction.sendCallMedia(callId: id, kind: kind, timestampUs: timestamp, keyFrame: key, data: data)
        guard outgoing.append((action, allowed), kind: kind) else { return }
        Task { @MainActor [weak self, outgoing] in
            for (action, allowed) in outgoing.take() {
                guard let self, allowed(),
                      case .sendCallMedia(let id, let kind, _, _, _) = action,
                      self.call?.callId == id, self.endingCallID != id,
                      self.call?.phase == "connected", self.audioActive,
                      kind == 1 ? !(self.pendingMuted ?? self.call?.muted ?? true) :
                        (self.pendingVideo ?? self.call?.video ?? false) else {
#if DEBUG
                    if case .sendCallMedia(_, 1, _, _, _) = action {
                        IrisCallAudioContinuityProbe.shared.event(.controllerRejected)
                    }
#endif
                    continue
                }
                if let sendMedia = self.sendMedia { sendMedia(action, allowed) }
                else if allowed() { self.dispatch(action) }
            }
        }
    }

    func start(chatID: String, video: Bool) {
        guard permissionRequestID == nil, call == nil || call?.phase == "ended" else { return }
        let requestID = UUID()
        permissionRequestID = requestID
        startingVideo = video
        Task { @MainActor [weak self] in
            guard let self else { return }
            let error = await self.permissionAccess.error(video: video)
            guard self.permissionRequestID == requestID else { return }
            if let error { self.startFailed(); self.showError(error); return }
            self.startDispatched = true
            self.dispatch(.startCall(chatId: chatID, video: video))
        }
    }

    func startFailed() {
        permissionRequestID = nil
        startingVideo = nil
        startDispatched = false
    }

    func answer(voiceOnly: Bool = false) {
        guard let call, call.phase == "incoming", endingCallID != call.callId else { return }
#if os(iOS)
        if let systemCallID {
            answerWithVoice = voiceOnly
            systemCalls.request(CXTransaction(action: CXAnswerCallAction(call: systemCallID))) { [weak self] error in
                if error != nil {
                    Task { @MainActor in self?.answerInApp(callID: call.callId, voiceOnly: voiceOnly) }
                }
            }
            return
        }
#endif
        answerInApp(callID: call.callId, voiceOnly: voiceOnly)
    }

    private func answerInApp(callID: String, voiceOnly: Bool, completion: ((Bool) -> Void)? = nil) {
        Task { @MainActor [weak self] in
            guard let self, let current = self.call, current.callId == callID,
                  current.phase == "incoming", self.endingCallID != callID else { completion?(false); return }
            guard await self.permissions(video: current.video && !voiceOnly),
                  self.call?.callId == callID, self.call?.phase == "incoming", self.endingCallID != callID else {
                completion?(false)
                self.dispatch(.endCall(callId: callID))
                return
            }
            if voiceOnly { self.dispatch(.answerCallWithVoice(callId: callID)) }
            else { self.dispatch(.answerCall(callId: callID)) }
            completion?(true)
        }
    }

    func end() {
#if os(iOS)
        toneAudioReady = false
        pendingPushCallID = nil
        pushRecoveryTask?.cancel()
        pushRecoveryTask = nil
#endif
        startFailed()
        tones?.update(nil)
        IrisAudioActivity.setCallActive(false)
        guard let call else {
#if os(iOS)
            updateSystemCall(nil)
#endif
            return
        }
        endingCallID = call.callId
        self.call = nil
        pendingMuted = nil
        pendingVideo = nil
#if os(macOS)
        screenSharing.stop(restoreCamera: false)
#endif
        presentedCall = nil
        dismissalTask?.cancel()
        dismissalTask = nil
        sendGate.update(callID: nil, muted: true, video: false)
        // Stop capture immediately; don't wait for a network round trip.
        media.stop()
        mediaCallID = nil
        localCameraMirrored = true
        localSurface.setCallID(nil)
        remoteSurface.setCallID(nil)
#if os(iOS)
        updateSystemCall(nil)
#elseif os(macOS)
        desktopAlerts.update(nil)
#endif
        dispatch(.endCall(callId: call.callId))
    }

    func toggleMuted() {
        guard let call, endingCallID != call.callId else { return }
        let muted = !(pendingMuted ?? call.muted)
        pendingMuted = muted
        updateHardware()
        dispatch(.setCallMuted(muted: muted))
#if os(iOS)
        if let systemCallID {
            systemCalls.request(CXTransaction(action: CXSetMutedCallAction(call: systemCallID, muted: muted))) { _ in }
        }
#endif
    }

    func toggleCamera() {
#if os(macOS)
        guard !screenSharing.isSharing, !screenSharing.isChoosing else { return }
#endif
        guard let call, call.videoCapable, endingCallID != call.callId else { return }
        if pendingVideo ?? call.video {
            pendingVideo = false
            updateHardware()
            dispatch(.setCallVideoEnabled(enabled: false))
            return
        }
        Task { @MainActor [weak self] in
            guard let self, await self.permissions(video: true), self.call?.callId == call.callId,
                  self.endingCallID != call.callId else { return }
            self.pendingVideo = true
            self.updateHardware()
            self.dispatch(.setCallVideoEnabled(enabled: true))
        }
    }

    func flipCamera() {
#if os(iOS)
        guard let call, call.videoCapable, pendingVideo ?? call.video, endingCallID != call.callId else { return }
        media.flipCamera()
#endif
    }

    func toggleSpeaker() {
#if os(iOS)
        do { try audioRouting?.toggleSpeaker() }
        catch { showError("Couldn’t change the speaker.") }
#endif
    }

    func setQuality(_ quality: IrisCallQuality, customKilobits: Int? = nil) {
        let custom = min(10_000, max(100, customKilobits ?? self.customKilobits))
        dispatch(.setCallQuality(quality: quality.rawValue, maxBitrateBps: UInt32(custom * 1_000)))
    }

    func update(_ snapshot: CallSnapshot?, preferences: PreferencesSnapshot? = nil, error: String? = nil,
                accountID: String? = nil) {
        if let preferences { callPreferences = preferences }
        var snapshot = snapshot
        if let candidate = snapshot ?? call, !allowsCall(candidate) {
            if call?.callId == candidate.callId { end() }
            else { dispatch(.endCall(callId: candidate.callId)) }
            snapshot = nil
        }
#if os(iOS)
        if pendingPushCallID != nil {
            // Startup may emit several empty snapshots before the queued push
            // reaches the restored core. Keep the system call visible meanwhile.
            if snapshot == nil { return }
            self.pendingPushCallID = nil
            pushRecoveryTask?.cancel()
            pushRecoveryTask = nil
        }
#endif
        if snapshot?.callId != endingCallID { endingCallID = nil }
        let activeSnapshot = snapshot?.callId == endingCallID ? nil : snapshot
        IrisAudioActivity.setCallActive(activeSnapshot != nil && activeSnapshot?.phase != "ended")
        let previousID = call?.callId
        call = activeSnapshot
#if os(macOS)
        screenSharing.reconcile(callID: activeSnapshot?.callId, connected: activeSnapshot?.phase == "connected")
#endif
        if (activeSnapshot != nil && activeSnapshot?.phase != "ended") || (startDispatched && error != nil) {
            startFailed()
        }
        if previousID != activeSnapshot?.callId {
            pendingMuted = nil
            pendingVideo = nil
        }
        if pendingMuted == activeSnapshot?.muted { pendingMuted = nil }
        if pendingVideo == activeSnapshot?.video { pendingVideo = nil }
        if let preferences {
            quality = IrisCallQuality(rawValue: preferences.callQuality) ?? .automatic
            customKilobits = Int(preferences.callMaxBitrateBps / 1_000)
        }
        if previousID != activeSnapshot?.callId || activeSnapshot?.phase == "ended" || activeSnapshot == nil {
            media.stop()
            localCameraMirrored = true
            localSurface.setCallID(nil)
            remoteSurface.setCallID(nil)
        }
        if let activeSnapshot, activeSnapshot.phase == "connected" {
            media.setQuality(quality, customKilobits: customKilobits)
            media.adapt(targetBitrate: activeSnapshot.targetBitrateBps, keyFrameGeneration: activeSnapshot.keyFrameGeneration)
            media.start(IrisCallMediaSession(callID: activeSnapshot.callId, videoCapable: activeSnapshot.videoCapable))
            remoteSurface.setCallID(activeSnapshot.remoteVideo ? activeSnapshot.callId : nil)
        }
#if os(iOS)
        updateSystemCall(activeSnapshot)
#elseif os(macOS)
        if mediaForTesting == nil {
            if activeSnapshot != nil && activeSnapshot?.phase != "ended" {
                audioDevices.start()
                if activeSnapshot?.videoCapable == true { cameraDevices.start() }
            }
            desktopAlerts.update(activeSnapshot, accountID: accountID)
        }
#endif
        updateHardware()
        updatePresentation(snapshot, previousID: previousID)
    }

    private func allowsCall(_ snapshot: CallSnapshot) -> Bool {
        guard let preferences = callPreferences else { return true }
        guard !preferences.blockedOwnerPubkeys.contains(snapshot.chatId) else { return false }
        // Accepted-contact eligibility is checked by the shared core, including
        // outgoing chat history. The shell only applies these immediate vetoes.
        return snapshot.videoCapable ? preferences.videoCallsEnabled : preferences.voiceCallsEnabled
    }

    private func updatePresentation(_ snapshot: CallSnapshot?, previousID: String?) {
        if snapshot?.callId != previousID {
            dismissalTask?.cancel()
            dismissalTask = nil
        }
        guard let snapshot else { presentedCall = nil; return }
        if snapshot.callId == endingCallID {
            presentedCall = nil
            // Core keeps the terminal snapshot until dismissed. The call record
            // has already been saved; clearing the overlay doesn't remove it.
            if snapshot.phase == "ended" { dispatch(.endCall(callId: snapshot.callId)) }
            return
        }
        presentedCall = snapshot
        guard snapshot.phase == "ended", dismissalTask == nil else { return }
        // Match Signal: local hangup closes immediately, remote end/failure
        // remains briefly so the person can read what happened.
        dismissalTask = Task { @MainActor [weak self] in
            do { try await Task.sleep(nanoseconds: 1_500_000_000) }
            catch { return }
            guard let self, self.call?.callId == snapshot.callId,
                  self.call?.phase == "ended" else { return }
            self.end()
        }
    }

    func receiveMedia(callID: String, kind: UInt8, sequence: UInt32, timestampUs: UInt64, keyFrame: Bool, data: Data) {
        guard call?.callId == callID, call?.phase == "connected", endingCallID != callID,
              kind == 1 || call?.remoteVideo == true else { return }
        media.receive(callID: callID, kind: kind, sequence: sequence, timestampUs: timestampUs, keyFrame: keyFrame, data: data)
    }

    private func updateHardware() {
        tones?.update(toneAudioReady && call?.callId != endingCallID ? call : nil)
        let active = call?.phase == "connected" && audioActive && call?.callId != endingCallID
        let id = active ? call?.callId : nil
        mediaCallID = id
        sendGate.update(callID: id, muted: pendingMuted ?? call?.muted ?? true,
                        video: active && (pendingVideo ?? call?.video ?? false))
        localSurface.setCallID(active && (pendingVideo ?? call?.video ?? false) ? id : nil)
        media.configure(callID: id, muted: pendingMuted ?? call?.muted ?? true,
                        video: active && (pendingVideo ?? call?.video ?? false))
    }

    private func permissions(video: Bool) async -> Bool {
        if let error = await permissionAccess.error(video: video) {
            showError(error)
            return false
        }
        return true
    }

#if os(iOS)
    func outgoingAudioSessionConfigured() {
        guard call?.outgoing == true, call?.callId != endingCallID else { return }
        // Local progress tones can play before CallKit activates call media.
        // Microphone and camera remain gated by connected + audioActive.
        toneAudioReady = true
        updateHardware()
    }

    func configureAudioSession(video: Bool) throws {
        // Unlike ambient audio, call audio remains audible with the Ring/Silent
        // switch set to silent. Use the same session for progress tones and media.
        try AVAudioSession.sharedInstance().setCategory(.playAndRecord,
            mode: video ? .videoChat : .voiceChat, options: [.allowBluetooth])
        try AVAudioSession.sharedInstance().setPreferredSampleRate(48_000)
        try AVAudioSession.sharedInstance().setPreferredIOBufferDuration(0.02)
        audioRouting?.refresh()
    }

    func setSystemCallReporterForTesting(_ reporter: IrisCallSystemCallReporting?) {
        systemCallReporter = reporter
    }

    func receivePushInvite(_ invite: CallSnapshot?, completion: @escaping () -> Void) {
        guard let invite, allowsCall(invite) else {
            // iOS requires every delivered VoIP push to be reported, even if it
            // expired or the sender was blocked since subscription registration.
            reportUnavailablePush(completion: completion)
            return
        }
        if endingCallID == invite.callId
            || systemCallCoreID == invite.callId
            || call?.callId == invite.callId
            || invite.phase == "ended"
        {
            // iOS 13+ requires reporting every VoIP push to CallKit even when
            // duplicate, already ended, or arriving after a local decline.
            reportUnavailablePush(completion: completion)
            return
        }
        if let call, call.phase != "ended", call.callId != invite.callId {
            // Report the push as required without replacing the active call.
            // The core will send the authenticated busy response over FIPS.
            reportUnavailablePush(completion: completion)
            return
        }
        pushReportCompletion = completion
        update(invite)
        if let remaining = pushReportCompletion {
            pushReportCompletion = nil
            reportUnavailablePush(completion: remaining)
            return
        }
        guard call?.callId == invite.callId, endingCallID != invite.callId else { return }
        pendingPushCallID = invite.callId
        pushRecoveryTask?.cancel()
        pushRecoveryTask = Task { [weak self] in
            do { try await Task.sleep(nanoseconds: 5_000_000_000) } catch { return }
            guard let self, self.pendingPushCallID == invite.callId else { return }
            self.pendingPushCallID = nil
            self.end()
            self.onBackgroundPushRecoveryEnded?()
        }
    }

    private func reportUnavailablePush(completion: @escaping () -> Void) {
        guard let reporter = systemCallReporter else { completion(); return }
        let id = UUID()
        let update = CXCallUpdate()
        update.localizedCallerName = "Iris call"
        reporter.reportNewIncomingCall(with: id, update: update) { _ in
            reporter.reportCall(with: id, endedAt: Date(), reason: .failed)
            completion()
        }
    }

    private func updateSystemCall(_ snapshot: CallSnapshot?) {
        let pushCompletion = pushReportCompletion
        pushReportCompletion = nil
        var pushCompletionHandled = false
        defer {
            if let pushCompletion, !pushCompletionHandled {
                reportUnavailablePush(completion: pushCompletion)
            }
        }
        guard let reporter = systemCallReporter else {
            if let pushCompletion {
                pushCompletionHandled = true
                pushCompletion()
            }
            // Controller tests supply a media backend and avoid all system devices.
            guard mediaForTesting == nil else { return }
            if let snapshot, (snapshot.outgoing || snapshot.phase == "connected"), snapshot.phase != "ended", !fallbackAudioSessionActive {
                do {
                    try configureAudioSession(video: snapshot.videoCapable)
                    try AVAudioSession.sharedInstance().setActive(true)
                    fallbackAudioSessionActive = true
                    audioRouting?.refresh()
                } catch { showError("Couldn’t start call audio.") }
            } else if fallbackAudioSessionActive && (snapshot == nil || snapshot?.phase == "ended") {
                fallbackAudioSessionActive = false
                try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
            }
            toneAudioReady = fallbackAudioSessionActive
            return
        }
        guard let snapshot, snapshot.phase != "ended" else {
            if let systemCallID {
                reporter.reportCall(with: systemCallID, endedAt: Date(), reason: .remoteEnded)
            }
            systemCallID = nil
            systemCallCoreID = nil
            systemConnected = false
            audioActive = false
            toneAudioReady = false
            return
        }
        if systemCallCoreID != snapshot.callId {
            toneAudioReady = false
            if let systemCallID { reporter.reportCall(with: systemCallID, endedAt: Date(), reason: .remoteEnded) }
            let id = UUID()
            systemCallID = id
            systemCallCoreID = snapshot.callId
            systemOutgoing = snapshot.outgoing
            systemConnected = false
            answerWithVoice = false
            let update = CXCallUpdate()
            update.remoteHandle = CXHandle(type: .generic, value: snapshot.peerName)
            update.localizedCallerName = snapshot.peerName
            update.hasVideo = snapshot.videoCapable
            update.supportsHolding = false
            update.supportsGrouping = false
            update.supportsUngrouping = false
            update.supportsDTMF = false
            if systemOutgoing {
                let action = CXStartCallAction(call: id, handle: update.remoteHandle!)
                action.isVideo = snapshot.videoCapable
                if mediaForTesting == nil {
                    systemCalls.request(CXTransaction(action: action)) { [weak self] error in
                        guard error != nil else { return }
                        Task { @MainActor in self?.systemCallFailed(id: id) }
                    }
                }
                reporter.reportCall(with: id, updated: update)
            } else {
                pushCompletionHandled = true
                reporter.reportNewIncomingCall(with: id, update: update) { [weak self] error in
                    pushCompletion?()
                    Task { @MainActor in
                        // Cancellation can beat CallKit's asynchronous report.
                        guard let self, self.systemCallID == id else {
                            if error == nil { reporter.reportCall(with: id, endedAt: Date(), reason: .remoteEnded) }
                            return
                        }
                        if error != nil { self.systemCallFailed(id: id) }
                    }
                }
            }
        }
        if snapshot.phase == "connected", !systemConnected {
            systemConnected = true
            if let systemCallID {
                let update = CXCallUpdate()
                update.hasVideo = snapshot.videoCapable
                reporter.reportCall(with: systemCallID, updated: update)
            }
            if systemOutgoing, let systemCallID { reporter.reportOutgoingCall(with: systemCallID, connectedAt: Date()) }
        }
    }

    private func systemCallFailed(id: UUID) {
        guard systemCallID == id else { return }
        showError("Couldn’t start the system call.")
        end()
    }
#endif

}

#if os(iOS)
extension IrisCallController: @preconcurrency CXProviderDelegate {
    func providerDidReset(_ provider: CXProvider) { end(); audioActive = false }

    func provider(_ provider: CXProvider, perform action: CXStartCallAction) {
        guard action.callUUID == systemCallID, let call else { action.fail(); return }
        do {
            try configureAudioSession(video: call.videoCapable)
            provider.reportOutgoingCall(with: action.callUUID, startedConnectingAt: Date())
            action.fulfill()
            outgoingAudioSessionConfigured()
        } catch { action.fail(); end() }
    }

    func provider(_ provider: CXProvider, perform action: CXAnswerCallAction) {
        guard action.callUUID == systemCallID, let call else { action.fail(); return }
        do { try configureAudioSession(video: call.videoCapable && !answerWithVoice) }
        catch { action.fail(); end(); return }
        answerInApp(callID: call.callId, voiceOnly: answerWithVoice) { success in
            if success { action.fulfill() } else { action.fail() }
        }
    }

    func provider(_ provider: CXProvider, perform action: CXEndCallAction) {
        guard action.callUUID == systemCallID else { action.fulfill(); return }
        end()
        action.fulfill()
    }

    func provider(_ provider: CXProvider, perform action: CXSetMutedCallAction) {
        guard action.callUUID == systemCallID, call?.phase != "ended" else { action.fail(); return }
        pendingMuted = action.isMuted
        updateHardware()
        dispatch(.setCallMuted(muted: action.isMuted))
        action.fulfill()
    }

    func provider(_ provider: CXProvider, didActivate audioSession: AVAudioSession) {
#if DEBUG
        IrisCallAudioContinuityProbe.shared.event(.sessionActivations)
#endif
        audioActive = true
        toneAudioReady = true
        audioRouting?.refresh()
        updateHardware()
    }

    func provider(_ provider: CXProvider, didDeactivate audioSession: AVAudioSession) {
#if DEBUG
        IrisCallAudioContinuityProbe.shared.event(.sessionDeactivations)
#endif
        audioActive = false
        toneAudioReady = false
        updateHardware()
    }
}
#endif
