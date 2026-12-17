import SwiftUI

struct IrisChatCallButtons: View {
    @ObservedObject var manager: AppManager
    @ObservedObject private var controller: IrisCallController
    let chatID: String

    init(manager: AppManager, chatID: String) {
        self.manager = manager
        self.controller = manager.calls
        self.chatID = chatID
    }

    var body: some View {
        if !chatID.hasPrefix("group:"), !manager.isUserBlocked(chatID) {
            HStack(spacing: 0) {
                if manager.state.preferences.videoCallsEnabled {
                    Button { manager.calls.start(chatID: chatID, video: true) } label: {
                        callIcon("video.fill", video: true)
                    }
                    .accessibilityLabel("Video call")
                    .accessibilityIdentifier("startVideoCallButton")
                    .irisCallControlHelp("Video call")
                }
                if manager.state.preferences.voiceCallsEnabled {
                    Button { manager.calls.start(chatID: chatID, video: false) } label: {
                        callIcon("phone.fill", video: false)
                    }
                    .accessibilityLabel("Voice call")
                    .accessibilityIdentifier("startVoiceCallButton")
                    .irisCallControlHelp("Voice call")
                }
            }
            .font(.system(size: 20, weight: .regular))
            .buttonStyle(IrisHeaderButtonStyle())
            .disabled(controller.startingVideo != nil || (manager.state.call != nil && manager.state.call?.phase != "ended"))
        }
    }

    private func callIcon(_ name: String, video: Bool) -> some View {
        ZStack {
            Image(systemName: name).opacity(controller.startingVideo == video ? 0 : 1)
            if controller.startingVideo == video { ProgressView().controlSize(.small) }
        }
        .frame(width: 44, height: 44)
        .contentShape(Rectangle())
    }
}

struct IrisCallOverlay: View {
    @ObservedObject var controller: IrisCallController
    let voiceEnabled: Bool

    var body: some View {
        if let call = controller.presentedCall {
            IrisCallScreen(controller: controller, call: call, voiceEnabled: voiceEnabled)
        }
    }
}

struct IrisCallControlBarLayout: Equatable {
    static let standard = Self(buttonSize: 58, spacing: 20, iconSize: 23)

    let buttonSize: CGFloat
    let spacing: CGFloat
    let iconSize: CGFloat

    static func resolve(availableWidth: CGFloat, buttonCount: Int) -> Self {
        let defaultSize = standard.buttonSize
        let defaultSpacing = standard.spacing
        let defaultIcon = standard.iconSize
        guard buttonCount > 1, availableWidth > 0 else { return standard }
        let count = CGFloat(buttonCount)
        let gaps = CGFloat(buttonCount - 1)
        if count * defaultSize + gaps * defaultSpacing <= availableWidth {
            return standard
        }
        let minComfortSpacing: CGFloat = 12
        let spacingForDefaultSize = floor((availableWidth - count * defaultSize) / gaps)
        if spacingForDefaultSize >= minComfortSpacing {
            return Self(buttonSize: defaultSize, spacing: spacingForDefaultSize, iconSize: defaultIcon)
        }
        let minTouchSize: CGFloat = 44
        let sizeWithMinSpacing = floor((availableWidth - gaps * minComfortSpacing) / count)
        if sizeWithMinSpacing >= minTouchSize {
            let buttonSize = min(defaultSize, sizeWithMinSpacing)
            let spacing = min(defaultSpacing, floor((availableWidth - count * buttonSize) / gaps))
            let iconSize = max(19, (buttonSize * (defaultIcon / defaultSize)).rounded())
            return Self(buttonSize: buttonSize, spacing: spacing, iconSize: iconSize)
        }
        let spacing = max(4, floor((availableWidth - count * minTouchSize) / gaps))
        let buttonSize = max(36, min(minTouchSize, floor((availableWidth - gaps * spacing) / count)))
        let iconSize = max(17, (buttonSize * (defaultIcon / defaultSize)).rounded())
        return Self(buttonSize: buttonSize, spacing: spacing, iconSize: iconSize)
    }

    func totalWidth(buttonCount: Int) -> CGFloat {
        guard buttonCount > 0 else { return 0 }
        return CGFloat(buttonCount) * buttonSize + CGFloat(max(0, buttonCount - 1)) * spacing
    }
}

struct IrisCallScreen: View {
    @ObservedObject var controller: IrisCallController
    let call: CallSnapshot
    let voiceEnabled: Bool
    @State private var showsQuality = false
#if os(macOS)
    @State private var showsAudioDevices = false
#endif

    var body: some View {
        GeometryReader { geometry in
            ZStack {
                Color(red: 0.08, green: 0.075, blue: 0.12)
                if call.phase == "connected", call.remoteVideo {
                    IrisCallVideoView(surface: controller.remoteSurface)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
                LinearGradient(colors: [.black.opacity(0.5), .clear, .black.opacity(0.65)], startPoint: .top, endPoint: .bottom)
                VStack(spacing: 12) {
                    Text(call.peerName)
                        .font(.system(size: 30, weight: .semibold, design: .rounded))
                        .lineLimit(2)
                    status
                        .font(.subheadline)
                        .foregroundStyle(.white.opacity(0.75))
#if os(macOS)
                    if controller.screenSharing.isSharing {
                        Label("You’re sharing your screen", systemImage: "rectangle.on.rectangle")
                            .font(.subheadline.weight(.medium))
                            .accessibilityIdentifier("screenSharingStatus")
                    }
#endif
                    Spacer()
                    if !call.remoteVideo || call.phase != "connected" {
                        Text(String(call.peerName.prefix(1)).uppercased())
                            .font(.system(size: 64, weight: .medium, design: .rounded))
                            .frame(width: 132, height: 132)
                            .background(.white.opacity(0.1), in: Circle())
                    }
                    Spacer()
                    if call.remoteMuted && call.phase == "connected" {
                        Label("Their microphone is off", systemImage: "mic.slash.fill")
                            .font(.footnote).foregroundStyle(.white.opacity(0.7))
                    }
                    controls(layout: IrisCallControlBarLayout.resolve(
                        availableWidth: max(0, geometry.size.width - 48),
                        buttonCount: activeControlCount
                    ))
                        .padding(.bottom, 20)
                }
                .padding(.horizontal, 24)
                .padding(.top, max(geometry.safeAreaInsets.top, 24) + 20)
                .padding(.bottom, geometry.safeAreaInsets.bottom)

                if call.video, call.phase == "connected" {
                    VStack {
                        HStack {
                            Spacer()
                            IrisCallVideoView(surface: controller.localSurface)
                                .scaleEffect(x: localPreviewMirrored ? -1 : 1, y: 1)
                                .frame(width: isSharingScreen ? 160 : 104, height: isSharingScreen ? 100 : 138)
                                .background(.black).clipShape(RoundedRectangle(cornerRadius: 16))
                                .accessibilityLabel(isSharingScreen ? "Your screen" : "Your camera")
                        }
                        Spacer()
                    }
                    .padding(.trailing, 18).padding(.top, 130 + geometry.safeAreaInsets.top)
                    .allowsHitTesting(false)
                }
                if call.videoCapable, call.phase != "ended" {
                    VStack {
                        HStack {
                            Spacer()
                            Button { showsQuality = true } label: {
                                Image(systemName: "slider.horizontal.3")
                                    .font(.title3).padding(12)
                                    .background(.black.opacity(0.25), in: Circle())
                            }
                            .buttonStyle(.irisPlain)
                            .accessibilityLabel("Video quality")
                            .accessibilityIdentifier("callQualityButton")
                            .irisCallControlHelp("Video quality", onDarkBackground: true)
                        }
                        Spacer()
                    }
                    .padding(.horizontal, 16).padding(.top, max(geometry.safeAreaInsets.top, 24))
                }
            }
            .foregroundStyle(.white)
            .ignoresSafeArea()
            .accessibilityIdentifier("callScreen")
            .sheet(isPresented: $showsQuality) { IrisCallQualitySheet(controller: controller) }
#if os(macOS)
            .sheet(isPresented: $showsAudioDevices) {
                IrisCallAudioDevicesSheet(
                    devices: controller.audioDevices,
                    cameras: controller.cameraDevices,
                    showCamera: call.videoCapable,
                    cameraDisabled: controller.screenSharing.isSharing || controller.screenSharing.isChoosing
                )
            }
#endif
        }
    }

    private var isSharingScreen: Bool {
#if os(macOS)
        return controller.screenSharing.isSharing
#else
        return false
#endif
    }

    private var localPreviewMirrored: Bool {
        !isSharingScreen && controller.localCameraMirrored
    }

    private var cameraOn: Bool { call.video && !isSharingScreen }

    private var activeControlCount: Int {
        var count = 2 // Mute + End
        if call.videoCapable { count += 1 }
#if os(iOS)
        if call.videoCapable && cameraOn && controller.canFlipCamera { count += 1 }
        count += 1 // Speaker / Audio route
#elseif os(macOS)
        if call.videoCapable && call.phase == "connected" { count += 1 }
        count += 1 // Devices / Audio
#endif
        return count
    }

    @ViewBuilder private var status: some View {
        if call.phase == "incoming" { Text(call.videoCapable ? "Incoming video call" : "Incoming voice call") }
        else if call.phase == "ringing" { Text("Ringing…") }
        else if call.phase == "outgoing" { Text("Calling…") }
        else if call.phase == "ended" { Text(call.endReason ?? "Call ended") }
        else if !call.mediaConnected { Text("Connecting…") }
        else if let seconds = call.connectedAtSecs {
            Text(Date(timeIntervalSince1970: TimeInterval(seconds)), style: .timer)
        } else { Text("Connected") }
    }

    @ViewBuilder private func controls(layout: IrisCallControlBarLayout) -> some View {
        if call.phase == "ended" {
            Button("Done") { controller.end() }
                .buttonStyle(.borderedProminent).tint(.white.opacity(0.2))
                .irisHoverPointer()
                .accessibilityIdentifier("dismissCallButton")
        } else if call.phase == "incoming" {
            VStack(spacing: 24) {
                HStack(spacing: 64) {
                    callButton("Decline", icon: "phone.down.fill", color: .red, id: "declineCallButton") { controller.end() }
                    callButton("Answer", icon: call.videoCapable ? "video.fill" : "phone.fill", color: .green, id: "answerCallButton") { controller.answer() }
                }
                if call.videoCapable && voiceEnabled {
                    Button("Answer with voice") { controller.answer(voiceOnly: true) }
                        .font(.subheadline.weight(.semibold))
                        .accessibilityIdentifier("answerCallWithVoiceButton")
                }
            }
        } else {
            HStack(alignment: .top, spacing: layout.spacing) {
                callButton(call.muted ? "Unmute" : "Mute", icon: call.muted ? "mic.slash.fill" : "mic.fill",
                           color: call.muted ? .white.opacity(0.35) : .white.opacity(0.16), id: "muteCallButton",
                           layout: layout) { controller.toggleMuted() }
                if call.videoCapable {
                    callButton("Camera", icon: cameraOn ? "video.fill" : "video.slash.fill",
                               color: .white.opacity(0.16), id: "callCameraButton",
                               help: cameraOn ? "Turn camera off" : "Turn camera on",
                               layout: layout) { controller.toggleCamera() }
#if os(macOS)
                        .disabled(controller.screenSharing.isSharing || controller.screenSharing.isChoosing)
#endif
#if os(iOS)
                    if cameraOn && controller.canFlipCamera {
                        callButton("Flip", icon: "arrow.triangle.2.circlepath.camera.fill",
                                   color: .white.opacity(0.16), id: "callFlipCameraButton",
                                   help: "Flip camera", layout: layout) { controller.flipCamera() }
                    }
#endif
                }
#if os(iOS)
                if controller.audioRoute.external {
                    VStack(spacing: 8) {
                        IrisCallRoutePicker(routeName: controller.audioRoute.name)
                            .frame(width: layout.buttonSize, height: layout.buttonSize)
                            .background(.white.opacity(0.16), in: Circle())
                        Text("Audio").font(.caption).lineLimit(1).minimumScaleFactor(0.8)
                    }
                    .frame(width: layout.buttonSize)
                } else {
                    callButton("Speaker", icon: controller.audioRoute.speaker ? "speaker.wave.3.fill" : "speaker.fill",
                               color: controller.audioRoute.speaker ? .white.opacity(0.35) : .white.opacity(0.16), id: "callSpeakerButton",
                               layout: layout) { controller.toggleSpeaker() }
                }
#endif
#if os(macOS)
                if call.videoCapable, call.phase == "connected" {
                    callButton(controller.screenSharing.isSharing ? "Stop sharing" : "Share screen",
                               icon: controller.screenSharing.isSharing ? "rectangle.slash" : "rectangle.on.rectangle",
                               color: controller.screenSharing.isSharing ? .white.opacity(0.35) : .white.opacity(0.16),
                               id: "callScreenShareButton", layout: layout) {
                        if controller.screenSharing.isSharing { controller.screenSharing.stop() }
                        else { controller.chooseScreenShare() }
                    }
                    .disabled(controller.screenSharing.isChoosing)
                }
                callButton(call.videoCapable ? "Devices" : "Audio", icon: "speaker.wave.2.fill", color: .white.opacity(0.16), id: "callAudioDevicesButton",
                           help: call.videoCapable ? "Choose microphone, speaker, and camera" : "Choose microphone and speaker",
                           layout: layout) {
                    showsAudioDevices = true
                }
#endif
                callButton("End", icon: "phone.down.fill", color: .red, id: "endCallButton", help: "End call",
                           layout: layout) { controller.end() }
            }
        }
    }

    private func callButton(_ label: String, icon: String, color: Color, id: String, help: String? = nil,
                            layout: IrisCallControlBarLayout = .standard,
                            action: @escaping () -> Void) -> some View {
        Button(action: action) {
            VStack(spacing: 8) {
                Image(systemName: icon).font(.system(size: layout.iconSize, weight: .semibold))
                    .frame(width: layout.buttonSize, height: layout.buttonSize).background(color, in: Circle())
                Text(label).font(.caption)
#if os(iOS)
                    .lineLimit(1).minimumScaleFactor(0.8)
#endif
            }
#if os(iOS)
            .frame(width: layout.buttonSize)
#endif
        }
        .buttonStyle(.irisPlain).accessibilityLabel(help ?? label).accessibilityIdentifier(id)
        .irisCallControlHelp(help ?? label, onDarkBackground: true)
    }
}

struct IrisCallQualitySheet: View {
    @ObservedObject var controller: IrisCallController
    @Environment(\.dismiss) private var dismiss
    @State private var quality: IrisCallQuality
    @State private var customKilobits: Double

    init(controller: IrisCallController) {
        self.controller = controller
        _quality = State(initialValue: controller.quality)
        _customKilobits = State(initialValue: Double(controller.customKilobits))
    }

    var body: some View {
        NavigationStack {
            Form {
                Picker("Video quality", selection: $quality) {
                    ForEach(IrisCallQuality.allCases) { Text($0.label).tag($0) }
                }
                .irisHoverPointer()
                .accessibilityIdentifier("callQualityPicker")
                if quality == .custom {
                    VStack(alignment: .leading, spacing: 12) {
                        HStack {
                            Text("Maximum bitrate")
                            Spacer()
                            Text(String(format: "%.1f Mbps", customKilobits / 1_000))
                                .monospacedDigit()
                        }
                        Slider(value: $customKilobits, in: 100...10_000, step: 100) { editing in
                            if !editing { controller.setQuality(.custom, customKilobits: Int(customKilobits)) }
                        }
                        .irisHoverPointer()
                        .accessibilityLabel("Maximum bitrate")
                    }
                }
            }
            .formStyle(.grouped)
            .navigationTitle("Video quality")
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() }.irisHoverPointer() } }
            .onChange(of: quality) { controller.setQuality($0, customKilobits: Int(customKilobits)) }
        }
#if os(macOS)
        .frame(width: 380, height: 240)
#else
        .presentationDetents([.medium])
#endif
    }
}
