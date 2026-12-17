import AVFoundation

/// Voice processing stays in Apple's audio graph; Rust owns the shared Opus
/// codec, bounded jitter buffer and packet-loss concealment on every platform.
protocol IrisCallAudioHandling: AnyObject {
    func start() throws
    func setMuted(_ muted: Bool)
    func receive(sequence: UInt32, data: Data)
    func stop()
#if os(macOS)
    func setDevices(_ selection: IrisMacAudioDeviceSelection) throws
#endif
}

final class IrisCallAudio: IrisCallAudioHandling {
    private let queue: DispatchQueue
    private let permission: (UInt64) -> (() -> Bool)
    private let send: (Data, UInt64, @escaping () -> Bool) -> Void
    private let failed: (Error) -> Void
    private let captureQueue: IrisCallAudioCaptureQueue
    private var engine: AVAudioEngine?
    private var player: AVAudioPlayerNode?
    private var codec: CallAudioCodec?
    private var configurationObserver: NSObjectProtocol?
    private var muted = true
    private var stopGeneration: UInt64 = 0
    private var playoutBuffers: IrisCallAudioPlayoutQueue?
    #if DEBUG
    private var hasContinuityTap = false
#endif
    private var loggedCapture = false
    private var loggedPlayback = false
    private var loggedPlayed = false
#if os(macOS)
    private var deviceSelection = IrisMacAudioDeviceSelection()
#endif

    init(queue: DispatchQueue, permission: @escaping (UInt64) -> (() -> Bool), failed: @escaping (Error) -> Void,
         send: @escaping (Data, UInt64, @escaping () -> Bool) -> Void) {
        self.queue = queue
        self.captureQueue = IrisCallAudioCaptureQueue(queue: queue)
        self.permission = permission
        self.send = send
        self.failed = failed
    }

    func start() throws {
        guard engine == nil else { return }
        let previousCodec = self.codec
        let codec = try previousCodec ?? CallAudioCodec()
        let engine = AVAudioEngine()
        let input = engine.inputNode
        try input.setVoiceProcessingEnabled(true)
#if os(macOS)
        try deviceSelection.apply(to: engine)
#endif
        guard let wireFormat = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 1) else {
            throw NSError(domain: "IrisCall", code: 1)
        }
        let player = AVAudioPlayerNode()
        engine.attach(player)
        engine.connect(player, to: engine.mainMixerNode, format: wireFormat)
#if DEBUG
        if IrisCallAudioContinuityProbe.shared.enabled {
            engine.mainMixerNode.installTap(onBus: 0, bufferSize: 960, format: nil) { buffer, time in
                IrisCallAudioContinuityProbe.shared.pcm(buffer, time: time, render: true)
            }
            hasContinuityTap = true
        }
#endif
        guard installInputTap(on: engine, codec: codec, wireFormat: wireFormat) else {
#if DEBUG
            if hasContinuityTap { engine.mainMixerNode.removeTap(onBus: 0); hasContinuityTap = false }
#endif
            throw NSError(domain: "IrisCall", code: 1)
        }
        do {
            self.codec = codec
            configurationObserver = NotificationCenter.default.addObserver(
                forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil
            ) { [weak self, weak engine] _ in
                self?.queue.async { [weak self, weak engine] in
                    guard let self, let engine, self.engine === engine, !engine.isRunning else { return }
#if os(iOS)
                    self.recoverConfigurationChange(for: engine)
#else
                    self.rebuildGraphAfterConfigurationChange()
#endif
                }
            }
            engine.prepare()
            try engine.start()
#if DEBUG
            IrisCallAudioContinuityProbe.shared.event(.engineGenerations)
#endif
            self.engine = engine
            self.player = player
            playoutBuffers = IrisCallAudioPlayoutQueue(queue: queue) { [weak self] done in
                self?.playout(completion: done) ?? false
            }
            playoutBuffers?.start()
            player.play()
        } catch {
            if let configurationObserver { NotificationCenter.default.removeObserver(configurationObserver) }
            configurationObserver = nil
            self.codec = previousCodec
#if DEBUG
            if hasContinuityTap { engine.mainMixerNode.removeTap(onBus: 0); hasContinuityTap = false }
            IrisCallAudioContinuityProbe.shared.event(.engineStopped)
#endif
            input.removeTap(onBus: 0)
            engine.stop()
            throw error
        }
    }

    private func installInputTap(on engine: AVAudioEngine, codec: CallAudioCodec, wireFormat: AVAudioFormat) -> Bool {
        let input = engine.inputNode
        input.removeTap(onBus: 0)
        input.isVoiceProcessingInputMuted = muted
        let inputFormat = input.outputFormat(forBus: 0)
        guard inputFormat.sampleRate > 0, inputFormat.channelCount > 0,
              let converter = AVAudioConverter(from: inputFormat, to: wireFormat) else {
            return false
        }
        var pending: [Int16] = []
        var pendingPermission: (() -> Bool)?
        let captureBufferFrames = AVAudioFrameCount(ceil(inputFormat.sampleRate * 0.1))
        input.installTap(onBus: 0, bufferSize: captureBufferFrames, format: inputFormat) { [weak self, codec] buffer, time in
            guard let self else { return }
#if DEBUG
            IrisCallAudioContinuityProbe.shared.pcm(buffer, time: time, render: false)
#endif
            let timestamp = UInt64(max(0, (time.isHostTimeValid ? AVAudioTime.seconds(forHostTime: time.hostTime) :
                ProcessInfo.processInfo.systemUptime) * 1_000_000))
            let allowed = self.permission(timestamp)
            if pendingPermission?() != true { pending.removeAll(keepingCapacity: true); converter.reset() }
            pendingPermission = allowed
            guard allowed() else {
#if DEBUG
                IrisCallAudioContinuityProbe.shared.event(.capturePermissionRejected)
#endif
                pending.removeAll(keepingCapacity: true); return
            }
            let capacity = AVAudioFrameCount(ceil(Double(buffer.frameLength) * 48_000 / inputFormat.sampleRate)) + 32
            guard let output = AVAudioPCMBuffer(pcmFormat: wireFormat, frameCapacity: capacity) else {
#if DEBUG
                IrisCallAudioContinuityProbe.shared.event(.captureConversionRejected)
#endif
                return
            }
            var supplied = false
            var error: NSError?
            converter.convert(to: output, error: &error) { _, status in
                if supplied { status.pointee = .noDataNow; return nil }
                supplied = true
                status.pointee = .haveData
                return buffer
            }
            guard error == nil, let samples = output.floatChannelData?[0] else {
#if DEBUG
                IrisCallAudioContinuityProbe.shared.event(.captureConversionRejected)
#endif
                return
            }
            for index in 0..<Int(output.frameLength) {
                let sample = samples[index].isFinite ? max(-1, min(1, samples[index])) : 0
                pending.append(Int16(max(-32768, min(32767, Int(sample * 32768)))))
            }
            var frames: [[Int16]] = []
            while pending.count >= 960 {
                let frame = Array(pending.prefix(960))
                pending.removeFirst(960)
                frames.append(frame)
            }
            self.captureQueue.submit(frames, timestampUs: timestamp) { [weak self, weak codec] frame, frameTimestamp in
                guard let self, self.codec === codec, allowed(), let codec else {
#if DEBUG
                    IrisCallAudioContinuityProbe.shared.event(.encodePermissionRejected)
#endif
                    return
                }
                guard let bytes = try? codec.encode(samples: frame), !bytes.isEmpty else {
#if DEBUG
                    IrisCallAudioContinuityProbe.shared.event(.encodeRejected)
#endif
                    return
                }
#if DEBUG
                IrisCallAudioContinuityProbe.shared.event(.encodedFrames)
#endif
#if DEBUG
                if !self.loggedCapture { self.loggedCapture = true; NSLog("IrisCall first microphone frame encoded") }
#endif
                self.send(Data(bytes), frameTimestamp, allowed)
            }
        }
        return true
    }

#if os(iOS)
    private func recoverConfigurationChange(for engine: AVAudioEngine, retriesRemaining: Int = 5) {
        guard self.engine === engine, !engine.isRunning, let codec = self.codec,
              let wireFormat = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 1) else { return }
#if DEBUG
        NSLog("IrisCall restarting stopped audio graph after route change")
#endif
        // A CallKit/headset route change can stop the graph and change the
        // hardware sample rate (e.g. built-in 48 kHz <-> Bluetooth HFP 16/24 kHz).
        // Keep the voice-processing I/O unit on iOS, but rebuild the tap and
        // converter for the new input format.
        playoutBuffers?.stop()
        player?.stop()
#if DEBUG
        if hasContinuityTap {
            engine.mainMixerNode.removeTap(onBus: 0)
            engine.mainMixerNode.installTap(onBus: 0, bufferSize: 960, format: nil) { buffer, time in
                IrisCallAudioContinuityProbe.shared.pcm(buffer, time: time, render: true)
            }
        }
#endif
        guard installInputTap(on: engine, codec: codec, wireFormat: wireFormat) else {
            if retriesRemaining > 0 {
                queue.asyncAfter(deadline: .now() + .milliseconds(150)) { [weak self, weak engine] in
                    guard let self, let engine else { return }
                    self.recoverConfigurationChange(for: engine, retriesRemaining: retriesRemaining - 1)
                }
            }
            return
        }
        do {
            engine.prepare()
            try engine.start()
#if DEBUG
            IrisCallAudioContinuityProbe.shared.event(.engineGenerations)
#endif
            playoutBuffers?.start()
            player?.play()
        } catch {
            if retriesRemaining > 0 {
                queue.asyncAfter(deadline: .now() + .milliseconds(150)) { [weak self, weak engine] in
                    guard let self, let engine else { return }
                    self.recoverConfigurationChange(for: engine, retriesRemaining: retriesRemaining - 1)
                }
                return
            }
#if DEBUG
            NSLog("IrisCall audio route recovery failed: %@", error.localizedDescription)
#endif
            failed(error)
        }
    }
#endif

    func setMuted(_ muted: Bool) {
        self.muted = muted
        engine?.inputNode.isVoiceProcessingInputMuted = muted
    }

#if os(macOS)
    private func rebuildGraphAfterConfigurationChange(retriesRemaining: Int = 3) {
        guard let codec = self.codec else { return }
        let generation = stopGeneration
#if DEBUG
        NSLog("IrisCall rebuilding macOS audio graph after route change")
#endif
        teardownEngine()
        do {
            try start()
        } catch {
            guard retriesRemaining > 0 else {
#if DEBUG
                NSLog("IrisCall audio route recovery failed: %@", error.localizedDescription)
#endif
                self.codec = nil
                failed(error)
                return
            }
            self.codec = codec
            queue.asyncAfter(deadline: .now() + .milliseconds(200)) { [weak self] in
                guard let self, self.stopGeneration == generation, self.engine == nil, self.codec === codec else { return }
                self.rebuildGraphAfterConfigurationChange(retriesRemaining: retriesRemaining - 1)
            }
        }
    }

    func setDevices(_ selection: IrisMacAudioDeviceSelection) throws {
        guard selection != deviceSelection else { return }
        let previous = deviceSelection
        deviceSelection = selection
        guard engine != nil || codec != nil else { return }
        // Only the hardware graph changes. Preserve the codec and the live
        // call/transport, and rebuild the tap/converter for the new sample rate.
        let codec = self.codec
        teardownEngine()
        self.codec = codec
        do { try start() }
        catch {
            deviceSelection = previous
            self.codec = codec
            do { try start() }
            catch {
                self.codec = nil
                failed(error)
            }
            throw error
        }
    }
#endif

    func receive(sequence: UInt32, data: Data) {
        guard !data.isEmpty, data.count <= 1_275 else { return }
#if DEBUG
        if !loggedPlayback { loggedPlayback = true; NSLog("IrisCall first remote audio queued") }
        if codec != nil { IrisCallAudioContinuityProbe.shared.event(.receiveCodecPackets) }
#endif
        codec?.queue(sequence: sequence, data: data)
    }

    private func playout(completion: @escaping () -> Void) -> Bool {
        guard let codec, let player,
              let format = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 1),
              let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: 960),
              let channel = buffer.floatChannelData?[0] else { return false }
        let samples = codec.playout()
#if DEBUG
        IrisCallAudioContinuityProbe.shared.decoded(samples)
#endif
        guard samples.count == 960 else { return false }
#if DEBUG
        if !loggedPlayed && samples.contains(where: { $0 != 0 }) {
            loggedPlayed = true
            NSLog("IrisCall first non-silent remote audio played")
        }
#endif
        buffer.frameLength = 960
        for index in samples.indices { channel[index] = Float(samples[index]) / 32768 }
#if DEBUG
        IrisCallAudioContinuityProbe.shared.event(.scheduledFrames)
#endif
        player.scheduleBuffer(buffer, completionCallbackType: .dataConsumed) { _ in completion() }
        return true
    }

    private func teardownEngine() {
        playoutBuffers?.stop()
        playoutBuffers = nil
        if let configurationObserver { NotificationCenter.default.removeObserver(configurationObserver) }
        configurationObserver = nil
#if DEBUG
        if hasContinuityTap { engine?.mainMixerNode.removeTap(onBus: 0); hasContinuityTap = false }
        IrisCallAudioContinuityProbe.shared.event(.engineStopped)
#endif
        engine?.inputNode.removeTap(onBus: 0)
        engine?.stop()
        player?.stop()
        engine = nil
        player = nil
    }

    func stop() {
        stopGeneration &+= 1
        teardownEngine()
        codec = nil
    }

    deinit { stop() }
}
