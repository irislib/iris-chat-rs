package to.iris.chat.ui.screens

import to.iris.chat.ui.components.rememberNhashImageData

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.BackHandler
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.clickable
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.stopScroll
import androidx.compose.foundation.gestures.waitForUpOrCancellation
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.text.input.TextFieldState
import androidx.compose.foundation.text.input.setTextAndPlaceCursorAtEnd
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.KeyboardArrowDown
import androidx.compose.material.icons.rounded.Schedule
import androidx.compose.material.icons.rounded.Check
import androidx.compose.ui.draw.clip
import androidx.compose.material3.Icon
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.TextButton
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material.icons.filled.Clear
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextField
import androidx.compose.material3.ripple
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.boundsInParent
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import to.iris.chat.core.AppManager
import to.iris.chat.nearby.IrisNearbyService
import to.iris.chat.core.isRemovedFromGroup
import to.iris.chat.rust.AppAction
import to.iris.chat.rust.ChatKind
import to.iris.chat.rust.ChatMessageSnapshot
import to.iris.chat.rust.DirectChatCapabilityState
import to.iris.chat.rust.ChatThreadSnapshot
import to.iris.chat.rust.DeliveryState
import to.iris.chat.rust.Screen
import to.iris.chat.rust.SearchResultSnapshot
import to.iris.chat.ui.components.imageLoadRequest
import to.iris.chat.ui.components.IrisAvatar
import to.iris.chat.ui.components.IrisIcons
import to.iris.chat.ui.components.IrisSearchViewMoreRow
import to.iris.chat.ui.components.IrisSectionCard
import to.iris.chat.ui.components.IrisChatListRow
import to.iris.chat.ui.components.IrisTopBar
import to.iris.chat.ui.components.formatRelativeTime
import androidx.compose.foundation.lazy.items
import to.iris.chat.ui.components.formatTimelineDay
import to.iris.chat.ui.components.irisTextFieldColors
import to.iris.chat.ui.components.isSameTimelineDay
import to.iris.chat.ui.components.rememberIrisClipboard
import to.iris.chat.ui.components.rememberIrisHapticFeedback
import to.iris.chat.ui.theme.IrisTheme

private val DisappearingMessageOptions =
    listOf(
        "Off" to null,
        "5 minutes" to 300uL,
        "1 hour" to 3_600uL,
        "24 hours" to 86_400uL,
        "1 week" to 604_800uL,
        "1 month" to 2_592_000uL,
        "3 months" to 7_776_000uL,
    )

// Compact label for the chat header subtitle when disappearing-messages is on.
// Tries the canonical menu options first so the wording matches what the user
// picked, then falls back to a generic unit-based string for any odd value.
private fun disappearingLabel(seconds: ULong): String {
    DisappearingMessageOptions.firstOrNull { it.second == seconds }?.let { return it.first }
    return when {
        seconds < 3_600uL -> "${seconds / 60uL} min"
        seconds < 86_400uL -> "${seconds / 3_600uL} h"
        seconds < 604_800uL -> "${seconds / 86_400uL} d"
        seconds < 2_592_000uL -> "${seconds / 604_800uL} wk"
        else -> "${seconds / 2_592_000uL} mo"
    }
}

@Composable
fun ChatScreen(
    appManager: AppManager,
    chatId: String,
    nearbyService: IrisNearbyService? = null,
) {
    // Subscribe to per-slice flows so this screen only recomposes when
    // *its* state slice changed. Tapping into the consolidated
    // `appManager.state` would force a full recompose every time a
    // relay event landed in another chat, which on Android debug took
    // 1-2 s of UI thread time per relay event.
    val currentChat by appManager.currentChat.collectAsStateWithLifecycle()
    val preferences by appManager.preferences.collectAsStateWithLifecycle()
    val busy by appManager.busy.collectAsStateWithLifecycle()
    val router by appManager.router.collectAsStateWithLifecycle()
    val chatListSnapshots by appManager.chatList.collectAsStateWithLifecycle()
    val pendingShare by appManager.pendingShare.collectAsStateWithLifecycle()
    val isAppForegrounded by appManager.appForegrounded.collectAsStateWithLifecycle()
    val lastUserActivityAtSecs by appManager.lastUserActivityAtSecs.collectAsStateWithLifecycle()

    val context = LocalContext.current
    val clipboard = rememberIrisClipboard()
    val focusManager = LocalFocusManager.current
    val keyboardController = LocalSoftwareKeyboardController.current
    val chat = currentChat?.takeIf { it.chatId == chatId }
    val draft = remember(chatId) { TextFieldState() }
    var lastPersistedDraft by remember(chatId) { mutableStateOf<String?>(null) }
    var selectedAttachments by rememberSaveable(chatId, stateSaver = listSaver<List<PickedAttachment>, String>(
        save = { attachments -> attachments.flatMap { listOf(it.path, it.filename) } },
        restore = { values -> values.chunked(2).map { PickedAttachment(it[0], it[1]) } },
    )) { mutableStateOf(emptyList()) }
    var sendFilesDirectly by rememberSaveable(chatId) { mutableStateOf(false) }
    var showAttachmentSources by remember(chatId) { mutableStateOf(false) }
    val attachmentPaste = rememberChatAttachmentPaste(chatId)
    val listState = rememberLazyListState()
    val coroutineScope = rememberCoroutineScope()
    val haptics = rememberIrisHapticFeedback()
    val jumpInteractionSource = remember { MutableInteractionSource() }
    var shouldFollowLatest by remember(chatId) { mutableStateOf(true) }
    var forceScrollToLatest by remember(chatId) { mutableStateOf(false) }
    var initialScrollPending by remember(chatId) { mutableStateOf(true) }
    var observedMessageCount by remember(chatId) { mutableStateOf(0) }
    var replyTarget by remember(chatId) { mutableStateOf<ChatMessageSnapshot?>(null) }
    var editTarget by remember(chatId) { mutableStateOf<ChatMessageSnapshot?>(null) }
    val editDraft = remember(chatId) { TextFieldState() }
    var deleteForEveryoneTarget by remember(chatId) { mutableStateOf<ChatMessageSnapshot?>(null) }
    var imageViewerItem by remember(chatId) { mutableStateOf<ImageViewerItem?>(null) }
    var lastTypingSentMs by remember(chatId) { mutableStateOf(0L) }
    var hasSentTyping by remember(chatId) { mutableStateOf(false) }
    var composerBounds by remember { mutableStateOf<Rect?>(null) }
    var showMessageRequestBlockDialog by remember(chatId) { mutableStateOf(false) }
    var showMessageRequestBlockAndReportDialog by remember(chatId) { mutableStateOf(false) }
    val composerFocusRequester = remember { FocusRequester() }
    val backUnreadCount by remember(chatId) {
        derivedStateOf {
            chatListSnapshots
                .filter { it.chatId != chatId }
                .fold(0uL) { total, thread -> total + thread.unreadCount }
        }
    }
    val attachmentPicker =
        rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
            if (uris.isEmpty()) {
                if (selectedAttachments.isEmpty()) sendFilesDirectly = false
                return@rememberLauncherForActivityResult
            }
            val convertPhotos = !sendFilesDirectly
            coroutineScope.launch {
                val attachments =
                    withContext(Dispatchers.IO) {
                        uris.mapNotNull { uri ->
                            copyAttachmentToCache(
                                context = context,
                                uri = uri,
                                convertUnsupportedPhotos = convertPhotos,
                            )
                        }
                    }
                if (attachments.isNotEmpty()) {
                    selectedAttachments = selectedAttachments + attachments
                }
            }
        }
    if (showAttachmentSources) {
        ChatAttachmentSourceDialog(onDismiss = { showAttachmentSources = false }) { directly ->
            showAttachmentSources = false
            sendFilesDirectly = directFileSendMode(sendFilesDirectly, selectedAttachments.isNotEmpty(), directly)
            attachmentPicker.launch(arrayOf("*/*"))
        }
    }
    val showJumpToBottom by remember(chat?.messages?.size, listState) {
        derivedStateOf {
            val total = chat?.messages?.size ?: 0
            if (total == 0) {
                false
            } else {
                val lastVisible = listState.layoutInfo.visibleItemsInfo.lastOrNull()?.index ?: -1
                lastVisible < total - 1
            }
        }
    }

    LaunchedEffect(chatId) {
        shouldFollowLatest = true
        forceScrollToLatest = false
        initialScrollPending = true
        observedMessageCount = 0
    }

    LaunchedEffect(chat?.messages) {
        val deletedIds = chat?.messages.orEmpty().filter { it.deletedForEveryone }.map { it.id }.toSet()
        if (editTarget?.id in deletedIds) editTarget = null
        if (replyTarget?.id in deletedIds) replyTarget = null
    }

    // Keep the composer aligned with the persisted thread draft without
    // clobbering unsaved local typing. This handles the initial load, a
    // draft restored after the screen appears, and external clears after send.
    LaunchedEffect(chatId, chat?.draft) {
        val persisted = chat?.draft ?: return@LaunchedEffect
        val previousPersisted = lastPersistedDraft
        when {
            previousPersisted == null -> {
                if (draft.text.isEmpty()) {
                    draft.setTextAndPlaceCursorAtEnd(persisted)
                }
                lastPersistedDraft = persisted
            }
            persisted != previousPersisted && draft.text.toString() == previousPersisted -> {
                draft.setTextAndPlaceCursorAtEnd(persisted)
                lastPersistedDraft = persisted
            }
            else -> {
                lastPersistedDraft = persisted
            }
        }
    }

    LaunchedEffect(chatId, chat?.chatId, pendingShare) {
        if (chat == null) return@LaunchedEffect
        appManager.takePendingShareForChat(chatId)?.let { share ->
            editTarget = null
            replyTarget = null
            val hadExistingAttachments = selectedAttachments.isNotEmpty()
            val combinedText = listOf(draft.text.toString(), share.text).filter { it.isNotBlank() }.joinToString("\n")
            draft.setTextAndPlaceCursorAtEnd(combinedText)
            selectedAttachments = selectedAttachments + share.attachments.map { PickedAttachment(it.filePath, it.filename) }
            sendFilesDirectly = directFileSendMode(sendFilesDirectly, hadExistingAttachments, selectedDirectly = false)
            appManager.dispatch(AppAction.SetChatDraft(chatId, combinedText))
            lastPersistedDraft = combinedText
            composerFocusRequester.requestFocus()
            keyboardController?.show()
        }
    }

    // Debounced persist: 500ms after the user stops typing, push the
    // current text into the thread's `draft` column. The Rust side
    // dedups against the previous value so no-op writes are cheap.
    LaunchedEffect(chatId, draft) {
        // Observe edits outside composition so typing does not recompose the
        // entire transcript. A newer edit cancels the pending draft save.
        snapshotFlow { draft.text.toString() }.collectLatest { currentDraft ->
            if (shouldPersistChatDraft(lastPersistedDraft, currentDraft)) {
                delay(500)
                if (draft.text.toString() == currentDraft && shouldPersistChatDraft(lastPersistedDraft, currentDraft)) {
                    appManager.dispatch(AppAction.SetChatDraft(chatId, currentDraft))
                    lastPersistedDraft = currentDraft
                }
            }
        }
    }

    ObserveChatTimelineViewport(
        listState, chat?.messages?.size ?: 0, preserveAnchor = !initialScrollPending,
    ) { shouldFollowLatest = it }

    val pendingScrollMessage by appManager.pendingScrollMessage.collectAsStateWithLifecycle()

    LaunchedEffect(chatId, chat?.messages?.size, chat?.messages?.lastOrNull()?.id, forceScrollToLatest, pendingScrollMessage) {
        val messages = chat?.messages.orEmpty()
        val total = messages.size
        if (total == 0) {
            initialScrollPending = true
            observedMessageCount = 0
            forceScrollToLatest = false
            return@LaunchedEffect
        }
        // Search-hit jump: when the user tapped a "Messages" row, the
        // manager set a one-shot target id. If the chat's now showing
        // that message, scroll to it instead of bottom and clear the
        // flag so back-and-forth navigation doesn't keep snapping.
        val target = pendingScrollMessage
        if (target != null) {
            val targetIndex = messages.indexOfFirst { it.id == target }
            if (targetIndex >= 0) {
                observedMessageCount = total
                initialScrollPending = false
                shouldFollowLatest = false
                forceScrollToLatest = false
                listState.scrollToItem(targetIndex)
                appManager.consumePendingScrollMessage()
                return@LaunchedEffect
            }
            appManager.loadChatAroundMessage(chatId, target)
        }
        val previousTotal = observedMessageCount
        val lastVisible = listState.layoutInfo.visibleItemsInfo.lastOrNull()?.index ?: -1
        val wasNearPreviousBottom = previousTotal == 0 || lastVisible >= previousTotal - 2
        val messageCountIncreased = total > previousTotal
        val shouldScroll =
            initialScrollPending ||
                forceScrollToLatest ||
                (messageCountIncreased && (shouldFollowLatest || wasNearPreviousBottom))
        observedMessageCount = total
        if (shouldScroll) {
            if (initialScrollPending) {
                listState.scrollToItem(total - 1)
            } else {
                listState.animateScrollToItem(total - 1)
            }
            initialScrollPending = false
            shouldFollowLatest = true
        }
        if (forceScrollToLatest) {
            forceScrollToLatest = false
        }
    }

    // Repin to the bottom when the LAST bubble's height grows (a reaction
    // landed, an attachment image lazy-loaded taller than its placeholder,
    // a quote preview rendered) while we were already following the latest.
    // We watch `last.size` rather than `lastBottom > viewportEnd` because
    // the latter also turns true the moment the user scrolls up, which
    // would force-snap them back down — exactly the bug iOS just fixed.
    // `last.size` only changes when the last bubble actually resizes.
    LaunchedEffect(listState, chatId) {
        var previousLastSize = 0
        snapshotFlow {
            val info = listState.layoutInfo
            val last = info.visibleItemsInfo.lastOrNull() ?: return@snapshotFlow null
            if (last.index != info.totalItemsCount - 1) return@snapshotFlow null
            Triple(info.totalItemsCount, last.size, last.offset + last.size > info.viewportEndOffset)
        }
            .distinctUntilChanged()
            .collect { snap ->
                if (snap == null) {
                    previousLastSize = 0
                    return@collect
                }
                val (total, lastSize, overflowsViewport) = snap
                val grew = previousLastSize > 0 && lastSize > previousLastSize
                previousLastSize = lastSize
                if (initialScrollPending || !shouldFollowLatest || total == 0) return@collect
                if (grew && overflowsViewport) {
                    listState.scrollToItem(total - 1)
                }
            }
    }

    val unseenIncomingIds =
        remember(chat?.messages) {
            chat
                ?.messages
                ?.filter { message -> !message.isOutgoing && message.delivery != DeliveryState.SEEN }
                ?.map { message -> message.id }
                .orEmpty()
        }

    LaunchedEffect(chatId, unseenIncomingIds, isAppForegrounded, lastUserActivityAtSecs) {
        if (
            unseenIncomingIds.isNotEmpty() &&
                appManager.canMarkActiveChatSeen(isAppForegrounded, lastUserActivityAtSecs)
        ) {
            appManager.dispatch(AppAction.MarkMessagesSeen(chatId, unseenIncomingIds))
        }
    }

    DisposableEffect(chatId) {
        onDispose {
            if (hasSentTyping) {
                hasSentTyping = false
                lastTypingSentMs = 0L
                appManager.dispatch(AppAction.StopTyping(chatId))
            }
            // Flush any pending draft on the way out so the latest
            // text always hits SQLite before this screen tears down,
            // without wiping a saved draft before initial hydration.
            val draftOnDispose = draft.text.toString()
            if (shouldPersistChatDraft(lastPersistedDraft, draftOnDispose)) {
                appManager.dispatch(AppAction.SetChatDraft(chatId, draftOnDispose))
            }
        }
    }

    Scaffold(
        modifier = attachmentDropTarget(
            enabled = chat != null && !chat.isRemovedFromGroup && !isUserBlocked(preferences, chatId) &&
                (chat.kind != ChatKind.DIRECT || chat.directChatCapability == null ||
                    chat.directChatCapability == DirectChatCapabilityState.AVAILABLE),
            onAttachments = { selectedAttachments = selectedAttachments + it },
        ),
        containerColor = MaterialTheme.colorScheme.background,
        contentWindowInsets = WindowInsets(0, 0, 0, 0),
        topBar = {
            val chatHeaderAvatarBytes by rememberNhashImageData(appManager, chat?.pictureUrl)
            IrisTopBar(
                personIdentity = chat?.chatId?.takeIf { chat?.kind == ChatKind.DIRECT },
                explicitName = to.iris.chat.ui.components.explicitPersonName(chat?.nickname, chat?.profileName),
                title =
                    when {
                        chat?.kind == ChatKind.GROUP && chat.subtitle != null ->
                            "${chat.displayName} · ${chat.subtitle}"
                        else -> chat?.displayName ?: "Chat"
                    },
                subtitle =
                    when {
                        chat?.messageTtlSeconds?.let { it > 0uL } == true ->
                            disappearingLabel(chat.messageTtlSeconds!!)
                        chat?.isMuted == true -> "muted"
                        else -> null
                    },
                subtitleIcon =
                    when {
                        chat?.messageTtlSeconds?.let { it > 0uL } == true -> Icons.Rounded.Schedule
                        chat?.isMuted == true -> IrisIcons.NotificationsOff
                        else -> null
                    },
                onBack = { appManager.navigateBack() },
                backBadgeCount = backUnreadCount,
                titleAccessoryLeading =
                    if (chat != null) {
                        {
                            IrisAvatar(
                                socialConnection = chat.socialConnection, ownerPubkeyHex = chat.chatId.takeIf { chat.kind == ChatKind.DIRECT }, label = chat.displayName,
                                size = 36.dp,
                                emphasize = false,
                                imageRequest =
                                    chat.pictureUrl
                                        ?.takeIf {
                                            it.startsWith("http://") || it.startsWith("https://")
                                        }
                                        ?.let { url ->
                                            imageLoadRequest(
                                                originalSrc = url,
                                                preferences = preferences,
                                                width = 72u,
                                                height = 72u,
                                                square = true,
                                            )
                                        },
                                imageData = chatHeaderAvatarBytes,
                            )
                        }
                    } else {
                        null
                    },
                onTitleClick =
                    chat?.let { current ->
                        current.groupId?.let { groupId ->
                            { appManager.pushScreen(Screen.GroupDetails(groupId)) }
                        } ?: { appManager.pushScreen(Screen.DirectChatInfo(chatId)) }
                    },
                actions = {
                    if (chat?.kind == ChatKind.DIRECT && !chat.isRequest && !isUserBlocked(preferences, chatId)) {
                        to.iris.chat.calls.ChatCallButtons(appManager, chatId)
                    }
                },
            )
        },
    ) { padding ->
        if (chat == null) {
            Box(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .padding(padding),
                contentAlignment = Alignment.Center,
            ) {
                Text("Loading chat…")
            }
            return@Scaffold
        }
        val visibleMessages = chat.messages
        val composerBlocked = chat.kind == ChatKind.DIRECT && isUserBlocked(preferences, chat.chatId)
        val isMessageRequest = chat.kind == ChatKind.DIRECT && chat.isRequest && !composerBlocked
        val directCapability = chat.directChatCapability.takeIf { chat.kind == ChatKind.DIRECT }
        val capabilityBlocked =
            directCapability != null && directCapability != DirectChatCapabilityState.AVAILABLE
        var scrollDateHeaderVisible by remember(chatId) { mutableStateOf(false) }
        var scrollDateHeaderLabel by remember(chatId) { mutableStateOf<String?>(null) }

        LaunchedEffect(chatId, visibleMessages, listState) {
            snapshotFlow { listState.isScrollInProgress to listState.firstVisibleItemIndex }
                .distinctUntilChanged()
                .collectLatest { (isScrolling, firstVisibleIndex) ->
                    visibleMessages.getOrNull(firstVisibleIndex)?.let { message ->
                        scrollDateHeaderLabel = formatTimelineDay(message.createdAtSecs.toLong())
                    }
                    if (isScrolling) {
                        scrollDateHeaderVisible = scrollDateHeaderLabel != null
                    } else {
                        delay(900)
                        if (!listState.isScrollInProgress) {
                            scrollDateHeaderVisible = false
                        }
                    }
                }
        }

        Box(
            modifier =
                Modifier
                    .fillMaxSize()
                    .padding(padding)
                    .background(MaterialTheme.colorScheme.background)
                    .clearFocusOnTapOutside(composerBounds) {
                        focusManager.clearFocus(force = true)
                        keyboardController?.hide()
                    },
        ) {
            Column(modifier = Modifier.fillMaxSize()) {
                to.iris.chat.ui.components.IrisNameChangeNotice(appManager, chat)
                Box(
                    modifier =
                        Modifier
                            .weight(1f)
                            .fillMaxWidth(),
                ) {
                    LazyColumn(
                        state = listState,
                        modifier =
                            Modifier
                                .fillMaxSize()
                                .testTag("chatTimeline"),
                        verticalArrangement = Arrangement.spacedBy(0.dp, Alignment.Bottom),
                    ) {
                        itemsIndexed(visibleMessages, key = { _, message -> message.id }) { index, message ->
                            if (index == 0) {
                                LaunchedEffect(chat.chatId, message.id) {
                                    appManager.loadOlderMessages(chat.chatId)
                                }
                            }
                            val previous = visibleMessages.getOrNull(index - 1)
                            val next = visibleMessages.getOrNull(index + 1)
                            val showDayChip =
                                previous == null ||
                                    !isSameTimelineDay(
                                        previous.createdAtSecs.toLong(),
                                        message.createdAtSecs.toLong(),
                                    )
                            val isFirstInCluster = startsMessageCluster(previous, message, chat.kind)
                            val isLastInCluster = next == null || startsMessageCluster(message, next, chat.kind)

                            if (showDayChip) {
                                TimelineDaySeparator(
                                    text = formatTimelineDay(message.createdAtSecs.toLong()),
                                    floating = false,
                                )
                            }

                            MessageBubble(
                                message = message,
                                chatKind = chat.kind,
                                isFirstInCluster = isFirstInCluster,
                                isLastInCluster = isLastInCluster,
                                showFooter = showsMessageFooter(message, next, chat.kind),
                                reactions = message.reactions,
                                onReply = {
                                    editTarget = null
                                    replyTarget = message
                                    composerFocusRequester.requestFocus()
                                },
                                onForward = {
                                    appManager.startForward(forwardableMessageText(message))
                                },
                                onReact = { emoji ->
                                    appManager.dispatch(
                                        AppAction.ToggleReaction(
                                            chatId = chatId,
                                            messageId = message.id,
                                            emoji = emoji,
                                        ),
                                    )
                                },
                                onEdit = {
                                    editDraft.setTextAndPlaceCursorAtEnd(parseReplyEncodedMessage(message.body).body)
                                    editTarget = message
                                    composerFocusRequester.requestFocus()
                                },
                                onDeleteForEveryone = { deleteForEveryoneTarget = message },
                                onDelete = {
                                    if (editTarget?.id == message.id) editTarget = null
                                    appManager.dispatch(
                                        AppAction.DeleteLocalMessage(
                                            chatId = chatId,
                                            messageId = message.id,
                                        ),
                                    )
                                    if (replyTarget?.id == message.id) {
                                        replyTarget = null
                                    }
                                },
                                onScrollToQuote = {
                                    val parsedReply = parseReplyEncodedMessage(message.body).reply
                                    if (parsedReply != null) {
                                        val target = chat.messages.indexOfLast { candidate ->
                                            candidate.author == parsedReply.author &&
                                                replySnippet(candidate) == parsedReply.body &&
                                                candidate.createdAtSecs <= message.createdAtSecs &&
                                                candidate.id != message.id
                                        }
                                        if (target >= 0) {
                                            coroutineScope.launch {
                                                listState.animateScrollToItem(target)
                                            }
                                        }
                                    }
                                },
                                downloadAttachment = { attachment ->
                                    appManager.downloadAttachment(attachment)
                                },
                                onOpenImage = { data, attachment ->
                                    val imageAttachments = message.attachments.filter { it.isImage }
                                    val initialIndex = imageAttachments
                                        .indexOfFirst { it.htreeUrl == attachment.htreeUrl }
                                        .coerceAtLeast(0)
                                    imageViewerItem = ImageViewerItem(
                                        attachments = imageAttachments,
                                        initialIndex = initialIndex,
                                        initialData = data,
                                        senderName = if (message.isOutgoing) "You" else message.author,
                                        createdAtSecs = message.createdAtSecs.toLong(),
                                    )
                                },
                                chat = chat,
                                appManager = appManager,
                            )
                        }
                    }

                    if (scrollDateHeaderVisible && scrollDateHeaderLabel != null) {
                        scrollDateHeaderLabel?.let { label ->
                            TimelineDaySeparator(
                                text = label,
                                floating = true,
                                modifier =
                                    Modifier
                                        .align(Alignment.TopCenter)
                                        .padding(top = 12.dp)
                                        .testTag("chatFloatingDaySeparator"),
                            )
                        }
                    }
                }

                if (!composerBlocked && !isMessageRequest && !chat.isRemovedFromGroup) {
                    if (chat.typingIndicators.isNotEmpty()) {
                        TypingIndicatorBubble(
                            names = chat.typingIndicators.map { indicator -> indicator.displayName },
                            modifier =
                                Modifier
                                    .padding(start = 14.dp, end = 14.dp, top = 6.dp, bottom = 4.dp),
                        )
                    }
                    if (editTarget != null) {
                        Row(
                            modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp).testTag("chatEditingBanner"),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text("Editing message", modifier = Modifier.weight(1f))
                            TextButton(onClick = { editTarget = null }) { Text("Cancel") }
                        }
                    }
                    if (editTarget == null) replyTarget?.let { reply ->
                        ReplyComposerStrip(
                            message = reply,
                            onCancel = { replyTarget = null },
                        )
                    }
                }

                when {
                    chat.isRemovedFromGroup -> {
                        Text(
                            "You’re no longer in this group",
                            modifier = Modifier.fillMaxWidth().padding(18.dp).testTag("removedGroupBar"),
                            textAlign = androidx.compose.ui.text.style.TextAlign.Center,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                    composerBlocked -> {
                        BlockedComposerBar(
                            onUnblock = {
                                appManager.dispatch(AppAction.SetUserBlocked(chat.chatId, false))
                            },
                            onDelete = {
                                appManager.dispatch(AppAction.DeleteChat(chat.chatId))
                                appManager.navigateBack()
                            },
                        )
                    }
                    isMessageRequest -> {
                        MessageRequestBar(
                            displayName = chat.displayName,
                            onBlock = { showMessageRequestBlockDialog = true },
                            onBlockAndReport = { showMessageRequestBlockAndReportDialog = true },
                            onAccept = {
                                appManager.dispatch(AppAction.SetMessageRequestAccepted(chat.chatId))
                                composerFocusRequester.requestFocus()
                            },
                        )
                    }
                    else -> {
                        DirectChatComposer(chat.chatId, directCapability, {
                            appManager.dispatch(AppAction.RetryDirectChatCapability(chat.chatId))
                        }) {
                            ComposerBar(
                                draft = if (editTarget == null) draft else editDraft,
                                mentionParticipants = if (chat.kind == ChatKind.GROUP) chat.participants else emptyList(),
                                inputContentModifier = attachmentPaste.receiverModifier(
                                    enabled = editTarget == null && !capabilityBlocked && !busy.sendingMessage && !busy.uploadingAttachment,
                                    sendDirectly = sendFilesDirectly,
                                    onAttachments = { selectedAttachments = selectedAttachments + it },
                                ),
                                sendAllowed = !capabilityBlocked,
                                selectedAttachments = if (editTarget == null) selectedAttachments else emptyList(),
                                isEditing = editTarget != null,
                                sendFilesDirectly = sendFilesDirectly,
                                isSending = busy.sendingMessage,
                                isUploading = busy.uploadingAttachment,
                                uploadFraction = busy.uploadProgress?.let { progress ->
                                    if (progress.totalBytes > 0u) {
                                        (progress.bytesUploaded.toDouble() / progress.totalBytes.toDouble())
                                            .toFloat()
                                            .coerceIn(0f, 1f)
                                    } else {
                                        null
                                    }
                                },
                                focusRequester = composerFocusRequester,
                                modifier = Modifier.onGloballyPositioned { coordinates ->
                                    composerBounds = coordinates.boundsInParent()
                                },
                                onDraftChange = { value ->
                                    if (editTarget != null) return@ComposerBar
                                    if (value.isBlank()) {
                                        if (hasSentTyping) {
                                            hasSentTyping = false
                                            lastTypingSentMs = 0L
                                            appManager.dispatch(AppAction.StopTyping(chatId))
                                        }
                                    } else {
                                        val nowMs = System.currentTimeMillis()
                                        if (!capabilityBlocked && nowMs - lastTypingSentMs >= 3_000L) {
                                            lastTypingSentMs = nowMs
                                            hasSentTyping = true
                                            appManager.dispatch(AppAction.SendTyping(chatId))
                                        }
                                    }
                                },
                                onAttach = {
                                    if (chat.kind == ChatKind.DIRECT) showAttachmentSources = true
                                    else { sendFilesDirectly = false; attachmentPicker.launch(arrayOf("*/*")) }
                                },
                                onRemoveAttachment = { attachment ->
                                    attachmentPaste.remove(attachment)
                                    selectedAttachments = selectedAttachments - attachment
                                    if (selectedAttachments.none { it.path == attachment.path }) {
                                        coroutineScope.launch(Dispatchers.IO) {
                                            deleteCachedOutgoingAttachment(context.cacheDir, attachment.path)
                                        }
                                    }
                                    if (selectedAttachments.isEmpty()) sendFilesDirectly = false
                                },
                                onSend = {
                                    if (appManager.state.value.currentChat?.isRemovedFromGroup == true) return@ComposerBar
                                    editTarget?.let { target ->
                                        val text = editDraft.text.toString().trim()
                                        if (text.isNotEmpty()) {
                                            appManager.dispatch(AppAction.EditMessage(chatId, target.id, editedMessageText(target.body, text)))
                                            editTarget = null
                                        }
                                        return@ComposerBar
                                    }
                                    attachmentPaste.sent(selectedAttachments)
                                    shouldFollowLatest = true
                                    forceScrollToLatest = true
                                    val outgoingDraft = replyEncodedMessage(replyTarget, draft.text.toString().trim())
                                    replyTarget = null
                                    if (selectedAttachments.isEmpty()) {
                                        appManager.sendText(chatId, outgoingDraft)
                                    } else {
                                        appManager.dispatch(attachmentSendAction(chatId, selectedAttachments, outgoingDraft, sendFilesDirectly))
                                        sendFilesDirectly = false
                                        selectedAttachments = emptyList()
                                    }
                                    draft.setTextAndPlaceCursorAtEnd("")
                                    lastPersistedDraft = ""
                                    appManager.dispatch(AppAction.SetChatDraft(chatId, ""))
                                    if (hasSentTyping) {
                                        hasSentTyping = false
                                        lastTypingSentMs = 0L
                                        appManager.dispatch(AppAction.StopTyping(chatId))
                                    }
                                },
                            )
                        }
                    }
                }
            }

            if (showJumpToBottom) {
                // Signal-style FAB: 36dp circular surface raised over the
                // timeline with a soft shadow, sitting just above the
                // composer (~12dp gap, plus the composer's own 70dp).
                Surface(
                    modifier =
                        Modifier
                            .align(Alignment.BottomEnd)
                            .padding(end = 12.dp, bottom = 92.dp)
                            .size(36.dp)
                            .clip(CircleShape)
                            .clickable(
                                interactionSource = jumpInteractionSource,
                                indication = ripple(radius = 18.dp),
                            ) {
                                haptics.press()
                                coroutineScope.launch {
                                    listState.stopScroll()
                                    val total = chat.messages.size
                                    if (total > 0) {
                                        listState.animateScrollToItem(total - 1)
                                    }
                                }
                            }
                            .testTag("chatJumpToBottom"),
                    color = IrisTheme.palette.panelRaised,
                    shape = CircleShape,
                    shadowElevation = 4.dp,
                ) {
                    Box(contentAlignment = Alignment.Center) {
                        Icon(
                            imageVector = Icons.Rounded.KeyboardArrowDown,
                            contentDescription = "Scroll to bottom",
                            tint = MaterialTheme.colorScheme.onSurface,
                            modifier = Modifier.size(22.dp),
                        )
                    }
                }
            }

            imageViewerItem?.let { item ->
                ImageViewerDialog(
                    item = item,
                    downloadAttachment = { attachment -> appManager.downloadAttachment(attachment) },
                    onForward = { attachment ->
                        appManager.startForward(forwardableAttachmentText(attachment))
                    },
                    onDismiss = { imageViewerItem = null },
                )
            }
        }

        deleteForEveryoneTarget?.let { target ->
            AlertDialog(
                onDismissRequest = { deleteForEveryoneTarget = null },
                title = { Text("Delete for everyone?") },
                text = { Text("People who allow message deletion will see “Message deleted”.") },
                confirmButton = {
                    TextButton(onClick = {
                        appManager.dispatch(AppAction.DeleteMessageForEveryone(chatId, target.id))
                        if (replyTarget?.id == target.id) replyTarget = null
                        if (editTarget?.id == target.id) editTarget = null
                        deleteForEveryoneTarget = null
                    }) { Text("Delete for everyone") }
                },
                dismissButton = { TextButton(onClick = { deleteForEveryoneTarget = null }) { Text("Cancel") } },
            )
        }
        if (showMessageRequestBlockDialog) {
            MessageRequestBlockDialog(
                displayName = chat.displayName,
                onDismiss = { showMessageRequestBlockDialog = false },
                onBlock = {
                    appManager.dispatch(AppAction.SetUserBlocked(chat.chatId, true))
                    showMessageRequestBlockDialog = false
                },
                onReportAndBlock = {
                    reportUser(context, appManager, clipboard, chat.chatId, chat.displayName, block = true)
                    showMessageRequestBlockDialog = false
                },
                onDelete = {
                    appManager.dispatch(AppAction.DeleteChat(chat.chatId))
                    appManager.navigateBack()
                    showMessageRequestBlockDialog = false
                },
            )
        }

        if (showMessageRequestBlockAndReportDialog) {
            MessageRequestBlockAndReportDialog(
                displayName = chat.displayName,
                onDismiss = { showMessageRequestBlockAndReportDialog = false },
                onBlockAndReport = {
                    reportUser(context, appManager, clipboard, chat.chatId, chat.displayName, block = true)
                    showMessageRequestBlockAndReportDialog = false
                },
                onDelete = {
                    appManager.dispatch(AppAction.DeleteChat(chat.chatId))
                    appManager.navigateBack()
                    showMessageRequestBlockAndReportDialog = false
                },
            )
        }
    }
}

@Composable
private fun TimelineDaySeparator(
    text: String,
    floating: Boolean,
    modifier: Modifier = Modifier,
) {
    Box(
        modifier =
            modifier
                .fillMaxWidth()
                .padding(top = if (floating) 0.dp else 12.dp, bottom = if (floating) 0.dp else 13.dp),
        contentAlignment = Alignment.Center,
    ) {
        if (floating) {
            Surface(
                color = IrisTheme.palette.panelRaised,
                shape = RoundedCornerShape(18.dp),
                shadowElevation = 2.dp,
                tonalElevation = 0.dp,
            ) {
                Text(
                    text = text,
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        } else {
            Text(
                text = text,
                modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
internal fun DisappearingMessagesCard(
    currentTtlSeconds: ULong?,
    onSelect: (ULong?) -> Unit,
    modifier: Modifier = Modifier,
) {
    val haptics = rememberIrisHapticFeedback()
    IrisSectionCard(modifier = modifier) {
        Text(
            text = "Disappearing messages",
            style = MaterialTheme.typography.titleMedium,
            fontWeight = FontWeight.SemiBold,
        )
        Text(
            text = "Messages auto-delete after the chosen interval.",
            style = MaterialTheme.typography.bodySmall,
            color = IrisTheme.palette.muted,
        )
        Column {
            DisappearingMessageOptions.forEach { (label, ttlSeconds) ->
                val interactionSource = remember(ttlSeconds) { MutableInteractionSource() }
                Row(
                    modifier =
                        Modifier
                            .fillMaxWidth()
                            .clickable(
                                interactionSource = interactionSource,
                                indication = null,
                            ) {
                                haptics.press()
                                onSelect(ttlSeconds)
                            }
                            .padding(vertical = 12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Text(
                        text = label,
                        style = MaterialTheme.typography.bodyLarge,
                    )
                    if (currentTtlSeconds == ttlSeconds) {
                        Icon(
                            imageVector = Icons.Rounded.Check,
                            contentDescription = "Selected",
                            tint = MaterialTheme.colorScheme.onSurface,
                        )
                    }
                }
            }
        }
    }
}

private fun Modifier.clearFocusOnTapOutside(
    ignoredBounds: Rect?,
    onTapOutside: () -> Unit,
): Modifier =
    pointerInput(ignoredBounds, onTapOutside) {
        awaitEachGesture {
            val down = awaitFirstDown(requireUnconsumed = false, pass = PointerEventPass.Final)
            val up = waitForUpOrCancellation(pass = PointerEventPass.Final)
            if (up != null && ignoredBounds?.contains(down.position) != true) {
                onTapOutside()
            }
        }
    }

/// Scoped message search opened from the user or group details page.
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun InChatSearchSheet(
    appManager: AppManager,
    chatId: String,
    chatDisplayName: String,
    onDismiss: () -> Unit,
) {
    val state by appManager.state.collectAsStateWithLifecycle()
    var query by remember(chatId) { mutableStateOf("") }
    val focusRequester = remember { FocusRequester() }
    LaunchedEffect(Unit) {
        focusRequester.requestFocus()
    }
    val trimmed = query.trim()
    var messageSearchLimit by remember(chatId, trimmed) { mutableStateOf(InitialMessageSearchLimit) }
    var results by remember(chatId) { mutableStateOf<SearchResultSnapshot?>(null) }

    LaunchedEffect(chatId, trimmed, messageSearchLimit) {
        results =
            if (trimmed.isEmpty()) {
                null
            } else {
                appManager.search(trimmed, scopeChatId = chatId, limit = messageSearchLimit)
            }
    }

    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false),
    ) {
        Surface(
            modifier =
                Modifier
                    .fillMaxSize()
                    .testTag("inChatSearchSheet"),
            color = MaterialTheme.colorScheme.background,
        ) {
            Scaffold(
                containerColor = MaterialTheme.colorScheme.background,
                topBar = {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 8.dp, vertical = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        IconButton(onClick = onDismiss) {
                            Icon(
                                imageVector = Icons.Filled.Clear,
                                contentDescription = "Close search",
                                tint = MaterialTheme.colorScheme.onBackground,
                            )
                        }
                        TextField(
                            value = query,
                            onValueChange = { query = it },
                            modifier = Modifier
                                .weight(1f)
                                .focusRequester(focusRequester)
                                .testTag("inChatSearchField"),
                            placeholder = { Text("Search in $chatDisplayName") },
                            singleLine = true,
                            keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
                            shape = RoundedCornerShape(24.dp),
                            colors = irisTextFieldColors(containerColor = IrisTheme.palette.panelRaised),
                        )
                    }
                },
            ) { padding ->
                LazyColumn(
                    modifier = Modifier
                        .fillMaxSize()
                        .padding(padding)
                        .background(MaterialTheme.colorScheme.background),
                ) {
                    val current = results?.takeIf { it.matchesSearchRequest(trimmed, scopeChatId = chatId) }
                    if (trimmed.isEmpty()) {
                        item {
                            Box(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(vertical = 48.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = "Type to search messages in this chat.",
                                    style = MaterialTheme.typography.bodyMedium,
                                    color = IrisTheme.palette.muted,
                                )
                            }
                        }
                    } else if (current == null || current.messages.isEmpty()) {
                        item {
                            Box(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .padding(vertical = 48.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = "No matches",
                                    style = MaterialTheme.typography.bodyMedium,
                                    color = IrisTheme.palette.muted,
                                )
                            }
                        }
                    } else {
                        val nowMs = System.currentTimeMillis()
                        items(current.messages, key = { it.messageId }) { hit ->
                            val avatarData by rememberNhashImageData(appManager, hit.authorPictureUrl)
                            val avatarRequest = hit.authorPictureUrl
                                ?.takeIf { it.startsWith("http://") || it.startsWith("https://") }
                                ?.let { imageLoadRequest(
                                    originalSrc = it,
                                    preferences = state.preferences,
                                    width = 84u,
                                    height = 84u,
                                    square = true,
                                ) }
                            IrisChatListRow(
                                ownerPubkeyHex = hit.authorPubkey.takeIf { it.isNotEmpty() },
                                title = hit.authorDisplayName,
                                isMuted = false,
                                isPinned = false,
                                preview = hit.body,
                                timeLabel = formatRelativeTime(hit.createdAtSecs.toLong(), nowMs),
                                imageRequest = avatarRequest,
                                imageData = avatarData,
                                unreadCount = 0L,
                                lastMessageMine = false,
                                lastDelivery = null,
                                onClick = {
                                    onDismiss()
                                    appManager.openChatAtMessage(hit.chatId, hit.messageId)
                                },
                            )
                        }
                        if (current.messages.size.toUInt() >= messageSearchLimit) {
                            item(key = "in-chat-search-more") {
                                IrisSearchViewMoreRow {
                                    messageSearchLimit = nextMessageSearchLimit(messageSearchLimit)
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

internal fun shouldPersistChatDraft(
    lastPersistedDraft: String?,
    currentDraft: String,
): Boolean =
    if (lastPersistedDraft == null) {
        currentDraft.isNotEmpty()
    } else {
        lastPersistedDraft != currentDraft
    }
