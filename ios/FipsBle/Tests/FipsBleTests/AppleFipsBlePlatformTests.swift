import CoreBluetooth
import Foundation
@testable import FipsBle
import XCTest

final class AppleFipsBlePlatformTests: XCTestCase {
    func testBluetoothPowerCycleRecoversScanningListeningAndAdvertisingWithUpdatedPsm() {
        let central = FakeCentralManager(state: .poweredOn)
        let peripheral = FakePeripheralManager(state: .poweredOn)
        let platform = AppleFipsBlePlatform(central: central, peripheralManager: peripheral)
        var events: [HostBleEvent] = []
        platform.eventSink = { events.append($0) }

        let initialBootstrap = Data([0x46, 0x42, 0x02, 0x00, 0x00, 0xC0, 0x08, 0x00])
        platform.submit(.listen(requestId: 1, preferredPsm: 0x00C0))
        XCTAssertEqual(peripheral.publishCount, 1)
        platform.handlePublishedL2CAPChannel(psm: 0x00C0, error: nil)

        platform.submit(.startAdvertising(requestId: 2, bootstrap: initialBootstrap))
        XCTAssertEqual(peripheral.addedServices.count, 1)
        platform.handleAddedService(uuid: peripheral.addedServices[0].uuid, error: nil)
        platform.handleStartedAdvertising(error: nil)

        platform.submit(.startScanning(requestId: 3))
        XCTAssertEqual(central.scanStartCount, 1)
        XCTAssertTrue(central.isScanning)

        let incoming = BoundStreamChannel()
        let outgoing = BoundStreamChannel()
        platform.registerStreamChannel(incoming, peerIdentifier: UUID(), outgoingRequest: nil)
        platform.registerStreamChannel(outgoing, peerIdentifier: UUID(), outgoingRequest: 4)
        events.removeAll()

        // Simulate Bluetooth / Airplane Mode off.
        central.isScanning = false
        central.state = .poweredOff
        peripheral.state = .poweredOff
        platform.handleCentralStateUpdate()
        platform.handlePeripheralStateUpdate()

        let disconnectedIds = events.compactMap { event -> UInt64? in
            if case let .disconnected(connectionId, _) = event { return connectionId }
            return nil
        }
        XCTAssertEqual(Set(disconnectedIds), [1, 2], "Powering Bluetooth off must tear down stale incoming and outgoing links")
        XCTAssertEqual(peripheral.stopAdvertisingCount, 0, "Must not invoke CoreBluetooth peripheral mutations while poweredOff")
        XCTAssertEqual(peripheral.unpublishCount, 0)
        XCTAssertEqual(central.stopScanCount, 0)
        events.removeAll()

        // Simulate Bluetooth back on.
        central.state = .poweredOn
        peripheral.state = .poweredOn
        platform.handleCentralStateUpdate()
        platform.handlePeripheralStateUpdate()

        XCTAssertEqual(central.scanStartCount, 2, "Scanning must restart automatically after Bluetooth returns")
        XCTAssertTrue(central.isScanning)
        XCTAssertEqual(peripheral.publishCount, 2, "Listener must republish L2CAP PSM after Bluetooth returns")

        // New PSM assigned by CoreBluetooth updates the advertised bootstrap bytes.
        platform.handlePublishedL2CAPChannel(psm: 0x00C1, error: nil)
        XCTAssertEqual(peripheral.addedServices.count, 2)
        let republishedBootstrap = peripheral.addedServices[1].characteristics?.first?.value
        XCTAssertEqual(republishedBootstrap, Data([0x46, 0x42, 0x02, 0x00, 0x00, 0xC1, 0x08, 0x00]))

        platform.handleAddedService(uuid: peripheral.addedServices[1].uuid, error: nil)
        XCTAssertEqual(peripheral.startAdvertisingCount, 2)
        platform.handleStartedAdvertising(error: nil)
        XCTAssertTrue(events.isEmpty, "Internal power-cycle recovery must not emit duplicate request-scoped responses")

        platform.close()
    }

    func testInFlightPeripheralRequestsFailOnResettingAndPoweredOff() {
        let central = FakeCentralManager(state: .poweredOn)
        let peripheral = FakePeripheralManager(state: .poweredOn)
        let platform = AppleFipsBlePlatform(central: central, peripheralManager: peripheral)
        var events: [HostBleEvent] = []
        platform.eventSink = { events.append($0) }

        platform.submit(.listen(requestId: 10, preferredPsm: 0x0085))
        peripheral.state = .resetting
        platform.handlePeripheralStateUpdate()
        XCTAssertTrue(events.contains { if case .failed(10, _) = $0 { return true }; return false })

        events.removeAll()
        peripheral.state = .poweredOn
        platform.handlePeripheralStateUpdate()
        XCTAssertEqual(peripheral.publishCount, 1, "Failed listen must not auto-republish on recovery")

        platform.submit(.startAdvertising(requestId: 11, bootstrap: Data([0x46, 0x42, 0x02, 0x00, 0x00, 0x85, 0x08, 0x00])))
        peripheral.state = .poweredOff
        platform.handlePeripheralStateUpdate()
        XCTAssertTrue(events.contains { if case .failed(11, _) = $0 { return true }; return false })

        platform.close()
    }

    func testL2CapConnectionDeliversBytesDuringTrackingRunLoopMode() {
        XCTAssertEqual(AppleBleConnection.streamRunLoopMode, .common)

        var peerToLocalInput: InputStream?
        var peerToLocalOutput: OutputStream?
        Stream.getBoundStreams(withBufferSize: 1024, inputStream: &peerToLocalInput, outputStream: &peerToLocalOutput)
        var localToPeerInput: InputStream?
        var localToPeerOutput: OutputStream?
        Stream.getBoundStreams(withBufferSize: 1024, inputStream: &localToPeerInput, outputStream: &localToPeerOutput)
        guard let inStream = peerToLocalInput,
              let peerWriter = peerToLocalOutput,
              let peerReader = localToPeerInput,
              let outStream = localToPeerOutput else {
            XCTFail("Failed to allocate bound streams")
            return
        }
        peerWriter.open()
        peerReader.open()
        defer {
            peerWriter.close()
            peerReader.close()
        }

        let channel = DirectStreamChannel(inputStream: inStream, outputStream: outStream)
        var received: [Data] = []
        let connection = AppleBleConnection(
            id: 1,
            channel: channel,
            eventSink: { event in
                if case let .bytesReceived(_, bytes) = event { received.append(bytes) }
            },
            closed: { _, _ in }
        )
        connection.open()
        defer { connection.close(reason: nil) }

        let payload = Data([1, 2, 3, 4, 5])
        payload.withUnsafeBytes { raw in
            _ = peerWriter.write(raw.bindMemory(to: UInt8.self).baseAddress!, maxLength: payload.count)
        }

        let trackingMode = RunLoop.Mode(rawValue: "IrisBleTestTrackingMode")
        CFRunLoopAddCommonMode(CFRunLoopGetMain(), CFRunLoopMode(rawValue: trackingMode.rawValue as CFString))
        let deadline = Date().addingTimeInterval(0.5)
        while received.isEmpty && Date() < deadline {
            RunLoop.main.run(mode: trackingMode, before: Date().addingTimeInterval(0.02))
        }
        XCTAssertEqual(received, [payload], "L2CAP streams scheduled in .common mode must not stall during scrolling/tracking")
    }
}

private final class FakeCentralManager: AppleBleCentralManaging {
    var state: CBManagerState
    var isScanning = false
    var scanStartCount = 0
    var stopScanCount = 0

    init(state: CBManagerState) { self.state = state }

    func scanForPeripherals(withServices serviceUUIDs: [CBUUID]?, options: [String: Any]?) {
        isScanning = true
        scanStartCount += 1
    }

    func stopScan() {
        isScanning = false
        stopScanCount += 1
    }

    func connect(_ peripheral: CBPeripheral, options: [String: Any]?) {}
    func cancelPeripheralConnection(_ peripheral: CBPeripheral) {}
    func retrievePeripherals(withIdentifiers identifiers: [UUID]) -> [CBPeripheral] { [] }
    func retrieveConnectedPeripherals(withServices serviceUUIDs: [CBUUID]) -> [CBPeripheral] { [] }
}

private final class FakePeripheralManager: AppleBlePeripheralManaging {
    var state: CBManagerState
    var publishCount = 0
    var unpublishCount = 0
    var addedServices: [CBMutableService] = []
    var startAdvertisingCount = 0
    var stopAdvertisingCount = 0

    init(state: CBManagerState) { self.state = state }

    func publishL2CAPChannel(withEncryption encryptionRequired: Bool) { publishCount += 1 }
    func unpublishL2CAPChannel(_ PSM: CBL2CAPPSM) { unpublishCount += 1 }
    func add(_ service: CBMutableService) { addedServices.append(service) }
    func remove(_ service: CBMutableService) {}
    func removeAllServices() {}
    func startAdvertising(_ advertisementData: [String: Any]?) { startAdvertisingCount += 1 }
    func stopAdvertising() { stopAdvertisingCount += 1 }
}

private final class DirectStreamChannel: AppleBleStreamChannel {
    let inputStream: InputStream!
    let outputStream: OutputStream!

    init(inputStream: InputStream, outputStream: OutputStream) {
        self.inputStream = inputStream
        self.outputStream = outputStream
    }
}

private final class BoundStreamChannel: AppleBleStreamChannel {
    let inputStream: InputStream!
    let outputStream: OutputStream!
    private let peerInput: InputStream
    private let peerOutput: OutputStream

    init() {
        var inA: InputStream?
        var outA: OutputStream?
        Stream.getBoundStreams(withBufferSize: 512, inputStream: &inA, outputStream: &outA)
        var inB: InputStream?
        var outB: OutputStream?
        Stream.getBoundStreams(withBufferSize: 512, inputStream: &inB, outputStream: &outB)
        inputStream = inA!
        peerOutput = outA!
        peerInput = inB!
        outputStream = outB!
        peerInput.open()
        peerOutput.open()
    }

    deinit {
        peerInput.close()
        peerOutput.close()
    }
}
