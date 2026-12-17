package to.iris.chat

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color as AndroidColor
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Parcelable
import android.provider.Settings
import android.util.Log
import android.widget.Toast
import androidx.activity.SystemBarStyle
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.runtime.SideEffect
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.content.pm.ShortcutManagerCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import to.iris.chat.account.AccountBootstrapState
import to.iris.chat.core.AppContainer
import to.iris.chat.core.DirectShareShortcuts
import to.iris.chat.rust.AppAction
import to.iris.chat.rust.DeviceAuthorizationState
import to.iris.chat.rust.OutgoingAttachment
import to.iris.chat.ui.navigation.NdrApp
import to.iris.chat.ui.screens.copySharedAttachmentToCache
import to.iris.chat.ui.theme.IrisChatTheme

class MainActivity : ComponentActivity() {
    private lateinit var container: AppContainer
    private var returnAfterCallId: String? = null
    private var returningFromBackground = true
    private var shareImportJob: Job? = null
    private var pendingPermissionRequest: RuntimePermissionRequest? = null
    private val permissionLauncher =
        registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { grants ->
            val request = pendingPermissionRequest
            pendingPermissionRequest = null
            if (::container.isInitialized) {
                container.nearbyIrisService.refreshPermissionState()
                container.appManager.refreshNearbyPermissions()
            }
            if (request != null) {
                request.preferenceKeys.forEach(::markPermissionRequested)
                if (request.permissions.all { permission ->
                        grants[permission] == true ||
                            ContextCompat.checkSelfPermission(this, permission) == PackageManager.PERMISSION_GRANTED
                    }
                ) {
                    request.onGranted()
                } else {
                    request.onDenied()
                    if (shouldOpenSettingsForPermissions(request.permissions, request.preferenceKeys)) {
                        openAppSettings()
                    }
                }
            }
        }

    private data class RuntimePermissionRequest(
        val permissions: List<String>,
        val preferenceKeys: List<String>,
        val onGranted: () -> Unit,
        val onDenied: () -> Unit,
    )

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        IrisDebugLog.d(TAG, "onCreate")
        container = (application as IrisChatApp).container
        returnAfterCallId = savedInstanceState?.getString("returnAfterCallId")
        lifecycleScope.launch {
            container.appManager.call.collect { call ->
                setShowWhenLocked(call?.phase in listOf("incoming", "connected"))
                setTurnScreenOn(call?.phase == "incoming")
            }
        }
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.RESUMED) {
                combine(container.appManager.bootstrapState, container.appManager.state) { bootstrap, state ->
                    bootstrap is AccountBootstrapState.LoggedIn &&
                        state.account?.authorizationState == DeviceAuthorizationState.AUTHORIZED &&
                        (state.preferences.desktopNotificationsEnabled ||
                            state.preferences.voiceCallsEnabled || state.preferences.videoCallsEnabled) &&
                        (state.call == null || state.call?.phase == "ended")
                }.distinctUntilChanged().collect { ready ->
                    if (ready) requestNotificationPermissionIfNeeded()
                }
            }
        }
        attachNip55Signer(container.appManager.signer)
        handleLaunchIntent(intent)

        setContent {
            val darkTheme = isSystemInDarkTheme()
            SideEffect {
                syncSystemBars(darkTheme)
            }
            IrisChatTheme(darkTheme = darkTheme) {
                NdrApp(
                    container = container,
                    onCallDismissed = ::callDismissed,
                    onNearbyVisibilityChange = ::setNearbyVisible,
                    onNearbyLanVisibilityChange = ::setNearbyLanVisible,
                )
            }
        }
    }

    private fun syncSystemBars(darkTheme: Boolean) {
        val lightBackground = AndroidColor.rgb(251, 252, 255)
        val systemBarStyle =
            if (darkTheme) {
                SystemBarStyle.dark(AndroidColor.BLACK)
            } else {
                SystemBarStyle.light(lightBackground, lightBackground)
            }
        enableEdgeToEdge(
            statusBarStyle = systemBarStyle,
            navigationBarStyle = systemBarStyle,
        )
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleLaunchIntent(intent)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putString("returnAfterCallId", returnAfterCallId)
        super.onSaveInstanceState(outState)
    }

    private fun callDismissed(callId: String) {
        if (returnAfterCallId != callId) return
        returnAfterCallId = null
        val call = container.appManager.call.value
        if (call?.callId == callId && call.phase == "ended") moveTaskToBack(true)
    }

    override fun onUserInteraction() {
        super.onUserInteraction()
        if (::container.isInitialized) {
            container.appManager.recordUserActivity()
        }
    }

    override fun onStart() {
        // Foreground the Rust core before super.onStart() dispatches pending
        // ActivityResult callbacks (e.g., NIP-55 signer approvals returning from Amber).
        if (::container.isInitialized) {
            container.nearbyIrisService.refreshPermissionState()
            container.appManager.appForegrounded()
        }
        super.onStart()
        IrisDebugLog.d(TAG, "onStart")
        restoreNearbyVisibilityPreference()
    }

    override fun onStop() {
        IrisDebugLog.d(TAG, "onStop")
        returningFromBackground = true
        container.appManager.appBackgrounded()
        super.onStop()
    }

    override fun onResume() {
        super.onResume()
        returningFromBackground = false
    }

    private companion object {
        const val TAG = "NdrDebug"
        const val ACTION_OPEN_CHAT_LIST = "to.iris.chat.OPEN_CHAT_LIST"
        const val NOTIFICATION_PERMISSION_REQUEST = 1001
        const val PERMISSION_PREFS = "iris_runtime_permissions"
        const val NOTIFICATION_PERMISSION_KEY = "notifications"
        const val BLUETOOTH_PERMISSION_KEY = "nearby_bluetooth"
        const val LOCAL_NETWORK_PERMISSION_KEY = "nearby_local_network"
    }

    private fun handleLaunchIntent(intent: Intent?) {
        if (intent == null || (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0) {
            return
        }
        if (intent.action in setOf("to.iris.chat.SHOW_CALL", "to.iris.chat.ANSWER_CALL")) {
            // A stopped activity can receive onNewIntent after onStart has
            // already marked the app foregrounded, but always before onResume.
            if (returningFromBackground) {
                returnAfterCallId = intent?.getStringExtra("callId")
            }
            if (intent?.action == "to.iris.chat.ANSWER_CALL") {
                val provided = intent.getStringExtra(AppContainer.EXTRA_CALL_ANSWER_TOKEN)?.toByteArray()
                val expected = container.internalCallAnswerToken.toByteArray()
                if (provided != null && java.security.MessageDigest.isEqual(provided, expected)) {
                    intent.getStringExtra("callId")?.let(container.callRuntime::requestAnswer)
                }
            }
            intent?.action = null
            return
        }
        // An ordinary app launch supersedes returning to the previous app after a call.
        if (intent?.action != null) returnAfterCallId = null
        if (intent?.action == to.iris.chat.push.BackgroundMessageService.ACTION_ALLOW_BACKGROUND) {
            intent.action = null
            val power = getSystemService(android.os.PowerManager::class.java)
            if (!power.isIgnoringBatteryOptimizations(packageName)) {
                startActivity(Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
                    Uri.parse("package:$packageName")))
            }
            return
        }
        if (intent?.action == to.iris.chat.push.MobilePushNotifier.ACTION_OPEN_CHAT) {
            intent.getStringExtra(to.iris.chat.push.MobilePushNotifier.CHAT_ID_EXTRA)?.let { chatId ->
                container.appManager.receiveNotificationChat(chatId, intent.getStringExtra(to.iris.chat.push.MobilePushNotifier.OWNER_EXTRA))
            }
            intent.removeExtra(to.iris.chat.push.MobilePushNotifier.CHAT_ID_EXTRA)
            intent.removeExtra(to.iris.chat.push.MobilePushNotifier.OWNER_EXTRA)
            intent.action = null
            intent.data = null
            return
        }
        if (intent.action == ACTION_OPEN_CHAT_LIST) {
            intent.action = null
            intent.data = null
            container.appManager.dispatch(AppAction.UpdateScreenStack(emptyList()))
            return
        }
        if (intent.action == Intent.ACTION_SEND || intent.action == Intent.ACTION_SEND_MULTIPLE) {
            handleShareIntent(intent)
            return
        }
        if (intent.action == DirectShareShortcuts.ACTION_OPEN_CHAT) {
            intent.getStringExtra(ShortcutManagerCompat.EXTRA_SHORTCUT_ID)?.let(container.appManager::receiveShareShortcut)
            intent.action = null
            return
        }
        if (intent.action == Intent.ACTION_VIEW) {
            val data = intent.data
            intent.action = null
            intent.data = null
            handleChatLink(data)
        }
    }

    private fun handleShareIntent(intent: Intent) {
        val text = shareTextFromIntent(intent)
        val streamUris = streamUrisFromIntent(intent)
        val shortcutId = intent.getStringExtra(ShortcutManagerCompat.EXTRA_SHORTCUT_ID)
        if (text.isBlank() && streamUris.isEmpty()) {
            return
        }
        shareImportJob?.cancel()
        shareImportJob = lifecycleScope.launch {
            val attachments =
                withContext(Dispatchers.IO) {
                    streamUris.mapNotNull { uri ->
                        copySharedAttachmentToCache(this@MainActivity, uri)?.let { attachment ->
                            OutgoingAttachment(
                                filePath = attachment.path,
                                filename = attachment.filename,
                            )
                        }
                    }
                }
            container.appManager.receiveShare(text, attachments, shortcutId)
            // Consume only after import; recreation during import must be able to retry it.
            intent.action = null
        }
    }

    private fun shareTextFromIntent(intent: Intent): String {
        val text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString().orEmpty()
        if (text.isNotBlank()) {
            return text
        }
        return intent.getCharSequenceExtra(Intent.EXTRA_SUBJECT)?.toString().orEmpty()
    }

    private fun streamUrisFromIntent(intent: Intent): List<Uri> {
        val uris = mutableListOf<Uri>()
        if (intent.action == Intent.ACTION_SEND_MULTIPLE) {
            uris += intent.parcelableArrayListExtraCompat<Uri>(Intent.EXTRA_STREAM).orEmpty()
        } else {
            intent.parcelableExtraCompat<Uri>(Intent.EXTRA_STREAM)?.let { uris += it }
        }
        intent.clipData?.let { clipData ->
            for (index in 0 until clipData.itemCount) {
                clipData.getItemAt(index).uri?.let { uris += it }
            }
        }
        return uris.distinctBy { it.toString() }
    }

    private inline fun <reified T : Parcelable> Intent.parcelableExtraCompat(name: String): T? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            getParcelableExtra(name, T::class.java)
        } else {
            @Suppress("DEPRECATION")
            getParcelableExtra(name) as? T
        }

    private inline fun <reified T : Parcelable> Intent.parcelableArrayListExtraCompat(name: String): ArrayList<T>? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            getParcelableArrayListExtra(name, T::class.java)
        } else {
            @Suppress("DEPRECATION")
            getParcelableArrayListExtra(name)
        }

    private fun handleChatLink(uri: Uri?) {
        container.appManager.receiveChatLink(uri?.toString().orEmpty())
    }

    private fun requestNotificationPermissionIfNeeded() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            return
        }
        if (pendingPermissionRequest != null) {
            return
        }
        if (permissionWasRequested(NOTIFICATION_PERMISSION_KEY)) {
            return
        }
        if (
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) ==
                PackageManager.PERMISSION_GRANTED
        ) {
            return
        }
        // Respect a denial from older versions, which did not record this preference.
        if (ActivityCompat.shouldShowRequestPermissionRationale(this, Manifest.permission.POST_NOTIFICATIONS)) {
            markPermissionRequested(NOTIFICATION_PERMISSION_KEY)
            return
        }
        // Persist before opening the dialog so activity restarts cannot prompt again.
        markPermissionRequested(NOTIFICATION_PERMISSION_KEY)
        ActivityCompat.requestPermissions(
            this,
            arrayOf(Manifest.permission.POST_NOTIFICATIONS),
            NOTIFICATION_PERMISSION_REQUEST,
        )
    }

    private fun setNearbyVisible(visible: Boolean) {
        if (!visible) {
            container.appManager.dispatch(AppAction.SetNearbyBluetoothEnabled(false))
            return
        }
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            container.appManager.dispatch(AppAction.SetNearbyBluetoothEnabled(false))
            Toast.makeText(
                this,
                "Bluetooth nearby needs Android 10 or newer.",
                Toast.LENGTH_LONG,
            ).show()
            return
        }
        requestRuntimePermissionsIfNeeded(
            permissions = nearbyPermissions().toList(),
            preferenceKeys = listOf(BLUETOOTH_PERMISSION_KEY),
            onGranted = {
                container.appManager.dispatch(AppAction.SetNearbyBluetoothEnabled(true))
            },
            onDenied = {
                container.appManager.dispatch(AppAction.SetNearbyBluetoothEnabled(false))
            },
        )
    }

    private fun setNearbyLanVisible(visible: Boolean) {
        if (!visible) {
            container.appManager.dispatch(AppAction.SetNearbyLanEnabled(false))
            return
        }
        requestRuntimePermissionsIfNeeded(
            permissions = localNetworkPermissions().toList(),
            preferenceKeys = listOf(LOCAL_NETWORK_PERMISSION_KEY),
            onGranted = {
                container.appManager.dispatch(AppAction.SetNearbyLanEnabled(true))
            },
            onDenied = {
                container.appManager.dispatch(AppAction.SetNearbyLanEnabled(false))
            },
        )
    }

    private fun nearbyPermissions(): Array<String> =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            arrayOf(
                Manifest.permission.BLUETOOTH_SCAN,
                Manifest.permission.BLUETOOTH_CONNECT,
                Manifest.permission.BLUETOOTH_ADVERTISE,
            )
        } else {
            arrayOf(Manifest.permission.ACCESS_FINE_LOCATION)
        }

    private fun localNetworkPermissions(): Array<String> =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            arrayOf(Manifest.permission.NEARBY_WIFI_DEVICES)
        } else {
            emptyArray()
        }

    private fun requestRuntimePermissionsIfNeeded(
        permissions: List<String>,
        preferenceKeys: List<String>,
        onGranted: () -> Unit,
        onDenied: () -> Unit,
    ) {
        val missing =
            permissions.filter {
                ContextCompat.checkSelfPermission(this, it) != PackageManager.PERMISSION_GRANTED
            }
        container.nearbyIrisService.refreshPermissionState()
        if (missing.isEmpty()) {
            onGranted()
            return
        }
        if (shouldOpenSettingsForPermissions(missing, preferenceKeys)) {
            onDenied()
            openAppSettings()
            return
        }
        if (pendingPermissionRequest != null) {
            return
        }
        pendingPermissionRequest = RuntimePermissionRequest(missing, preferenceKeys, onGranted, onDenied)
        permissionLauncher.launch(missing.toTypedArray())
    }

    private fun shouldOpenSettingsForPermissions(
        permissions: List<String>,
        preferenceKeys: List<String> = emptyList(),
    ): Boolean {
        val wasRequested = preferenceKeys.isNotEmpty() && preferenceKeys.all(::permissionWasRequested)
        return wasRequested && permissions.any { !ActivityCompat.shouldShowRequestPermissionRationale(this, it) }
    }

    private fun permissionWasRequested(preferenceKey: String): Boolean =
        getSharedPreferences(PERMISSION_PREFS, Context.MODE_PRIVATE).getBoolean(preferenceKey, false)

    private fun markPermissionRequested(preferenceKey: String) {
        getSharedPreferences(PERMISSION_PREFS, Context.MODE_PRIVATE)
            .edit()
            .putBoolean(preferenceKey, true)
            .apply()
    }

    private fun openAppSettings() {
        val uri = Uri.fromParts("package", packageName, null)
        startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, uri))
    }

    private fun restoreNearbyVisibilityPreference() {
        val preferences = container.appManager.state.value.preferences
        if (!preferences.nearbyEnabled) {
            return
        }
        if (preferences.nearbyBluetoothEnabled) {
            if (
                Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q &&
                    container.nearbyIrisService.hasBluetoothPermission()
            ) {
                container.appManager.dispatch(AppAction.SetNearbyBluetoothEnabled(true))
            } else {
                container.appManager.dispatch(AppAction.SetNearbyBluetoothEnabled(false))
            }
        }
        if (preferences.nearbyLanEnabled) {
            if (!container.nearbyIrisService.hasLocalNetworkPermission()) {
                container.appManager.dispatch(AppAction.SetNearbyLanEnabled(false))
            }
        }
    }
}
