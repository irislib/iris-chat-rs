package to.iris.chat.nearby

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.net.wifi.WifiManager
import android.os.Build
import androidx.core.content.ContextCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.flowOf
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import to.iris.chat.rust.AppState
import to.iris.chat.rust.DeviceAuthorizationState
import to.iris.chat.rust.DesktopNearbySnapshot

/** UI and permission state for FIPS-owned Nearby transports. */
class IrisNearbyService(context: Context) {
    data class Snapshot(
        val visible: Boolean,
        val status: String,
        val bluetoothOn: Boolean,
        val bluetoothPermissionGranted: Boolean,
        val localNetworkVisible: Boolean,
        val localNetworkPermissionGranted: Boolean,
        val localNetworkStatus: String,
        val peerCount: Int,
        val peers: List<Peer>,
        val bluetoothPeers: List<Peer>,
        val localNetworkPeers: List<Peer>,
        val mailbagSummary: String?,
    )

    data class Peer(
        val id: String,
        val name: String,
        val ownerPubkeyHex: String?,
        val pictureUrl: String?,
        val profileEventId: String?,
        val bluetoothRssi: Int?,
        val lastSeenMillis: Long,
    )

    private val appContext = context.applicationContext
    @Volatile private var fipsBluetoothVisible = false
    @Volatile private var fipsLanVisible = false
    private var requestedLanVisible = false
    private var appForegrounded = false
    @Volatile private var localNetworkPermissionGranted = readLocalNetworkPermission()
    @Volatile private var fipsPeers: List<Peer> = emptyList()
    @Volatile private var fipsBluetoothPeerIds: Set<String> = emptySet()
    @Volatile private var fipsLanPeerIds: Set<String> = emptySet()
    private var multicastLock: WifiManager.MulticastLock? = null
    private val mutableSnapshotFlow = MutableStateFlow(buildSnapshot())
    val snapshotFlow: StateFlow<Snapshot> = mutableSnapshotFlow.asStateFlow()

    val snapshot: Snapshot
        get() = mutableSnapshotFlow.value

    private fun buildSnapshot(): Snapshot =
        Snapshot(
            visible = fipsBluetoothVisible,
            status = if (fipsBluetoothVisible) "Visible" else "Off",
            bluetoothOn = fipsBluetoothVisible,
            bluetoothPermissionGranted = hasBluetoothPermission(),
            localNetworkVisible = fipsLanVisible,
            localNetworkPermissionGranted = localNetworkPermissionGranted,
            localNetworkStatus = if (fipsLanVisible) "Visible" else "Off",
            peerCount = fipsPeers.size,
            peers = fipsPeers,
            bluetoothPeers = fipsPeers.filter { it.id in fipsBluetoothPeerIds },
            localNetworkPeers = fipsPeers.filter { it.id in fipsLanPeerIds },
            mailbagSummary = null,
        )

    private fun publishSnapshot() {
        mutableSnapshotFlow.value = buildSnapshot()
    }

    @Synchronized
    fun refreshPermissionState() {
        localNetworkPermissionGranted = readLocalNetworkPermission()
        setLocalNetworkVisible(requestedLanVisible)
        publishSnapshot()
    }

    /** Receiving may restore an account without ever creating an Activity. */
    fun observeAppState(
        states: Flow<AppState>,
        scope: CoroutineScope,
        foregrounded: Flow<Boolean> = flowOf(true),
    ) = scope.launch {
        combine(
            states.map { state ->
                val enabled = state.account?.authorizationState == DeviceAuthorizationState.AUTHORIZED &&
                    state.preferences.nearbyEnabled
                Pair(enabled && state.preferences.nearbyBluetoothEnabled,
                    enabled && state.preferences.nearbyLanEnabled)
            }.distinctUntilChanged(),
            foregrounded.distinctUntilChanged(),
        ) { (bluetooth, lan), inForeground ->
            Triple(bluetooth, lan, inForeground)
        }.collect { (bluetooth, lan, inForeground) ->
            setFipsBluetoothVisible(bluetooth)
            setAppForegrounded(inForeground)
            setLocalNetworkVisible(lan)
        }
    }

    @Synchronized
    fun setAppForegrounded(inForeground: Boolean) {
        if (appForegrounded == inForeground) return
        appForegrounded = inForeground
        syncMulticastLock()
    }

    fun hasBluetoothPermission(): Boolean = hasBluetoothPermission(appContext)

    fun hasLocalNetworkPermission(): Boolean = localNetworkPermissionGranted

    fun setFipsBluetoothVisible(visible: Boolean) {
        fipsBluetoothVisible = visible
        publishSnapshot()
    }

    @Synchronized
    fun setLocalNetworkVisible(visible: Boolean) {
        requestedLanVisible = visible
        fipsLanVisible = visible && localNetworkPermissionGranted
        syncMulticastLock()
        publishSnapshot()
    }

    private fun syncMulticastLock() {
        // On Android 13+ (API 33+), native NsdManager runs through the system
        // mDNS daemon without holding a power-hungry app MulticastLock. On older
        // Android versions, release the MulticastLock while backgrounded so the
        // Wi-Fi chip keeps filtering multicast traffic while the screen is off.
        if (fipsLanVisible && appForegrounded && Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            acquireMulticastLock()
        } else {
            releaseMulticastLock()
        }
    }

    fun applyFipsPeerSnapshot(
        snapshot: DesktopNearbySnapshot,
        bluetoothPeerIds: List<String>,
        lanPeerIds: List<String>,
    ) {
        fipsPeers =
            snapshot.peers.map { peer ->
                Peer(
                    id = peer.id,
                    name = peer.name,
                    ownerPubkeyHex = peer.ownerPubkeyHex,
                    pictureUrl = peer.pictureUrl,
                    profileEventId = peer.profileEventId,
                    bluetoothRssi = null,
                    lastSeenMillis = peer.lastSeenSecs.toLong() * 1_000L,
                )
            }
        fipsBluetoothPeerIds = bluetoothPeerIds.toSet()
        fipsLanPeerIds = lanPeerIds.toSet()
        publishSnapshot()
    }

    private fun readLocalNetworkPermission(): Boolean =
        localNetworkPermissions().all {
            ContextCompat.checkSelfPermission(appContext, it) == PackageManager.PERMISSION_GRANTED
        }

    /** Android filters multicast unless the app explicitly permits FIPS's mDNS scan window. */
    @Synchronized
    private fun acquireMulticastLock() {
        if (multicastLock?.isHeld == true) return
        val lock =
            appContext
                .getSystemService(WifiManager::class.java)
                ?.createMulticastLock("iris-fips-lan")
                ?: return
        lock.setReferenceCounted(false)
        if (runCatching { lock.acquire() }.isSuccess) {
            multicastLock = lock
        }
    }

    @Synchronized
    private fun releaseMulticastLock() {
        val lock = multicastLock ?: return
        multicastLock = null
        runCatching {
            if (lock.isHeld) lock.release()
        }
    }

    private fun localNetworkPermissions(): Array<String> =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            arrayOf(Manifest.permission.NEARBY_WIFI_DEVICES)
        } else {
            emptyArray()
        }
}

internal fun bluetoothPermissions(sdkInt: Int = Build.VERSION.SDK_INT): Array<String> =
    if (sdkInt >= Build.VERSION_CODES.S) {
        arrayOf(
            Manifest.permission.BLUETOOTH_SCAN,
            Manifest.permission.BLUETOOTH_CONNECT,
            Manifest.permission.BLUETOOTH_ADVERTISE,
        )
    } else {
        arrayOf(Manifest.permission.ACCESS_FINE_LOCATION)
    }

internal fun hasBluetoothPermission(context: Context): Boolean =
    bluetoothPermissions().all {
        ContextCompat.checkSelfPermission(context, it) == PackageManager.PERMISSION_GRANTED
    }
