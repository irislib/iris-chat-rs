package to.iris.chat.nearby

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import java.net.Inet6Address
import java.net.InetAddress
import java.util.concurrent.Executor
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicBoolean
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
    private val executor: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "iris-android-lan").apply { isDaemon = true }
    }
    private val safeCallbackExecutor = Executor { runnable -> postIfOpen { runnable.run() } }

    private var started = false
    private val closing = AtomicBoolean(false)
    @Volatile private var closed = false
    private var backgroundMode = true
    private var activeAdvertisement: NearbyLanAdvertisement? = null
    private var registrationListener: NsdManager.RegistrationListener? = null
    private var discoveryListener: NsdManager.DiscoveryListener? = null
    private val serviceInfoCallbacks = mutableMapOf<String, NsdManager.ServiceInfoCallback>()
    private val legacyResolveQueue =
        LegacyNsdResolveQueue<NsdServiceInfo>(maxPending = MAX_ACTIVE_RESOLVES) { generation, instanceName, service ->
            startLegacyResolve(generation, instanceName, service)
        }
    private val instanceNpubs = mutableMapOf<String, String>()
    private val instanceAddresses = mutableMapOf<String, Set<String>>()
    private val peerInstances = mutableMapOf<String, MutableSet<String>>()

    private fun postIfOpen(action: () -> Unit) {
        postToExecutorIfOpen(executor, isClosed = { closed }, action = action)
    }

    fun start() {
        postIfOpen {
            if (closed || started || nsdManager == null) return@postIfOpen
            started = true
            setNativeActive(true)
        }
    }

    fun updateAdvertisement(advertisement: NearbyLanAdvertisement?) {
        postIfOpen {
            if (closed || !started) return@postIfOpen
            applyAdvertisement(advertisement)
        }
    }

    /**
     * When backgrounded, stop active mDNS browsing to avoid waking the app on
     * LAN chatter while keeping OS-managed `registerService` active so nearby
     * peers can still discover and connect to this device.
     */
    fun setBackgroundMode(background: Boolean) {
        postIfOpen {
            if (closed || backgroundMode == background) return@postIfOpen
            backgroundMode = background
            if (!started || activeAdvertisement == null) return@postIfOpen
            if (background) {
                stopDiscoveryOnly()
            } else {
                startDiscoveryIfNeeded()
            }
        }
    }

    override fun close() {
        if (!closing.compareAndSet(false, true)) return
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
        closed = true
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
                    postIfOpen { handleServiceFound(service) }
                }

                override fun onServiceLost(service: NsdServiceInfo) {
                    postIfOpen { handleServiceLost(service.serviceName) }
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
        legacyResolveQueue.clear()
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
                        postIfOpen { serviceInfoCallbacks.remove(instanceName) }
                    }

                    override fun onServiceUpdated(serviceInfo: NsdServiceInfo) {
                        postIfOpen { applyResolvedService(instanceName, serviceInfo) }
                    }

                    override fun onServiceLost() {
                        postIfOpen { handleServiceLost(instanceName) }
                    }

                    override fun onServiceInfoCallbackUnregistered() = Unit
                }
            if (runCatching {
                    manager.registerServiceInfoCallback(service, safeCallbackExecutor, callback)
                }.isSuccess
            ) {
                serviceInfoCallbacks[instanceName] = callback
            }
        } else {
            legacyResolveQueue.enqueue(instanceName, service)
        }
    }

    private fun startLegacyResolve(
        generation: Int,
        instanceName: String,
        service: NsdServiceInfo,
    ): Boolean {
        val manager = nsdManager ?: return false
        if (closed || discoveryListener == null || activeAdvertisement == null) return false
        @Suppress("DEPRECATION")
        return runCatching {
            manager.resolveService(
                service,
                object : NsdManager.ResolveListener {
                    override fun onResolveFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {
                        postIfOpen {
                            IrisDebugLog.d(TAG, "resolve failed for $instanceName code=$errorCode")
                            legacyResolveQueue.finish(generation, instanceName)
                        }
                    }

                    override fun onServiceResolved(serviceInfo: NsdServiceInfo) {
                        postIfOpen {
                            if (legacyResolveQueue.isCurrent(generation, instanceName) && discoveryListener != null) {
                                applyResolvedService(instanceName, serviceInfo)
                            }
                            legacyResolveQueue.finish(generation, instanceName)
                        }
                    }
                },
            )
        }.isSuccess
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
        } else {
            legacyResolveQueue.remove(instanceName)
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

internal fun postToExecutorIfOpen(
    executor: ExecutorService,
    isClosed: () -> Boolean,
    action: () -> Unit,
): Boolean {
    if (isClosed() || executor.isShutdown) return false
    return try {
        executor.execute {
            if (!isClosed()) action()
        }
        true
    } catch (_: RejectedExecutionException) {
        false
    }
}

/**
 * Serializes `NsdManager.resolveService()` calls on Android 8–13 (API < 34),
 * where concurrent calls fail with `FAILURE_ALREADY_ACTIVE`.
 */
internal class LegacyNsdResolveQueue<T>(
    private val maxPending: Int = 64,
    private val startResolve: (generation: Int, instanceName: String, service: T) -> Boolean,
) {
    private val pending = linkedMapOf<String, T>()
    private var inFlight: String? = null
    private var inFlightCancelled = false
    private var generation = 0

    fun enqueue(instanceName: String, service: T) {
        if (inFlight == instanceName && !inFlightCancelled) return
        if (pending.containsKey(instanceName)) return
        if (pending.size >= maxPending) return
        pending[instanceName] = service
        drain()
    }

    fun isCurrent(gen: Int, instanceName: String): Boolean =
        generation == gen && inFlight == instanceName && !inFlightCancelled

    fun finish(gen: Int, instanceName: String) {
        if (generation != gen || inFlight != instanceName) return
        inFlight = null
        inFlightCancelled = false
        drain()
    }

    fun remove(instanceName: String) {
        pending.remove(instanceName)
        if (inFlight == instanceName) {
            inFlightCancelled = true
        }
    }

    fun clear() {
        generation += 1
        inFlight = null
        inFlightCancelled = false
        pending.clear()
    }

    private fun drain() {
        while (inFlight == null && pending.isNotEmpty()) {
            val iterator = pending.entries.iterator()
            val entry = iterator.next()
            iterator.remove()
            val name = entry.key
            val service = entry.value
            val gen = generation
            inFlight = name
            inFlightCancelled = false
            val started = runCatching { startResolve(gen, name, service) }.getOrDefault(false)
            if (!started) {
                if (generation == gen && inFlight == name) {
                    inFlight = null
                    inFlightCancelled = false
                } else {
                    break
                }
            }
        }
    }
}
