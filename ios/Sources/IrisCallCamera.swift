import AVFoundation

/// Capture delegates execute on the media queue; late camera frames are dropped
/// by AVFoundation instead of growing latency behind encoding/network work.
final class IrisCallCamera: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
    private var session: AVCaptureSession?
    private let queue: DispatchQueue
    private let output: (CVPixelBuffer, UInt64) -> Void
    private let onMirrorChanged: ((Bool) -> Void)?
    private var height = 0
#if os(iOS)
    private var position: AVCaptureDevice.Position = .front

    static var canFlipCamera: Bool {
        AVCaptureDevice.default(.builtInWideAngleCamera, for: .video, position: .front) != nil &&
            AVCaptureDevice.default(.builtInWideAngleCamera, for: .video, position: .back) != nil
    }
#else
    private var selectedDeviceID = ""
    private var activeDeviceID = ""
#endif

    static func shouldMirror(position: AVCaptureDevice.Position) -> Bool {
        position != .back
    }

    static func preferredPresets(forHeight height: Int) -> [AVCaptureSession.Preset] {
        height > 720
            ? [.hd1920x1080, .hd1280x720, .vga640x480, .medium]
            : [.hd1280x720, .vga640x480, .medium]
    }

    static func selectPreset(forHeight height: Int, canSet: (AVCaptureSession.Preset) -> Bool) -> AVCaptureSession.Preset? {
        preferredPresets(forHeight: height).first(where: canSet)
    }

    init(queue: DispatchQueue,
         onMirrorChanged: ((Bool) -> Void)? = nil,
         output: @escaping (CVPixelBuffer, UInt64) -> Void) {
        self.queue = queue
        self.onMirrorChanged = onMirrorChanged
        self.output = output
    }

#if os(iOS)
    func start(height: Int, position: AVCaptureDevice.Position? = nil) throws {
        let targetPosition = position ?? self.position
        guard session == nil || self.height != height || self.position != targetPosition else { return }
        let device = AVCaptureDevice.default(.builtInWideAngleCamera, for: .video, position: targetPosition)
            ?? AVCaptureDevice.default(for: .video)
        guard let device else { throw NSError(domain: "IrisCall", code: 1) }
        try startSession(device: device, height: height)
        self.position = device.position
    }
#else
    static func shouldRestartSession(
        isRunning: Bool,
        currentHeight: Int,
        requestedHeight: Int,
        activeDeviceID: String,
        resolvedDeviceID: String
    ) -> Bool {
        !(isRunning && currentHeight == requestedHeight && activeDeviceID == resolvedDeviceID)
    }

    static func resolveDeviceID(
        targetID: String,
        lookupSpecific: (String) -> String?,
        defaultDeviceID: () -> String?
    ) -> String? {
        if !targetID.isEmpty { return lookupSpecific(targetID) }
        return defaultDeviceID()
    }

    func start(height: Int, deviceID: String? = nil) throws {
        let targetID = deviceID ?? self.selectedDeviceID
        let device: AVCaptureDevice?
        if !targetID.isEmpty {
            if let specific = AVCaptureDevice(uniqueID: targetID), specific.hasMediaType(.video) {
                device = specific
            } else {
                device = nil
            }
        } else {
            device = AVCaptureDevice.default(for: .video)
            if device == nil { stop() }
        }
        guard let device else { throw NSError(domain: "IrisCall", code: 1) }
        if !Self.shouldRestartSession(
            isRunning: session != nil && session?.isRunning == true,
            currentHeight: self.height,
            requestedHeight: height,
            activeDeviceID: self.activeDeviceID,
            resolvedDeviceID: device.uniqueID
        ) {
            self.selectedDeviceID = targetID
            return
        }
        try startSession(device: device, height: height)
        self.selectedDeviceID = targetID
        self.activeDeviceID = device.uniqueID
    }
#endif

    private func startSession(device: AVCaptureDevice, height: Int) throws {
        stop()
        let session = AVCaptureSession()
#if os(iOS)
        // CallKit owns the audio session; camera startup must not reconfigure it.
        session.automaticallyConfiguresApplicationAudioSession = false
#endif
        try {
            session.beginConfiguration()
            defer { session.commitConfiguration() }
            let input = try AVCaptureDeviceInput(device: device)
            guard session.canAddInput(input) else { throw NSError(domain: "IrisCall", code: 2) }
            session.addInput(input)
            let output = AVCaptureVideoDataOutput()
            output.alwaysDiscardsLateVideoFrames = true
            output.videoSettings = [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarFullRange]
            output.setSampleBufferDelegate(self, queue: queue)
            guard session.canAddOutput(output) else { throw NSError(domain: "IrisCall", code: 3) }
            session.addOutput(output)
            if let preset = Self.selectPreset(forHeight: height, canSet: { session.canSetSessionPreset($0) }) {
                session.sessionPreset = preset
            }
#if os(iOS)
            if let connection = output.connection(with: .video), connection.isVideoOrientationSupported {
                connection.videoOrientation = .portrait
            }
#endif
        }()
        if device.activeFormat.videoSupportedFrameRateRanges.contains(where: { $0.minFrameRate <= 30 && $0.maxFrameRate >= 30 }) {
            try device.lockForConfiguration()
            defer { device.unlockForConfiguration() }
            device.activeVideoMinFrameDuration = CMTime(value: 1, timescale: 30)
            device.activeVideoMaxFrameDuration = CMTime(value: 1, timescale: 30)
        }
        self.height = height
        self.session = session
        onMirrorChanged?(Self.shouldMirror(position: device.position))
        session.startRunning()
    }

    func captureOutput(_ output: AVCaptureOutput, didOutput sampleBuffer: CMSampleBuffer,
                       from connection: AVCaptureConnection) {
        guard session != nil, let image = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let time = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let micros = CMTimeConvertScale(time, timescale: 1_000_000, method: .default).value
        self.output(image, UInt64(max(0, micros)))
    }

    func stop() {
        session?.stopRunning()
        session = nil
        height = 0
#if !os(iOS)
        activeDeviceID = ""
#endif
    }
    deinit { stop() }
}
