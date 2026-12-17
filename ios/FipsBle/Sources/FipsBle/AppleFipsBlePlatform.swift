import CoreBluetooth
import Foundation
#if os(iOS)
import UIKit
#endif

private let fipsServiceUuid = CBUUID(string: "9c90b792-2cc5-42c0-9f87-c9cc40648f4c")
private let fipsBootstrapUuid = CBUUID(string: "9c90b793-2cc5-42c0-9f87-c9cc40648f4c")
let appleSegmentMtu: UInt16 = 512
private let maxPlatformConnections = 64

protocol AppleBleCentralManaging: AnyObject, AppleBleScanner {
    var state: CBManagerState { get }
    func connect(_ peripheral: CBPeripheral, options: [String: Any]?)
    func cancelPeripheralConnection(_ peripheral: CBPeripheral)
    func retrievePeripherals(withIdentifiers identifiers: [UUID]) -> [CBPeripheral]
    func retrieveConnectedPeripherals(withServices serviceUUIDs: [CBUUID]) -> [CBPeripheral]
}

extension CBCentralManager: AppleBleCentralManaging {}

protocol AppleBlePeripheralManaging: AnyObject {
    var state: CBManagerState { get }
    func publishL2CAPChannel(withEncryption encryptionRequired: Bool)
    func unpublishL2CAPChannel(_ PSM: CBL2CAPPSM)
    func add(_ service: CBMutableService)
    func remove(_ service: CBMutableService)
    func removeAllServices()
    func startAdvertising(_ advertisementData: [String: Any]?)
    func stopAdvertising()
}

extension CBPeripheralManager: AppleBlePeripheralManaging {}

public final class AppleFipsBlePlatform: NSObject, FipsBlePlatform {
    public var eventSink: HostBleEventSink = { _ in }

    private var central: AppleBleCentralManaging!
    private var peripheralManager: AppleBlePeripheralManaging!
    private var deferredCommands: [HostBleCommand] = []
    private var listenRequest: UInt64?
    private var wantsListening = false
    private var republishingListener = false
    private var publishedPsm: CBL2CAPPSM?
    private var pendingAdvertising: (requestId: UInt64, service: CBMutableService, bootstrap: Data)?
    private var readvertisingService: CBMutableService?
    private var advertisedService: CBMutableService?
    private var advertisedBootstrap: Data?
    private var scanRequest: UInt64?
    private var peripherals: [UUID: CBPeripheral] = [:]
    private var bootstrapDiscovery = AppleBleBootstrapDiscovery()
    private var bootstrapRetry: DispatchWorkItem?
    private var bootstrapReads: [UUID: AppleBootstrapRead] = [:]
    #if os(macOS)
    private let bluetoothAudio = MacBluetoothAudioActivity()
    #endif
    private var connectRequests: [UUID: (requestId: UInt64, psm: UInt16, peerToken: String)] = [:]
    private var outgoingConnections = AppleBlePeripheralConnections()
    private var outgoingConnectionIds: Set<UInt64> = []
    private var nextConnectionId: UInt64 = 1
    private var connections: [UInt64: AppleBleConnection] = [:]
    private var locallyClosedConnections: Set<UInt64> = []
    private var isClosed = false
#if os(iOS)
    private var backgrounded = false
    private var lifecycleObservers: [NSObjectProtocol] = []
    private var restoredPeers: [CBPeripheral] = []
    private var restoredServices = false
    private var recentPeers: [UUID: TimeInterval] = [:]
#endif

    public override convenience init() {
        self.init(restorationIdentifier: nil)
    }

    public init(restorationIdentifier: String?) {
        super.init()
        onMainSync {
#if os(iOS)
            backgrounded = UIApplication.shared.applicationState == .background
            central = CBCentralManager(delegate: self, queue: .main, options: restorationIdentifier.map {
                [CBCentralManagerOptionRestoreIdentifierKey: "\($0).central.v1"]
            })
            peripheralManager = CBPeripheralManager(delegate: self, queue: .main, options: restorationIdentifier.map {
                [CBPeripheralManagerOptionRestoreIdentifierKey: "\($0).peripheral.v1"]
            })
            for name in [UIApplication.didEnterBackgroundNotification, UIApplication.willEnterForegroundNotification] {
                lifecycleObservers.append(NotificationCenter.default.addObserver(forName: name, object: nil, queue: .main) {
                    [weak self] notification in
                    guard let self, !self.isClosed else { return }
                    self.backgrounded = notification.name == UIApplication.didEnterBackgroundNotification
                    self.scheduleBootstrapRetry()
                    if self.backgrounded { self.armBackgroundReconnects() }
                    else { self.discoverConnectedPeripherals() }
                })
            }
#else
            central = CBCentralManager(delegate: self, queue: .main)
            peripheralManager = CBPeripheralManager(delegate: self, queue: .main)
#endif
            #if os(macOS)
            bluetoothAudio.onChange = { [weak self] in self?.bluetoothAudioActivityChanged() }
            bluetoothAudio.start()
            #endif
        }
    }

    init(central: AppleBleCentralManaging, peripheralManager: AppleBlePeripheralManaging) {
        super.init()
        self.central = central
        self.peripheralManager = peripheralManager
    }

    public func submit(_ command: HostBleCommand) {
        onMain { [weak self] in self?.handle(command) }
    }

    public func close() {
        // Final owners may disappear before the main queue runs this cleanup.
        onMain { self.closeOnMain() }
    }

    private func handle(_ command: HostBleCommand) {
        guard !isClosed else {
            if let requestId = command.requestId {
                emit(.failed(requestId: requestId, message: "BLE adapter is closed"))
            }
            return
        }
        if shouldDefer(command) {
            if deferredCommands.count < 32 {
                deferredCommands.append(command)
            } else if let requestId = command.requestId {
                emit(.failed(requestId: requestId, message: "BLE state queue is full"))
            }
            return
        }

        switch command {
        case let .listen(requestId, _):
            startListening(requestId: requestId)
        case .stopListening:
            stopListening()
        case let .startAdvertising(requestId, bootstrap):
            startAdvertising(requestId: requestId, bootstrap: bootstrap)
        case let .stopAdvertising(requestId):
            stopAdvertising(requestId: requestId)
        case let .startScanning(requestId):
            startScanning(requestId: requestId)
        case .stopScanning:
            stopScanning()
        case let .connect(requestId, peerToken, psm):
            connect(requestId: requestId, peerToken: peerToken, psm: psm)
        case let .write(requestId, connectionId, bytes):
            write(requestId: requestId, connectionId: connectionId, bytes: bytes)
        case let .close(connectionId):
            locallyClosedConnections.insert(connectionId)
            connections[connectionId]?.close(reason: nil)
        }
    }

    private func shouldDefer(_ command: HostBleCommand) -> Bool {
        switch command {
        case .listen, .startAdvertising:
            return peripheralManager.state == .unknown || peripheralManager.state == .resetting
        case .startScanning, .connect:
            return central.state == .unknown || central.state == .resetting
        default:
            return false
        }
    }

    private func replayDeferredCommands() {
        let ready = deferredCommands.filter { !shouldDefer($0) }
        deferredCommands.removeAll { !shouldDefer($0) }
        ready.forEach(handle)
    }

    private func startListening(requestId: UInt64) {
        guard peripheralManager.state == .poweredOn else {
            emit(.failed(requestId: requestId, message: peripheralStateMessage()))
            return
        }
        guard listenRequest == nil, publishedPsm == nil, !republishingListener else {
            emit(.failed(requestId: requestId, message: "BLE listener is already running"))
            return
        }
        listenRequest = requestId
        peripheralManager.publishL2CAPChannel(withEncryption: false)
    }

    private func stopListening() {
        wantsListening = false
        republishingListener = false
        if let psm = publishedPsm, peripheralManager.state == .poweredOn {
            peripheralManager.unpublishL2CAPChannel(psm)
        }
        publishedPsm = nil
        listenRequest = nil
    }

    private func startAdvertising(requestId: UInt64, bootstrap: Data) {
        guard peripheralManager.state == .poweredOn else {
            emit(.failed(requestId: requestId, message: peripheralStateMessage()))
            return
        }
        guard pendingAdvertising == nil, advertisedService == nil, readvertisingService == nil else {
            emit(.failed(requestId: requestId, message: "BLE advertising is already running"))
            return
        }
        let service = Self.makeBootstrapService(bootstrap: bootstrap)
        pendingAdvertising = (requestId, service, bootstrap)
        peripheralManager.add(service)
    }

    private func startInternalReadvertising(bootstrap: Data) {
        guard !isClosed, peripheralManager.state == .poweredOn,
              pendingAdvertising == nil, advertisedService == nil, readvertisingService == nil else { return }
        let service = Self.makeBootstrapService(bootstrap: bootstrap)
        readvertisingService = service
        peripheralManager.add(service)
    }

    private static func makeBootstrapService(bootstrap: Data) -> CBMutableService {
        let characteristic = CBMutableCharacteristic(
            type: fipsBootstrapUuid,
            properties: [.read],
            value: bootstrap,
            permissions: [.readable]
        )
        let service = CBMutableService(type: fipsServiceUuid, primary: true)
        service.characteristics = [characteristic]
        return service
    }

    static func updatingBootstrapPsm(_ bootstrap: Data, psm: UInt16) -> Data {
        guard bootstrap.count == 8,
              bootstrap[bootstrap.startIndex] == UInt8(ascii: "F"),
              bootstrap[bootstrap.startIndex + 1] == UInt8(ascii: "B"),
              bootstrap[bootstrap.startIndex + 2] == 2 else {
            return bootstrap
        }
        var updated = bootstrap
        updated[updated.startIndex + 4] = UInt8((psm >> 8) & 0xff)
        updated[updated.startIndex + 5] = UInt8(psm & 0xff)
        return updated
    }

    private func stopAdvertising(requestId: UInt64) {
        advertisedBootstrap = nil
        if peripheralManager.state == .poweredOn {
            peripheralManager.stopAdvertising()
            if let service = pendingAdvertising?.service ?? readvertisingService ?? advertisedService {
                peripheralManager.remove(service)
            }
        }
        pendingAdvertising = nil
        readvertisingService = nil
        advertisedService = nil
        emit(.advertisingStopped(requestId: requestId))
    }

    private func startScanning(requestId: UInt64) {
        guard central.state == .poweredOn else {
            emit(.failed(requestId: requestId, message: centralStateMessage()))
            return
        }
        guard scanRequest == nil else {
            emit(.failed(requestId: requestId, message: "BLE scanning is already running"))
            return
        }
        scanRequest = requestId
        bootstrapDiscovery.reset()
        bootstrapReads.removeAll()
        updateRadioScan()
        emit(.scanningStarted(requestId: requestId))
#if os(iOS)
        resumeRestoredPeers()
#endif
    }

    private func stopScanning() {
        bootstrapRetry?.cancel()
        bootstrapRetry = nil
        if central.state == .poweredOn {
            central.stopScan()
        }
        scanRequest = nil
        for (identifier, peripheral) in peripherals {
            if bootstrapDiscovery.isPending(identifier)
                || (peripheral.state != .disconnected
                    && connectRequests[identifier] == nil && !hasOutgoingConnection(identifier)) {
                retirePeripheral(peripheral)
            }
        }
        bootstrapDiscovery.reset()
        bootstrapReads.removeAll()
    }

    private func connect(requestId: UInt64, peerToken: String, psm: UInt16) {
        guard central.state == .poweredOn else {
            emit(.failed(requestId: requestId, message: centralStateMessage()))
            return
        }
        guard let identifier = AppleBlePeerToken.peripheralIdentifier(peerToken) else {
            emit(.failed(requestId: requestId, message: "Invalid Apple BLE peer token"))
            return
        }
        guard outgoingConnections.canConnect(identifier) else {
            emit(.failed(requestId: requestId, message: "BLE peripheral is still disconnecting"))
            return
        }
        guard connectRequests[identifier] == nil else {
            emit(.failed(requestId: requestId, message: "BLE peripheral already has a pending open"))
            return
        }
        let peripheral = peripherals[identifier] ?? central.retrievePeripherals(withIdentifiers: [identifier]).first
        guard let peripheral else {
            emit(.failed(requestId: requestId, message: "Apple BLE peer is no longer available"))
            return
        }
        guard !bluetoothAudioActive || peripheral.state == .connected else {
            emit(.failed(requestId: requestId, message: "Bluetooth audio is active"))
            return
        }
        peripherals[identifier] = peripheral
        peripheral.delegate = self
        connectRequests[identifier] = (requestId, psm, peerToken)
        if peripheral.state == .connected {
            peripheral.openL2CAPChannel(CBL2CAPPSM(psm))
        } else {
            central.connect(peripheral, options: nil)
        }
    }

    private func write(requestId: UInt64, connectionId: UInt64, bytes: Data) {
        guard let connection = connections[connectionId] else {
            emit(.failed(requestId: requestId, message: "Unknown BLE connection"))
            return
        }
        connection.write(requestId: requestId, bytes: bytes)
    }

    private func register(
        channel: CBL2CAPChannel,
        outgoingRequest: UInt64?,
        outgoingPeerToken: String? = nil
    ) {
        registerStreamChannel(
            channel,
            peerIdentifier: channel.peer.identifier,
            outgoingRequest: outgoingRequest,
            outgoingPeerToken: outgoingPeerToken
        )
    }

    func registerStreamChannel(
        _ channel: AppleBleStreamChannel,
        peerIdentifier: UUID,
        outgoingRequest: UInt64?,
        outgoingPeerToken: String? = nil
    ) {
        guard connections.count < maxPlatformConnections else {
            channel.inputStream.close()
            channel.outputStream.close()
            if let requestId = outgoingRequest {
                emit(.failed(requestId: requestId, message: "BLE connection limit reached"))
            }
            return
        }
        let connectionId = nextConnectionId
        nextConnectionId &+= 1
        let isOutgoing = outgoingRequest != nil
        if isOutgoing {
            outgoingConnections.insert(connectionId, peer: peerIdentifier)
            outgoingConnectionIds.insert(connectionId)
        }
        let connection = AppleBleConnection(
            id: connectionId,
            channel: channel,
            eventSink: { [weak self] event in self?.emit(event) },
            closed: { [weak self] id, reason in
                guard let self else { return }
                let wasLocallyClosed = locallyClosedConnections.remove(id) != nil
                connections.removeValue(forKey: id)
                outgoingConnectionIds.remove(id)
                if isOutgoing, outgoingConnections.remove(id) {
                    // L2CAP channels share a peripheral connection. Cancelling
                    // it here races a queued replacement open and disconnects
                    // other channels. Keep the discovered GATT connection while
                    // scanning on deliberate local closes; on unexpected drops,
                    // retire the stale GATT handle once idle so rediscovery gets
                    // a fresh PSM.
                    if outgoingConnections.canDisconnect(
                        peerIdentifier,
                        scanning: wasLocallyClosed && scanRequest != nil,
                        connecting: connectRequests[peerIdentifier] != nil
                    ),
                       let peripheral = peripherals[peerIdentifier] {
                        retirePeripheral(peripheral)
                    } else if let peripheral = peripherals[peerIdentifier] {
                        cancelRetiredPeripheralIfIdle(peripheral)
                    }
                }
                if isOutgoing, !wasLocallyClosed, scanRequest != nil, !isClosed, peripherals[peerIdentifier] != nil {
                    bootstrapDiscovery.scheduleRediscovery(peerIdentifier, after: 2)
                    scheduleBootstrapRetry()
                }
                emit(.disconnected(connectionId: id, reason: reason))
            }
        )
        connections[connectionId] = connection
        connection.open()
        let token = outgoingPeerToken ?? peerIdentifier.uuidString
        if let requestId = outgoingRequest {
            emit(.connected(
                requestId: requestId,
                connectionId: connectionId,
                peerToken: token,
                sendSegmentMtu: appleSegmentMtu,
                receiveSegmentMtu: appleSegmentMtu
            ))
        } else {
            emit(.incomingConnection(
                connectionId: connectionId,
                peerToken: token,
                sendSegmentMtu: appleSegmentMtu,
                receiveSegmentMtu: appleSegmentMtu
            ))
        }
    }

    private func retirePeripheral(_ peripheral: CBPeripheral) {
        outgoingConnections.retire(peripheral.identifier)
        cancelRetiredPeripheralIfIdle(peripheral)
    }

    private func cancelRetiredPeripheralIfIdle(_ peripheral: CBPeripheral) {
        if outgoingConnections.beginCancellation(
            peripheral.identifier, connecting: connectRequests[peripheral.identifier] != nil
        ) {
            central.cancelPeripheralConnection(peripheral)
        }
    }

    private func failDiscovery(_ peripheral: CBPeripheral) {
        guard bootstrapDiscovery.isPending(peripheral.identifier) else { return }
        bootstrapReads.removeValue(forKey: peripheral.identifier)
        bootstrapDiscovery.fail(peripheral.identifier)
        retirePeripheral(peripheral)
        scheduleBootstrapRetry()
    }

    private func scheduleBootstrapRetry(drainedAt: TimeInterval? = nil) {
        bootstrapRetry?.cancel()
        bootstrapRetry = nil
#if os(iOS)
        // Pending connects are retained by CoreBluetooth and wake the app when
        // the peer returns. Do not cancel them on a foreground-only deadline.
        guard !backgrounded else { return }
#endif
        guard scanRequest != nil, central.state == .poweredOn,
              let delay = bootstrapDiscovery.wakeupDelay(
                  now: ProcessInfo.processInfo.systemUptime,
                  drainedAt: drainedAt,
                  allowing: canDiscoverBootstrap
              ) else { return }
        // CoreBluetooth can coalesce unchanged advertisements. Retry transient
        // discovery failures even when no further advertisement callback arrives.
        let retry = DispatchWorkItem { [weak self] in
            guard let self, self.scanRequest != nil, self.central.state == .poweredOn else { return }
            let now = ProcessInfo.processInfo.systemUptime
            for identifier in self.bootstrapDiscovery.expirePending(now: now) {
                self.bootstrapReads.removeValue(forKey: identifier)
                if let peripheral = self.peripherals[identifier] {
                    self.retirePeripheral(peripheral)
                }
            }
            for identifier in self.bootstrapDiscovery.dueRetries(
                now: now, allowing: self.canDiscoverBootstrap
            ) {
                if let peripheral = self.peripherals[identifier] {
                    self.discoverBootstrap(peripheral, scheduleRetry: false)
                } else {
                    self.bootstrapDiscovery.disconnected(identifier)
                }
            }
            self.scheduleBootstrapRetry(drainedAt: now)
        }
        bootstrapRetry = retry
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: retry)
    }

    private func canDiscoverBootstrap(_ identifier: UUID) -> Bool {
        peripherals[identifier] != nil && !bluetoothAudioActive && outgoingConnections.canConnect(identifier)
    }

    private var bluetoothAudioActive: Bool {
        #if os(macOS)
        return bluetoothAudio.isActive
        #else
        return false
        #endif
    }

    private func updateRadioScan() {
        guard !isClosed, central.state == .poweredOn else { return }
        central.updateDiscoveryScan(for: fipsServiceUuid, requested: scanRequest != nil, bluetoothAudioActive: bluetoothAudioActive)
        if scanRequest != nil && !bluetoothAudioActive {
            discoverConnectedPeripherals()
        }
    }

    #if os(macOS)
    private func bluetoothAudioActivityChanged() {
        guard !isClosed else { return }
        updateRadioScan()
        if bluetoothAudio.isActive {
            for peripheral in peripherals.values where bootstrapDiscovery.isPending(peripheral.identifier) {
                failDiscovery(peripheral)
            }
        }
        scheduleBootstrapRetry()
    }
    #endif

    private func discoverConnectedPeripherals() {
        guard !isClosed, scanRequest != nil, central.state == .poweredOn else { return }
        // A peer connected by another app may no longer advertise. CoreBluetooth
        // still requires our own local connection before reading its services.
        for peripheral in central.retrieveConnectedPeripherals(withServices: [fipsServiceUuid]).prefix(maxPlatformConnections) {
            discoverBootstrap(peripheral, connectLocally: true)
        }
    }

    private func discoverBootstrap(
        _ peripheral: CBPeripheral,
        refresh: Bool = false,
        connectLocally: Bool = false,
        scheduleRetry: Bool = true
    ) {
        guard scanRequest != nil, central.state == .poweredOn else { return }
        let identifier = peripheral.identifier
        peripherals[identifier] = peripheral
        peripheral.delegate = self
        guard bootstrapDiscovery.begin(
            identifier, refresh: refresh, canRead: canDiscoverBootstrap(identifier)
        ) else { return }
        if scheduleRetry {
            scheduleBootstrapRetry()
        }
        if peripheral.state == .connected && !connectLocally {
            peripheral.discoverServices([fipsServiceUuid])
        } else {
            central.connect(peripheral, options: nil)
        }
    }

    private func readNextBootstrap(_ peripheral: CBPeripheral) {
        guard bootstrapDiscovery.isPending(peripheral.identifier),
              let read = bootstrapReads[peripheral.identifier] else { return }
        if !read.characteristics.isEmpty {
            let characteristic = read.characteristics.removeFirst()
            read.characteristic = characteristic
            read.instance += 1
            peripheral.readValue(for: characteristic)
        } else if !read.services.isEmpty {
            let service = read.services.removeFirst()
            read.service = service
            read.characteristic = nil
            peripheral.discoverCharacteristics([fipsBootstrapUuid], for: service)
        } else {
            bootstrapReads.removeValue(forKey: peripheral.identifier)
            guard !read.values.isEmpty else {
                failDiscovery(peripheral)
                return
            }
            guard bootstrapDiscovery.complete(peripheral.identifier) else { return }
#if os(iOS)
            rememberPeer(peripheral)
#endif
            scheduleBootstrapRetry()
            for (token, value) in read.values {
                emit(.peerDiscovered(peerToken: token, bootstrap: value))
            }
        }
    }

    private func closeOnMain() {
        guard !isClosed else { return }
        isClosed = true
#if os(iOS)
        lifecycleObservers.forEach(NotificationCenter.default.removeObserver)
        lifecycleObservers.removeAll()
        restoredPeers.removeAll()
        recentPeers.removeAll()
#endif
        #if os(macOS)
        bluetoothAudio.stop()
        #endif
        wantsListening = false
        republishingListener = false
        advertisedBootstrap = nil
        readvertisingService = nil
        deferredCommands.removeAll()
        stopScanning()
        if peripheralManager.state == .poweredOn {
            peripheralManager.stopAdvertising()
            peripheralManager.removeAllServices()
        }
        stopListening()
        if central.state == .poweredOn {
            for peripheral in peripherals.values where peripheral.state != .disconnected {
                central.cancelPeripheralConnection(peripheral)
            }
        }
        connections.values.forEach { $0.close(reason: nil) }
        connections.removeAll()
        outgoingConnectionIds.removeAll()
        locallyClosedConnections.removeAll()
        connectRequests.removeAll()
        outgoingConnections.reset()
        peripherals.removeAll()
    }

    private func emit(_ event: HostBleEvent) {
        eventSink(event)
    }

    private func hasOutgoingConnection(_ peer: UUID) -> Bool {
        outgoingConnections.contains(peer)
    }

    private func peripheralStateMessage() -> String {
        switch peripheralManager.state {
        case .poweredOff: return "Bluetooth is off"
        case .unauthorized: return "Bluetooth access is not allowed"
        case .unsupported: return "Bluetooth LE is unavailable"
        default: return "Bluetooth is not ready"
        }
    }

    private func centralStateMessage() -> String {
        switch central.state {
        case .poweredOff: return "Bluetooth is off"
        case .unauthorized: return "Bluetooth access is not allowed"
        case .unsupported: return "Bluetooth LE is unavailable"
        default: return "Bluetooth is not ready"
        }
    }

#if os(iOS)
    private func rememberPeer(_ peripheral: CBPeripheral) {
        let now = ProcessInfo.processInfo.systemUptime
        recentPeers[peripheral.identifier] = now
        recentPeers = recentPeers.filter { now - $0.value < 15 * 60 }
        for (id, _) in recentPeers.sorted(by: { $0.value > $1.value }).dropFirst(16) {
            recentPeers.removeValue(forKey: id)
        }
    }

    private func armBackgroundReconnects() {
        guard !isClosed, scanRequest != nil, central.state == .poweredOn else { return }
        let now = ProcessInfo.processInfo.systemUptime
        for (identifier, seen) in recentPeers where now - seen < 15 * 60 {
            guard let peripheral = peripherals[identifier], peripheral.state == .disconnected,
                  canDiscoverBootstrap(identifier), connectRequests[identifier] == nil else { continue }
            bootstrapDiscovery.disconnected(identifier)
            discoverBootstrap(peripheral)
        }
    }

    private func resumeRestoredPeers() {
        guard !isClosed, scanRequest != nil, central.state == .poweredOn else { return }
        let peers = restoredPeers
        restoredPeers.removeAll()
        for peer in peers {
            rememberPeer(peer)
            discoverBootstrap(peer, refresh: true)
        }
    }
#endif
    func handlePeripheralStateUpdate() {
        guard !isClosed else { return }
        switch peripheralManager.state {
        case .poweredOn:
#if os(iOS)
            if restoredServices {
                // A restored bootstrap contains the previous process's L2CAP PSM.
                // Publish a fresh channel and service through the new Rust bridge.
                peripheralManager.stopAdvertising()
                peripheralManager.removeAllServices()
                restoredServices = false
            }
#endif
            replayDeferredCommands()
            recoverPeripheralAfterPowerOn()
        case .poweredOff, .resetting, .unauthorized, .unsupported:
            let message = peripheralStateMessage()
            if let requestId = listenRequest {
                listenRequest = nil
                emit(.failed(requestId: requestId, message: message))
            }
            if let pending = pendingAdvertising {
                pendingAdvertising = nil
                emit(.failed(requestId: pending.requestId, message: message))
            }
            publishedPsm = nil
            advertisedService = nil
            republishingListener = false
            readvertisingService = nil
            let activeIncoming = connections.values.filter { !outgoingConnectionIds.contains($0.id) }
            for connection in activeIncoming {
                connection.close(reason: message)
            }
            replayDeferredCommands()
        case .unknown:
            break
        @unknown default:
            break
        }
    }

    private func recoverPeripheralAfterPowerOn() {
        guard !isClosed, peripheralManager.state == .poweredOn else { return }
        if wantsListening, publishedPsm == nil, listenRequest == nil, !republishingListener {
            republishingListener = true
            peripheralManager.publishL2CAPChannel(withEncryption: false)
            return
        }
        if !wantsListening || publishedPsm != nil,
           let bootstrap = advertisedBootstrap,
           advertisedService == nil,
           pendingAdvertising == nil,
           readvertisingService == nil {
            startInternalReadvertising(bootstrap: bootstrap)
        }
    }

    func handlePublishedL2CAPChannel(psm: CBL2CAPPSM, error: Error?) {
        if let requestId = listenRequest {
            listenRequest = nil
            if let error {
                emit(.failed(requestId: requestId, message: "BLE listen failed: \(error.localizedDescription)"))
            } else {
                wantsListening = true
                publishedPsm = psm
                emit(.listening(requestId: requestId, psm: UInt16(psm)))
            }
            return
        }
        if republishingListener {
            republishingListener = false
            guard !isClosed, wantsListening else {
                if error == nil, peripheralManager.state == .poweredOn {
                    peripheralManager.unpublishL2CAPChannel(psm)
                }
                return
            }
            guard error == nil else { return }
            publishedPsm = psm
            if let bootstrap = advertisedBootstrap, advertisedService == nil, pendingAdvertising == nil, readvertisingService == nil {
                let updated = Self.updatingBootstrapPsm(bootstrap, psm: UInt16(psm))
                advertisedBootstrap = updated
                startInternalReadvertising(bootstrap: updated)
            }
            return
        }
        if error == nil, peripheralManager.state == .poweredOn {
            peripheralManager.unpublishL2CAPChannel(psm)
        }
    }

    func handleAddedService(uuid: CBUUID, error: Error?) {
        if let pending = pendingAdvertising, pending.service.uuid == uuid {
            if let error {
                pendingAdvertising = nil
                if peripheralManager.state == .poweredOn { peripheralManager.remove(pending.service) }
                emit(.failed(
                    requestId: pending.requestId,
                    message: "BLE bootstrap service failed: \(error.localizedDescription)"
                ))
            } else {
                peripheralManager.startAdvertising([CBAdvertisementDataServiceUUIDsKey: [fipsServiceUuid]])
            }
            return
        }
        if let service = readvertisingService, service.uuid == uuid {
            if error != nil {
                readvertisingService = nil
                if peripheralManager.state == .poweredOn { peripheralManager.remove(service) }
            } else {
                peripheralManager.startAdvertising([CBAdvertisementDataServiceUUIDsKey: [fipsServiceUuid]])
            }
        }
    }

    func handleStartedAdvertising(error: Error?) {
        if let pending = pendingAdvertising {
            pendingAdvertising = nil
            if let error {
                if peripheralManager.state == .poweredOn { peripheralManager.remove(pending.service) }
                emit(.failed(
                    requestId: pending.requestId,
                    message: "BLE advertising failed: \(error.localizedDescription)"
                ))
            } else {
                advertisedService = pending.service
                advertisedBootstrap = pending.bootstrap
                emit(.advertisingStarted(requestId: pending.requestId))
            }
            return
        }
        if let service = readvertisingService {
            readvertisingService = nil
            if error != nil {
                if peripheralManager.state == .poweredOn { peripheralManager.remove(service) }
            } else {
                advertisedService = service
            }
        }
    }

    func handleCentralStateUpdate() {
        guard !isClosed else { return }
        switch central.state {
        case .poweredOn:
            replayDeferredCommands()
            if !central.isScanning { updateRadioScan() }
            scheduleBootstrapRetry()
#if os(iOS)
            resumeRestoredPeers()
            if backgrounded { armBackgroundReconnects() }
#endif
        case .poweredOff, .resetting, .unauthorized, .unsupported:
            let message = centralStateMessage()
            bootstrapRetry?.cancel()
            bootstrapRetry = nil
            bootstrapReads.removeAll()
            bootstrapDiscovery.reset()
            outgoingConnections.reset()
            peripherals.removeAll()
#if os(iOS)
            restoredPeers.removeAll()
            recentPeers.removeAll()
#endif
            let pendingConnects = connectRequests
            connectRequests.removeAll()
            for (_, request) in pendingConnects {
                emit(.failed(requestId: request.requestId, message: message))
            }
            let activeOutgoing = outgoingConnectionIds.compactMap { connections[$0] }
            for connection in activeOutgoing {
                connection.close(reason: message)
            }
            replayDeferredCommands()
        case .unknown:
            break
        @unknown default:
            break
        }
    }
}

extension AppleFipsBlePlatform: CBPeripheralManagerDelegate {
    public func peripheralManagerDidUpdateState(_ peripheral: CBPeripheralManager) {
        handlePeripheralStateUpdate()
    }

#if os(iOS)
    public func peripheralManager(_ peripheral: CBPeripheralManager, willRestoreState dict: [String: Any]) {
        restoredServices = true
    }
#endif

    public func peripheralManager(
        _ peripheral: CBPeripheralManager,
        didPublishL2CAPChannel psm: CBL2CAPPSM,
        error: Error?
    ) {
        handlePublishedL2CAPChannel(psm: psm, error: error)
    }

    public func peripheralManager(
        _ peripheral: CBPeripheralManager,
        didAdd service: CBService,
        error: Error?
    ) {
        handleAddedService(uuid: service.uuid, error: error)
    }

    public func peripheralManagerDidStartAdvertising(
        _ peripheral: CBPeripheralManager,
        error: Error?
    ) {
        handleStartedAdvertising(error: error)
    }

    public func peripheralManager(
        _ peripheral: CBPeripheralManager,
        didOpen channel: CBL2CAPChannel?,
        error: Error?
    ) {
        guard let channel, error == nil else { return }
        register(channel: channel, outgoingRequest: nil)
    }
}

extension AppleFipsBlePlatform: CBCentralManagerDelegate {
    public func centralManagerDidUpdateState(_ central: CBCentralManager) {
        handleCentralStateUpdate()
    }

#if os(iOS)
    public func centralManager(_ central: CBCentralManager, willRestoreState dict: [String: Any]) {
        guard !isClosed else { return }
        restoredPeers = Array((dict[CBCentralManagerRestoredStatePeripheralsKey] as? [CBPeripheral] ?? []).prefix(maxPlatformConnections))
        for peer in restoredPeers {
            peripherals[peer.identifier] = peer
            peer.delegate = self
        }
    }
#endif

    public func centralManager(
        _ central: CBCentralManager,
        didDiscover peripheral: CBPeripheral,
        advertisementData: [String: Any],
        rssi RSSI: NSNumber
    ) {
        guard scanRequest != nil else { return }
        discoverBootstrap(peripheral)
    }

    public func centralManager(_ central: CBCentralManager, didConnect peripheral: CBPeripheral) {
        guard !outgoingConnections.isCancelling(peripheral.identifier) else { return }
        peripheral.delegate = self
        if bootstrapDiscovery.isPending(peripheral.identifier) {
            peripheral.discoverServices([fipsServiceUuid])
        }
        if let request = connectRequests[peripheral.identifier] {
            peripheral.openL2CAPChannel(CBL2CAPPSM(request.psm))
        }
    }

    public func centralManager(
        _ central: CBCentralManager,
        didFailToConnect peripheral: CBPeripheral,
        error: Error?
    ) {
        bootstrapReads.removeValue(forKey: peripheral.identifier)
        bootstrapDiscovery.fail(peripheral.identifier)
        outgoingConnections.didDisconnect(peripheral.identifier)
        scheduleBootstrapRetry()
        if let request = connectRequests.removeValue(forKey: peripheral.identifier) {
            emit(.failed(
                requestId: request.requestId,
                message: "BLE connect failed: \(error?.localizedDescription ?? "unknown error")"
            ))
        }
    }

    public func centralManager(
        _ central: CBCentralManager,
        didDisconnectPeripheral peripheral: CBPeripheral,
        error: Error?
    ) {
        bootstrapReads.removeValue(forKey: peripheral.identifier)
        let wasCancelling = outgoingConnections.isCancelling(peripheral.identifier)
        if error != nil,
           !wasCancelling,
           scanRequest != nil,
           !isClosed,
           peripherals[peripheral.identifier] != nil {
            bootstrapDiscovery.scheduleRediscovery(peripheral.identifier, after: 2)
        } else {
            bootstrapDiscovery.fail(peripheral.identifier)
        }
        outgoingConnections.didDisconnect(peripheral.identifier)
        scheduleBootstrapRetry()
        if let request = connectRequests.removeValue(forKey: peripheral.identifier) {
            emit(.failed(
                requestId: request.requestId,
                message: "BLE disconnected before L2CAP opened: \(error?.localizedDescription ?? "peer closed")"
            ))
        }
#if os(iOS)
        if backgrounded { armBackgroundReconnects() }
#endif
    }
}

extension AppleFipsBlePlatform: CBPeripheralDelegate {
    public func peripheral(_ peripheral: CBPeripheral, didModifyServices invalidatedServices: [CBService]) {
        guard invalidatedServices.contains(where: { $0.uuid == fipsServiceUuid }) else { return }
        discoverBootstrap(peripheral, refresh: true)
    }

    public func peripheral(_ peripheral: CBPeripheral, didDiscoverServices error: Error?) {
        guard bootstrapDiscovery.isPending(peripheral.identifier) else { return }
        guard error == nil,
              let services = peripheral.services?.filter({ $0.uuid == fipsServiceUuid }), !services.isEmpty
        else {
            failDiscovery(peripheral)
            return
        }
        // Multiple apps share the peripheral's GATT server and service UUID.
        // Discover each endpoint separately instead of choosing the first app.
        bootstrapReads[peripheral.identifier] = AppleBootstrapRead(services: Array(services.prefix(maxPlatformConnections)))
        readNextBootstrap(peripheral)
    }

    public func peripheral(
        _ peripheral: CBPeripheral,
        didDiscoverCharacteristicsFor service: CBService,
        error: Error?
    ) {
        guard bootstrapDiscovery.isPending(peripheral.identifier),
              let read = bootstrapReads[peripheral.identifier], read.service === service else { return }
        if error == nil {
            read.characteristics = Array((service.characteristics ?? [])
                .filter { $0.uuid == fipsBootstrapUuid }.prefix(maxPlatformConnections - read.instance))
        }
        readNextBootstrap(peripheral)
    }

    public func peripheral(
        _ peripheral: CBPeripheral,
        didUpdateValueFor characteristic: CBCharacteristic,
        error: Error?
    ) {
        guard bootstrapDiscovery.isPending(peripheral.identifier),
              let read = bootstrapReads[peripheral.identifier], read.characteristic === characteristic else { return }
        if error == nil, let value = characteristic.value {
            read.values.append((AppleBlePeerToken.forCharacteristic(peripheral.identifier, instance: read.instance), value))
        }
        readNextBootstrap(peripheral)
    }

    public func peripheral(
        _ peripheral: CBPeripheral,
        didOpen channel: CBL2CAPChannel?,
        error: Error?
    ) {
        defer { cancelRetiredPeripheralIfIdle(peripheral) }
        guard !outgoingConnections.isCancelling(peripheral.identifier),
              let request = connectRequests.removeValue(forKey: peripheral.identifier) else {
            channel?.inputStream.close()
            channel?.outputStream.close()
            return
        }
        guard let channel, error == nil else {
            emit(.failed(
                requestId: request.requestId,
                message: "BLE L2CAP open failed: \(error?.localizedDescription ?? "unknown error")"
            ))
            // A restarted peer can advertise the same UUID with a new PSM.
            discoverBootstrap(peripheral, refresh: true)
            return
        }
        register(channel: channel, outgoingRequest: request.requestId, outgoingPeerToken: request.peerToken)
    }
}

private final class AppleBootstrapRead {
    var services: [CBService]
    var service: CBService?
    var characteristics: [CBCharacteristic] = []
    var characteristic: CBCharacteristic?
    var instance = 0
    var values: [(String, Data)] = []

    init(services: [CBService]) { self.services = services }
}

private extension HostBleCommand {
    var requestId: UInt64? {
        switch self {
        case let .listen(requestId, _),
             let .startAdvertising(requestId, _),
             let .stopAdvertising(requestId),
             let .startScanning(requestId),
             let .connect(requestId, _, _),
             let .write(requestId, _, _):
            return requestId
        case .stopListening, .stopScanning, .close:
            return nil
        }
    }
}

private func onMain(_ body: @escaping () -> Void) {
    if Thread.isMainThread {
        body()
    } else {
        DispatchQueue.main.async(execute: body)
    }
}

private func onMainSync(_ body: () -> Void) {
    if Thread.isMainThread {
        body()
    } else {
        DispatchQueue.main.sync(execute: body)
    }
}

public final class FipsBleAdapter {
    private let runner: FipsBleCommandRunner

    public init(eventSink: @escaping HostBleEventSink) {
        runner = FipsBleCommandRunner(platform: AppleFipsBlePlatform(), eventSink: eventSink)
    }

    public func submit(_ command: HostBleCommand) {
        runner.submit(command)
    }

    public func close() {
        runner.close()
    }
}
