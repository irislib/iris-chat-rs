package to.iris.chat.core

import android.content.Context
import android.graphics.Bitmap
import to.iris.chat.ui.components.IrisAvatarBitmapCache
import to.iris.chat.ui.screens.SelectedImageThumbnailCache
import to.iris.chat.ui.screens.ChatAttachmentPreviewBitmapCache
import to.iris.chat.ui.components.NhashImageDataCache
import android.content.ContextWrapper
import java.io.File
import android.os.SystemClock
import android.util.Base64
import androidx.datastore.core.DataStore
import androidx.datastore.preferences.core.PreferenceDataStoreFactory
import androidx.datastore.preferences.core.emptyPreferences
import androidx.datastore.preferences.core.edit
import androidx.datastore.preferences.core.Preferences
import androidx.datastore.preferences.core.stringPreferencesKey
import androidx.datastore.preferences.preferencesDataStoreFile
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import java.io.IOException
import java.util.UUID
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.catch
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import to.iris.chat.account.AccountBootstrapState
import to.iris.chat.account.EncryptedSecret
import to.iris.chat.account.SecureSecretStore
import to.iris.chat.account.StoredAccountBundle
import to.iris.chat.account.StoredPendingDeviceLink
import to.iris.chat.rust.AccountSnapshot
import to.iris.chat.rust.AppAction
import to.iris.chat.rust.AppState
import to.iris.chat.rust.AppUpdate
import to.iris.chat.rust.BusyState
import to.iris.chat.rust.ChatKind
import to.iris.chat.rust.ChatMessageKind
import to.iris.chat.rust.ChatMessageSnapshot
import to.iris.chat.rust.CurrentChatSnapshot
import to.iris.chat.rust.DeviceAuthorizationState
import to.iris.chat.rust.DeliveryState
import to.iris.chat.rust.MessageDeliveryTraceSnapshot
import to.iris.chat.rust.MobilePushNotificationResolution
import to.iris.chat.rust.MobilePushSyncSnapshot
import to.iris.chat.rust.PreferencesSnapshot
import to.iris.chat.rust.Router
import to.iris.chat.rust.Screen
import to.iris.chat.rust.buildLargeTestAppState

@RunWith(AndroidJUnit4::class)
class AppManagerContractTest {
    private lateinit var appContext: Context
    private lateinit var storageRoot: File
    private lateinit var applicationScope: CoroutineScope
    private lateinit var secureSecretStore: RecordingSecureSecretStore
    private lateinit var rustFactory: RecordingRustFactory
    private lateinit var dataStoreName: String
    private lateinit var sharedDataStore: DataStore<Preferences>
    private var manager: AppManager? = null
    private var notificationClearCount = 0

    @Before
    fun setUp() {
        val base = InstrumentationRegistry.getInstrumentation().targetContext.applicationContext
        storageRoot = File(base.cacheDir, "manager-contract-${UUID.randomUUID()}").apply { mkdirs() }
        appContext = object : ContextWrapper(base) {
            private fun directory(name: String) = File(storageRoot, name).apply { mkdirs() }
            override fun getApplicationContext(): Context = this
            override fun getFilesDir() = directory("files")
            override fun getNoBackupFilesDir() = directory("no-backup")
            override fun getCacheDir() = directory("cache")
            override fun getExternalFilesDirs(type: String?) = arrayOf(directory("external-files"))
            override fun getExternalCacheDirs() = arrayOf(directory("external-cache"))
        }
        applicationScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
        notificationClearCount = 0
        secureSecretStore = RecordingSecureSecretStore()
        rustFactory = RecordingRustFactory()
        dataStoreName = "app-manager-contract-${UUID.randomUUID()}.preferences_pb"
        sharedDataStore =
            PreferenceDataStoreFactory.create(
                scope = applicationScope,
                produceFile = { appContext.preferencesDataStoreFile(dataStoreName) },
            )
    }

    @After
    fun tearDown() {
        manager?.resetForUiTestsBlocking()
        manager = null
        applicationScope.cancel()
        runCatching { appContext.preferencesDataStoreFile(dataStoreName).delete() }
        storageRoot.deleteRecursively()
    }

    @Test
    fun link_device_preserves_the_history_choice_and_trims_input() {
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        for (includeMessageHistory in listOf(true, false)) {
            appManager.addAuthorizedDevice("  device-link-code  ", includeMessageHistory)
            assertEquals(
                AppAction.AddAuthorizedDeviceWithHistory("device-link-code", includeMessageHistory),
                rust.dispatchedActions.filterIsInstance<AppAction.AddAuthorizedDeviceWithHistory>().last(),
            )
        }
        appManager.addAuthorizedDevice("  ", includeMessageHistory = true)
        assertEquals(2, rust.dispatchedActions.filterIsInstance<AppAction.AddAuthorizedDeviceWithHistory>().size)
        assertTrue(rust.dispatchedActions.none { it is AppAction.AddAuthorizedDevice })
    }

    @Test
    fun forward_marks_the_sent_body_for_each_recipient_and_leaves_normal_messages_alone() {
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        appManager.startForward("Bring a picnic blanket.")
        assertTrue(appManager.pendingShare.value!!.isForward)
        assertEquals("Forwarded:\n\nBring a picnic blanket.", appManager.pendingShare.value!!.text)
        appManager.sendPendingShareToChats(listOf("recipient-one", "recipient-two"))
        val sends = rust.dispatchedActions.filterIsInstance<AppAction.SendMessage>()
        assertEquals(listOf("recipient-one", "recipient-two"), sends.map { it.chatId })
        assertTrue(sends.all { it.text == "Forwarded:\n\nBring a picnic blanket." })
        assertNull(appManager.pendingShare.value)
        appManager.sendText("recipient-one", "My own message")
        assertEquals("My own message", rust.dispatchedActions.filterIsInstance<AppAction.SendMessage>().last().text)
    }

    @Test
    fun startup_without_stored_credentials_settles_to_needs_login() {
        val appManager = createManager()

        waitFor("bootstrap settles without credentials") {
            appManager.bootstrapState.value is AccountBootstrapState.NeedsLogin
        }

        val labels =
            rustFactory.instances.single().dispatchedActions
                .filterIsInstance<AppAction.SetCurrentDeviceLabels>()
                .single()
        assertTrue(labels.deviceLabel.isNotBlank())
        assertTrue(labels.clientLabel.isNotBlank())
    }

    @Test
    fun foreground_dispatches_relay_refresh_action() {
        val appManager = createManager()
        val rust = rustFactory.instances.single()

        appManager.appForegrounded()

        assertTrue(rust.dispatchedActions.contains(AppAction.AppForegrounded))
    }

    @Test
    fun background_flushes_rust_core_before_process_can_be_stopped() {
        val appManager = createManager()
        val rust = rustFactory.instances.single()

        appManager.appBackgrounded()

        assertEquals(1, rust.prepareForSuspendCount)
        assertTrue(rust.dispatchedActions.contains(AppAction.AppBackgrounded))
    }

    @Test
    fun background_receiver_keeps_transport_until_service_stops() {
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        appManager.appForegrounded()
        appManager.setBackgroundReceiving(true)
        appManager.appBackgrounded()
        assertEquals(0, rust.prepareForSuspendCount)
        assertTrue(rust.dispatchedActions.contains(AppAction.AppBackgrounded))
        appManager.setBackgroundReceiving(false)
        assertEquals(1, rust.prepareForSuspendCount)
    }

    @Test
    fun service_restart_resumes_network_without_making_the_chat_visible() {
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        appManager.setBackgroundReceiving(true)
        assertEquals(listOf(AppAction.AppForegrounded, AppAction.AppBackgrounded),
            rust.dispatchedActions.filter { it == AppAction.AppForegrounded || it == AppAction.AppBackgrounded })
        assertFalse(appManager.appForegrounded.value)
    }

    @Test
    fun stale_composition_cannot_mark_background_messages_seen() {
        val appManager = createManager()
        appManager.appForegrounded()
        assertTrue(appManager.canMarkActiveChatSeen())
        val foregroundActivityTime = appManager.lastUserActivityAtSecs.value
        appManager.setBackgroundReceiving(true)
        appManager.appBackgrounded()
        assertFalse(appManager.canMarkActiveChatSeen(true, foregroundActivityTime))
    }

    @Test
    fun followed_people_search_contract_uses_rust_rows_and_create_chat_action() = runBlocking {
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        val global = appManager.search("needle")
        assertEquals(11, global.people.size)
        assertTrue(global.people.first().displayLabel.contains("Needle"))
        val person = global.people.first()
        appManager.dispatch(AppAction.CreateChat(person.ownerPubkeyHex))
        assertTrue(rust.dispatchedActions.contains(AppAction.CreateChat(person.ownerPubkeyHex)))
        assertTrue(appManager.search("needle", "chat-1").people.isEmpty())
    }

    @Test
    fun active_chat_notification_suppression_matches_direct_sender() {
        rustFactory.initialStates += makeLargeFixtureState(
            currentChat = makeCurrentChat(chatId = "ABCDEF", kind = ChatKind.DIRECT),
        )
        val appManager = createManager()
        appManager.appForegrounded()

        val resolution =
            MobilePushNotificationResolution(
                shouldShow = true,
                title = "Alice",
                body = "hello",
                payloadJson = """{"sender_pubkey":"abcdef"}""",
            )

        assertTrue(appManager.shouldSuppressNotificationForActiveChat(resolution))
    }

    @Test
    fun active_chat_notification_suppression_matches_group_payload_id() {
        rustFactory.initialStates += makeLargeFixtureState(
            currentChat = makeCurrentChat(
                chatId = "group:Group-123",
                kind = ChatKind.GROUP,
                groupId = "Group-123",
            ),
        )
        val appManager = createManager()
        appManager.appForegrounded()

        val resolution =
            MobilePushNotificationResolution(
                shouldShow = true,
                title = "Group",
                body = "hello",
                payloadJson = """{"group_id":"group-123"}""",
            )

        assertTrue(appManager.shouldSuppressNotificationForActiveChat(resolution))
    }

    @Test
    fun create_group_allows_empty_member_list() {
        val appManager = createManager()
        val rust = rustFactory.instances.single()

        appManager.createGroup("  Notes  ", emptyList())

        val action = rust.dispatchedActions.filterIsInstance<AppAction.CreateGroup>().single()
        assertEquals("Notes", action.name)
        assertEquals(emptyList<String>(), action.memberInputs)
    }

    @Test
    fun dispatch_failure_shows_diagnostic_toast_instead_of_throwing() {
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        rust.dispatchError = IllegalStateException("ffi failed")

        appManager.dispatch(AppAction.PushScreen(Screen.NewChat))

        assertEquals("Action failed. Copy support bundle in Settings.", appManager.state.value.toast)
        assertFalse(rust.dispatchedActions.any { it is AppAction.PushScreen })
    }

    @Test
    fun restore_from_stored_bundle_dispatches_restore_account_bundle() {
        persistStoredSecret(
            StoredAccountBundle(
                ownerNsec = "nsec1owner",
                ownerPubkeyHex = "owner-hex",
                deviceNsec = "nsec1device",
            ).toJson(),
        )

        val appManager = createManager()
        val firstRust = rustFactory.instances.single()

        waitFor("restore account bundle dispatch") {
            firstRust.dispatchedActions.any { it is AppAction.RestoreAccountBundle }
        }

        val action =
            firstRust.dispatchedActions.filterIsInstance<AppAction.RestoreAccountBundle>().single()
        assertEquals("nsec1owner", action.ownerNsec)
        assertEquals("owner-hex", action.ownerPubkeyHex)
        assertEquals("nsec1device", action.deviceNsec)
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.Loading)

        firstRust.emit(AppUpdate.FullState(makeLoggedInState(rev = 1u)))
        waitFor("bootstrap settles after restored account") {
            appManager.bootstrapState.value is AccountBootstrapState.LoggedIn
        }
    }

    @Test
    fun queued_unrelated_state_does_not_finish_pending_account_restore() {
        persistStoredSecret(StoredAccountBundle("nsec1owner", "owner-hex", "nsec1device").toJson())
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        waitFor("restore dispatched") { rust.dispatchedActions.any { it is AppAction.RestoreAccountBundle } }

        rust.emit(AppUpdate.FullState(makeAppState(rev = 1u)))
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.Loading)
        rust.emit(AppUpdate.FullState(makeLoggedInState(rev = 2u)))
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.LoggedIn)
    }

    @Test
    fun failed_account_restore_finishes_loading_when_busy_state_was_coalesced() {
        persistStoredSecret(StoredAccountBundle("nsec1owner", "owner-hex", "nsec1device").toJson())
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        waitFor("restore dispatched") { rust.dispatchedActions.any { it is AppAction.RestoreAccountBundle } }
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.Loading)
        rust.emit(AppUpdate.FullState(makeAppState(rev = 1u, toast = "Invalid key.")))
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.NeedsLogin)
    }

    @Test
    fun restore_pending_device_link_takes_priority_over_stale_account_bundle() {
        persistStoredSecret(
            StoredAccountBundle("stale-owner", "stale-owner-hex", "stale-device").toJson(),
        )
        val pending = StoredPendingDeviceLink(
            deviceNsec = "nsec1device",
            approvalBootstrapJson = "{\"request\":true}",
        )
        persistPendingDeviceLink(pending)

        val appManager = createManager()
        val rust = rustFactory.instances.single()
        waitFor("pending link restore dispatch") {
            rust.dispatchedActions.any { it is AppAction.RestorePendingDeviceLink }
        }

        val action =
            rust.dispatchedActions.filterIsInstance<AppAction.RestorePendingDeviceLink>().single()
        assertEquals(pending.deviceNsec, action.deviceNsec)
        assertEquals(pending.approvalBootstrapJson, action.approvalBootstrapJson)
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.Loading)
        rust.emit(AppUpdate.FullState(makeAppState(rev = 1u,
            router = Router(Screen.Welcome, listOf(Screen.AddDevice))).copy(
            linkDevice = to.iris.chat.rust.LinkDeviceSnapshot("device-link", ""))))
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.NeedsLogin)
    }

    @Test
    fun legacy_direct_secret_restore_dispatches_restore_session() {
        persistStoredSecret("nsec1legacy")

        createManager()
        val firstRust = rustFactory.instances.single()

        waitFor("legacy restore dispatch") {
            firstRust.dispatchedActions.any { it is AppAction.RestoreSession }
        }

        val action = firstRust.dispatchedActions.filterIsInstance<AppAction.RestoreSession>().single()
        assertEquals("nsec1legacy", action.ownerNsec)
    }

    @Test
    fun stale_full_state_updates_are_dropped() {
        rustFactory.initialStates += makeLargeFixtureState(rev = 1u)
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        val newer =
            makeLargeFixtureState(
                rev = 2u,
                router = Router(Screen.ChatList, emptyList()),
                toast = "synced",
            )
        val older = makeLargeFixtureState(rev = 1u, toast = "stale")

        rust.emit(AppUpdate.FullState(newer))
        waitFor("newer snapshot applied") {
            appManager.state.value.rev == 2uL
        }
        rust.emit(AppUpdate.FullState(older))
        SystemClock.sleep(100)

        assertEquals(2uL, appManager.state.value.rev)
        assertEquals("synced", appManager.state.value.toast)
    }

    @Test
    fun navigate_back_dispatches_explicit_stack_and_updates_shell_immediately() {
        val chatScreen = Screen.Chat("chat-1")
        val initial = makeLoggedInState(rev = 1u).also { state ->
            state.router = Router(Screen.ChatList, listOf(chatScreen))
            state.currentChat = makeCurrentChat(chatId = "chat-1", kind = ChatKind.DIRECT)
        }
        rustFactory.initialStates += initial
        val appManager = createManager()
        val rust = rustFactory.instances.single()

        appManager.navigateBack()

        val updateAction = rust.dispatchedActions.filterIsInstance<AppAction.UpdateScreenStack>().single()
        assertEquals(emptyList<Screen>(), updateAction.stack)
        assertEquals(emptyList<Screen>(), appManager.state.value.router.screenStack)
        assertNull(appManager.state.value.currentChat)
    }

    @Test
    fun navigate_back_keeps_local_route_while_rust_catches_up() {
        val chatScreen = Screen.Chat("chat-1")
        val initial = makeLoggedInState(rev = 1u).also { state ->
            state.router = Router(Screen.ChatList, listOf(chatScreen))
            state.currentChat = makeCurrentChat(chatId = "chat-1", kind = ChatKind.DIRECT)
        }
        rustFactory.initialStates += initial
        val appManager = createManager()
        val rust = rustFactory.instances.single()

        appManager.navigateBack()
        rust.emit(
            AppUpdate.FullState(
                makeLoggedInState(rev = 2u).also { state ->
                    state.router = Router(Screen.ChatList, listOf(chatScreen))
                    state.currentChat = makeCurrentChat(chatId = "chat-1", kind = ChatKind.DIRECT)
                },
            ),
        )
        waitFor("stale route reconciled with local back") {
            appManager.state.value.rev == 2uL
        }

        assertEquals(emptyList<Screen>(), appManager.state.value.router.screenStack)
        assertNull(appManager.state.value.currentChat)

        rust.emit(
            AppUpdate.FullState(
                makeLoggedInState(rev = 3u).also { state ->
                    state.router = Router(Screen.ChatList, emptyList())
                    state.currentChat = null
                },
            ),
        )
        waitFor("rust catches up to local back") {
            appManager.state.value.rev == 3uL
        }

        assertEquals(emptyList<Screen>(), appManager.state.value.router.screenStack)
        assertNull(appManager.state.value.currentChat)
    }

    @Test
    fun open_chat_updates_shell_route_before_rust_catches_up() {
        val initial = makeLoggedInState(rev = 1u)
        rustFactory.initialStates += initial
        val appManager = createManager()
        val rust = rustFactory.instances.single()

        appManager.dispatch(AppAction.OpenChat("chat-1"))

        assertTrue(rust.dispatchedActions.contains(AppAction.OpenChat("chat-1")))
        assertEquals(listOf(Screen.Chat("chat-1")), appManager.state.value.router.screenStack)
        assertEquals("chat-1", appManager.state.value.currentChat?.chatId)

        rust.emit(
            AppUpdate.FullState(
                makeLoggedInState(rev = 2u).also { state ->
                    state.router = Router(Screen.ChatList, emptyList())
                },
            ),
        )
        waitFor("stale route reconciled with local open") {
            appManager.state.value.rev == 2uL
        }

        assertEquals(listOf(Screen.Chat("chat-1")), appManager.state.value.router.screenStack)
    }

    @Test
    fun open_chat_at_message_loads_search_hit_page_outside_initial_page() {
        rustFactory.initialStates += makeLoggedInState(rev = 1u)
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        val aroundPage =
            makeCurrentChat(
                chatId = "chat-1",
                kind = ChatKind.DIRECT,
                messages = (15..35).map { makeMessage("chat-1", it.toString()) },
            )
        rust.pagesAround["chat-1" to "25"] = aroundPage

        appManager.openChatAtMessage("chat-1", "25")

        assertTrue(rust.dispatchedActions.contains(AppAction.OpenChat("chat-1")))
        assertEquals(listOf(Screen.Chat("chat-1")), appManager.state.value.router.screenStack)
        waitFor("search hit page merge") {
            appManager.state.value.currentChat?.messages.orEmpty().any { it.id == "25" }
        }
        assertTrue(appManager.state.value.currentChat?.messages.orEmpty().any { it.id == "25" })
    }

    @Test
    fun full_state_keeps_loaded_search_hit_context_for_visible_chat() {
        val initial =
            makeLoggedInState(rev = 1u).also { state ->
                state.router = Router(Screen.ChatList, listOf(Screen.Chat("chat-1")))
                state.currentChat =
                    makeCurrentChat(
                        chatId = "chat-1",
                        kind = ChatKind.DIRECT,
                        messages = (15..35).map { makeMessage("chat-1", it.toString()) },
                    )
            }
        rustFactory.initialStates += initial
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        val latestPage =
            makeCurrentChat(
                chatId = "chat-1",
                kind = ChatKind.DIRECT,
                messages = (121..200).map { makeMessage("chat-1", it.toString()) },
            )

        rust.emit(
            AppUpdate.FullState(
                makeLoggedInState(rev = 2u).also { state ->
                    state.router = Router(Screen.ChatList, listOf(Screen.Chat("chat-1")))
                    state.currentChat = latestPage
                },
            ),
        )
        waitFor("visible chat page preserved") {
            appManager.state.value.rev == 2uL
        }

        val messages = appManager.state.value.currentChat?.messages.orEmpty()
        assertTrue(messages.any { it.id == "25" })
        assertTrue(messages.any { it.id == "200" })
        assertEquals("15", messages.first().id)
        assertEquals("200", messages.last().id)
    }

    @Test
    fun push_screen_updates_shell_route_before_rust_catches_up() {
        val initial = makeLoggedInState(rev = 1u)
        rustFactory.initialStates += initial
        val appManager = createManager()
        val rust = rustFactory.instances.single()

        appManager.dispatch(AppAction.PushScreen(Screen.Settings))

        assertTrue(rust.dispatchedActions.contains(AppAction.PushScreen(Screen.Settings)))
        assertEquals(listOf(Screen.Settings), appManager.state.value.router.screenStack)

        rust.emit(
            AppUpdate.FullState(
                makeLoggedInState(rev = 2u).also { state ->
                    state.router = Router(Screen.ChatList, emptyList())
                },
            ),
        )
        waitFor("stale route reconciled with local push") {
            appManager.state.value.rev == 2uL
        }

        assertEquals(listOf(Screen.Settings), appManager.state.value.router.screenStack)
    }

    @Test
    fun persist_account_bundle_side_effect_applies_even_when_stale() {
        rustFactory.initialStates += makeLargeFixtureState(rev = 5u)
        createManager()
        val rust = rustFactory.instances.single()

        rust.emit(
            AppUpdate.PersistAccountBundle(
                rev = 1u,
                ownerNsec = "nsec1owner",
                ownerPubkeyHex = "owner-hex",
                deviceNsec = "nsec1device",
            ),
        )

        waitFor("persisted account bundle") {
            loadPersistedBundle() != null
        }

        assertEquals(
            StoredAccountBundle(
                ownerNsec = "nsec1owner",
                ownerPubkeyHex = "owner-hex",
                deviceNsec = "nsec1device",
            ),
            loadPersistedBundle(),
        )
    }

    @Test
    fun pending_device_link_updates_persist_and_clear_secure_state() {
        createManager()
        val rust = rustFactory.instances.single()
        rust.emit(AppUpdate.PersistPendingDeviceLink(
            deviceNsec = "nsec1device",
            approvalBootstrapJson = "{}",
        ))
        waitFor("persisted pending device link") { loadPersistedPendingDeviceLink() != null }

        rust.emit(AppUpdate.ClearPendingDeviceLink)
        waitFor("cleared pending device link") { loadPersistedPendingDeviceLink() == null }
    }

    @Test
    fun export_owner_secret_reads_persisted_account_bundle() {
        val appManager = createManager()
        persistStoredSecret(
            StoredAccountBundle(
                ownerNsec = "nsec1owner",
                ownerPubkeyHex = "owner-hex",
                deviceNsec = "nsec1device",
            ).toJson(),
        )

        val ownerNsec = runBlocking { appManager.exportOwnerNsec() }

        assertEquals("nsec1owner", ownerNsec)
    }

    @Test
    fun export_owner_secret_returns_null_for_linked_device_bundle() {
        val appManager = createManager()
        persistStoredSecret(
            StoredAccountBundle(
                ownerNsec = null,
                ownerPubkeyHex = "owner-hex",
                deviceNsec = "nsec1device",
            ).toJson(),
        )

        val ownerNsec = runBlocking { appManager.exportOwnerNsec() }

        assertNull(ownerNsec)
    }

    @Test
    fun logout_clears_native_secrets_and_app_files_then_rebinds_fresh_rust_core() {
        rustFactory.initialStates += makeLoggedInState(rev = 5u)
        rustFactory.initialStates += makeAppState(rev = 0u)
        val appManager = createManager()
        val firstRust = rustFactory.instances.single()
        persistStoredSecret(
            StoredAccountBundle(
                ownerNsec = "nsec1owner",
                ownerPubkeyHex = "owner-hex",
                deviceNsec = "nsec1device",
            ).toJson(),
        )
        val staleFile = appContext.filesDir.resolve("contract-logout-${UUID.randomUUID()}.txt")
        staleFile.writeText("stale")
        val cachedImage = appContext.cacheDir.resolve("private-image.png").apply { writeText("private pixels") }
        val externalCache = appContext.externalCacheDirs.first().resolve("shared-image.png").apply { writeText("shared pixels") }
        val oldImageSession = AccountImageSession.current()
        val pixels = Bitmap.createBitmap(2, 1, Bitmap.Config.ARGB_8888)
        SelectedImageThumbnailCache.put("fixture", pixels, oldImageSession)
        ChatAttachmentPreviewBitmapCache.put("fixture", pixels, oldImageSession)
        IrisAvatarBitmapCache.put("fixture", pixels, oldImageSession)
        NhashImageDataCache.put("fixture", byteArrayOf(1, 2), oldImageSession)

        appManager.logout()

        waitFor("fresh rust core after logout") {
            rustFactory.instances.size == 2
        }
        val secondRust = rustFactory.instances[1]

        assertTrue(firstRust.dispatchedActions.contains(AppAction.Logout))
        assertEquals(1, firstRust.shutdownCount)
        assertEquals(1, secureSecretStore.clearCount)
        assertNull(loadPersistedBundle())
        assertFalse(staleFile.exists())
        assertEquals("Delivered notifications must be cleared", 1, notificationClearCount)
        assertFalse("Downloaded images must be removed", cachedImage.exists())
        assertFalse("External cached images must be removed", externalCache.exists())
        assertNull(SelectedImageThumbnailCache.get("fixture"))
        assertNull(ChatAttachmentPreviewBitmapCache.get("fixture"))
        assertNull(IrisAvatarBitmapCache.get("fixture"))
        assertNull(NhashImageDataCache.get("fixture"))
        assertFalse(SelectedImageThumbnailCache.put("fixture", pixels, oldImageSession))
        assertFalse(ChatAttachmentPreviewBitmapCache.put("fixture", pixels, oldImageSession))
        IrisAvatarBitmapCache.put("fixture", pixels, oldImageSession)
        NhashImageDataCache.put("fixture", byteArrayOf(1, 2), oldImageSession)
        assertNull(IrisAvatarBitmapCache.get("fixture"))
        assertNull(NhashImageDataCache.get("fixture"))
        val currentSession = AccountImageSession.current()
        assertTrue(SelectedImageThumbnailCache.put("new fixture", pixels, currentSession))
        assertTrue(ChatAttachmentPreviewBitmapCache.put("new fixture", pixels, currentSession))
        assertNull(appManager.state.value.account)
        assertEquals(secondRust.currentState, appManager.state.value)
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.NeedsLogin)
    }

    @Test
    fun revoked_current_device_snapshot_logs_out_and_clears_native_secrets() {
        rustFactory.initialStates += makeLoggedInState(rev = 1u)
        rustFactory.initialStates += makeAppState(rev = 0u)
        val appManager = createManager()
        val firstRust = rustFactory.instances.single()
        persistStoredSecret(
            StoredAccountBundle(
                ownerNsec = null,
                ownerPubkeyHex = "owner-hex",
                deviceNsec = "nsec1device",
            ).toJson(),
        )
        val staleFile = appContext.filesDir.resolve("contract-revoked-${UUID.randomUUID()}.txt")
        staleFile.writeText("stale")

        firstRust.emit(AppUpdate.FullState(makeRevokedState(rev = 2u)))

        waitFor("fresh rust core after revoked snapshot") {
            rustFactory.instances.size == 2 && appManager.state.value.account == null
        }
        val secondRust = rustFactory.instances[1]

        assertTrue(firstRust.dispatchedActions.contains(AppAction.Logout))
        assertEquals(1, firstRust.shutdownCount)
        assertEquals(1, secureSecretStore.clearCount)
        assertNull(loadPersistedBundle())
        assertFalse(staleFile.exists())
        assertEquals("This device was removed. You’ve been logged out.", appManager.state.value.toast)
        assertEquals(secondRust.currentState.copy(toast = appManager.state.value.toast), appManager.state.value)
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.NeedsLogin)
    }

    @Test
    fun logout_does_not_delete_local_data_when_secure_secret_clear_fails() {
        rustFactory.initialStates += makeLoggedInState(rev = 5u)
        val appManager = createManager()
        val firstRust = rustFactory.instances.single()
        secureSecretStore.clearSucceeds = false
        persistStoredSecret(
            StoredAccountBundle(
                ownerNsec = "nsec1owner",
                ownerPubkeyHex = "owner-hex",
                deviceNsec = "nsec1device",
            ).toJson(),
        )
        val staleFile = appContext.filesDir.resolve("contract-logout-failed-${UUID.randomUUID()}.txt")
        staleFile.writeText("stale")

        appManager.logout()

        waitFor("secure clear failure") {
            secureSecretStore.clearCount == 1 &&
                appManager.state.value.toast == "Could not clear secret key."
        }

        assertFalse(firstRust.dispatchedActions.contains(AppAction.Logout))
        assertEquals(1, rustFactory.instances.size)
        assertEquals(0, firstRust.shutdownCount)
        assertTrue(staleFile.exists())
        assertEquals(0, notificationClearCount)
        assertEquals("nsec1device", loadPersistedBundle()?.deviceNsec)
        assertEquals(makeLoggedInState(rev = 5u).account, appManager.state.value.account)
        firstRust.emit(AppUpdate.FullState(makeRevokedState(rev = 6u)))
        waitFor("revocation secure clear failure") {
            secureSecretStore.clearCount == 2 && appManager.state.value.toast == "Could not clear secret key."
        }
        assertEquals(1, rustFactory.instances.size)
        assertFalse(firstRust.dispatchedActions.contains(AppAction.Logout))
        secureSecretStore.clearSucceeds = true
    }

    @Test
    fun reset_for_ui_tests_rebinds_fresh_rust_core_and_clears_shell_state() {
        rustFactory.initialStates += makeLoggedInState(rev = 3u)
        rustFactory.initialStates += makeAppState(rev = 0u)
        val appManager = createManager()
        val firstRust = rustFactory.instances.single()
        persistStoredSecret(
            StoredAccountBundle(
                ownerNsec = "nsec1owner",
                ownerPubkeyHex = "owner-hex",
                deviceNsec = "nsec1device",
            ).toJson(),
        )
        val staleFile = appContext.filesDir.resolve("contract-reset-${UUID.randomUUID()}.txt")
        staleFile.writeText("stale")

        appManager.resetForUiTestsBlocking()

        assertEquals(2, rustFactory.instances.size)
        val secondRust = rustFactory.instances[1]
        assertEquals(1, firstRust.shutdownCount)
        assertEquals(1, secureSecretStore.clearCount)
        assertNull(loadPersistedBundle())
        assertFalse(staleFile.exists())
        assertNull(appManager.state.value.account)
        assertEquals(secondRust.currentState, appManager.state.value)
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.NeedsLogin)
    }

    @Test
    fun signup_after_key_loss_preserves_legacy_data_and_uses_a_fresh_store() {
        persistStoredSecret(StoredAccountBundle("old-owner", "old-owner-hex", "old-device").toJson())
        secureSecretStore.decryptSucceeds = false
        val stranded = File(appContext.filesDir, "iris.sqlite").apply { writeText("old chats") }
        val appManager = createManager()
        val oldRust = rustFactory.instances.single()
        waitFor("missing key reaches signup") { appManager.bootstrapState.value is AccountBootstrapState.NeedsLogin }

        appManager.createAccount(" New profile ")
        appManager.createAccount("Second tap")
        waitFor("create in fresh core") {
            rustFactory.instances.last().dispatchedActions.any { it is AppAction.CreateAccount }
        }

        assertEquals(2, rustFactory.instances.size)
        assertEquals(1, oldRust.shutdownCount)
        assertEquals("old chats", stranded.readText())
        assertEquals(appContext.filesDir.absolutePath, rustFactory.dataDirectories.first())
        assertTrue(rustFactory.dataDirectories.last().startsWith(appContext.noBackupFilesDir.absolutePath + "/"))
        val fresh = rustFactory.instances.last()
        assertEquals(listOf(AppAction.CreateAccount("New profile")), fresh.dispatchedActions.filterIsInstance<AppAction.CreateAccount>())

        // A late update from the closed core must not replace the new session.
        oldRust.emit(AppUpdate.FullState(makeLoggedInState(rev = 999u)))
        assertNull(appManager.state.value.account)
        fresh.emit(AppUpdate.FullState(makeLoggedInState(rev = 1u)))
        appManager.createAccount("Already signed in")
        assertEquals(2, rustFactory.instances.size)
        assertEquals(1, fresh.dispatchedActions.filterIsInstance<AppAction.CreateAccount>().size)
    }

    @Test
    fun signup_waits_for_saved_account_restore() {
        persistStoredSecret(StoredAccountBundle("owner", "owner-hex", "device").toJson())
        val appManager = createManager()
        val rust = rustFactory.instances.single()
        waitFor("restore in flight") { rust.dispatchedActions.any { it is AppAction.RestoreAccountBundle } }
        appManager.createAccount("Too soon")
        assertEquals(1, rustFactory.instances.size)
        assertFalse(rust.dispatchedActions.any { it is AppAction.CreateAccount })
    }

    @Test
    fun transient_keystore_error_preserves_secret_and_retries_on_foreground() {
        persistStoredSecret(StoredAccountBundle("nsec1owner", "owner-hex", "nsec1device").toJson())
        secureSecretStore.decryptError = java.security.KeyStoreException("Keystore daemon temporarily unavailable")
        val appManager = createManager()
        val rust = rustFactory.instances.single()

        Thread.sleep(150)
        assertTrue(appManager.bootstrapState.value is AccountBootstrapState.Loading)
        assertFalse(rust.dispatchedActions.any { it is AppAction.RestoreAccountBundle })

        secureSecretStore.decryptError = null
        assertNotNull("transient Keystore failure must not delete persisted credentials", loadPersistedBundle())

        appManager.appForegrounded()
        waitFor("deferred restore dispatched on foreground") {
            rust.dispatchedActions.any { it is AppAction.RestoreAccountBundle }
        }
        rust.emit(AppUpdate.FullState(makeLoggedInState(rev = 1u)))
        waitFor("logged in after transient keystore recovery") {
            appManager.bootstrapState.value is AccountBootstrapState.LoggedIn
        }
    }

    @Test
    fun same_device_stale_pending_link_prefers_completed_account_bundle() {
        persistStoredSecret(
            StoredAccountBundle(null, "owner-hex", "same-device-nsec").toJson(),
        )
        persistPendingDeviceLink(
            StoredPendingDeviceLink(
                deviceNsec = "same-device-nsec",
                approvalBootstrapJson = "{\"request\":true}",
            ),
        )
        createManager()
        val rust = rustFactory.instances.single()
        waitFor("completed bundle restored instead of stale pending link") {
            rust.dispatchedActions.any { it is AppAction.RestoreAccountBundle }
        }
        assertFalse(rust.dispatchedActions.any { it is AppAction.RestorePendingDeviceLink })
        assertNull(loadPersistedPendingDeviceLink())
    }

    private fun createManager(): AppManager {
        val appManager =
            AppManager(
                context = appContext,
                applicationScope = applicationScope,
                secureSecretStore = secureSecretStore,
                ioDispatcher = Dispatchers.IO,
                dataStoreName = dataStoreName,
                dataStore = sharedDataStore,
                rustFactory = { dataDir, _ ->
                    rustFactory.dataDirectories += dataDir
                    rustFactory.create()
                },
                clearDeliveredNotifications = { notificationClearCount += 1 },
            )
        manager = appManager
        return appManager
    }

    private fun persistStoredSecret(value: String) {
        val encrypted = secureSecretStore.encrypt(value.encodeToByteArray())
        runBlocking {
            sharedDataStore.edit { preferences ->
                preferences[SECRET_CIPHERTEXT] = Base64.encodeToString(encrypted.cipherText, Base64.NO_WRAP)
                preferences[SECRET_IV] = Base64.encodeToString(encrypted.iv, Base64.NO_WRAP)
            }
        }
    }

    private fun persistPendingDeviceLink(link: StoredPendingDeviceLink) {
        val encrypted = secureSecretStore.encrypt(link.toJson().encodeToByteArray())
        runBlocking {
            sharedDataStore.edit { preferences ->
                preferences[PENDING_LINK_CIPHERTEXT] = Base64.encodeToString(encrypted.cipherText, Base64.NO_WRAP)
                preferences[PENDING_LINK_IV] = Base64.encodeToString(encrypted.iv, Base64.NO_WRAP)
            }
        }
    }

    private fun loadPersistedPendingDeviceLink(): StoredPendingDeviceLink? {
        val encrypted = runBlocking {
            val preferences = sharedDataStore.data.first()
            val cipherText = preferences[PENDING_LINK_CIPHERTEXT] ?: return@runBlocking null
            val iv = preferences[PENDING_LINK_IV] ?: return@runBlocking null
            EncryptedSecret(
                cipherText = Base64.decode(cipherText, Base64.NO_WRAP),
                iv = Base64.decode(iv, Base64.NO_WRAP),
            )
        } ?: return null
        return StoredPendingDeviceLink.fromJson(
            secureSecretStore.decrypt(encrypted).decodeToString(),
        )
    }

    private fun loadPersistedBundle(): StoredAccountBundle? {
        val encrypted =
            runBlocking {
                val preferences =
                    sharedDataStore.data
                        .catch { throwable ->
                            if (throwable is IOException) {
                                emit(emptyPreferences())
                            } else {
                                throw throwable
                            }
                        }.first()
                val cipherText = preferences[SECRET_CIPHERTEXT] ?: return@runBlocking null
                val iv = preferences[SECRET_IV] ?: return@runBlocking null
                EncryptedSecret(
                    cipherText = Base64.decode(cipherText, Base64.NO_WRAP),
                    iv = Base64.decode(iv, Base64.NO_WRAP),
                )
            } ?: return null

        val raw = secureSecretStore.decrypt(encrypted).decodeToString()
        return StoredAccountBundle.fromJson(raw)
    }

    private fun waitFor(
        description: String,
        timeoutMs: Long = 5_000,
        predicate: () -> Boolean,
    ) {
        val deadline = SystemClock.elapsedRealtime() + timeoutMs
        while (SystemClock.elapsedRealtime() < deadline) {
            if (predicate()) {
                return
            }
            SystemClock.sleep(25)
        }
        throw AssertionError("Timed out waiting for $description")
    }

    private fun makeAppState(
        rev: ULong = 0u,
        router: Router = Router(Screen.Welcome, emptyList()),
        toast: String? = null,
        account: AccountSnapshot? = null,
        currentChat: CurrentChatSnapshot? = null,
    ): AppState =
        AppState(
            call = null, rev = rev,
            router = router,
            account = account,
            deviceRoster = null,
            deviceHistorySync = null,
            busy =
                BusyState(
                    creatingAccount = false,
                    restoringSession = false,
                    linkingDevice = false,
                    creatingChat = false,
                    creatingGroup = false,
                    sendingMessage = false,
                    updatingRoster = false,
                    updatingGroup = false,
                    creatingInvite = false,
                    acceptingInvite = false,
                    syncingNetwork = false,
                    uploadingAttachment = false,
                    uploadProgress = null,
                ),
            chatList = emptyList(),
            blockedPeople = emptyList(),
            messageVisibilityRevision = 0u,
            currentChat = currentChat,
            groupDetails = null,
            publicInvite = null,
            linkDevice = null, remoteSignerLogin = null,
            networkStatus = null,
            mobilePush = MobilePushSyncSnapshot(null, null, emptyList(), emptyList(), emptyList(), emptyList(), emptyList()),
            userDiscoveryRevision = 0u,
            userDiscoverySyncing = false,
            preferences = PreferencesSnapshot(
                    voiceCallsEnabled = true, videoCallsEnabled = true, sendTypingIndicators = true,
                    callQuality = "auto", callMaxBitrateBps = 2_000_000u,
                    sendReadReceipts = true,
                    desktopNotificationsEnabled = true,
                    inviteAcceptanceNotificationsEnabled = true,
                    startupAtLoginEnabled = false,
                    nearbyEnabled = true,
                    nearbyBluetoothEnabled = false,
                    nearbyLanEnabled = false,
                    nearbyShowInChatList = true,
                    nearbyMailbagEnabled = true,
                    nostrRelayUrls = listOf(
                        "wss://relay.damus.io",
                        "wss://nos.lol",
                        "wss://relay.primal.net",
                        "wss://relay.snort.social",
                        "wss://temp.iris.to",
                    ),
                    imageProxyEnabled = true,
                    imageProxyFallbackEnabled = false,
                    imageProxyUrl = "https://imgproxy.iris.to",
                    imageProxyKeyHex = "f66233cb160ea07078ff28099bfa3e3e654bc10aa4a745e12176c433d79b8996",
                    imageProxySaltHex = "5e608e60945dcd2a787e8465d76ba34149894765061d39287609fb9d776caa0c",
                    mutedChatIds = emptyList(),
                timedChatMutes = emptyList(),
                    pinnedChatIds = emptyList(),
                    blockedOwnerPubkeys = emptyList(),
                    acceptedOwnerPubkeys = emptyList(),
                    debugLoggingEnabled = false,
                    acceptUnknownDirectMessages = true,
                    mobilePushServerUrl = "",
                ),
            toast = toast,
        )

    private fun makeLargeFixtureState(
        rev: ULong = 1u,
        router: Router? = null,
        toast: String? = null,
        account: AccountSnapshot? = null,
        currentChat: CurrentChatSnapshot? = null,
    ): AppState =
        buildLargeTestAppState(
            directChatCount = 80u,
            groupChatCount = 20u,
            messagesInCurrentChat = LARGE_FIXTURE_MESSAGE_COUNT,
        ).also { state ->
            state.rev = rev
            state.preferences.nearbyBluetoothEnabled = false
            state.preferences.nearbyLanEnabled = false
            router?.let { state.router = it }
            account?.let { state.account = it }
            currentChat?.let { state.currentChat = it }
            state.toast = toast
        }

    private fun makeCurrentChat(
        chatId: String,
        kind: ChatKind,
        groupId: String? = null,
        messages: List<ChatMessageSnapshot> = emptyList(),
    ): CurrentChatSnapshot =
        CurrentChatSnapshot(contactIdentity = null, socialConnection = null, chatId = chatId,
            kind = kind,
            displayName = "Chat",
            nickname = null,
            contactNote = null,
            profileName = null,
            subtitle = null,
            pictureUrl = null,
            about = null,
            groupId = groupId,
            memberCount = 0u,
            messageTtlSeconds = null,
            isMuted = false,
            participants = emptyList(),
            messages = messages,
            typingIndicators = emptyList(),
            draft = "",
            isRequest = false, directChatCapability = if (kind == ChatKind.DIRECT) to.iris.chat.rust.DirectChatCapabilityState.AVAILABLE else null,
        )

    private fun makeMessage(
        chatId: String,
        id: String,
        body: String = "message $id",
    ): ChatMessageSnapshot =
        ChatMessageSnapshot(
            id = id,
            chatId = chatId,
            kind = ChatMessageKind.USER,
            author = "owner-hex",
            authorOwnerPubkeyHex = "owner-hex",
            authorPictureUrl = null,
            body = body,
            attachments = emptyList(),
            reactions = emptyList(),
            reactors = emptyList(),
            isOutgoing = true,
            createdAtSecs = id.toULongOrNull() ?: 0u,
            expiresAtSecs = null,
            delivery = DeliveryState.SENT,
            recipientDeliveries = emptyList(),
            deliveryTrace =
                MessageDeliveryTraceSnapshot(
                    outerEventIds = emptyList(),
                    pendingRelayEventIds = emptyList(),
                    queuedProtocolTargets = emptyList(),
                    transportChannels = emptyList(),
                    lastTransportError = null,
                ),
            sourceEventId = null,
        )

    private fun makeLoggedInState(rev: ULong): AppState =
        makeLargeFixtureState(
            rev = rev,
            router = Router(Screen.ChatList, emptyList()),
            account =
                AccountSnapshot(
                    publicKeyHex = "owner-hex",
                    npub = "npub1owner",
                    displayName = "Owner",
                    pictureUrl = null,
                    about = null,
                    devicePublicKeyHex = "device-hex",
                    deviceNpub = "npub1device",
                    hasOwnerSigningAuthority = true,
                    authorizationState = DeviceAuthorizationState.AUTHORIZED,
                ),
        )

    private fun makeRevokedState(rev: ULong): AppState =
        makeLargeFixtureState(
            rev = rev,
            router = Router(Screen.DeviceRevoked, emptyList()),
            account =
                AccountSnapshot(
                    publicKeyHex = "owner-hex",
                    npub = "npub1owner",
                    displayName = "Owner",
                    pictureUrl = null,
                    about = null,
                    devicePublicKeyHex = "device-hex",
                    deviceNpub = "npub1device",
                    hasOwnerSigningAuthority = false,
                    authorizationState = DeviceAuthorizationState.REVOKED,
                ),
        )

    private companion object {
        val LARGE_FIXTURE_MESSAGE_COUNT = 1_200u
        val SECRET_CIPHERTEXT = stringPreferencesKey("secret_ciphertext")
        val SECRET_IV = stringPreferencesKey("secret_iv")
        val PENDING_LINK_CIPHERTEXT = stringPreferencesKey("pending_link_ciphertext")
        val PENDING_LINK_IV = stringPreferencesKey("pending_link_iv")
    }
}
