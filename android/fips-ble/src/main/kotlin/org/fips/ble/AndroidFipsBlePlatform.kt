package org.fips.ble

import android.annotation.SuppressLint
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothGatt
import android.bluetooth.BluetoothGattCallback
import android.bluetooth.BluetoothGattCharacteristic
import android.bluetooth.BluetoothGattServer
import android.bluetooth.BluetoothGattServerCallback
import android.bluetooth.BluetoothGattService
import android.bluetooth.BluetoothManager
import android.bluetooth.BluetoothProfile
import android.bluetooth.BluetoothServerSocket
import android.bluetooth.BluetoothSocket
import android.bluetooth.le.AdvertiseCallback
import android.bluetooth.le.AdvertiseData
import android.bluetooth.le.AdvertiseSettings
import android.bluetooth.le.ScanCallback
import android.bluetooth.le.ScanFilter
import android.bluetooth.le.ScanResult
import android.bluetooth.le.ScanSettings
import android.content.Context
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.os.ParcelUuid
import java.io.IOException
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.SynchronousQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

private val FIPS_SERVICE_UUID: UUID = UUID.fromString("9c90b792-2cc5-42c0-9f87-c9cc40648f4c")
private val FIPS_BOOTSTRAP_UUID: UUID = UUID.fromString("9c90b793-2cc5-42c0-9f87-c9cc40648f4c")
private const val MAX_PLATFORM_CONNECTIONS = 64
private const val MAX_IO_THREADS = MAX_PLATFORM_CONNECTIONS * 2 + 2
private const val POWER_MODE_DEBOUNCE_MS = 1_500L
private const val SCAN_THROTTLE_WINDOW_MS = 30_000L
private const val SCAN_THROTTLE_MAX_STARTS = 4
private const val MAX_ADVERTISE_RESTART_RETRIES = 3

/** Android BLE v2 adapter. L2CAP CoC requires Android API 29 or newer. */
@SuppressLint("MissingPermission")
@Suppress("DEPRECATION")
class AndroidFipsBlePlatform(context: Context) : FipsBlePlatform {
    private val appContext = context.applicationContext
    private val manager = appContext.getSystemService(BluetoothManager::class.java)
    private val adapter: BluetoothAdapter?
        get() = manager?.adapter
    private val stateThread = HandlerThread("fips-ble-state").apply { start() }
    private val state = Handler(stateThread.looper)
    private val io: ExecutorService =
        ThreadPoolExecutor(
            0,
            MAX_IO_THREADS,
            60L,
            TimeUnit.SECONDS,
            SynchronousQueue<Runnable>(),
        )
    private val nextConnectionId = AtomicLong(1)
    private val connections = mutableMapOf<Long, AndroidBleConnection>()
    private val pendingConnectRequests = mutableSetOf<Long>()
    private val pendingConnectSockets = ConcurrentHashMap<Long, BluetoothSocket>()
    private val discoveryGatts = mutableMapOf<String, BluetoothGatt>()
    private val discoveredTokens = BootstrapDiscoveryCache(clock = SystemClock::elapsedRealtime)
    private val scanRestartThrottle = BleScanRestartThrottle(clock = SystemClock::elapsedRealtime)
    private val advertiseTracker = BleAdvertiseRestartTracker()
    private val bootstrapRetry = Runnable { retryBootstrapDiscovery() }
    private val powerModeScanRestart = Runnable { applyPowerModeScanRestart() }
    private val powerModeAdvertiseRestart = Runnable { applyPowerModeAdvertiseRestart() }
    private val advertiseRetryRunnable = Runnable { applyPowerModeAdvertiseRestart() }
    private var eventSink = HostBleEventSink {}
    private var serverSocket: BluetoothServerSocket? = null
    private var gattServer: BluetoothGattServer? = null
    private var bootstrapValue = byteArrayOf()
    private var pendingAdvertiseRequest: Long? = null
    private var activeAdvertiseRequest: Long? = null
    private var wantAdvertising = false
    private var appliedAdvertiseLowPower: Boolean? = null
    private var attemptedAdvertiseLowPower = false
    private var lowPowerMode = false
    private var appliedScanLowPower: Boolean? = null
    private var scanRequest: Long? = null
    private val closing = AtomicBoolean(false)
    private var closed = false

    fun setLowPowerMode(lowPower: Boolean) {
        state.post {
            if (closed || lowPowerMode == lowPower) return@post
            lowPowerMode = lowPower
            // Re-apply only the radio duty cycle; active L2CAP links and the
            // GATT bootstrap server stay open uninterrupted.
            schedulePowerModeAdvertiseRestart()
            schedulePowerModeScanRestart()
        }
    }

    override fun setEventSink(sink: HostBleEventSink) {
        state.post { eventSink = sink }
    }

    override fun submit(command: HostBleCommand) {
        state.post {
            if (closed) {
                command.requestIdOrNull()?.let { emit(HostBleEvent.Failed(it, "BLE adapter is closed")) }
                return@post
            }
            try {
                when (command) {
                    is HostBleCommand.Listen -> listen(command)
                    HostBleCommand.StopListening -> stopListening()
                    is HostBleCommand.StartAdvertising -> startAdvertising(command)
                    is HostBleCommand.StopAdvertising -> stopAdvertising(command.requestId)
                    is HostBleCommand.StartScanning -> startScanning(command.requestId)
                    HostBleCommand.StopScanning -> stopScanning()
                    is HostBleCommand.Connect -> connect(command)
                    is HostBleCommand.Write -> write(command)
                    is HostBleCommand.Close -> closeConnection(command.connectionId, null, byHost = true)
                }
            } catch (error: Exception) {
                command.requestIdOrNull()?.let {
                    emit(HostBleEvent.Failed(it, error.bleMessage("BLE command")))
                }
            }
        }
    }

    override fun close() {
        if (!closing.compareAndSet(false, true)) return
        state.post {
            if (closed) return@post
            closed = true
            try {
                runCatching { stopScanning() }
                runCatching { stopAdvertisingWithoutEvent() }
                runCatching { stopListening() }
                pendingConnectSockets.values.forEach { runCatching { it.close() } }
                pendingConnectSockets.clear()
                pendingConnectRequests.clear()
                connections.keys.toList().forEach {
                    runCatching { closeConnection(it, null, byHost = true) }
                }
            } finally {
                io.shutdownNow()
                stateThread.quitSafely()
            }
        }
    }

    private fun listen(command: HostBleCommand.Listen) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            emit(HostBleEvent.Failed(command.requestId, "Android L2CAP CoC requires API 29"))
            return
        }
        if (serverSocket != null) {
            emit(HostBleEvent.Failed(command.requestId, "BLE listener is already running"))
            return
        }
        val bluetooth = adapter
        if (bluetooth == null || !bluetooth.isEnabled) {
            emit(HostBleEvent.Failed(command.requestId, "Bluetooth is unavailable or off"))
            return
        }
        io.execute {
            try {
                val socket = bluetooth.listenUsingInsecureL2capChannel()
                state.post {
                    if (closed || serverSocket != null) {
                        runCatching { socket.close() }
                        return@post
                    }
                    serverSocket = socket
                    emit(HostBleEvent.Listening(command.requestId, socket.psm))
                    acceptConnections(socket)
                }
            } catch (error: Exception) {
                state.post { emit(HostBleEvent.Failed(command.requestId, error.bleMessage("listen"))) }
            }
        }
    }

    private fun acceptConnections(server: BluetoothServerSocket) {
        io.execute {
            while (!closed && serverSocket === server) {
                val socket =
                    try {
                        server.accept()
                    } catch (_: IOException) {
                        break
                    } catch (error: SecurityException) {
                        state.post { stopListening() }
                        break
                    }
                state.post { registerIncoming(socket) }
            }
        }
    }

    private fun registerIncoming(socket: BluetoothSocket) {
        try {
            if (connections.size + pendingConnectRequests.size >= MAX_PLATFORM_CONNECTIONS) {
                runCatching { socket.close() }
                return
            }
            val connection = createConnection(socket, socket.remoteDevice?.address) ?: return
            connections[connection.id] = connection
            connection.startReading()
            emit(
                HostBleEvent.IncomingConnection(
                    connection.id,
                    socket.remoteDevice.address,
                    connection.sendMtu,
                    connection.receiveMtu,
                ),
            )
        } catch (_: Exception) {
            runCatching { socket.close() }
        }
    }

    private fun stopListening() {
        val socket = serverSocket
        serverSocket = null
        runCatching { socket?.close() }
    }

    private fun startAdvertising(command: HostBleCommand.StartAdvertising) {
        val bluetooth = adapter
        val advertiser = bluetooth?.bluetoothLeAdvertiser
        if (bluetooth == null || !bluetooth.isEnabled || advertiser == null) {
            emit(HostBleEvent.Failed(command.requestId, "BLE advertising is unavailable"))
            return
        }
        if (pendingAdvertiseRequest != null || gattServer != null) {
            emit(HostBleEvent.Failed(command.requestId, "BLE advertising is already running"))
            return
        }
        bootstrapValue = command.bootstrap.copyOf()
        pendingAdvertiseRequest = command.requestId
        activeAdvertiseRequest = command.requestId
        wantAdvertising = true
        advertiseTracker.reset()
        appliedAdvertiseLowPower = null
        attemptedAdvertiseLowPower = lowPowerMode
        try {
            val server = manager?.openGattServer(appContext, gattServerCallback)
            if (server == null) {
                failAdvertising(command.requestId, "Could not open BLE GATT server")
                return
            }
            gattServer = server
            val service = BluetoothGattService(FIPS_SERVICE_UUID, BluetoothGattService.SERVICE_TYPE_PRIMARY)
            val characteristic =
                BluetoothGattCharacteristic(
                    FIPS_BOOTSTRAP_UUID,
                    BluetoothGattCharacteristic.PROPERTY_READ,
                    BluetoothGattCharacteristic.PERMISSION_READ,
                )
            characteristic.value = bootstrapValue
            service.addCharacteristic(characteristic)
            if (!server.addService(service)) {
                failAdvertising(command.requestId, "Could not add BLE bootstrap service")
            }
        } catch (error: Exception) {
            failAdvertising(command.requestId, error.bleMessage("advertise"))
        }
    }

    private val gattServerCallback =
        object : BluetoothGattServerCallback() {
            override fun onServiceAdded(status: Int, service: BluetoothGattService) {
                state.post {
                    val requestId = pendingAdvertiseRequest ?: return@post
                    if (status != BluetoothGatt.GATT_SUCCESS || service.uuid != FIPS_SERVICE_UUID) {
                        failAdvertising(requestId, "Could not publish BLE bootstrap service ($status)")
                        return@post
                    }
                    beginAdvertising(requestId)
                }
            }

            override fun onCharacteristicReadRequest(
                device: BluetoothDevice,
                requestId: Int,
                offset: Int,
                characteristic: BluetoothGattCharacteristic,
            ) {
                state.post {
                    val server = gattServer ?: return@post
                    runCatching {
                        if (characteristic.uuid != FIPS_BOOTSTRAP_UUID || offset > bootstrapValue.size) {
                            server.sendResponse(
                                device,
                                requestId,
                                BluetoothGatt.GATT_INVALID_OFFSET,
                                offset,
                                null,
                            )
                        } else {
                            server.sendResponse(
                                device,
                                requestId,
                                BluetoothGatt.GATT_SUCCESS,
                                offset,
                                bootstrapValue.copyOfRange(offset, bootstrapValue.size),
                            )
                        }
                    }
                }
            }
        }

    private fun buildAdvertiseSettings(): AdvertiseSettings =
        AdvertiseSettings.Builder()
            .setAdvertiseMode(bleAdvertiseModeForPower(lowPowerMode))
            .setConnectable(true)
            .setTimeout(0)
            .build()

    private fun buildAdvertiseData(): AdvertiseData =
        AdvertiseData.Builder()
            .setIncludeDeviceName(false)
            .addServiceUuid(ParcelUuid(FIPS_SERVICE_UUID))
            .build()

    private fun buildScanSettings(): ScanSettings =
        ScanSettings.Builder()
            .setScanMode(bleScanModeForPower(lowPowerMode))
            .setCallbackType(ScanSettings.CALLBACK_TYPE_ALL_MATCHES)
            .build()

    private fun beginAdvertising(requestId: Long) {
        val advertiser = adapter?.bluetoothLeAdvertiser
        if (advertiser == null) {
            failAdvertising(requestId, "BLE advertising became unavailable")
            return
        }
        attemptedAdvertiseLowPower = lowPowerMode
        try {
            advertiser.startAdvertising(buildAdvertiseSettings(), buildAdvertiseData(), advertiseCallback)
        } catch (error: Exception) {
            failAdvertising(requestId, error.bleMessage("advertise"))
        }
    }

    private fun schedulePowerModeAdvertiseRestart() {
        state.removeCallbacks(powerModeAdvertiseRestart)
        if (closed || !wantAdvertising || pendingAdvertiseRequest != null || gattServer == null) return
        if (advertiseTracker.active && appliedAdvertiseLowPower == lowPowerMode) return
        if (advertiseTracker.restartInFlight) return
        state.postDelayed(powerModeAdvertiseRestart, POWER_MODE_DEBOUNCE_MS)
    }

    private fun applyPowerModeAdvertiseRestart() {
        runCatching {
            if (closed || !wantAdvertising || pendingAdvertiseRequest != null || gattServer == null) return
            if (advertiseTracker.restartInFlight) return
            if (advertiseTracker.active && appliedAdvertiseLowPower == lowPowerMode) return
            state.removeCallbacks(advertiseRetryRunnable)
            val advertiser = adapter?.bluetoothLeAdvertiser
            advertiseTracker.onStopOrRestartBegin()
            attemptedAdvertiseLowPower = lowPowerMode
            if (advertiser == null) {
                handlePowerModeAdvertiseFailure("BLE advertising became unavailable")
                return
            }
            runCatching { advertiser.stopAdvertising(advertiseCallback) }
            try {
                advertiser.startAdvertising(buildAdvertiseSettings(), buildAdvertiseData(), advertiseCallback)
            } catch (error: Exception) {
                handlePowerModeAdvertiseFailure(error.bleMessage("advertise"))
            }
        }
    }

    private fun handlePowerModeAdvertiseFailure(message: String) {
        val retryDelay = advertiseTracker.onStartFailure()
        if (retryDelay != null && !closed && wantAdvertising && gattServer != null) {
            state.removeCallbacks(advertiseRetryRunnable)
            state.postDelayed(advertiseRetryRunnable, retryDelay)
            return
        }
        val requestId = activeAdvertiseRequest
        stopAdvertisingWithoutEvent()
        if (requestId != null) {
            emit(HostBleEvent.Failed(requestId, message))
        }
    }

    private fun schedulePowerModeScanRestart() {
        state.removeCallbacks(powerModeScanRestart)
        if (closed || scanRequest == null) return
        if (appliedScanLowPower == lowPowerMode) return
        val delayMs = maxOf(POWER_MODE_DEBOUNCE_MS, scanRestartThrottle.delayUntilAllowedMs())
        state.postDelayed(powerModeScanRestart, delayMs)
    }

    private fun applyPowerModeScanRestart() {
        runCatching {
            if (closed || scanRequest == null) return
            if (appliedScanLowPower == lowPowerMode) return
            val waitMs = scanRestartThrottle.delayUntilAllowedMs()
            if (waitMs > 0L) {
                state.postDelayed(powerModeScanRestart, waitMs)
                return
            }
            val scanner = adapter?.bluetoothLeScanner ?: return
            val filter = ScanFilter.Builder().setServiceUuid(ParcelUuid(FIPS_SERVICE_UUID)).build()
            runCatching { scanner.stopScan(scanCallback) }
            scanRestartThrottle.recordStart()
            val started =
                runCatching {
                    scanner.startScan(listOf(filter), buildScanSettings(), scanCallback)
                    true
                }.getOrDefault(false)
            if (started) {
                appliedScanLowPower = lowPowerMode
            }
        }
    }

    private val advertiseCallback: AdvertiseCallback =
        object : AdvertiseCallback() {
            override fun onStartSuccess(settingsInEffect: AdvertiseSettings) {
                state.post {
                    if (closed) {
                        runCatching { adapter?.bluetoothLeAdvertiser?.stopAdvertising(this) }
                        return@post
                    }
                    advertiseTracker.onStartSuccess()
                    appliedAdvertiseLowPower = attemptedAdvertiseLowPower
                    pendingAdvertiseRequest?.let {
                        pendingAdvertiseRequest = null
                        emit(HostBleEvent.AdvertisingStarted(it))
                    }
                    if (wantAdvertising && appliedAdvertiseLowPower != lowPowerMode) {
                        schedulePowerModeAdvertiseRestart()
                    }
                }
            }

            override fun onStartFailure(errorCode: Int) {
                state.post {
                    val requestId = pendingAdvertiseRequest
                    if (requestId != null) {
                        advertiseTracker.reset()
                        failAdvertising(requestId, "BLE advertising failed ($errorCode)")
                    } else if (!closed && wantAdvertising && gattServer != null) {
                        handlePowerModeAdvertiseFailure("BLE advertising failed ($errorCode)")
                    } else {
                        advertiseTracker.reset()
                    }
                }
            }
        }

    private fun failAdvertising(requestId: Long, message: String) {
        pendingAdvertiseRequest = null
        stopAdvertisingWithoutEvent()
        emit(HostBleEvent.Failed(requestId, message))
    }

    private fun stopAdvertising(requestId: Long) {
        stopAdvertisingWithoutEvent()
        emit(HostBleEvent.AdvertisingStopped(requestId))
    }

    private fun stopAdvertisingWithoutEvent() {
        wantAdvertising = false
        activeAdvertiseRequest = null
        appliedAdvertiseLowPower = null
        advertiseTracker.reset()
        state.removeCallbacks(powerModeAdvertiseRestart)
        state.removeCallbacks(advertiseRetryRunnable)
        runCatching { adapter?.bluetoothLeAdvertiser?.stopAdvertising(advertiseCallback) }
        runCatching { gattServer?.clearServices() }
        runCatching { gattServer?.close() }
        gattServer = null
        pendingAdvertiseRequest = null
        bootstrapValue = byteArrayOf()
    }

    private fun startScanning(requestId: Long) {
        val scanner = adapter?.bluetoothLeScanner
        if (scanner == null) {
            emit(HostBleEvent.Failed(requestId, "BLE scanning is unavailable"))
            return
        }
        if (scanRequest != null) {
            emit(HostBleEvent.Failed(requestId, "BLE scanning is already running"))
            return
        }
        discoveredTokens.clear()
        scanRequest = requestId
        val filter = ScanFilter.Builder().setServiceUuid(ParcelUuid(FIPS_SERVICE_UUID)).build()
        try {
            scanRestartThrottle.recordStart()
            scanner.startScan(listOf(filter), buildScanSettings(), scanCallback)
            appliedScanLowPower = lowPowerMode
            emit(HostBleEvent.ScanningStarted(requestId))
        } catch (error: Exception) {
            scanRequest = null
            appliedScanLowPower = null
            emit(HostBleEvent.Failed(requestId, error.bleMessage("scan")))
        }
    }

    private val scanCallback =
        object : ScanCallback() {
            override fun onScanResult(callbackType: Int, result: ScanResult) {
                state.post { discoverBootstrap(result.device) }
            }

            override fun onBatchScanResults(results: MutableList<ScanResult>) {
                state.post { results.forEach { discoverBootstrap(it.device) } }
            }

            override fun onScanFailed(errorCode: Int) {
                state.post {
                    val requestId = scanRequest ?: return@post
                    stopScanning()
                    emit(HostBleEvent.Failed(requestId, "BLE scan failed ($errorCode)"))
                }
            }
        }

    private fun discoverBootstrap(device: BluetoothDevice) {
        if (closed || scanRequest == null) return
        try {
            val token = device.address
            if (!discoveredTokens.begin(token)) return
            val callback = BootstrapGattCallback(token)
            val gatt =
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    device.connectGatt(appContext, false, callback, BluetoothDevice.TRANSPORT_LE, 0, state)
                } else {
                    device.connectGatt(appContext, false, callback, BluetoothDevice.TRANSPORT_LE)
                }
            if (gatt == null) {
                discoveredTokens.fail(token)
            } else {
                discoveryGatts.put(token, gatt)?.let(::closeDiscoveryGatt)
            }
        } catch (_: Exception) {
            runCatching { discoveredTokens.fail(device.address) }
        }
        scheduleBootstrapRetry()
    }

    private fun scheduleBootstrapRetry() {
        state.removeCallbacks(bootstrapRetry)
        if (closed || scanRequest == null) return
        val deadline = discoveredTokens.nextWakeupAt() ?: return
        state.postDelayed(bootstrapRetry, (deadline - SystemClock.elapsedRealtime()).coerceAtLeast(0))
    }

    private fun retryBootstrapDiscovery() {
        runCatching {
            if (closed || scanRequest == null) return
            for (token in discoveredTokens.expirePending()) {
                discoveryGatts.remove(token)?.let(::closeDiscoveryGatt)
            }
            val bluetooth = adapter
            if (bluetooth == null || !bluetooth.isEnabled) {
                val requestId = scanRequest ?: return
                stopScanning()
                emit(HostBleEvent.Failed(requestId, "Bluetooth is unavailable or off"))
                return
            }
            // Retry even if Android batches or coalesces further advertisements.
            for (token in discoveredTokens.dueRetries()) {
                runCatching { bluetooth.getRemoteDevice(token) }
                    .onSuccess(::discoverBootstrap)
                    .onFailure {
                        if (discoveredTokens.begin(token)) {
                            discoveredTokens.fail(token)
                        }
                    }
            }
            scheduleBootstrapRetry()
        }
    }

    private fun closeDiscoveryGatt(gatt: BluetoothGatt) {
        runCatching { gatt.disconnect() }
        runCatching { gatt.close() }
    }

    private inner class BootstrapGattCallback(private val token: String) : BluetoothGattCallback() {
        private val finished = AtomicBoolean(false)
        private val reads = ArrayDeque<BluetoothGattCharacteristic>()
        private val bootstraps = linkedMapOf<String, ByteArray>()
        private var reading: BluetoothGattCharacteristic? = null

        override fun onConnectionStateChange(gatt: BluetoothGatt, status: Int, newState: Int) {
            state.post {
                if (!isCurrent(gatt)) return@post
                if (status == BluetoothGatt.GATT_SUCCESS && newState == BluetoothProfile.STATE_CONNECTED) {
                    val started = runCatching { gatt.discoverServices() }.getOrDefault(false)
                    if (!started) finish(gatt)
                } else if (newState == BluetoothProfile.STATE_DISCONNECTED || status != BluetoothGatt.GATT_SUCCESS) {
                    finish(gatt)
                }
            }
        }

        override fun onServicesDiscovered(gatt: BluetoothGatt, status: Int) {
            state.post {
                if (!isCurrent(gatt)) return@post
                if (status != BluetoothGatt.GATT_SUCCESS) {
                    finish(gatt)
                    return@post
                }
                // iOS exposes services from multiple apps on one peripheral.
                // getService(UUID) selects only the first, which may be a VPN
                // or another Iris installation rather than the desired peer.
                val characteristics =
                    runCatching {
                        gatt.services.filter { it.uuid == FIPS_SERVICE_UUID }
                            .flatMap { it.characteristics }.filter { it.uuid == FIPS_BOOTSTRAP_UUID }
                            .take(MAX_PLATFORM_CONNECTIONS)
                    }.getOrElse {
                        finish(gatt)
                        return@post
                    }
                reads.addAll(characteristics)
                readNext(gatt)
            }
        }

        private fun readNext(gatt: BluetoothGatt) {
            while (reads.isNotEmpty()) {
                val characteristic = reads.removeFirst()
                reading = characteristic
                val started = runCatching { gatt.readCharacteristic(characteristic) }.getOrDefault(false)
                if (started) return
            }
            reading = null
            finish(gatt)
        }

        override fun onCharacteristicRead(
            gatt: BluetoothGatt,
            characteristic: BluetoothGattCharacteristic,
            value: ByteArray,
            status: Int,
        ) {
            finishRead(gatt, characteristic, value, status)
        }

        @Deprecated("Used on Android 12 and older")
        override fun onCharacteristicRead(
            gatt: BluetoothGatt,
            characteristic: BluetoothGattCharacteristic,
            status: Int,
        ) {
            finishRead(gatt, characteristic, characteristic.value ?: byteArrayOf(), status)
        }

        private fun finishRead(
            gatt: BluetoothGatt,
            characteristic: BluetoothGattCharacteristic,
            value: ByteArray,
            status: Int,
        ) {
            val bytes = value.copyOf()
            state.post {
                if (!isCurrent(gatt) || reading?.instanceId != characteristic.instanceId) return@post
                if (status == BluetoothGatt.GATT_SUCCESS && characteristic.uuid == FIPS_BOOTSTRAP_UUID) {
                    bootstraps[BlePeerToken.forCharacteristic(token, characteristic.instanceId)] = bytes
                }
                readNext(gatt)
            }
        }

        private fun finish(gatt: BluetoothGatt) {
            if (!finished.compareAndSet(false, true)) return
            state.post {
                // A timeout or stopped scan may already have replaced this
                // GATT. Its late callbacks must not complete the new read.
                if (discoveryGatts[token] !== gatt) return@post
                discoveryGatts.remove(token)
                if (bootstraps.isEmpty() || scanRequest == null) {
                    discoveredTokens.fail(token)
                } else if (discoveredTokens.complete(token)) {
                    bootstraps.forEach { (peerToken, bytes) -> emit(HostBleEvent.PeerDiscovered(peerToken, bytes)) }
                }
                closeDiscoveryGatt(gatt)
                scheduleBootstrapRetry()
            }
        }

        private fun isCurrent(gatt: BluetoothGatt): Boolean =
            !finished.get() && scanRequest != null && discoveryGatts[token] === gatt
    }

    private fun stopScanning() {
        state.removeCallbacks(powerModeScanRestart)
        appliedScanLowPower = null
        runCatching { adapter?.bluetoothLeScanner?.stopScan(scanCallback) }
        scanRequest = null
        state.removeCallbacks(bootstrapRetry)
        discoveryGatts.values.forEach(::closeDiscoveryGatt)
        discoveryGatts.clear()
        discoveredTokens.clear()
    }

    private fun connect(command: HostBleCommand.Connect) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            emit(HostBleEvent.Failed(command.requestId, "Android L2CAP CoC requires API 29"))
            return
        }
        val bluetooth = adapter
        if (bluetooth == null || !bluetooth.isEnabled) {
            emit(HostBleEvent.Failed(command.requestId, "Bluetooth is unavailable or off"))
            return
        }
        if (connections.size + pendingConnectRequests.size >= MAX_PLATFORM_CONNECTIONS) {
            emit(HostBleEvent.Failed(command.requestId, "BLE connection limit reached"))
            return
        }
        pendingConnectRequests.add(command.requestId)
        try {
            io.execute {
                var socket: BluetoothSocket? = null
                try {
                    if (closing.get()) return@execute
                    val device = bluetooth.getRemoteDevice(BlePeerToken.deviceAddress(command.peerToken))
                    socket = device.createInsecureL2capChannel(command.psm)
                    pendingConnectSockets[command.requestId] = socket
                    if (closing.get()) {
                        pendingConnectSockets.remove(command.requestId)
                        runCatching { socket?.close() }
                        return@execute
                    }
                    socket.connect()
                    pendingConnectSockets.remove(command.requestId)
                    val connectedSocket = socket
                    state.post {
                        pendingConnectRequests.remove(command.requestId)
                        registerOutgoing(command, connectedSocket)
                    }
                    socket = null
                } catch (error: Exception) {
                    pendingConnectSockets.remove(command.requestId)
                    runCatching { socket?.close() }
                    state.post {
                        pendingConnectRequests.remove(command.requestId)
                        val address = BlePeerToken.deviceAddress(command.peerToken)
                        discoveredTokens.invalidate(address)
                        emit(HostBleEvent.Failed(command.requestId, error.bleMessage("connect")))
                        runCatching { bluetooth.getRemoteDevice(address) }
                            .onSuccess(::discoverBootstrap)
                    }
                }
            }
        } catch (error: Exception) {
            pendingConnectRequests.remove(command.requestId)
            throw error
        }
    }

    private fun registerOutgoing(command: HostBleCommand.Connect, socket: BluetoothSocket) {
        if (closed) {
            runCatching { socket.close() }
            return
        }
        val connection = createConnection(socket, BlePeerToken.deviceAddress(command.peerToken))
        if (connection == null) {
            emit(HostBleEvent.Failed(command.requestId, "BLE connection reported an invalid MTU"))
            return
        }
        connections[connection.id] = connection
        connection.startReading()
        emit(
            HostBleEvent.Connected(
                command.requestId,
                connection.id,
                command.peerToken,
                connection.sendMtu,
                connection.receiveMtu,
            ),
        )
    }

    private fun createConnection(socket: BluetoothSocket, peerAddress: String?): AndroidBleConnection? {
        val sendMtu = socket.maxTransmitPacketSize
        val receiveMtu = socket.maxReceivePacketSize
        if (sendMtu <= 0 || receiveMtu <= 0) {
            runCatching { socket.close() }
            return null
        }
        return AndroidBleConnection(
            nextConnectionId.getAndIncrement(),
            socket,
            peerAddress,
            sendMtu,
            receiveMtu,
        )
    }

    private fun write(command: HostBleCommand.Write) {
        val connection = connections[command.connectionId]
        if (connection == null) {
            emit(HostBleEvent.Failed(command.requestId, "Unknown BLE connection"))
            return
        }
        connection.write(command.requestId, command.bytes.copyOf())
    }

    private fun closeConnection(connectionId: Long, reason: String?, byHost: Boolean = false) {
        val connection = connections.remove(connectionId) ?: return
        connection.close()
        if (!byHost && !closed && scanRequest != null) {
            val address = connection.peerAddress
            if (!address.isNullOrBlank()) {
                discoveryGatts.remove(address)?.let(::closeDiscoveryGatt)
                discoveredTokens.scheduleRediscovery(address, 2_000L)
                scheduleBootstrapRetry()
            }
        }
        emit(HostBleEvent.Disconnected(connectionId, reason))
    }

    private inner class AndroidBleConnection(
        val id: Long,
        private val socket: BluetoothSocket,
        val peerAddress: String?,
        val sendMtu: Int,
        val receiveMtu: Int,
    ) {
        private val stopped = AtomicBoolean(false)
        private val writer = Executors.newSingleThreadExecutor()

        fun startReading() {
            io.execute {
                val buffer = ByteArray(receiveMtu)
                try {
                    val input = socket.inputStream
                    while (!stopped.get()) {
                        val count = input.read(buffer)
                        if (count < 0) break
                        if (count > 0) {
                            emitFromAnyThread(HostBleEvent.BytesReceived(id, buffer.copyOf(count)))
                        }
                    }
                    state.post { closeConnection(id, null) }
                } catch (error: Exception) {
                    state.post { closeConnection(id, error.bleMessage("read")) }
                }
            }
        }

        fun write(requestId: Long, bytes: ByteArray) {
            writer.execute {
                try {
                    if (bytes.isEmpty() || bytes.size > sendMtu) {
                        throw IOException("invalid BLE write length ${bytes.size} for MTU $sendMtu")
                    }
                    socket.outputStream.write(bytes)
                    socket.outputStream.flush()
                    emitFromAnyThread(HostBleEvent.WriteCompleted(requestId))
                } catch (error: Exception) {
                    emitFromAnyThread(HostBleEvent.Failed(requestId, error.bleMessage("write")))
                    state.post { closeConnection(id, error.bleMessage("write")) }
                }
            }
        }

        fun close() {
            if (!stopped.compareAndSet(false, true)) return
            runCatching { socket.close() }
            writer.shutdownNow()
        }
    }

    private fun emitFromAnyThread(event: HostBleEvent) {
        state.post { emit(event) }
    }

    private fun emit(event: HostBleEvent) {
        if (!closed || event is HostBleEvent.Disconnected) eventSink.emit(event)
    }
}

private fun HostBleCommand.requestIdOrNull(): Long? =
    when (this) {
        is HostBleCommand.Listen -> requestId
        is HostBleCommand.StartAdvertising -> requestId
        is HostBleCommand.StopAdvertising -> requestId
        is HostBleCommand.StartScanning -> requestId
        is HostBleCommand.Connect -> requestId
        is HostBleCommand.Write -> requestId
        is HostBleCommand.Close, HostBleCommand.StopListening, HostBleCommand.StopScanning -> null
    }

internal fun bleAdvertiseModeForPower(lowPower: Boolean): Int =
    if (lowPower) AdvertiseSettings.ADVERTISE_MODE_LOW_POWER else AdvertiseSettings.ADVERTISE_MODE_BALANCED

internal fun bleScanModeForPower(lowPower: Boolean): Int =
    if (lowPower) ScanSettings.SCAN_MODE_LOW_POWER else ScanSettings.SCAN_MODE_BALANCED

/**
 * Keeps BLE scan restarts strictly below Android's 5-starts-in-30s throttle
 * window so rapid foreground/background toggles never silence discovery.
 */
internal class BleScanRestartThrottle(
    private val maxStartsPerWindow: Int = SCAN_THROTTLE_MAX_STARTS,
    private val windowMs: Long = SCAN_THROTTLE_WINDOW_MS,
    private val clock: () -> Long = SystemClock::elapsedRealtime,
) {
    private val startTimestamps = ArrayDeque<Long>()

    init {
        require(maxStartsPerWindow > 0)
        require(windowMs > 0)
    }

    fun delayUntilAllowedMs(): Long {
        val now = clock()
        evictExpired(now)
        if (startTimestamps.size < maxStartsPerWindow) return 0L
        return (startTimestamps.first() + windowMs - now).coerceAtLeast(1L)
    }

    fun recordStart() {
        val now = clock()
        evictExpired(now)
        startTimestamps.addLast(now)
    }

    private fun evictExpired(now: Long) {
        while (startTimestamps.isNotEmpty() && now - startTimestamps.first() >= windowMs) {
            startTimestamps.removeFirst()
        }
    }
}

/** Tracks power-mode advertising restarts with bounded exponential backoff. */
internal class BleAdvertiseRestartTracker(
    private val maxRetries: Int = MAX_ADVERTISE_RESTART_RETRIES,
    private val baseDelayMs: Long = 1_000L,
    private val maxDelayMs: Long = 8_000L,
) {
    var active: Boolean = false
        private set
    var restartInFlight: Boolean = false
        private set
    var retryCount: Int = 0
        private set

    fun onStopOrRestartBegin() {
        active = false
        restartInFlight = true
    }

    fun onStartSuccess() {
        active = true
        restartInFlight = false
        retryCount = 0
    }

    fun onStartFailure(): Long? {
        active = false
        restartInFlight = false
        if (retryCount >= maxRetries) return null
        retryCount += 1
        return (baseDelayMs shl (retryCount - 1)).coerceAtMost(maxDelayMs)
    }

    fun reset() {
        active = false
        restartInFlight = false
        retryCount = 0
    }
}

private fun Exception.bleMessage(operation: String): String =
    "$operation failed: ${message ?: javaClass.simpleName}"

class FipsBleAdapter(
    context: Context,
    eventSink: HostBleEventSink,
) : AutoCloseable {
    private val runner = FipsBleCommandRunner(AndroidFipsBlePlatform(context), eventSink)

    fun submit(command: HostBleCommand) = runner.submit(command)

    override fun close() = runner.close()
}
