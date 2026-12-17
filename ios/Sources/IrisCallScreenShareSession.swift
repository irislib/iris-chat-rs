#if os(macOS)
import CoreVideo
import Foundation

@MainActor
protocol IrisScreenShareCapturing: AnyObject {
    func choose(frame: @escaping (CVPixelBuffer, UInt64) -> Void,
                ready: @escaping (Bool, String?) -> Void,
                stopped: @escaping (String?) -> Void)
    func stop()
}

/// Buffers the initial SCStream frame delivered while startCapture() is still
/// awaiting activation, so static windows display immediately once ready fires.
private final class PendingScreenFrameGate: @unchecked Sendable {
    private let lock = NSLock()
    private var active = false
    private var stopped = false
    private var deliveredFirstFrame = false
    private var activatedAtUs: UInt64 = 0
    private var buffered: (pixel: CVPixelBuffer, timestamp: UInt64)?

    func receive(pixel: CVPixelBuffer, timestamp: UInt64) -> UInt64? {
        lock.lock()
        defer { lock.unlock() }
        guard !stopped else { return nil }
        if !active {
            buffered = (pixel, timestamp)
            return nil
        }
        if !deliveredFirstFrame {
            deliveredFirstFrame = true
            return max(timestamp, activatedAtUs)
        }
        return timestamp
    }

    func activate(at activatedAtUs: UInt64) -> (pixel: CVPixelBuffer, timestamp: UInt64)? {
        lock.lock()
        defer { lock.unlock() }
        guard !stopped else { return nil }
        active = true
        self.activatedAtUs = activatedAtUs
        guard let pending = buffered else { return nil }
        buffered = nil
        deliveredFirstFrame = true
        return (pending.pixel, max(pending.timestamp, activatedAtUs))
    }

    func stop() {
        lock.lock()
        stopped = true
        active = false
        buffered = nil
        lock.unlock()
    }
}

/// Owns user intent separately from asynchronous picker/capture callbacks.
@MainActor
final class IrisCallScreenShareSession {
    private(set) var isChoosing = false
    private(set) var isSharing = false
    private var request: UUID?
    private var callID: String?
    private var previousCamera = false
    private var frameGate: PendingScreenFrameGate?
    private let capture: IrisScreenShareCapturing
    private let changeVideo: (String, Bool, Bool) -> Void
    private let frame: (String, CVPixelBuffer, UInt64) -> Void
    private let changed: () -> Void
    private let error: (String) -> Void
    private let nowUs: () -> UInt64

    init(capture: IrisScreenShareCapturing,
         changeVideo: @escaping (String, Bool, Bool) -> Void,
         frame: @escaping (String, CVPixelBuffer, UInt64) -> Void,
         changed: @escaping () -> Void, error: @escaping (String) -> Void,
         nowUs: @escaping () -> UInt64 = { UInt64(ProcessInfo.processInfo.systemUptime * 1_000_000) }) {
        self.capture = capture; self.changeVideo = changeVideo
        self.frame = frame; self.changed = changed; self.error = error; self.nowUs = nowUs
    }

    func choose(callID: String, connected: Bool, videoCapable: Bool, camera: Bool) {
        guard connected, videoCapable, request == nil else { return }
        let request = UUID()
        let gate = PendingScreenFrameGate()
        self.request = request; self.callID = callID
        self.frameGate = gate
        previousCamera = camera; isChoosing = true
        changed()
        // Frame delivery stays on the capture/media queues, never the UI queue.
        let frame = self.frame
        capture.choose(frame: { pixel, timestamp in
            guard let effectiveTimestamp = gate.receive(pixel: pixel, timestamp: timestamp) else { return }
            frame(callID, pixel, effectiveTimestamp)
        }, ready: { [weak self] started, message in
            guard let self, self.request == request else { return }
            if !started {
                self.stop()
                if let message { self.error(message) }
                return
            }
            self.isChoosing = false; self.isSharing = true
            self.changeVideo(callID, true, true)
            self.changed()
            if let initial = gate.activate(at: self.nowUs()) {
                frame(callID, initial.pixel, initial.timestamp)
            }
        }, stopped: { [weak self] message in
            guard let self, self.request == request else { return }
            self.stop()
            if let message { self.error(message) }
        })
    }

    func reconcile(callID: String?, connected: Bool) {
        if self.callID != callID || !connected { stop(restoreCamera: false) }
    }

    func stop(restoreCamera: Bool = true) {
        guard request != nil else { return }
        request = nil
        frameGate?.stop()
        frameGate = nil
        let wasSharing = isSharing
        isChoosing = false; isSharing = false
        if wasSharing, let callID { changeVideo(callID, restoreCamera && previousCamera, false) }
        capture.stop()
        callID = nil
        changed()
    }
}
#endif
