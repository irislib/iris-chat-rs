import AVFoundation
import XCTest
#if os(macOS)
@testable import IrisChatMac
#else
@testable import IrisChat
#endif

private final class CallAudioProbe: IrisCallAudioHandling {
    var started = false
    var muted = true
    var muteStatesAtStart: [Bool] = []
    var didStart: (() -> Void)?
    var error: Error?
    var startCount = 0
    var stopped: (() -> Void)?
    func start() throws {
        if let error { throw error }
        muteStatesAtStart.append(muted)
        started = true; startCount += 1
        didStart?()
    }
    func setMuted(_ muted: Bool) { self.muted = muted }
    func receive(sequence: UInt32, data: Data) {}
    func stop() { stopped?() }
#if os(macOS)
    var selections: [IrisMacAudioDeviceSelection] = []
    var muteStatesAtDeviceSelection: [Bool] = []
    func setDevices(_ selection: IrisMacAudioDeviceSelection) throws {
        if let error { throw error }
        muteStatesAtDeviceSelection.append(muted)
        selections.append(selection)
    }
#endif
}

final class CallMediaTests: XCTestCase {
    func testAudioStartsWithRequestedMuteState() {
        for requestedMuted in [false, true] {
            let ready = expectation(description: "audio ready with requested mute state")
            let stopped = expectation(description: "audio cleaned up")
            let audio = CallAudioProbe()
            audio.stopped = { stopped.fulfill() }
            let engine = IrisCallMediaEngine(send: { _, _, _, _, _, _ in }, frame: { _, _, _ in },
                connectionChanged: { _, _ in ready.fulfill() }, requestKeyFrame: { _ in },
                failed: { _, message in XCTFail(message) }, audioForTesting: audio)
            engine.start(.init(callID: "initial-mute", videoCapable: false))
            engine.configure(callID: "initial-mute", muted: requestedMuted, video: false)
            wait(for: [ready], timeout: 2)
            XCTAssertEqual(audio.muteStatesAtStart, [requestedMuted],
                           "Audio must start with the requested state, without a temporary opposite mute state")
#if os(macOS)
            XCTAssertEqual(audio.muteStatesAtDeviceSelection, [requestedMuted],
                           "Selecting a device may restart audio and must receive the requested state first")
#endif
            engine.stop()
            wait(for: [stopped], timeout: 2)
            audio.stopped = nil
        }
    }

    func testAudioResumeUsesLatestMuteStateBeforeRestart() {
        for initiallyMuted in [false, true] {
            let ready = expectation(description: "initial audio ready")
            let suspended = expectation(description: "audio suspended")
            let restarted = expectation(description: "audio restarted")
            let cleaned = expectation(description: "audio cleaned up")
            let audio = CallAudioProbe()
            let engine = IrisCallMediaEngine(send: { _, _, _, _, _, _ in }, frame: { _, _, _ in },
                connectionChanged: { _, _ in ready.fulfill() }, requestKeyFrame: { _ in },
                failed: { _, message in XCTFail(message) }, audioForTesting: audio)
            engine.start(.init(callID: "resume-mute", videoCapable: false))
            engine.configure(callID: "resume-mute", muted: initiallyMuted, video: false)
            wait(for: [ready], timeout: 2)
            audio.stopped = { suspended.fulfill() }
            engine.configure(callID: nil, muted: !initiallyMuted, video: false)
            wait(for: [suspended], timeout: 2)
            audio.stopped = { cleaned.fulfill() }
            audio.didStart = { restarted.fulfill() }
            engine.configure(callID: "resume-mute", muted: !initiallyMuted, video: false)
            wait(for: [restarted], timeout: 2)
            XCTAssertEqual(audio.muteStatesAtStart, [initiallyMuted, !initiallyMuted],
                           "A restarted graph must use the latest intent, for mute and unmute alike")
#if os(macOS)
            XCTAssertEqual(audio.muteStatesAtDeviceSelection, [initiallyMuted, !initiallyMuted])
#endif
            engine.stop()
            wait(for: [cleaned], timeout: 2)
            audio.didStart = nil
            audio.stopped = nil
        }
    }

#if os(macOS)
    func testChangingAudioDevicesDoesNotRestartCallOrTransport() {
        let ready = expectation(description: "call ready")
        let switched = expectation(description: "devices changed")
        let audio = CallAudioProbe()
        let engine = IrisCallMediaEngine(send: { _, _, _, _, _, _ in }, frame: { _, _, _ in },
            connectionChanged: { _, _ in ready.fulfill() }, requestKeyFrame: { _ in },
            failed: { _, message in XCTFail(message) }, audioForTesting: audio)
        engine.start(.init(callID: "devices", videoCapable: false))
        engine.configure(callID: "devices", muted: true, video: false)
        wait(for: [ready], timeout: 2)
        engine.setAudioDevices(.init(input: 10, output: 20)) { succeeded in
            XCTAssertTrue(succeeded)
            switched.fulfill()
        }
        wait(for: [switched], timeout: 2)
        XCTAssertEqual(audio.startCount, 1)
        XCTAssertEqual(audio.selections.last, .init(input: 10, output: 20))
        engine.stop()
    }
#endif
    func testMutedVoiceCallIsReadyAfterLocalAudioInitialization() {
        let ready = expectation(description: "muted voice call ready without incoming media")
        let stopped = expectation(description: "audio cleaned up")
        let audio = CallAudioProbe()
        audio.stopped = { stopped.fulfill() }
        let engine = IrisCallMediaEngine(send: { _, _, _, _, _, _ in XCTFail("muted call cannot capture") },
            frame: { _, _, _ in XCTFail("voice call cannot capture video") },
            connectionChanged: { id, connected in
                XCTAssertEqual(id, "muted"); XCTAssertTrue(connected); ready.fulfill()
            }, requestKeyFrame: { _ in }, failed: { _, message in XCTFail(message) }, audioForTesting: audio)
        engine.start(IrisCallMediaSession(callID: "muted", videoCapable: false))
        engine.configure(callID: "muted", muted: true, video: false)
        wait(for: [ready], timeout: 2)
        XCTAssertTrue(audio.started); XCTAssertTrue(audio.muted)
        engine.stop()
        wait(for: [stopped], timeout: 2)
        audio.stopped = nil
    }

    func testAudioInitializationFailureDoesNotReportReady() {
        let failed = expectation(description: "audio failure surfaced")
        let audio = CallAudioProbe()
        audio.error = NSError(domain: "test", code: 1)
        let engine = IrisCallMediaEngine(send: { _, _, _, _, _, _ in }, frame: { _, _, _ in },
            connectionChanged: { _, _ in XCTFail("failed audio cannot connect") },
            requestKeyFrame: { _ in }, failed: { _, _ in failed.fulfill() }, audioForTesting: audio)
        engine.start(IrisCallMediaSession(callID: "failed", videoCapable: false))
        engine.configure(callID: "failed", muted: true, video: false)
        wait(for: [failed], timeout: 2)
        engine.stop()
    }

    func testOpusFFIPlaysAudioAcrossReorderingAndLossThenFallsSilent() throws {
        let encoder = try CallAudioCodec()
        let decoder = try CallAudioCodec()
        let packets = try (0..<12).map { frame in
            try encoder.encode(samples: (0..<960).map { index in
                Int16(sin(Double(frame * 960 + index) * 440 * 2 * Double.pi / 48_000) * 12_000)
            })
        }
        XCTAssertTrue(packets.allSatisfy { !$0.isEmpty && $0.count <= 1_275 })
        for index in [0, 2, 1, 3, 4, 6, 7, 8, 9, 10, 11] {
            decoder.queue(sequence: UInt32(index), data: packets[index])
        }
        var audible = 0
        for _ in 0..<22 {
            let samples = decoder.playout()
            XCTAssertEqual(samples.count, 960)
            if samples.contains(where: { abs(Int($0)) > 100 }) { audible += 1 }
        }
        XCTAssertGreaterThan(audible, 6)
        XCTAssertTrue(decoder.playout().allSatisfy { $0 == 0 })
    }

    func testH264DecoderRequiresAKeyFrameAndRejectsMalformedAccessUnits() {
        let decoder = IrisH264Decoder { _, _ in XCTFail("malformed input must not produce a frame") }
        let invalid = [Data(), Data([1, 2, 3]), Data([0, 0, 1]), Data([0, 0, 1, 0x80]),
                       Data(repeating: 0, count: IrisH264Wire.maximumBytes + 1)]
        for data in invalid { XCTAssertFalse(decoder.decode(data, timestampUs: 1, keyFrame: true)) }
        XCTAssertFalse(decoder.decode(Data([0, 0, 0, 1, 0x41, 1]), timestampUs: 1, keyFrame: false))
        XCTAssertFalse(decoder.decode(Data([0, 0, 0, 1, 0x65, 1]), timestampUs: 1, keyFrame: true))
    }

    func testBatchedMicrophoneFramesReachRemoteOpusDecoderWithoutDroppingSpeech() throws {
        let queue = DispatchQueue(label: "test.audio.opus.batch")
        let capture = IrisCallAudioCaptureQueue(queue: queue)
        let encoder = try CallAudioCodec()
        let decoder = try CallAudioCodec()
        var sent: UInt32 = 0
        var audible = 0
        for batch in 0..<20 {
            let frames: [[Int16]] = (0..<5).map { frame -> [Int16] in
                let firstSample = (batch * 5 + frame) * 960
                return (0..<960).map { sample -> Int16 in
                    let phase = Double(firstSample + sample) * 440.0 * 2.0 * Double.pi / 48_000.0
                    return Int16(sin(phase) * 12_000.0)
                }
            }
            queue.suspend()
            capture.submit(frames, timestampUs: UInt64(batch) * 100_000) { frame, _ in
                do {
                    decoder.queue(sequence: sent, data: try encoder.encode(samples: frame))
                    sent += 1
                } catch { XCTFail("Opus capture failed: \(error)") }
            }
            queue.resume()
            queue.sync {}
            for _ in 0..<5 {
                if decoder.playout().contains(where: { abs(Int($0)) > 100 }) { audible += 1 }
            }
        }
        XCTAssertEqual(sent, 100)
        XCTAssertEqual(audible, 97, "only the initial three jitter-buffer priming frames are silent")
    }

    func testHardwareEncoderPreservesOriginalCapturePermission() throws {
        try CallVideoTestSupport.requireHardwareH264Encoder()
        let gate = IrisCallSendGate()
        gate.update(callID: "video", muted: false, video: true)
        let stale = gate.permission(callID: "video", kind: 2)
        gate.update(callID: "video", muted: false, video: false)
        gate.update(callID: "video", muted: false, video: true)
        var outputCount = 0
        var queuedPermission: (() -> Bool)?
        let encoder = IrisH264Encoder { _, _, _, allowed in
            outputCount += 1
            queuedPermission = allowed
        }
        var pixel: CVPixelBuffer?
        XCTAssertEqual(CVPixelBufferCreate(kCFAllocatorDefault, 1280, 720, kCVPixelFormatType_32BGRA,
            [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &pixel), kCVReturnSuccess)
        let buffer = try XCTUnwrap(pixel)
        CVPixelBufferLockBaseAddress(buffer, [])
        memset(CVPixelBufferGetBaseAddress(buffer), 128, CVPixelBufferGetDataSize(buffer))
        CVPixelBufferUnlockBaseAddress(buffer, [])
        try encoder.encode(buffer, timestampUs: 1, isCurrent: stale)
        encoder.stop()
        XCTAssertEqual(outputCount, 0)
        try encoder.encode(buffer, timestampUs: 2, isCurrent: gate.permission(callID: "video", kind: 2))
        encoder.stop()
        XCTAssertEqual(outputCount, 1)
        XCTAssertEqual(queuedPermission?(), true)
        gate.update(callID: "video", muted: false, video: false)
        gate.update(callID: "video", muted: false, video: true)
        XCTAssertEqual(queuedPermission?(), false)
    }

    func testHardwareH264AccessUnitIncludesRecoveryHeadersAndDecodesAt720p() throws {
        try CallVideoTestSupport.requireHardwareH264Encoder()
        let decoded = expectation(description: "hardware encoded access unit decodes")
        let queue = DispatchQueue(label: "iris.codec.test")
        let decoder = IrisH264Decoder { pixel, _ in
            XCTAssertEqual(CVPixelBufferGetWidth(pixel), 1280)
            XCTAssertEqual(CVPixelBufferGetHeight(pixel), 720)
            decoded.fulfill()
        }
        let encoder = IrisH264Encoder { data, timestamp, key, _ in
            XCTAssertTrue(key)
            XCTAssertLessThanOrEqual(data.count, IrisH264Wire.maximumBytes)
            let units = IrisH264Wire.units(data) ?? []
            XCTAssertTrue(units.contains { $0.first.map { $0 & 31 == 7 } == true })
            XCTAssertTrue(units.contains { $0.first.map { $0 & 31 == 8 } == true })
            queue.async { XCTAssertTrue(decoder.decode(data, timestampUs: timestamp, keyFrame: key)) }
        }
        var pixel: CVPixelBuffer?
        XCTAssertEqual(CVPixelBufferCreate(kCFAllocatorDefault, 1280, 720, kCVPixelFormatType_32BGRA,
            [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary, &pixel), kCVReturnSuccess)
        let buffer = try XCTUnwrap(pixel)
        CVPixelBufferLockBaseAddress(buffer, [])
        memset(CVPixelBufferGetBaseAddress(buffer), 128, CVPixelBufferGetDataSize(buffer))
        CVPixelBufferUnlockBaseAddress(buffer, [])
        try encoder.encode(buffer, timestampUs: 1_000_000)
        encoder.stop()
        wait(for: [decoded], timeout: 5)
        queue.sync { decoder.stop() }
    }

    func testCameraMirrorsFrontAndUnspecifiedDevicesButNotRear() {
        XCTAssertTrue(IrisCallCamera.shouldMirror(position: .front))
        XCTAssertTrue(IrisCallCamera.shouldMirror(position: .unspecified))
        XCTAssertFalse(IrisCallCamera.shouldMirror(position: .back))
    }
}
