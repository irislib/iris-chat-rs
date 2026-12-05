package to.iris.chat.nearby

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import java.net.Inet6Address
import java.net.InetAddress
import java.util.concurrent.Executors
import to.iris.chat.IrisDebugLog
import to.iris.chat.rust.NearbyLanAdvertisement

/**
 * Native Android DNS-SD (`_fips._udp.`) LAN publisher and continuous browser
 * using `NsdManager`, eliminating FIPS's 55-second mDNS blackout windows.
 */
class AndroidNearbyLanDiscovery(
    context: Context,
    private val setNativeActive: (Boolean) -> Unit,
    private val reportPeer: (String, List<String>) -> Unit,
    private val removePeer: (String) -> Unit,
) : AutoCloseable {
    private val appContext = context.applicationContext
    private val nsdManager: NsdManager? =
        runCatching { appContext.getSystemService(NsdManager::class.java) }.getOrNull()
    private val executor = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "iris-android-lan").apply { isDaemon = true }
    }

    private var started = false
    private var closed = false
    private var backgroundMode = true
    private var activeAdvertisement: NearbyLanAdvertisement? = null
    private var registrationListener: NsdManager.RegistrationListener? = null
    private var discoveryListener: NsdManager.DiscoveryListener? = null
    private val serviceInfoCallbacks = mutableMapOf<String, NsdManager.ServiceInfoCallback>()
    private val instanceNpubs = mutableMapOf<String, String>()
    private val instanceAddresses = mutableMapOf<String, Set<String>>()
    private val peerInstances = mutableMapOf<String, MutableSet<String>>()

    fun start() {
        executor.execute {
            if (closed || started || nsdManager == null) return@execute
            started = true
            setNativeActive(true)
        }
    }

    fun updateAdvertisement(advertisement: NearbyLanAdvertisement?) {
        executor.execute {
            if (closed || !started) return@execute
            applyAdvertisement(advertisement)
        }
    }

    /**
     * When backgrounded, stop active mDNS browsing to avoid waking the app on
     * LAN chatter while keeping OS-managed `registerService` active so nearby
     * peers can still discover and connect to this device.
     */
    fun setBackgroundMode(background: Boolean) {
        executor.execute {
            if (closed || backgroundMode == background) return@execute
            backgroundMode = background
            if (!started || activeAdvertisement == null) return@execute
            if (background) {
                stopDiscoveryOnly()
            } else {
                startDiscoveryIfNeeded()
            }
        }
    }

    override fun close() {
        val future =
            runCatching {
                executor.submit {
                    if (closed) return@submit
                    closed = true
                    tearDownAll()
                    if (started) {
                        started = false
                        setNativeActive(false)
                    }
                }
            }.getOrNull()
        runCatching { future?.get() }
        executor.shutdownNow()
    }

    private fun applyAdvertisement(advertisement: NearbyLanAdvertisement?) {
        if (activeAdvertisement == advertisement) return
        tearDownAll()
        activeAdvertisement = advertisement
        val advert = advertisement ?: return
        val manager = nsdManager ?: return
        if (advert.udpPort.toInt() == 0 || advert.npub.isBlank()) return

        val label = "fips-${advert.npub.take(16)}"
        val serviceInfo =
            NsdServiceInfo().apply {
                serviceName = label
                serviceType = SERVICE_TYPE
                port = advert.udpPort.toInt()
                setAttribute("npub", advert.npub)
                if (advert.scope.isNotEmpty()) {
                    setAttribute("scope", advert.scope)
                }
                setAttribute("v", advert.protocolVersion.toString())
            }
        val regListener =
            object : NsdManager.RegistrationListener {
                override fun onServiceRegistered(info: NsdServiceInfo) {
                    IrisDebugLog.d(TAG, "registered ${info.serviceName} port=${advert.udpPort}")
                }

                override fun onRegistrationFailed(info: NsdServiceInfo, errorCode: Int) {
                    IrisDebugLog.d(TAG, "registration failed code=$errorCode")
                }

                override fun onServiceUnregistered(info: NsdServiceInfo) = Unit

                override fun onUnregistrationFailed(info: NsdServiceInfo, errorCode: Int) = Unit
            }
        if (runCatching {
                manager.registerService(serviceInfo, NsdManager.PROTOCOL_DNS_SD, regListener)
            }.isSuccess
        ) {
            registrationListener = regListener
        }

        if (!backgroundMode) {
            startDiscoveryIfNeeded()
        }
    }

    private fun startDiscoveryIfNeeded() {
        val manager = nsdManager ?: return
        if (discoveryListener != null || activeAdvertisement == null) return
        val discListener =
            object : NsdManager.DiscoveryListener {
                override fun onDiscoveryStarted(regType: String) {
                    IrisDebugLog.d(TAG, "discovery started for $regType")
                }

                override fun onServiceFound(service: NsdServiceInfo) {
                    executor.execute { handleServiceFound(service) }
                }

                override fun onServiceLost(service: NsdServiceInfo) {
                    executor.execute { handleServiceLost(service.serviceName) }
                }

                override fun onDiscoveryStopped(serviceType: String) = Unit

                override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                    IrisDebugLog.d(TAG, "discovery start failed code=$errorCode")
                }

                override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) = Unit
            }
        if (runCatching {
                manager.discoverServices(SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, discListener)
            }.isSuccess
        ) {
            discoveryListener = discListener
        }
    }

    private fun stopDiscoveryOnly() {
        val manager = nsdManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE && manager != null) {
            serviceInfoCallbacks.values.forEach { callback ->
                runCatching { manager.unregisterServiceInfoCallback(callback) }
            }
        }
        serviceInfoCallbacks.clear()
        discoveryListener?.let { listener ->
            runCatching { manager?.stopServiceDiscovery(listener) }
        }
        discoveryListener = null

        val previousPeers = peerInstances.keys.toList()
        instanceNpubs.clear()
        instanceAddresses.clear()
        peerInstances.clear()
        previousPeers.forEach(removePeer)
    }

    private fun handleServiceFound(service: NsdServiceInfo) {
        val manager = nsdManager ?: return
        val advert = activeAdvertisement ?: return
        val instanceName = service.serviceName ?: return
        if (instanceName == "fips-${advert.npub.take(16)}") return

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            if (serviceInfoCallbacks.containsKey(instanceName)) return
            if (serviceInfoCallbacks.size >= MAX_ACTIVE_RESOLVES) return
            val callback =
                object : NsdManager.ServiceInfoCallback {
                    override fun onServiceInfoCallbackRegistrationFailed(errorCode: Int) {
                        executor.execute { serviceInfoCallbacks.remove(instanceName) }
                    }

                    override fun onServiceUpdated(serviceInfo: NsdServiceInfo) {
                        executor.execute { applyResolvedService(instanceName, serviceInfo) }
                    }

                    override fun onServiceLost() {
                        executor.execute { handleServiceLost(instanceName) }
                    }

                    override fun onServiceInfoCallbackUnregistered() = Unit
                }
            if (runCatching {
                    manager.registerServiceInfoCallback(service, executor, callback)
                }.isSuccess
            ) {
                serviceInfoCallbacks[instanceName] = callback
            }
        } else {
            @Suppress("DEPRECATION")
            runCatching {
                manager.resolveService(
                    service,
                    object : NsdManager.ResolveListener {
                        override fun onResolveFailed(serviceInfo: NsdServiceInfo, errorCode: Int) = Unit

                        override fun onServiceResolved(serviceInfo: NsdServiceInfo) {
                            executor.execute { applyResolvedService(instanceName, serviceInfo) }
                        }
                    },
                )
            }
        }
    }

    private fun applyResolvedService(instanceName: String, info: NsdServiceInfo) {
        val advert = activeAdvertisement ?: return
        val port = info.port
        if (port <= 0 || port > 65535) return

        val attrs = info.attributes
        val npub = attrs["npub"]?.let { String(it, Charsets.UTF_8) }?.trim() ?: return
        if (npub.isEmpty() || npub == advert.npub) return
        if (advert.scope.isNotEmpty()) {
            val scope = attrs["scope"]?.let { String(it, Charsets.UTF_8) }?.trim()
            if (scope != advert.scope) return
        }

        val hosts: List<InetAddress> =
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                info.hostAddresses
            } else {
                @Suppress("DEPRECATION")
                listOfNotNull(info.host)
            }
        val formatted =
            hosts.mapNotNull { host -> formatSocketAddress(host, port) }.toSet()
        if (formatted.isEmpty()) return

        val previousNpub = instanceNpubs.put(instanceName, npub)
        if (previousNpub != null && previousNpub != npub) {
            removeInstanceFromPeer(instanceName, previousNpub)
        }
        instanceAddresses[instanceName] = formatted
        peerInstances.getOrPut(npub) { linkedSetOf() }.add(instanceName)
        reportPeerCombined(npub)
    }

    private fun handleServiceLost(instanceName: String?) {
        if (instanceName.isNullOrEmpty()) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            serviceInfoCallbacks.remove(instanceName)?.let { callback ->
                runCatching { nsdManager?.unregisterServiceInfoCallback(callback) }
            }
        }
        instanceAddresses.remove(instanceName)
        val npub = instanceNpubs.remove(instanceName) ?: return
        removeInstanceFromPeer(instanceName, npub)
    }

    private fun removeInstanceFromPeer(instanceName: String, npub: String) {
        val set = peerInstances[npub] ?: return
        set.remove(instanceName)
        if (set.isEmpty()) {
            peerInstances.remove(npub)
            removePeer(npub)
        } else {
            reportPeerCombined(npub)
        }
    }

    private fun reportPeerCombined(npub: String) {
        val names = peerInstances[npub] ?: return
        val addresses = names.flatMap { name -> instanceAddresses[name].orEmpty() }.distinct()
        if (addresses.isNotEmpty()) {
            reportPeer(npub, addresses)
        }
    }

    private fun tearDownAll() {
        val manager = nsdManager
        stopDiscoveryOnly()
        registrationListener?.let { listener ->
            runCatching { manager?.unregisterService(listener) }
        }
        registrationListener = null
        activeAdvertisement = null
    }

    private fun formatSocketAddress(host: InetAddress, port: Int): String? {
        val raw = host.hostAddress?.substringBefore('%') ?: return null
        return if (host is Inet6Address) {
            "[$raw]:$port"
        } else {
            "$raw:$port"
        }
    }

    private companion object {
        const val TAG = "IrisAndroidLan"
        const val SERVICE_TYPE = "_fips._udp."
        const val MAX_ACTIVE_RESOLVES = 64
    }
}
