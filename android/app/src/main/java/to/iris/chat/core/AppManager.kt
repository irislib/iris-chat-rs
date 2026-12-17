package to.iris.chat.core

import android.content.Context
import android.os.Build
import android.os.SystemClock
import android.provider.Settings
import android.util.Base64
import android.util.Log
import androidx.datastore.core.DataStore
import androidx.datastore.preferences.core.PreferenceDataStoreFactory
import androidx.datastore.preferences.core.Preferences
import androidx.datastore.preferences.core.edit
import androidx.datastore.preferences.core.emptyPreferences
import androidx.datastore.preferences.core.stringPreferencesKey
import androidx.datastore.preferences.preferencesDataStoreFile
import java.io.IOException
import java.io.File
import java.security.KeyStoreException
import java.security.ProviderException
import java.util.Collections
import java.util.Locale
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.catch
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.json.JSONArray
import org.json.JSONObject
import to.iris.chat.BuildConfig
import to.iris.chat.IrisDebugLog
import to.iris.chat.account.AccountBootstrapState
import to.iris.chat.account.AccountState
import to.iris.chat.account.AccountStorage
import to.iris.chat.account.wipeAppStorage
import to.iris.chat.account.AndroidKeystoreSecretStore
import to.iris.chat.account.EncryptedSecret
import to.iris.chat.account.SecureSecretStore
import to.iris.chat.account.StoredAccountBundle
import to.iris.chat.account.StoredPendingDeviceLink
import to.iris.chat.account.isAwaitingRestoreResult
import to.iris.chat.rust.AppAction
import to.iris.chat.rust.AppReconciler
import to.iris.chat.rust.AccountSnapshot
import to.iris.chat.rust.AppState
import to.iris.chat.rust.CallSnapshot
import to.iris.chat.rust.BusyState
import to.iris.chat.rust.ChatMessageSnapshot
import to.iris.chat.rust.ChatThreadSnapshot
import to.iris.chat.rust.CurrentChatSnapshot
import to.iris.chat.rust.DeviceAuthorizationState
import to.iris.chat.rust.DeviceRosterSnapshot
import to.iris.chat.rust.DeviceHistorySyncSnapshot
import to.iris.chat.rust.DesktopNearbySnapshot
import to.iris.chat.rust.GroupDetailsSnapshot
import to.iris.chat.rust.NetworkStatusSnapshot
import to.iris.chat.rust.DirectFileDestination
import to.iris.chat.rust.PreferencesSnapshot
import to.iris.chat.rust.PublicInviteSnapshot
import to.iris.chat.rust.Router
import to.iris.chat.rust.AppUpdate
import to.iris.chat.rust.MessageAttachmentSnapshot
import to.iris.chat.rust.OutgoingAttachment
import to.iris.chat.rust.PeerProfileDebugSnapshot
import to.iris.chat.rust.Screen
import to.iris.chat.rust.SearchResultSnapshot
import to.iris.chat.rust.downloadHashtreeAttachment
import to.iris.chat.rust.optimisticPushScreenStack
import to.iris.chat.rust.pendingNavigationSettled
import to.iris.chat.nearby.hasBluetoothPermission
import to.iris.chat.push.AndroidMobilePushRuntime
import to.iris.chat.rust.DirectFileTransferStatus
import to.iris.chat.ui.screens.deleteCachedOutgoingAttachment
import to.iris.chat.ui.screens.pruneTemporaryAttachmentCache
import to.iris.chat.update.AndroidSelfUpdateManager
private const val ACTIVE_CHAT_SEEN_IDLE_LIMIT_SECS = 5 * 60L

data class PendingShare(
    val text: String,
    val attachments: List<OutgoingAttachment>,
    val isForward: Boolean = false,
    val shortcutId: String? = null,
    val targetChatId: String? = null,
)

private data class PendingNavigationOverride(
    val stack: List<Screen>,
    val expiresAtMs: Long,
)

private data class ClientDebugLogEntry(
    val timestampSecs: Long,
    val category: String,
    val detail: String,
) {
    fun toJsonObject(): JSONObject =
        JSONObject()
            .put("timestamp_secs", timestampSecs)
            .put("category", category)
            .put("detail", detail)
}

class AppManager(
    context: Context,
    private val applicationScope: CoroutineScope,
    private val secureSecretStore: SecureSecretStore = AndroidKeystoreSecretStore(),
    private val ioDispatcher: CoroutineDispatcher = Dispatchers.IO,
    dataStoreName: String = DATASTORE_NAME,
    dataStore: DataStore<Preferences>? = null,
    private val rustFactory: ((dataDir: String, appVersion: String) -> RustAppClient)? = null,
    private val clearDeliveredNotifications: (Context) -> Unit = to.iris.chat.push.MobilePushNotifier::dismissAll,
) {
    private val appContext = context.applicationContext
    private val accountStorage = AccountStorage(appContext.filesDir, appContext.noBackupFilesDir)
    private val rustDataDir: String get() = accountStorage.currentDirectory().absolutePath
    private val creatingProfile = AtomicBoolean(false)
    private val dataStore =
        dataStore
            ?: PreferenceDataStoreFactory.create(
                produceFile = { appContext.preferencesDataStoreFile(dataStoreName) },
            )
    val messageFontSize = to.iris.chat.ui.theme.MessageFontSizePreference(this.dataStore, applicationScope)
    private val mobilePushRuntime = AndroidMobilePushRuntime(this.dataStore)
    private val callPushRuntime = AndroidMobilePushRuntime(this.dataStore, forCalls = true)
    private val readNotificationCleanup = to.iris.chat.push.ReadNotificationCleanup(applicationScope, ioDispatcher)
    private val directShareShortcuts = DirectShareShortcuts(appContext)
    @Volatile private var pendingShortcutOpen: String? = null
    private val selfUpdateManager =
        AndroidSelfUpdateManager(
            context = appContext,
            dataStore = this.dataStore,
            scope = applicationScope,
            ioDispatcher = ioDispatcher,
        )

    @Volatile private var rust = createRustApp()
    private val rustGeneration = AtomicLong(0L)
    @Volatile
    private var appInForeground: Boolean = false
    private var backgroundReceiving: Boolean = false
    @Volatile private var googlePushAvailable: Boolean = true

    @Volatile private var lastRevApplied: ULong = 0u
    @Volatile private var restoreCheckComplete = false
    @Volatile private var persistedRestoreInFlight = false
    @Volatile private var deferredSecretStoreRestore = false
    @Volatile private var cachedAccountBundle: StoredAccountBundle? = null
    private val secretPersistenceMutex = Mutex()
    private val secretPersistenceOps = Channel<SecretPersistenceOp>(Channel.UNLIMITED)
    private val backgroundSearch = BackgroundSearch(
        ioDispatcher,
        lookup = { query, scope, limit -> rust.search(query, scope, limit) },
        onFailure = { query, scope, error ->
            logFfiFailure("ffi.search.failed", "query_len=${query.length} scoped=${scope != null}", error)
        },
    )
    private var lastMobilePushSyncInput: AndroidMobilePushSyncInput? = null
    private var mobilePushRetryInput: AndroidMobilePushSyncInput? = null
    private var mobilePushRetryAttempt = 0
    private var lastSyncedDeviceLabelsKey: String? = null
    private val logoutInFlight = AtomicBoolean(false)
    private val pendingChatLink = PendingChatLink()
    private var pendingNavigationOverride: PendingNavigationOverride? = null
    @Volatile private var callMediaReceiver: ((AppUpdate.CallMedia) -> Unit)? = null
    private var fipsNearbyPeersPublisher:
        ((DesktopNearbySnapshot, List<String>, List<String>) -> Unit)? = null
    private val olderChatPageLoads = Collections.synchronizedSet(mutableSetOf<String>())
    private val exhaustedOlderChatPages = Collections.synchronizedSet(mutableSetOf<String>())
    private val aroundChatPageLoads = Collections.synchronizedSet(mutableSetOf<String>())
    private val clientDebugLog = Collections.synchronizedList(mutableListOf<ClientDebugLogEntry>())

    private val mutableState = MutableStateFlow(rust.state())
    private val mutableAppForegrounded = MutableStateFlow(false)
    private val mutableForegroundedAtSecs = MutableStateFlow(currentTimeSeconds())
    private val mutableLastUserActivityAtSecs = MutableStateFlow(currentTimeSeconds())

    /**
     * Whole-state flow for callers that genuinely need the consolidated
     * snapshot (notification side effects, ad-hoc reads). **Composable
     * screens should subscribe to one of the slice flows below instead**
     * because `state.collectAsStateWithLifecycle()` recomposes on every
     * relay event, even those that don't change anything the screen renders.
     */
    val state: StateFlow<AppState> = mutableState.asStateFlow()
    val appForegrounded: StateFlow<Boolean> = mutableAppForegrounded.asStateFlow()
    val foregroundedAtSecs: StateFlow<Long> = mutableForegroundedAtSecs.asStateFlow()
    val lastUserActivityAtSecs: StateFlow<Long> = mutableLastUserActivityAtSecs.asStateFlow()

    // Distinct slices avoid recomposing unrelated screens for each incoming event.
    val router: StateFlow<Router> = slice { it.router }
    val account: StateFlow<AccountSnapshot?> = slice { it.account }
    val deviceRoster: StateFlow<DeviceRosterSnapshot?> =
        slice { it.deviceRoster }
    val deviceHistorySync: StateFlow<DeviceHistorySyncSnapshot?> =
        slice { it.deviceHistorySync }
    val busy: StateFlow<BusyState> = slice { it.busy }
    val chatList: StateFlow<List<ChatThreadSnapshot>> =
        slice { it.chatList }
    val messageVisibilityRevision: StateFlow<ULong> = slice { it.messageVisibilityRevision }
    val userDiscoveryRevision: StateFlow<ULong> =
        slice { it.userDiscoveryRevision }
    val userDiscoverySyncing: StateFlow<Boolean> =
        slice { it.userDiscoverySyncing }
    val currentChat: StateFlow<CurrentChatSnapshot?> =
        slice { it.currentChat }
    val groupDetails: StateFlow<GroupDetailsSnapshot?> =
        slice { it.groupDetails }
    val publicInvite: StateFlow<PublicInviteSnapshot?> =
        slice { it.publicInvite }
    val networkStatus: StateFlow<NetworkStatusSnapshot?> =
        slice { it.networkStatus }
    val preferences: StateFlow<PreferencesSnapshot> =
        slice { it.preferences }
    val toast: StateFlow<String?> = slice { it.toast }
    val call: StateFlow<CallSnapshot?> = slice { it.call }
    val selfUpdateState = selfUpdateManager.state
    private val mutablePendingShare = MutableStateFlow<PendingShare?>(null)
    val pendingShare: StateFlow<PendingShare?> = mutablePendingShare.asStateFlow()
    val signer = Nip55Signer(appContext, applicationScope, ::dispatchToRust, ::publishShellToast)
    private fun <T> slice(select: (AppState) -> T): StateFlow<T> =
        mutableState.slice(applicationScope, select)

    private val mutableBootstrapState =
        MutableStateFlow<AccountBootstrapState>(AccountBootstrapState.Loading)
    val bootstrapState: StateFlow<AccountBootstrapState> = mutableBootstrapState.asStateFlow()

    init {
        val initial = bindRust(rust)
        IrisDebugLog.enabled = initial.preferences.debugLoggingEnabled
        IrisDebugLog.d(TAG, "init rev=${initial.rev} defaultScreen=${initial.router.defaultScreen}")
        publishState(initial)
        applicationScope.launch(ioDispatcher) {
            val shareInputs = state.map { Triple(it.account, it.chatList, it.preferences.blockedOwnerPubkeys) }.distinctUntilChanged()
            combine(shareInputs, bootstrapState, foregroundedAtSecs) { (account, chats, blocked), bootstrap, foregrounded ->
                if (bootstrap is AccountBootstrapState.Loading && account?.authorizationState != DeviceAuthorizationState.REVOKED) null
                else (if (bootstrap is AccountBootstrapState.NeedsLogin) ShareShortcutState(null, emptyList())
                    else ShareShortcutState.from(account, chats, blocked)) to foregrounded
            }.filterNotNull().distinctUntilChanged().collect { (shortcuts, _) ->
                directShareShortcuts.update(shortcuts)
            }
        }
        applicationScope.launch(ioDispatcher) {
            for (op in secretPersistenceOps) {
                processSecretPersistenceOp(op)
            }
        }
        if (!logoutInFlight.get()) {
            applicationScope.launch(ioDispatcher) {
                restoreSessionFromSecureStore()
            }
        }
        applicationScope.launch(ioDispatcher) {
            pruneTemporaryAttachmentCache(
                cacheDir = appContext.cacheDir,
                protectedPaths = activeTemporaryAttachmentPaths(),
            )
        }
    }

    fun createAccount() {
        createAccount("")
    }

    fun setFipsNearbyPeersPublisher(
        publisher: (DesktopNearbySnapshot, List<String>, List<String>) -> Unit,
    ) {
        fipsNearbyPeersPublisher = publisher
    }

    fun createAccount(name: String) {
        if (!restoreCheckComplete || persistedRestoreInFlight || logoutInFlight.get() || mutableState.value.account != null ||
            !creatingProfile.compareAndSet(false, true)
        ) return
        publishState(mutableState.value.copy(busy = mutableState.value.busy.copy(creatingAccount = true), toast = null))
        applicationScope.launch(ioDispatcher) {
            var shutdownPrevious = false
            try {
                rustGeneration.incrementAndGet()
                rust.shutdown()
                shutdownPrevious = true
                accountStorage.prepareNewProfile()
                AccountImageSession.clear()
                lastSyncedDeviceLabelsKey = null
                bindRust(createRustApp())
                shutdownPrevious = false
                dispatchToRust(AppAction.PushScreen(Screen.CreateAccount))
                if (!dispatchToRust(AppAction.CreateAccount(name.trim()))) creatingProfile.set(false)
            } catch (error: Exception) {
                if (shutdownPrevious) {
                    runCatching { bindRust(createRustApp()) }
                        .onFailure { rebindError -> Log.e(TAG, "failed to rebind core after profile error", rebindError) }
                }
                creatingProfile.set(false)
                Log.w(TAG, "failed to prepare new profile", error)
                publishShellToast("Could not create profile. Try again.")
            } finally {
                if (!creatingProfile.get()) publishState(
                    mutableState.value.copy(busy = mutableState.value.busy.copy(creatingAccount = false)),
                )
            }
        }
    }

    fun updateProfileMetadata(
        name: String,
        pictureUrl: String?,
        about: String?,
    ) {
        val trimmed = name.trim()
        if (trimmed.isEmpty()) {
            return
        }
        dispatchToRust(
            AppAction.UpdateProfileMetadata(
                name = trimmed,
                pictureUrl = pictureUrl?.trim()?.ifEmpty { null },
                about = about?.trim()?.ifEmpty { null },
            ),
        )
    }

    fun uploadProfilePicture(filePath: String) {
        val trimmedPath = filePath.trim()
        if (trimmedPath.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.UploadProfilePicture(trimmedPath))
    }

    fun restoreSession(nsecOrHex: String) {
        if (logoutInFlight.get()) return
        val trimmed = nsecOrHex.trim()
        if (trimmed.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.RestoreSession(trimmed))
    }

    fun startLinkedDevice(ownerInput: String) {
        if (logoutInFlight.get()) return
        dispatchToRust(AppAction.StartLinkedDevice(ownerInput.trim()))
    }

    fun addAuthorizedDevice(deviceInput: String, includeMessageHistory: Boolean) {
        val trimmed = deviceInput.trim()
        if (trimmed.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.AddAuthorizedDeviceWithHistory(trimmed, includeMessageHistory))
    }

    fun removeAuthorizedDevice(devicePubkeyHex: String) {
        val trimmed = devicePubkeyHex.trim()
        if (trimmed.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.RemoveAuthorizedDevice(trimmed))
    }

    fun dispatch(action: AppAction) {
        if (handleOptimisticNavigation(action)) {
            return
        }
        dispatchToRust(action)
    }

    fun acceptDirectFiles(chatId: String, transferId: String, destination: DirectFileDestination) {
        try { rust.acceptDirectFiles(chatId, transferId, destination) }
        catch (_: Exception) { publishShellToast("Couldn’t receive files") }
    }

    fun receiveNotificationChat(chatId: String, owner: String?) {
        if (logoutInFlight.get()) return
        pendingChatLink.offerChat(chatId, owner)
        if (!logoutInFlight.get()) pendingChatLink.takeWhenAuthorized(mutableState.value.account?.authorizationState, mutableState.value.account?.publicKeyHex)?.let(::dispatch)
    }

    fun receiveChatLink(input: String) {
        pendingChatLink.offer(input)
        if (!logoutInFlight.get()) pendingChatLink.takeWhenAuthorized(mutableState.value.account?.authorizationState, mutableState.value.account?.publicKeyHex)?.let(::dispatch)
    }

    fun setCallMediaReceiver(receiver: (AppUpdate.CallMedia) -> Unit) { callMediaReceiver = receiver }

    fun userProfile(ownerPubkeyHex: String) = rust.userProfile(ownerPubkeyHex)

    suspend fun search(query: String, scopeChatId: String? = null, limit: UInt = 50u): SearchResultSnapshot =
        backgroundSearch.search(query, scopeChatId, limit)

    fun appForegrounded() {
        appInForeground = true
        mutableAppForegrounded.value = true
        mutableForegroundedAtSecs.value = currentTimeSeconds()
        recordUserActivity()
        syncFipsBleEnabled(mutableState.value)
        rust.setBackgroundMode(false)
        selfUpdateManager.startAutomaticChecks()
        dispatchToRust(AppAction.AppForegrounded, showsToastOnFailure = false)
        if (deferredSecretStoreRestore && !logoutInFlight.get() && mutableState.value.account == null) {
            applicationScope.launch(ioDispatcher) {
                restoreSessionFromSecureStore()
            }
        }
    }

    fun appBackgrounded() {
        appInForeground = false
        mutableAppForegrounded.value = false
        rust.setBackgroundMode(true)
        AccountImageSession.trimMemory()
        selfUpdateManager.stopAutomaticChecks()
        dispatchToRust(AppAction.AppBackgrounded, showsToastOnFailure = false)
        suspendBackgroundNetworkIfIdle()
    }

    fun refreshNearbyPermissions() {
        syncFipsBleEnabled(mutableState.value)
    }

    fun setGooglePushAvailable(available: Boolean) {
        googlePushAvailable = available
        if (available) refreshMobilePushSubscription()
    }

    fun setBackgroundReceiving(receiving: Boolean) {
        if (backgroundReceiving == receiving) return
        backgroundReceiving = receiving
        if (receiving && !appInForeground) {
            dispatchToRust(AppAction.AppForegrounded, showsToastOnFailure = false)
            dispatchToRust(AppAction.AppBackgrounded, showsToastOnFailure = false)
        } else if (!receiving) {
            suspendBackgroundNetworkIfIdle()
        }
    }

    private fun suspendBackgroundNetworkIfIdle() {
        if (appInForeground || backgroundReceiving || signer.busy.value) return
        // A foreground call service keeps the encrypted transport alive during calls.
        if (mutableState.value.call?.phase in listOf("incoming", "outgoing", "ringing", "connected")) return
        runCatching {
            rust.prepareForSuspend()
        }.onFailure { error ->
            logFfiFailure("ffi.prepare_suspend.failed", "", error)
            Log.w(TAG, "failed to prepare Rust core for suspend", error)
        }
    }

    fun createChat(peerInput: String) {
        val trimmed = peerInput.trim()
        if (trimmed.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.CreateChat(trimmed))
    }

    fun createGroup(
        name: String,
        memberInputs: List<String>,
        pictureFilePath: String? = null,
        pictureFilename: String? = null,
    ) {
        val trimmedName = name.trim()
        val trimmedMembers = memberInputs.map(String::trim).filter(String::isNotEmpty)
        if (trimmedName.isEmpty()) {
            return
        }
        val trimmedPicturePath = pictureFilePath?.trim().orEmpty()
        val trimmedPictureFilename = pictureFilename?.trim().orEmpty()
        if (trimmedPicturePath.isNotEmpty() && trimmedPictureFilename.isNotEmpty()) {
            dispatchToRust(
                AppAction.CreateGroupWithPicture(
                    trimmedName,
                    trimmedMembers,
                    trimmedPicturePath,
                    trimmedPictureFilename,
                ),
            )
        } else {
            dispatchToRust(AppAction.CreateGroup(trimmedName, trimmedMembers))
        }
    }

    fun recordUserActivity() {
        val now = currentTimeSeconds()
        if (now != mutableLastUserActivityAtSecs.value) {
            mutableLastUserActivityAtSecs.value = now
        }
    }

    fun canMarkActiveChatSeen(
        appForegrounded: Boolean = this.appInForeground,
        lastUserActivityAtSecs: Long = this.mutableLastUserActivityAtSecs.value,
    ): Boolean =
        // A stopped lifecycle collector can retain its last foreground value.
        appInForeground && appForegrounded &&
            currentTimeSeconds() - lastUserActivityAtSecs <= ACTIVE_CHAT_SEEN_IDLE_LIMIT_SECS

    fun updateGroupName(
        groupId: String,
        name: String,
    ) {
        val trimmedGroupId = groupId.trim()
        val trimmedName = name.trim()
        if (trimmedGroupId.isEmpty() || trimmedName.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.UpdateGroupName(trimmedGroupId, trimmedName))
    }

    fun updateGroupAbout(
        groupId: String,
        about: String,
    ) {
        val trimmedGroupId = groupId.trim()
        if (trimmedGroupId.isEmpty()) {
            return
        }
        val normalized = about.trim().takeIf { it.isNotEmpty() }
        dispatchToRust(AppAction.UpdateGroupAbout(trimmedGroupId, normalized))
    }

    fun updateGroupPicture(
        groupId: String,
        filePath: String,
        filename: String,
    ) {
        val trimmedGroupId = groupId.trim()
        val trimmedPath = filePath.trim()
        val trimmedFilename = filename.trim()
        if (trimmedGroupId.isEmpty() || trimmedPath.isEmpty() || trimmedFilename.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.UpdateGroupPicture(trimmedGroupId, trimmedPath, trimmedFilename))
    }

    fun addGroupMembers(
        groupId: String,
        memberInputs: List<String>,
    ) {
        val trimmedGroupId = groupId.trim()
        val trimmedMembers = memberInputs.map(String::trim).filter(String::isNotEmpty)
        if (trimmedGroupId.isEmpty() || trimmedMembers.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.AddGroupMembers(trimmedGroupId, trimmedMembers))
    }

    fun removeGroupMember(
        groupId: String,
        ownerPubkeyHex: String,
    ) {
        val trimmedGroupId = groupId.trim()
        val trimmedOwner = ownerPubkeyHex.trim()
        if (trimmedGroupId.isEmpty() || trimmedOwner.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.RemoveGroupMember(trimmedGroupId, trimmedOwner))
    }

    fun setGroupAdmin(
        groupId: String,
        ownerPubkeyHex: String,
        isAdmin: Boolean,
    ) {
        val trimmedGroupId = groupId.trim()
        val trimmedOwner = ownerPubkeyHex.trim()
        if (trimmedGroupId.isEmpty() || trimmedOwner.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.SetGroupAdmin(trimmedGroupId, trimmedOwner, isAdmin))
    }

    fun openChat(chatId: String) {
        val trimmed = chatId.trim()
        if (trimmed.isEmpty()) {
            return
        }
        dispatch(AppAction.OpenChat(trimmed))
    }

    /// Open a chat with a one-shot "scroll to this message" hint.
    /// ChatScreen consumes it on first paint and resets via
    /// `consumePendingScrollMessage`.
    fun openChatAtMessage(chatId: String, messageId: String) {
        val trimmedChat = chatId.trim()
        val trimmedMessage = messageId.trim()
        if (trimmedChat.isEmpty() || trimmedMessage.isEmpty()) {
            return
        }
        pendingScrollMessageState.value = trimmedMessage
        dispatch(AppAction.OpenChat(trimmedChat))
        loadChatAroundMessage(trimmedChat, trimmedMessage)
    }

    fun consumePendingScrollMessage() {
        if (pendingScrollMessageState.value != null) {
            pendingScrollMessageState.value = null
        }
    }

    private val pendingScrollMessageState = MutableStateFlow<String?>(null)
    val pendingScrollMessage: StateFlow<String?> = pendingScrollMessageState.asStateFlow()

    fun loadOlderMessages(chatId: String): Boolean {
        val trimmedChat = chatId.trim()
        val current = mutableState.value.currentChat
        val firstMessage = current?.messages?.firstOrNull()
        if (
            trimmedChat.isEmpty() ||
                trimmedChat in exhaustedOlderChatPages ||
                current?.chatId != trimmedChat ||
                firstMessage == null
        ) {
            return false
        }
        synchronized(olderChatPageLoads) {
            if (trimmedChat in olderChatPageLoads) {
                return true
            }
            olderChatPageLoads += trimmedChat
        }
        val visibilityRevision = mutableState.value.messageVisibilityRevision
        val firstMessageId = firstMessage.id
        applicationScope.launch(ioDispatcher) {
            val page =
                runCatching {
                    rust.chatSnapshotBefore(trimmedChat, firstMessageId, CHAT_PAGE_SIZE)
                }.getOrNull()
            if (mutableState.value.messageVisibilityRevision != visibilityRevision) return@launch
            synchronized(olderChatPageLoads) {
                olderChatPageLoads -= trimmedChat
            }
            if (page == null) {
                return@launch
            }
            if (page.messages.isEmpty() || page.messages.size.toUInt() < CHAT_PAGE_SIZE) {
                exhaustedOlderChatPages += trimmedChat
            }
            if (page.messages.isNotEmpty()) {
                mergeCurrentChatSnapshot(page)
            }
        }
        return true
    }

    fun loadChatAroundMessage(chatId: String, messageId: String) {
        val trimmedChat = chatId.trim()
        val trimmedMessage = messageId.trim()
        if (trimmedChat.isEmpty() || trimmedMessage.isEmpty()) {
            return
        }
        val current = mutableState.value.currentChat
        if (current?.chatId == trimmedChat && current.messages.any { it.id == trimmedMessage }) {
            return
        }
        val visibilityRevision = mutableState.value.messageVisibilityRevision
        val key = "$trimmedChat\u001F$trimmedMessage"
        synchronized(aroundChatPageLoads) {
            if (key in aroundChatPageLoads) {
                return
            }
            aroundChatPageLoads += key
        }
        applicationScope.launch(ioDispatcher) {
            val page =
                runCatching {
                    rust.chatSnapshotAroundMessage(
                        chatId = trimmedChat,
                        messageId = trimmedMessage,
                        beforeLimit = CHAT_AROUND_BEFORE_LIMIT,
                        afterLimit = CHAT_AROUND_AFTER_LIMIT,
                    )
                }.getOrNull()
            if (mutableState.value.messageVisibilityRevision != visibilityRevision) return@launch
            synchronized(aroundChatPageLoads) {
                aroundChatPageLoads -= key
            }
            if (page != null) {
                mergeCurrentChatSnapshot(page)
            }
        }
    }

    fun pushScreen(screen: Screen) {
        dispatch(AppAction.PushScreen(screen))
    }

    fun navigateBack() {
        val currentStack = mutableState.value.router.screenStack
        if (currentStack.isEmpty()) {
            return
        }
        if (currentStack.lastOrNull() in listOf(Screen.RestoreAccount, Screen.RemoteSigner)) signer.cancel()
        val nextStack = currentStack.dropLast(1)
        navigateOptimistically(
            stack = nextStack,
            action = AppAction.UpdateScreenStack(nextStack),
            showsToastOnFailure = false,
        )
    }

    private fun handleOptimisticNavigation(action: AppAction): Boolean =
        when (action) {
            is AppAction.NavigateBack -> {
                navigateBack()
                true
            }
            is AppAction.OpenChat -> {
                val trimmed = action.chatId.trim()
                if (trimmed.isNotEmpty()) {
                    navigateOptimistically(
                        stack = listOf(Screen.Chat(trimmed)),
                        action = AppAction.OpenChat(trimmed),
                    )
                }
                true
            }
            is AppAction.PushScreen -> {
                val current = mutableState.value
                val stack =
                    optimisticPushScreenStack(
                        hasAccount = current.account != null,
                        screenStack = current.router.screenStack,
                        screen = action.screen,
                    )
                if (stack == null) {
                    dispatchToRust(action)
                } else {
                    navigateOptimistically(stack = stack, action = action)
                }
                true
            }
            is AppAction.UpdateScreenStack -> {
                navigateOptimistically(
                    stack = action.stack,
                    action = action,
                    showsToastOnFailure = false,
                )
                true
            }
            else -> false
        }

    private fun navigateOptimistically(
        stack: List<Screen>,
        action: AppAction,
        showsToastOnFailure: Boolean = true,
    ) {
        pendingNavigationOverride =
            PendingNavigationOverride(
                stack = stack,
                expiresAtMs = SystemClock.elapsedRealtime() + NAVIGATION_OVERRIDE_TTL_MS,
            )
        publishState(stateByApplyingLocalScreenStack(stack, mutableState.value))
        val dispatched =
            dispatchToRust(
                action,
                showsToastOnFailure = showsToastOnFailure,
                preservesPendingNavigation = true,
            )
        if (!dispatched) {
            pendingNavigationOverride = null
        }
    }

    fun receiveShare(
        text: String,
        attachments: List<OutgoingAttachment>,
        shortcutId: String? = null,
    ) {
        val trimmedText = text.trim()
        val outgoing =
            attachments
                .map {
                    OutgoingAttachment(
                        filePath = it.filePath.trim(),
                        filename = it.filename.trim(),
                    )
                }.filter { it.filePath.isNotEmpty() && it.filename.isNotEmpty() }
        if (trimmedText.isEmpty() && outgoing.isEmpty()) {
            return
        }
        val previous = mutablePendingShare.value
        mutablePendingShare.value = PendingShare(trimmedText, outgoing, shortcutId = shortcutId)
        deleteReplacedPendingShareFiles(previous, keepPaths = outgoing.map { it.filePath }.toSet())
        if (shortcutId == null) dispatchToRust(AppAction.UpdateScreenStack(emptyList()))
        routePendingShareShortcut()
    }

    fun receiveShareShortcut(shortcutId: String) {
        pendingShortcutOpen = shortcutId
        routePendingShareShortcut()
    }

    @Synchronized
    private fun routePendingShareShortcut() {
        if (logoutInFlight.get() || mutableBootstrapState.value !is AccountBootstrapState.LoggedIn) return
        val snapshot = mutableState.value
        if (snapshot.account?.authorizationState != DeviceAuthorizationState.AUTHORIZED) return
        val share = mutablePendingShare.value
        if (share?.shortcutId == null && share?.targetChatId == null && pendingShortcutOpen == null) return
        val recipients = ShareShortcutState.from(snapshot)
        if (share?.targetChatId != null && recipients.recipients.none { it.chatId == share.targetChatId }) {
            mutablePendingShare.value = share.copy(targetChatId = null)
        }
        val shortcutId = share?.shortcutId ?: pendingShortcutOpen ?: return
        val chatId = directShareShortcuts.resolve(shortcutId, recipients)
        pendingShortcutOpen = null
        if (share?.shortcutId != null) {
            mutablePendingShare.value = share.copy(shortcutId = null, targetChatId = chatId)
        }
        if (chatId != null) openChat(chatId)
        else dispatchToRust(AppAction.UpdateScreenStack(emptyList()))
    }

    fun takePendingShareForChat(chatId: String): PendingShare? {
        val share = mutablePendingShare.value?.takeIf { it.targetChatId == chatId } ?: return null
        val snapshot = mutableState.value
        if (ShareShortcutState.from(snapshot).recipients.none { it.chatId == chatId }) return null
        clearPendingShare(deleteStagedFiles = false)
        return share
    }

    fun startForward(text: String) {
        val trimmedText = to.iris.chat.rust.formatForwardedMessage(text)
        if (trimmedText.isEmpty()) {
            return
        }
        val previous = mutablePendingShare.value
        mutablePendingShare.value = PendingShare(trimmedText, emptyList(), isForward = true)
        deleteReplacedPendingShareFiles(previous, keepPaths = emptySet())
    }

    fun clearPendingShare(deleteStagedFiles: Boolean = true) {
        val previous = mutablePendingShare.value
        mutablePendingShare.value = null
        if (deleteStagedFiles) {
            deleteReplacedPendingShareFiles(previous, keepPaths = emptySet())
        }
    }

    private fun deleteReplacedPendingShareFiles(
        previous: PendingShare?,
        keepPaths: Set<String>,
    ) {
        val paths =
            previous
                ?.attachments
                .orEmpty()
                .map { it.filePath }
                .filter { it.isNotBlank() && it !in keepPaths }
        if (paths.isEmpty()) return
        applicationScope.launch(ioDispatcher) {
            paths.forEach { path -> deleteCachedOutgoingAttachment(appContext.cacheDir, path) }
        }
    }

    private fun activeTemporaryAttachmentPaths(): Set<String> =
        buildSet {
            mutablePendingShare.value?.attachments.orEmpty().forEach { add(it.filePath) }
            mutableState.value.currentChat?.messages.orEmpty().forEach { message ->
                val transfer = message.directTransfer ?: return@forEach
                val active =
                    transfer.status == DirectFileTransferStatus.OFFERED ||
                        transfer.status == DirectFileTransferStatus.CONNECTING ||
                        transfer.status == DirectFileTransferStatus.TRANSFERRING
                if (active) {
                    transfer.files.mapNotNull { it.localPath }.forEach(::add)
                }
            }
        }

    fun sendPendingShareToChat(chatId: String) {
        sendPendingShareToChats(listOf(chatId))
    }

    fun sendPendingShareToChats(chatIds: Collection<String>) {
        val share = mutablePendingShare.value ?: return
        val targets = chatIds.map { it.trim() }.filter { it.isNotEmpty() }.distinct()
        if (targets.isEmpty()) {
            return
        }
        targets.forEach { chatId ->
            if (share.attachments.isEmpty()) {
                sendText(chatId, share.text)
            } else {
                sendAttachments(chatId, share.attachments, share.text)
            }
        }
        openChat(targets.first())
        clearPendingShare(deleteStagedFiles = false)
    }

    fun sendText(
        chatId: String,
        text: String,
    ) {
        val trimmedChatId = chatId.trim()
        val trimmedText = text.trim()
        if (trimmedChatId.isEmpty() || trimmedText.isEmpty()) {
            return
        }
        dispatchToRust(AppAction.SendMessage(trimmedChatId, trimmedText))
    }

    fun sendAttachment(
        chatId: String,
        filePath: String,
        filename: String,
        caption: String,
    ) {
        val trimmedChatId = chatId.trim()
        val trimmedPath = filePath.trim()
        val trimmedFilename = filename.trim()
        if (trimmedChatId.isEmpty() || trimmedPath.isEmpty() || trimmedFilename.isEmpty()) {
            return
        }
        dispatchToRust(
            AppAction.SendAttachment(
                trimmedChatId,
                trimmedPath,
                trimmedFilename,
                caption.trim(),
            ),
        )
    }

    fun sendAttachments(
        chatId: String,
        attachments: List<OutgoingAttachment>,
        caption: String,
    ) {
        val trimmedChatId = chatId.trim()
        val outgoing =
            attachments
                .map {
                    OutgoingAttachment(
                        filePath = it.filePath.trim(),
                        filename = it.filename.trim(),
                    )
                }.filter { it.filePath.isNotEmpty() && it.filename.isNotEmpty() }
        if (trimmedChatId.isEmpty() || outgoing.isEmpty()) {
            return
        }
        dispatchToRust(
            AppAction.SendAttachments(
                trimmedChatId,
                outgoing,
                caption.trim(),
            ),
        )
    }

    suspend fun downloadAttachment(attachment: MessageAttachmentSnapshot): ByteArray? {
        val generation = AccountImageSession.current()
        return withContext(ioDispatcher) {
            AccountImageSession.ifCurrent(generation) { cachedDownloadedAttachment(attachment) }?.let { return@withContext it }

            val result =
                downloadHashtreeAttachment(
                    nhash = attachment.nhash,
                )
            val data =
                result.dataBase64
                    ?.takeIf(String::isNotBlank)
                    ?.let { encoded -> Base64.decode(encoded, Base64.NO_WRAP) }
            if (data == null && !result.error.isNullOrBlank()) {
                Log.w(TAG, "failed to download attachment ${attachment.filename}: ${result.error}")
            }
            AccountImageSession.ifCurrent(generation) {
                if (data != null) cacheDownloadedAttachment(attachment, data)
                data
            }
        }
    }

    suspend fun downloadHashtreeBytes(nhash: String): ByteArray? =
        withContext(ioDispatcher) {
            val trimmed = nhash.trim()
            if (trimmed.isEmpty()) {
                return@withContext null
            }
            val result = downloadHashtreeAttachment(nhash = trimmed)
            result.dataBase64
                ?.takeIf(String::isNotBlank)
                ?.let { encoded -> Base64.decode(encoded, Base64.NO_WRAP) }
        }

    /**
     * Resolves an `htree://` profile picture (or any nhash) using the same
     * disk-backed cache that chat attachments use. Subsequent renders read
     * straight off disk instead of re-fetching from the hashtree network.
     */
    suspend fun resolveHashtreePictureBytes(nhash: String): ByteArray? {
        val generation = AccountImageSession.current()
        return withContext(ioDispatcher) {
            val trimmed = nhash.trim()
            if (trimmed.isEmpty()) {
                return@withContext null
            }
            val cacheFile = AccountImageSession.ifCurrent(generation) { pictureCacheFile(trimmed) }
                ?: return@withContext null
            AccountImageSession.ifCurrent(generation) {
                if (cacheFile.isFile) {
                    cacheFile.setLastModified(System.currentTimeMillis())
                    runCatching { cacheFile.readBytes() }.getOrNull()
                } else null
            }?.let { return@withContext it }
            val result = downloadHashtreeAttachment(nhash = trimmed)
            val data =
                result.dataBase64
                    ?.takeIf(String::isNotBlank)
                    ?.let { encoded -> Base64.decode(encoded, Base64.NO_WRAP) }
            AccountImageSession.ifCurrent(generation) {
                if (data != null) {
                    runCatching {
                        cacheFile.writeBytes(data)
                        pruneDownloadedAttachmentCache(protectedFile = cacheFile)
                    }.onFailure { error ->
                        Log.w(TAG, "failed to cache profile picture", error)
                    }
                }
                data
            }
        }
    }

    fun logout() = logout(completionNotice = null)

    private fun logout(completionNotice: String?) {
        if (!logoutInFlight.compareAndSet(false, true)) return
        pendingChatLink.clear()
        pendingShortcutOpen = null
        clearPendingShare()
        signer.cancel()
        applicationScope.launch(ioDispatcher) {
            try {
                // Logout is owned by Rust. The shell clears native secrets and then swaps in a fresh core
                // instead of fabricating a shell-authored logged-out snapshot.
                val stateBeforeLogout = mutableState.value
                val persistedBundle = loadPersistedBundle()
                val pushAuthNsec = persistedBundle?.mobilePushAuthNsec
                // Bound remote push unregistration so an offline or revoked device
                // never blocks local logout/wipe on network timeouts.
                withTimeoutOrNull(LOGOUT_PUSH_UNREGISTER_TIMEOUT_MS) {
                    callPushRuntime.unregisterStoredSubscription(stateBeforeLogout, pushAuthNsec)
                    mobilePushRuntime.unregisterStoredSubscription(stateBeforeLogout, pushAuthNsec)
                }
                if (!clearNativeSecretsBeforeReset()) {
                    return@launch
                }
                // Advance generation before dispatching Logout so stale snapshots or
                // pending credential writes from the dying core cannot race with reset.
                val previousRust = rust
                rustGeneration.incrementAndGet()
                runCatching { previousRust.dispatch(AppAction.Logout) }
                    .onFailure { error -> logFfiFailure("ffi.dispatch.failed", "Logout", error) }
                secretPersistenceMutex.withLock {
                    runCatching { dataStore.edit { it.clear() } }
                        .onFailure { error -> Log.w(TAG, "failed to clear preferences on logout", error) }
                }
                replaceRustCoreAfterReset(completionNotice, previousRust = previousRust)
            } finally {
                logoutInFlight.set(false)
            }
        }
    }

    suspend fun exportOwnerNsec(): String? =
        withContext(ioDispatcher) {
            loadPersistedBundle()?.ownerNsec
        }

    suspend fun hasPersistedDeviceSecret(): Boolean =
        withContext(ioDispatcher) {
            !loadPersistedBundle()?.deviceNsec.isNullOrBlank()
        }

    suspend fun exportSupportBundleJson(): String =
        withContext(ioDispatcher) {
            val rustJson =
                runCatching { rust.exportSupportBundleJson() }.getOrElse { error ->
                    logFfiFailure("ffi.support_bundle.failed", "", error)
                    "{}"
                }
            supportBundleJsonWithClientLog(rustJson, snapshotClientDebugLog())
        }

    suspend fun peerProfileDebug(ownerInput: String): PeerProfileDebugSnapshot? =
        withContext(ioDispatcher) {
            runCatching { rust.peerProfileDebug(ownerInput) }.getOrElse { error ->
                logFfiFailure(
                    category = "ffi.peer_profile_debug.failed",
                    detail = "input_len=${ownerInput.length}",
                    error = error,
                )
                null
            }
        }

    suspend fun mutualGroups(ownerInput: String): List<ChatThreadSnapshot> =
        withContext(ioDispatcher) {
            runCatching { rust.mutualGroups(ownerInput) }.getOrElse { error ->
                logFfiFailure(
                    category = "ffi.mutual_groups.failed",
                    detail = "input_len=${ownerInput.length}",
                    error = error,
                )
                emptyList()
            }
        }

    fun resetAppState() {
        logout()
    }

    fun resetForUiTestsBlocking() {
        pendingChatLink.clear()
        runBlocking(ioDispatcher) {
            val stateBeforeReset = mutableState.value
            val persistedBundle = loadPersistedBundle()
            callPushRuntime.unregisterStoredSubscription(
                stateBeforeReset,
                persistedBundle?.mobilePushAuthNsec,
            )
            mobilePushRuntime.unregisterStoredSubscription(
                stateBeforeReset,
                persistedBundle?.mobilePushAuthNsec,
            )
            if (clearNativeSecretsBeforeReset(showToast = false)) {
                val previousRust = rust
                rustGeneration.incrementAndGet()
                secretPersistenceMutex.withLock {
                    runCatching { dataStore.edit { it.clear() } }
                }
                replaceRustCoreAfterReset(previousRust = previousRust)
            }
        }
    }

    fun buildSummary(): String = "${BuildConfig.VERSION_NAME} (${BuildConfig.BUILD_GIT_SHA})"

    fun relaySetId(): String = BuildConfig.RELAY_SET_ID

    fun isTrustedTestBuild(): Boolean = BuildConfig.TRUSTED_TEST_BUILD

    fun checkForSelfUpdate() {
        selfUpdateManager.check(manual = true)
    }

    fun downloadSelfUpdate() {
        selfUpdateManager.download()
    }

    fun installSelfUpdate(context: Context) {
        selfUpdateManager.install(context)
    }

    fun setSelfUpdateAutoCheckEnabled(enabled: Boolean) {
        selfUpdateManager.setAutoCheckEnabled(enabled)
    }

    private fun applyUpdate(update: AppUpdate, generation: Long) {
        when (update) {
            is AppUpdate.SignerLoginSignEvent -> signer.signEvent(update)
            is AppUpdate.PersistAccountBundle -> {
                // Secure persistence is a shell side effect and must be applied even if snapshot revs race.
                val bundle = StoredAccountBundle(
                    ownerNsec = update.ownerNsec,
                    ownerPubkeyHex = update.ownerPubkeyHex,
                    deviceNsec = update.deviceNsec,
                )
                secretPersistenceOps.trySend(SecretPersistenceOp.PersistBundle(generation, bundle))
            }
            is AppUpdate.PersistPendingDeviceLink -> {
                val link = StoredPendingDeviceLink(
                    deviceNsec = update.deviceNsec,
                    approvalBootstrapJson = update.approvalBootstrapJson,
                )
                secretPersistenceOps.trySend(SecretPersistenceOp.PersistPendingLink(generation, link))
            }
            AppUpdate.ClearPendingDeviceLink -> {
                secretPersistenceOps.trySend(SecretPersistenceOp.ClearPendingLink(generation))
            }
            is AppUpdate.CallMedia -> callMediaReceiver?.invoke(update)
            is AppUpdate.GroupCallMedia -> Unit
            is AppUpdate.NearbyPublishedEvent -> Unit
            is AppUpdate.NearbyPeersChanged -> {
                fipsNearbyPeersPublisher?.invoke(
                    update.snapshot,
                    update.bluetoothPeerIds,
                    update.lanPeerIds,
                )
            }
            is AppUpdate.NearbyLanAdvertisementChanged -> {
                rust.updateNearbyLanAdvertisement(update.advertisement)
            }
            is AppUpdate.FullState -> {
                // Rust owns authoritative state. The shell only accepts the newest full snapshot.
                if (update.v1.rev <= lastRevApplied) {
                    return
                }
                if (update.v1.account != null || (!update.v1.busy.creatingAccount && update.v1.toast != null)) {
                    creatingProfile.set(false)
                }
                val reconciledState =
                    stateByPreservingVisibleChatPage(
                        oldState = mutableState.value,
                        nextState = stateByReconcilingPendingNavigation(update.v1),
                    )
                lastRevApplied = update.v1.rev
                IrisDebugLog.d(
                    TAG,
                    "reconcile rev=${reconciledState.rev} screen=${reconciledState.router.defaultScreen} " +
                        "chatList=${reconciledState.chatList.size} hasActiveChat=${reconciledState.currentChat != null} " +
                        "hasToast=${!reconciledState.toast.isNullOrEmpty()}",
                )
                publishState(reconciledState)
                scheduleMobilePushSyncIfNeeded(reconciledState, cachedAccountBundle?.mobilePushAuthNsec)
            }
        }
    }

    private fun dispatchToRust(
        action: AppAction,
        showsToastOnFailure: Boolean = true,
        preservesPendingNavigation: Boolean = false,
    ): Boolean = !blocksRemovedGroupAction(mutableState.value.currentChat, action) &&
        runCatching {
            if (!preservesPendingNavigation && actionClearsPendingNavigation(action)) {
                pendingNavigationOverride = null
            }
            rust.dispatch(action)
        }.fold(
            onSuccess = { true },
            onFailure = { error ->
                val actionName = actionLogName(action)
                logFfiFailure("ffi.dispatch.failed", actionName, error)
                Log.e(TAG, "FFI dispatch failed ($actionName)", error)
                if (showsToastOnFailure) {
                    publishShellToast(DISPATCH_FAILURE_TOAST)
                }
                false
            },
        )

    private fun stateByReconcilingPendingNavigation(nextState: AppState): AppState {
        val pending = pendingNavigationOverride ?: return nextState
        if (pendingNavigationSettled(
                hasAccount = nextState.account != null,
                pendingStack = pending.stack,
                coreStack = nextState.router.screenStack,
                expired = SystemClock.elapsedRealtime() >= pending.expiresAtMs,
            )
        ) {
            pendingNavigationOverride = null
            return nextState
        }
        return stateByApplyingLocalScreenStack(pending.stack, nextState)
    }

    private fun stateByPreservingVisibleChatPage(
        oldState: AppState,
        nextState: AppState,
    ): AppState {
        if (oldState.messageVisibilityRevision != nextState.messageVisibilityRevision) {
            olderChatPageLoads.clear()
            aroundChatPageLoads.clear()
            exhaustedOlderChatPages.clear()
            return nextState
        }
        val oldChat = oldState.currentChat ?: return nextState
        val newChat = nextState.currentChat ?: return nextState
        if (
            oldChat.chatId != newChat.chatId ||
                activeChatId(nextState) != newChat.chatId
        ) {
            return nextState
        }
        val newMessageIds = newChat.messages.mapTo(mutableSetOf()) { it.id }
        if (oldChat.messages.all { it.id in newMessageIds }) {
            return nextState
        }
        return nextState.copy(currentChat = mergeChatSnapshot(oldChat, newChat))
    }

    private fun mergeCurrentChatSnapshot(page: CurrentChatSnapshot) {
        val current = mutableState.value
        if (current.currentChat?.chatId != page.chatId) {
            return
        }
        publishState(current.copy(currentChat = mergeChatSnapshot(current.currentChat, page)))
    }

    private fun mergeChatSnapshot(
        existing: CurrentChatSnapshot?,
        page: CurrentChatSnapshot,
    ): CurrentChatSnapshot {
        if (existing?.chatId != page.chatId) {
            return page
        }
        val messagesById = LinkedHashMap<String, ChatMessageSnapshot>(existing.messages.size + page.messages.size)
        existing.messages.forEach { message -> messagesById[message.id] = message }
        page.messages.forEach { message -> messagesById[message.id] = message }
        val mergedMessages = messagesById.values.sortedWith(::compareChatMessages)
        return page.copy(
            participants =
                if (page.kind == to.iris.chat.rust.ChatKind.GROUP) page.participants
                else page.participants.ifEmpty { existing.participants },
            messages = mergedMessages,
            typingIndicators = page.typingIndicators.ifEmpty { existing.typingIndicators },
            draft = page.draft.ifEmpty { existing.draft },
        )
    }

    private fun activeChatId(state: AppState): String? =
        when (val active = state.router.screenStack.lastOrNull() ?: state.router.defaultScreen) {
            is Screen.Chat -> active.chatId
            else -> null
        }

    private fun stateByApplyingLocalScreenStack(
        stack: List<Screen>,
        baseState: AppState,
    ): AppState {
        val activeScreen = stack.lastOrNull() ?: baseState.router.defaultScreen
        var currentChat = baseState.currentChat
        var groupDetails = baseState.groupDetails
        when (activeScreen) {
            is Screen.Chat -> {
                if (currentChat?.chatId != activeScreen.chatId) {
                    currentChat = runCatching {
                        rust.chatSnapshot(activeScreen.chatId, CHAT_PAGE_SIZE)
                    }.getOrElse { error ->
                        logFfiFailure(
                            category = "ffi.chat_snapshot.failed",
                            detail = activeScreen.chatId,
                            error = error,
                        )
                        null
                    }
                }
                groupDetails = null
            }
            is Screen.GroupDetails -> {
                if (groupDetails?.groupId != activeScreen.groupId) {
                    groupDetails = null
                }
            }
            is Screen.DirectChatInfo -> {
                if (currentChat?.chatId != activeScreen.chatId) {
                    currentChat = runCatching {
                        rust.chatSnapshot(activeScreen.chatId, CHAT_PAGE_SIZE)
                    }.getOrElse { error ->
                        logFfiFailure(
                            category = "ffi.chat_snapshot.failed",
                            detail = activeScreen.chatId,
                            error = error,
                        )
                        null
                    }
                }
                groupDetails = null
            }
            else -> {
                currentChat = null
                groupDetails = null
            }
        }
        return baseState.copy(
            router = Router(baseState.router.defaultScreen, stack),
            currentChat = currentChat,
            groupDetails = groupDetails,
        )
    }

    private fun actionClearsPendingNavigation(action: AppAction): Boolean =
        when (action) {
            is AppAction.OpenChat,
            is AppAction.PushScreen,
            is AppAction.UpdateScreenStack,
            is AppAction.NavigateBack,
            is AppAction.CreateChat,
            is AppAction.CreateGroup,
            is AppAction.CreateGroupWithPicture,
            is AppAction.AcceptInvite,
            is AppAction.Logout,
            is AppAction.RestoreSession,
            is AppAction.RestoreAccountBundle,
            -> true
            else -> false
        }

    private fun publishShellToast(message: String) {
        val current = mutableState.value
        if (current.toast == message) {
            mutableState.value = current.copy(toast = null)
        }
        mutableState.value = mutableState.value.copy(toast = message)
    }

    private fun actionLogName(action: AppAction): String =
        action::class.simpleName
            ?: action::class.java.simpleName.ifEmpty { "unknown" }

    private fun updateLogName(update: AppUpdate): String =
        update::class.simpleName
            ?: update::class.java.simpleName.ifEmpty { "unknown" }

    private fun isFatalJvmError(error: Throwable): Boolean =
        error is VirtualMachineError || error is ThreadDeath

    private sealed interface SecretPersistenceOp {
        val generation: Long

        data class PersistBundle(
            override val generation: Long,
            val bundle: StoredAccountBundle,
        ) : SecretPersistenceOp

        data class PersistPendingLink(
            override val generation: Long,
            val link: StoredPendingDeviceLink,
        ) : SecretPersistenceOp

        data class ClearPendingLink(
            override val generation: Long,
        ) : SecretPersistenceOp
    }

    private sealed interface SecretLoadResult<out T> {
        data class Found<T>(val value: T) : SecretLoadResult<T>
        data object Missing : SecretLoadResult<Nothing>
        data class Unavailable(val error: Throwable) : SecretLoadResult<Nothing>
    }

    private suspend fun processSecretPersistenceOp(op: SecretPersistenceOp) {
        var persistedBundle: StoredAccountBundle? = null
        var persistFailed = false
        secretPersistenceMutex.withLock {
            if (op.generation != rustGeneration.get() || logoutInFlight.get()) {
                return
            }
            when (op) {
                is SecretPersistenceOp.PersistBundle -> {
                    runCatching { persistBundle(op.bundle) }
                        .onSuccess { persistedBundle = op.bundle }
                        .onFailure { error ->
                            persistFailed = true
                            Log.w(TAG, "failed to persist account bundle", error)
                        }
                }
                is SecretPersistenceOp.PersistPendingLink -> {
                    runCatching { persistPendingDeviceLink(op.link) }
                        .onFailure { error ->
                            Log.w(TAG, "failed to persist pending device link", error)
                        }
                }
                is SecretPersistenceOp.ClearPendingLink -> {
                    runCatching { clearPersistedPendingDeviceLink() }
                        .onFailure { error ->
                            Log.w(TAG, "failed to clear pending device link", error)
                        }
                }
            }
        }
        if (persistFailed) {
            publishShellToast("Could not save sign-in credentials on this device.")
        } else if (persistedBundle != null) {
            scheduleMobilePushSyncIfNeeded(
                mutableState.value,
                persistedBundle?.mobilePushAuthNsec,
            )
        }
    }

    private fun isTransientSecretStoreError(error: Throwable): Boolean {
        var current: Throwable? = error
        var depth = 0
        while (current != null && depth < 5) {
            if (current is IOException || current is KeyStoreException || current is ProviderException) {
                return true
            }
            current = current.cause
            depth += 1
        }
        return false
    }

    private suspend fun restoreSessionFromSecureStore() {
        // Native restore only rehydrates secure inputs. Rust rebuilds the authoritative app state.
        IrisDebugLog.d(TAG, "restoreSessionFromSecureStore start")
        val initial = mutableState.value
        if (initial.account == null && !initial.toast.isNullOrEmpty()) {
            deferredSecretStoreRestore = false
            persistedRestoreInFlight = false
            restoreCheckComplete = true
            publishBootstrapNeedsLogin()
            return
        }
        val pendingLinkResult = loadPersistedPendingDeviceLinkResult()
        val secretResult = loadPersistedSecretResult()

        when (pendingLinkResult) {
            is SecretLoadResult.Unavailable -> {
                IrisDebugLog.d(TAG, "restoreSessionFromSecureStore pending link temporarily unavailable", pendingLinkResult.error)
                deferredSecretStoreRestore = true
                persistedRestoreInFlight = false
                mutableBootstrapState.value = AccountBootstrapState.Loading
                return
            }
            is SecretLoadResult.Found -> {
                val pendingLink = pendingLinkResult.value
                val matchingSavedBundle =
                    if (secretResult is SecretLoadResult.Found) {
                        runCatching {
                            StoredAccountBundle.fromJson(
                                secureSecretStore.decrypt(secretResult.value).decodeToString(),
                            )
                        }.getOrNull()
                    } else {
                        null
                    }
                if (matchingSavedBundle != null && matchingSavedBundle.deviceNsec == pendingLink.deviceNsec) {
                    // This pending link already completed and persisted its bundle before a
                    // crash prevented clearing the pending entry; restore the bundle directly.
                    secretPersistenceMutex.withLock {
                        runCatching { clearPersistedPendingDeviceLink() }
                    }
                } else {
                    deferredSecretStoreRestore = false
                    persistedRestoreInFlight = true
                    restoreCheckComplete = true
                    val dispatched =
                        dispatchToRust(
                            AppAction.RestorePendingDeviceLink(
                                deviceNsec = pendingLink.deviceNsec,
                                approvalBootstrapJson = pendingLink.approvalBootstrapJson,
                            ),
                            showsToastOnFailure = false,
                        )
                    if (!dispatched) {
                        persistedRestoreInFlight = false
                        publishBootstrapNeedsLogin()
                    }
                    return
                }
            }
            SecretLoadResult.Missing -> Unit
        }

        val encrypted =
            when (secretResult) {
                is SecretLoadResult.Unavailable -> {
                    IrisDebugLog.d(TAG, "restoreSessionFromSecureStore secret store temporarily unavailable", secretResult.error)
                    deferredSecretStoreRestore = true
                    persistedRestoreInFlight = false
                    mutableBootstrapState.value = AccountBootstrapState.Loading
                    return
                }
                SecretLoadResult.Missing -> {
                    IrisDebugLog.d(TAG, "restoreSessionFromSecureStore no persisted secret")
                    deferredSecretStoreRestore = false
                    restoreCheckComplete = true
                    publishBootstrapNeedsLogin()
                    return
                }
                is SecretLoadResult.Found -> secretResult.value
            }

        val decrypted =
            try {
                secureSecretStore.decrypt(encrypted).decodeToString()
            } catch (error: Throwable) {
                if (isFatalJvmError(error)) {
                    throw error
                }
                if (isTransientSecretStoreError(error)) {
                    IrisDebugLog.d(TAG, "restoreSessionFromSecureStore transient decrypt error", error)
                    deferredSecretStoreRestore = true
                    persistedRestoreInFlight = false
                    mutableBootstrapState.value = AccountBootstrapState.Loading
                    return
                }
                IrisDebugLog.d(TAG, "restoreSessionFromSecureStore permanent decrypt failure", error)
                null
            }
        if (decrypted.isNullOrBlank()) {
            IrisDebugLog.d(TAG, "restoreSessionFromSecureStore decrypt failed or blank")
            deferredSecretStoreRestore = false
            restoreCheckComplete = true
            publishBootstrapNeedsLogin()
            return
        }

        deferredSecretStoreRestore = false
        val bundle = StoredAccountBundle.fromJson(decrypted)
        persistedRestoreInFlight = true
        restoreCheckComplete = true
        if (bundle != null) {
            cachedAccountBundle = bundle
            IrisDebugLog.d(TAG, "restoreSessionFromSecureStore dispatch bundle restore")
            val dispatched =
                dispatchToRust(
                    AppAction.RestoreAccountBundle(
                        ownerNsec = bundle.ownerNsec,
                        ownerPubkeyHex = bundle.ownerPubkeyHex,
                        deviceNsec = bundle.deviceNsec,
                    ),
                    showsToastOnFailure = false,
                )
            if (!dispatched) {
                persistedRestoreInFlight = false
                publishBootstrapNeedsLogin()
            }
        } else {
            IrisDebugLog.d(TAG, "restoreSessionFromSecureStore dispatch direct restore")
            val dispatched =
                dispatchToRust(AppAction.RestoreSession(decrypted), showsToastOnFailure = false)
            if (!dispatched) {
                persistedRestoreInFlight = false
                publishBootstrapNeedsLogin()
            }
        }
    }

    private fun bindRust(client: RustAppClient): AppState {
        rust = client
        val generation = rustGeneration.incrementAndGet()
        client.setBackgroundMode(!appInForeground)
        val initial = client.state()
        lastRevApplied = initial.rev
        runCatching {
            client.listenForUpdates(UpdateBridge(generation))
        }.onFailure { error ->
            logFfiFailure("ffi.listen_updates.failed", "generation=$generation", error)
        }
        return initial
    }

    /**
     * Decrypt an incoming FCM push payload against the persisted ratchet
     * state. Returns a resolution with the chat name as the title and
     * the decrypted plaintext as the body. Group notifications use the
     * group name as title and prefix the body with the sender name. If
     * we don't have the secrets yet (logged
     * out, restore in flight) or anything else fails, falls back to the
     * generic resolver so the user still gets *some* notification.
     *
     * Safe to call from the FCM service. Internally this loads the
     * encrypted bundle from the same DataStore + Android Keystore the
     * main process uses, so it works whether the app is alive,
     * background, or just been woken from killed by FCM.
     */
    suspend fun resolveCallPush(payloadJson: String): to.iris.chat.rust.CallSnapshot? {
        val bundle = loadPersistedBundle() ?: return null
        return to.iris.chat.rust.resolveCallPushInvite(rustDataDir, bundle.deviceNsec, payloadJson)
    }

    fun ingestCallPush(payloadJson: String) {
        dispatchToRust(AppAction.IngestMobilePushPayload(payloadJson), showsToastOnFailure = false)
    }

    suspend fun decryptOrResolveNotificationPayload(
        payloadJson: String,
    ): to.iris.chat.rust.MobilePushNotificationResolution = resolveNotificationWithOwner(payloadJson).first

    suspend fun resolveNotificationWithOwner(
        payloadJson: String,
    ): Pair<to.iris.chat.rust.MobilePushNotificationResolution, String?> {
        dispatchToRust(AppAction.IngestMobilePushPayload(payloadJson), showsToastOnFailure = false)
        val bundle = loadPersistedBundle()
        if (bundle == null) {
            return to.iris.chat.rust.resolveMobilePushNotificationPayload(payloadJson) to null
        }
        return to.iris.chat.rust.decryptMobilePushNotificationPayload(
            dataDir = rustDataDir,
            ownerPubkeyHex = bundle.ownerPubkeyHex,
            deviceNsec = bundle.deviceNsec,
            rawPayloadJson = payloadJson,
        ) to bundle.ownerPubkeyHex
    }

    fun shouldSuppressNotificationForActiveChat(
        resolution: to.iris.chat.rust.MobilePushNotificationResolution,
    ): Boolean {
        if (!appInForeground || !resolution.shouldShow) {
            return false
        }
        val snapshot = mutableState.value
        val activeChatIds = activeNotificationChatIds(snapshot.currentChat, snapshot.router)
        if (activeChatIds.isEmpty()) {
            return false
        }

        val payload = runCatching { JSONObject(resolution.payloadJson) }.getOrNull()
            ?: return false
        return pushNotificationChatCandidates(payload).any { candidate ->
            activeChatIds.any { activeChatId ->
                notificationChatIdMatches(activeChatId, candidate)
            }
        }
    }

    private suspend fun persistBundle(bundle: StoredAccountBundle) {
        val encrypted = secureSecretStore.encrypt(bundle.toJson().encodeToByteArray())
        dataStore.edit { preferences ->
            preferences[SECRET_CIPHERTEXT] = encrypted.cipherText.toBase64()
            preferences[SECRET_IV] = encrypted.iv.toBase64()
            preferences.remove(PENDING_LINK_CIPHERTEXT)
            preferences.remove(PENDING_LINK_IV)
        }
        cachedAccountBundle = bundle
    }

    private suspend fun persistPendingDeviceLink(link: StoredPendingDeviceLink) {
        val encrypted = secureSecretStore.encrypt(link.toJson().encodeToByteArray())
        dataStore.edit { preferences ->
            preferences[PENDING_LINK_CIPHERTEXT] = encrypted.cipherText.toBase64()
            preferences[PENDING_LINK_IV] = encrypted.iv.toBase64()
        }
    }

    private suspend fun loadPersistedPendingDeviceLinkResult(): SecretLoadResult<StoredPendingDeviceLink> {
        val preferences =
            try {
                dataStore.data.first()
            } catch (error: IOException) {
                return SecretLoadResult.Unavailable(error)
            }
        val cipherText = preferences[PENDING_LINK_CIPHERTEXT] ?: return SecretLoadResult.Missing
        val iv = preferences[PENDING_LINK_IV] ?: return SecretLoadResult.Missing
        val encrypted =
            runCatching { EncryptedSecret(cipherText.fromBase64(), iv.fromBase64()) }
                .getOrNull() ?: return SecretLoadResult.Missing
        val decrypted =
            try {
                secureSecretStore.decrypt(encrypted).decodeToString()
            } catch (error: Throwable) {
                if (isFatalJvmError(error)) {
                    throw error
                }
                if (isTransientSecretStoreError(error)) {
                    return SecretLoadResult.Unavailable(error)
                }
                return SecretLoadResult.Missing
            }
        val link = StoredPendingDeviceLink.fromJson(decrypted) ?: return SecretLoadResult.Missing
        return SecretLoadResult.Found(link)
    }

    private suspend fun clearPersistedPendingDeviceLink() {
        dataStore.edit { preferences ->
            preferences.remove(PENDING_LINK_CIPHERTEXT)
            preferences.remove(PENDING_LINK_IV)
        }
    }

    private suspend fun loadPersistedBundle(): StoredAccountBundle? {
        val encrypted =
            when (val result = loadPersistedSecretResult()) {
                is SecretLoadResult.Found -> result.value
                SecretLoadResult.Missing, is SecretLoadResult.Unavailable -> return null
            }
        val decrypted = runCatching { secureSecretStore.decrypt(encrypted).decodeToString() }.getOrNull()
            ?: return null
        return StoredAccountBundle.fromJson(decrypted)
    }

    private suspend fun loadPersistedSecretResult(): SecretLoadResult<EncryptedSecret> {
        val preferences =
            try {
                dataStore.data.first()
            } catch (error: IOException) {
                return SecretLoadResult.Unavailable(error)
            }

        val cipherText = preferences[SECRET_CIPHERTEXT] ?: return SecretLoadResult.Missing
        val iv = preferences[SECRET_IV] ?: return SecretLoadResult.Missing
        val decoded =
            runCatching {
                EncryptedSecret(
                    cipherText = cipherText.fromBase64(),
                    iv = iv.fromBase64(),
                )
            }.getOrNull() ?: return SecretLoadResult.Missing
        return SecretLoadResult.Found(decoded)
    }

    private suspend fun loadPersistedSecret(): EncryptedSecret? =
        (loadPersistedSecretResult() as? SecretLoadResult.Found)?.value

    private suspend fun clearPersistedSecret() {
        dataStore.edit { preferences ->
            preferences.remove(SECRET_CIPHERTEXT)
            preferences.remove(SECRET_IV)
            preferences.remove(PENDING_LINK_CIPHERTEXT)
            preferences.remove(PENDING_LINK_IV)
        }
        cachedAccountBundle = null
        lastMobilePushSyncInput = null
    }

    private suspend fun clearNativeSecretsBeforeReset(showToast: Boolean = true): Boolean =
        secretPersistenceMutex.withLock {
            val keyCleared =
                runCatching { secureSecretStore.clear() }
                    .onFailure { error -> Log.w(TAG, "failed to clear Android secure key", error) }
                    .getOrDefault(false)
            if (!keyCleared) {
                if (showToast) {
                    publishShellToast("Could not clear secret key.")
                }
                return@withLock false
            }

            val persistedCleared =
                runCatching { clearPersistedSecret() }
                    .onFailure { error -> Log.w(TAG, "failed to clear stored account bundle", error) }
                    .isSuccess
            val persistedSecretGone =
                runCatching { loadPersistedSecret() == null }
                    .onFailure { error -> Log.w(TAG, "failed to verify stored account bundle clear", error) }
                    .getOrDefault(false)
            if (!persistedCleared || !persistedSecretGone) {
                if (showToast) {
                    publishShellToast("Could not clear secret key.")
                }
                return@withLock false
            }
            true
        }

    private fun scheduleMobilePushSyncIfNeeded(
        state: AppState,
        ownerNsec: String?,
    ) {
        if (!googlePushAvailable) return
        val input = mobilePushSyncInput(state, ownerNsec)
        if (input.ownerPubkeyHex == null) {
            lastMobilePushSyncInput = null
            mobilePushRetryInput = null
            mobilePushRetryAttempt = 0
            return
        }
        if (input != mobilePushRetryInput) {
            mobilePushRetryInput = input
            mobilePushRetryAttempt = 0
        }
        if (input == lastMobilePushSyncInput) {
            return
        }
        lastMobilePushSyncInput = input
        applicationScope.launch(ioDispatcher) {
            val messagesSynced = mobilePushRuntime.sync(state, ownerNsec)
            val callsSynced = callPushRuntime.sync(state, ownerNsec)
            if (messagesSynced && callsSynced) {
                if (mobilePushRetryInput == input) {
                    mobilePushRetryAttempt = 0
                }
            } else if (lastMobilePushSyncInput == input) {
                val retryDelay =
                    minOf(
                        MOBILE_PUSH_MAX_RETRY_DELAY_MS,
                        MOBILE_PUSH_INITIAL_RETRY_DELAY_MS shl mobilePushRetryAttempt.coerceAtMost(4),
                    )
                mobilePushRetryAttempt += 1
                delay(retryDelay)
                if (lastMobilePushSyncInput == input) {
                    lastMobilePushSyncInput = null
                    scheduleMobilePushSyncIfNeeded(mutableState.value, cachedAccountBundle?.mobilePushAuthNsec)
                }
            }
        }
    }

    fun refreshMobilePushSubscription() {
        mobilePushRuntime.invalidate()
        callPushRuntime.invalidate()
        lastMobilePushSyncInput = null
        mobilePushRetryInput = null
        mobilePushRetryAttempt = 0
        scheduleMobilePushSyncIfNeeded(mutableState.value, cachedAccountBundle?.mobilePushAuthNsec)
    }

    private fun replaceRustCoreAfterReset(
        completionNotice: String? = null,
        previousRust: RustAppClient = rust,
    ) {
        pendingChatLink.clear()
        signer.cancel()
        previousRust.shutdown()
        clearDeliveredNotifications(appContext)
        AccountImageSession.clear()
        wipeAppStorage(appContext)
        pendingNavigationOverride = null
        lastSyncedDeviceLabelsKey = null
        deferredSecretStoreRestore = false
        persistedRestoreInFlight = false
        val initial = bindRust(createRustApp())
        restoreCheckComplete = true
        publishState(
            if (initial.account == null && completionNotice != null) {
                initial.copy(toast = completionNotice)
            } else {
                initial
            },
        )
    }

    private fun downloadedAttachmentDirectory(): File =
        File(appContext.cacheDir, "attachments/downloaded").apply { mkdirs() }

    private fun downloadedAttachmentFile(attachment: MessageAttachmentSnapshot): File =
        File(downloadedAttachmentDirectory(), attachmentCacheName(attachment.nhash, attachment.filename))

    private fun pictureCacheFile(nhash: String): File =
        File(downloadedAttachmentDirectory(), "picture-${safeAttachmentCacheComponent(nhash)}")

    private fun cachedDownloadedAttachment(attachment: MessageAttachmentSnapshot): ByteArray? {
        val file = downloadedAttachmentFile(attachment)
        if (!file.isFile) {
            return null
        }
        file.setLastModified(System.currentTimeMillis())
        return runCatching { file.readBytes() }.getOrNull()
    }

    private fun cacheDownloadedAttachment(
        attachment: MessageAttachmentSnapshot,
        data: ByteArray,
    ) {
        val file = downloadedAttachmentFile(attachment)
        runCatching {
            file.writeBytes(data)
            pruneDownloadedAttachmentCache(protectedFile = file)
        }.onFailure { error ->
            Log.w(TAG, "failed to cache attachment", error)
        }
    }

    private fun pruneDownloadedAttachmentCache(protectedFile: File) {
        val files =
            downloadedAttachmentDirectory()
                .listFiles()
                ?.filter { it.isFile }
                ?: return
        var totalSize = files.sumOf { it.length() }
        if (totalSize <= DOWNLOADED_ATTACHMENT_CACHE_LIMIT_BYTES) {
            return
        }

        val protectedPath = protectedFile.canonicalPath
        files
            .sortedBy { it.lastModified() }
            .forEach { file ->
                if (totalSize <= DOWNLOADED_ATTACHMENT_CACHE_LIMIT_BYTES || file.canonicalPath == protectedPath) {
                    return@forEach
                }
                val size = file.length()
                if (file.delete()) {
                    totalSize -= size
                }
            }
    }

    private fun syncCurrentDeviceLabelsIfNeeded(snapshot: AppState) {
        val currentDevice = snapshot.deviceRoster?.devices?.firstOrNull { it.isCurrentDevice }
        val deviceLabel =
            currentDevice?.deviceLabel?.trim()?.takeIf {
                it.isNotEmpty() && it.lowercase() !in setOf("linked device", "this device", "unnamed device")
            } ?: currentPlatformDeviceLabel()
        val clientLabel = "Iris Chat Android"
        val key = "$deviceLabel\u001F$clientLabel"
        if (key == lastSyncedDeviceLabelsKey) {
            return
        }
        lastSyncedDeviceLabelsKey = key
        if (
            !dispatchToRust(
                AppAction.SetCurrentDeviceLabels(deviceLabel, clientLabel),
                showsToastOnFailure = false,
            )
        ) {
            lastSyncedDeviceLabelsKey = null
        }
    }

    private fun currentPlatformDeviceLabel(): String {
        val configuredName =
            runCatching {
                Settings.Global.getString(appContext.contentResolver, Settings.Global.DEVICE_NAME)
            }.getOrNull()?.trim().orEmpty()
        val manufacturer = Build.MANUFACTURER.cleanDeviceLabelPart()
        val model = Build.MODEL.cleanDeviceLabelPart()
        val hardware =
            when {
                model.isEmpty() -> manufacturer
                manufacturer.isEmpty() -> model
                model.lowercase(Locale.ROOT).startsWith(manufacturer.lowercase(Locale.ROOT)) -> model
                else -> "$manufacturer $model"
            }
        return listOfNotNull(
            configuredName.ifEmpty { null },
            hardware.ifEmpty { null },
            "Android ${Build.VERSION.RELEASE}".trim(),
        ).distinctBy { it.lowercase(Locale.ROOT) }.joinToString(" - ")
    }

    private fun String.cleanDeviceLabelPart(): String =
        trim().replace(Regex("\\s+"), " ")

    private fun syncFipsBleEnabled(snapshot: AppState) {
        rust.setFipsBleEnabled(
            shouldEnableFipsBle(
                sdkInt = Build.VERSION.SDK_INT,
                hasAccount = snapshot.account != null,
                nearbyEnabled = snapshot.preferences.nearbyEnabled,
                nearbyBluetoothEnabled = snapshot.preferences.nearbyBluetoothEnabled,
                hasBluetoothPermission = hasBluetoothPermission(appContext),
            ),
            nearbyLanEnabled = snapshot.preferences.nearbyLanEnabled,
        )
    }

    private fun publishState(snapshot: AppState) {
        signer.onAppState(snapshot)
        IrisDebugLog.enabled = snapshot.preferences.debugLoggingEnabled
        syncFipsBleEnabled(snapshot)
        mutableState.value = snapshot
        if (snapshot.account != null && googlePushAvailable) readNotificationCleanup.schedule {
            (cachedAccountBundle ?: loadPersistedBundle())?.let { bundle ->
                to.iris.chat.push.MobilePushNotifier.dismissRead(appContext, rustDataDir, bundle.ownerPubkeyHex, bundle.deviceNsec)
            }
        }
        if (
            snapshot.account?.authorizationState == DeviceAuthorizationState.REVOKED &&
            !logoutInFlight.get()
        ) {
            logout(completionNotice = "This device was removed. You’ve been logged out.")
            return
        }
        syncCurrentDeviceLabelsIfNeeded(snapshot)
        if (!logoutInFlight.get()) pendingChatLink.takeWhenAuthorized(snapshot.account?.authorizationState, snapshot.account?.publicKeyHex)?.let(::dispatch)
        if (!restoreCheckComplete) {
            mutableBootstrapState.value = AccountBootstrapState.Loading
            return
        }
        val account = snapshot.account
        if (persistedRestoreInFlight) {
            if (snapshot.isAwaitingRestoreResult()) {
                mutableBootstrapState.value = AccountBootstrapState.Loading
                return
            }
            persistedRestoreInFlight = false
        }
        mutableBootstrapState.value =
            when {
                account != null ->
                    AccountBootstrapState.LoggedIn(
                        AccountState(
                            publicKeyHex = account.publicKeyHex,
                            npub = account.npub,
                        ),
                    )
                snapshot.busy.restoringSession && snapshot.router.screenStack.lastOrNull() != Screen.RemoteSigner -> AccountBootstrapState.Loading
                else -> AccountBootstrapState.NeedsLogin
            }
        routePendingShareShortcut()
    }

    private fun publishBootstrapNeedsLogin() {
        restoreCheckComplete = true
        IrisDebugLog.d(TAG, "bootstrap needs login")
        mutableBootstrapState.value = AccountBootstrapState.NeedsLogin
    }

    private fun logFfiFailure(
        category: String,
        detail: String,
        error: Throwable,
    ) {
        val errorDetail =
            buildString {
                if (detail.isNotBlank()) {
                    append(detail)
                    append(": ")
                }
                append(error::class.java.simpleName)
                error.message?.takeIf { it.isNotBlank() }?.let { message ->
                    append(": ")
                    append(message)
                }
            }
        appendClientDebugLog(category, errorDetail)
        IrisDebugLog.d(TAG, "$category $detail", error)
    }

    private fun appendClientDebugLog(category: String, detail: String) {
        val entry =
            ClientDebugLogEntry(
                timestampSecs = currentTimeSeconds(),
                category = category,
                detail = detail.take(MAX_CLIENT_DEBUG_LOG_DETAIL_CHARS),
            )
        synchronized(clientDebugLog) {
            clientDebugLog.add(entry)
            while (clientDebugLog.size > MAX_CLIENT_DEBUG_LOG_ENTRIES) {
                clientDebugLog.removeAt(0)
            }
        }
    }

    private fun snapshotClientDebugLog(): List<ClientDebugLogEntry> =
        synchronized(clientDebugLog) {
            clientDebugLog.toList()
        }

    private fun supportBundleJsonWithClientLog(
        rustJson: String,
        clientLog: List<ClientDebugLogEntry>,
    ): String {
        if (clientLog.isEmpty()) {
            return rustJson
        }
        return runCatching {
            val root = JSONObject(rustJson.ifBlank { "{}" })
            val array = JSONArray()
            clientLog.forEach { array.put(it.toJsonObject()) }
            root.put("client_log", array)
            root.toString(2)
        }.getOrDefault(rustJson)
    }

    private fun ByteArray.toBase64(): String = Base64.encodeToString(this, Base64.NO_WRAP)

    private fun String.fromBase64(): ByteArray = Base64.decode(this, Base64.NO_WRAP)

    private companion object {
        const val TAG = "NdrDebug"
        const val DATASTORE_NAME = "iris_chat_secure_store.preferences_pb"
        const val DISPATCH_FAILURE_TOAST = "Action failed. Copy support bundle in Settings."
        const val NAVIGATION_OVERRIDE_TTL_MS = 10_000L
        const val MOBILE_PUSH_INITIAL_RETRY_DELAY_MS = 5_000L
        const val MOBILE_PUSH_MAX_RETRY_DELAY_MS = 60_000L
        const val LOGOUT_PUSH_UNREGISTER_TIMEOUT_MS = 3_000L
        const val CHAT_PAGE_SIZE = 80u
        const val CHAT_AROUND_BEFORE_LIMIT = 40u
        const val CHAT_AROUND_AFTER_LIMIT = 40u
        const val DOWNLOADED_ATTACHMENT_CACHE_LIMIT_BYTES = 128L * 1024L * 1024L
        const val MAX_CLIENT_DEBUG_LOG_ENTRIES = 50
        const val MAX_CLIENT_DEBUG_LOG_DETAIL_CHARS = 1_000
        val SECRET_CIPHERTEXT = stringPreferencesKey("secret_ciphertext")
        val SECRET_IV = stringPreferencesKey("secret_iv")
        val PENDING_LINK_CIPHERTEXT = stringPreferencesKey("pending_link_ciphertext")
        val PENDING_LINK_IV = stringPreferencesKey("pending_link_iv")

        fun attachmentCacheName(
            nhash: String,
            filename: String,
        ): String = to.iris.chat.ui.screens.boundedAttachmentCacheName(nhash, filename)

        fun safeAttachmentCacheComponent(value: String): String =
            to.iris.chat.ui.screens.safeAttachmentCacheComponent(value)

        fun appVersion(context: Context): String =
            runCatching {
                context.packageManager.getPackageInfo(context.packageName, 0).versionName
            }.getOrNull()
                ?: "0.1.0"

        fun currentTimeSeconds(): Long =
            System.currentTimeMillis() / 1_000L
    }

    private fun createRustApp(): RustAppClient =
        rustFactory?.invoke(rustDataDir, appVersion(appContext))
            ?: LiveRustAppClient(
                context = appContext,
                dataDir = rustDataDir,
                appVersion = appVersion(appContext),
            )

    private inner class UpdateBridge(
        private val generation: Long,
    ) : AppReconciler {
        override fun reconcile(update: AppUpdate) {
            if (generation != rustGeneration.get()) {
                return
            }
            try {
                applyUpdate(update, generation)
            } catch (error: Throwable) {
                if (isFatalJvmError(error)) {
                    throw error
                }
                val updateName = updateLogName(update)
                logFfiFailure("ffi.update_callback.failed", updateName, error)
                Log.e(TAG, "FFI update callback failed ($updateName)", error)
                publishShellToast(DISPATCH_FAILURE_TOAST)
            }
        }
    }
}

internal fun shouldEnableFipsBle(
    sdkInt: Int,
    hasAccount: Boolean,
    nearbyEnabled: Boolean,
    nearbyBluetoothEnabled: Boolean,
    hasBluetoothPermission: Boolean,
): Boolean =
    sdkInt >= Build.VERSION_CODES.Q &&
        hasAccount &&
        nearbyEnabled &&
        nearbyBluetoothEnabled &&
        hasBluetoothPermission
