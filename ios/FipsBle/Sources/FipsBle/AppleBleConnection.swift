import CoreBluetooth
import Foundation

protocol AppleBleStreamChannel: AnyObject {
    var inputStream: InputStream! { get }
    var outputStream: OutputStream! { get }
}

extension CBL2CAPChannel: AppleBleStreamChannel {}

final class AppleBleConnection: NSObject, StreamDelegate {
    static let streamRunLoopMode: RunLoop.Mode = .common

    let id: UInt64
    private let channel: AppleBleStreamChannel
    private let eventSink: HostBleEventSink
    private let closedSink: (UInt64, String?) -> Void
    private var writes: [PendingWrite] = []
    private var closed = false

    init(
        id: UInt64,
        channel: AppleBleStreamChannel,
        eventSink: @escaping HostBleEventSink,
        closed: @escaping (UInt64, String?) -> Void
    ) {
        self.id = id
        self.channel = channel
        self.eventSink = eventSink
        closedSink = closed
    }

    func open() {
        channel.inputStream.delegate = self
        channel.outputStream.delegate = self
        channel.inputStream.schedule(in: .main, forMode: Self.streamRunLoopMode)
        channel.outputStream.schedule(in: .main, forMode: Self.streamRunLoopMode)
        channel.inputStream.open()
        channel.outputStream.open()
    }

    func write(requestId: UInt64, bytes: Data) {
        guard !closed else {
            eventSink(.failed(requestId: requestId, message: "BLE connection is closed"))
            return
        }
        guard !bytes.isEmpty, bytes.count <= Int(appleSegmentMtu) else {
            eventSink(.failed(requestId: requestId, message: "BLE write exceeds the Apple segment limit"))
            return
        }
        writes.append(PendingWrite(requestId: requestId, bytes: bytes, offset: 0))
        drainWrites()
    }

    func close(reason: String?) {
        guard !closed else { return }
        closed = true
        channel.inputStream.remove(from: .main, forMode: Self.streamRunLoopMode)
        channel.outputStream.remove(from: .main, forMode: Self.streamRunLoopMode)
        channel.inputStream.close()
        channel.outputStream.close()
        for write in writes {
            eventSink(.failed(requestId: write.requestId, message: reason ?? "BLE connection closed"))
        }
        writes.removeAll()
        closedSink(id, reason)
    }

    func stream(_ aStream: Stream, handle eventCode: Stream.Event) {
        if eventCode.contains(.hasBytesAvailable) {
            readAvailableBytes()
        }
        if eventCode.contains(.hasSpaceAvailable) || eventCode.contains(.openCompleted) {
            drainWrites()
        }
        if eventCode.contains(.errorOccurred) {
            close(reason: aStream.streamError?.localizedDescription ?? "BLE stream failed")
        } else if eventCode.contains(.endEncountered) {
            close(reason: nil)
        }
    }

    private func readAvailableBytes() {
        var buffer = [UInt8](repeating: 0, count: Int(appleSegmentMtu))
        while channel.inputStream.hasBytesAvailable {
            let count = channel.inputStream.read(&buffer, maxLength: buffer.count)
            if count > 0 {
                eventSink(.bytesReceived(connectionId: id, bytes: Data(buffer[..<count])))
            } else if count < 0 {
                close(reason: channel.inputStream.streamError?.localizedDescription ?? "BLE read failed")
                return
            } else {
                break
            }
        }
    }

    private func drainWrites() {
        guard !closed, channel.outputStream.hasSpaceAvailable else { return }
        while !writes.isEmpty, channel.outputStream.hasSpaceAvailable {
            var write = writes[0]
            let count = write.bytes.withUnsafeBytes { rawBuffer -> Int in
                guard let base = rawBuffer.bindMemory(to: UInt8.self).baseAddress else { return -1 }
                return channel.outputStream.write(
                    base.advanced(by: write.offset),
                    maxLength: write.bytes.count - write.offset
                )
            }
            if count < 0 {
                close(reason: channel.outputStream.streamError?.localizedDescription ?? "BLE write failed")
                return
            }
            if count == 0 { return }
            write.offset += count
            if write.offset == write.bytes.count {
                writes.removeFirst()
                eventSink(.writeCompleted(requestId: write.requestId))
            } else {
                writes[0] = write
            }
        }
    }
}

private struct PendingWrite {
    let requestId: UInt64
    let bytes: Data
    var offset: Int
}
