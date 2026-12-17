package to.iris.chat.core

import java.util.Locale
import org.json.JSONObject
import to.iris.chat.rust.CurrentChatSnapshot
import to.iris.chat.rust.Router

internal const val MOBILE_PUSH_GROUP_CHAT_PREFIX = "group:"

internal fun activeNotificationChatIds(
    currentChat: CurrentChatSnapshot?,
    router: Router,
): Set<String> =
    buildSet {
        // Single source of truth — the Rust core knows what "open chat"
        // means for the router stack. Keep the alternate currentChat
        // hints below to bridge the brief moment after we navigated but
        // before Rust has emitted the new state.
        to.iris.chat.rust
            .routerOpenChatId(router)
            ?.let(::normalizedNotificationId)
            ?.let(::add)
        normalizedNotificationId(currentChat?.chatId.orEmpty())?.let(::add)
        currentChat?.groupId
            ?.let(::normalizedNotificationId)
            ?.let { groupId ->
                add("$MOBILE_PUSH_GROUP_CHAT_PREFIX$groupId")
            }
    }

private val PUSH_CHAT_ID_KEYS =
    listOf(
        "chat_id",
        "chatId",
        "conversation_id",
        "conversationId",
        "thread_id",
        "threadId",
    )

private val PUSH_GROUP_ID_KEYS =
    listOf(
        "group_id",
        "groupId",
        "group_chat_id",
        "groupChatId",
    )

private val PUSH_SENDER_KEYS =
    listOf(
        "sender_pubkey",
        "senderPubkey",
        "author_pubkey",
        "authorPubkey",
    )

internal fun pushNotificationChatCandidates(payload: JSONObject): Set<String> =
    pushNotificationChatCandidates { key -> payload.optString(key) }

internal fun pushNotificationChatCandidates(lookup: (String) -> String?): Set<String> =
    buildSet {
        PUSH_CHAT_ID_KEYS.forEach { key ->
            normalizedNotificationId(lookup(key).orEmpty())?.let(::add)
        }
        PUSH_GROUP_ID_KEYS.forEach { key ->
            normalizedNotificationId(lookup(key).orEmpty())?.let { groupId ->
                if (groupId.startsWith(MOBILE_PUSH_GROUP_CHAT_PREFIX)) {
                    add(groupId)
                } else {
                    add("$MOBILE_PUSH_GROUP_CHAT_PREFIX$groupId")
                }
            }
        }
        // Only fall back to sender/author identity when the payload does not
        // name a chat or group; otherwise an open DM with a group member would
        // falsely suppress that group's notifications.
        if (isEmpty()) {
            PUSH_SENDER_KEYS.forEach { key ->
                normalizedNotificationId(lookup(key).orEmpty())?.let(::add)
            }
        }
    }

internal fun pushNotificationDeepLinkChatId(payload: JSONObject): String? =
    pushNotificationDeepLinkChatId { key -> payload.optString(key) }

/**
 * Extracts the chat ID for notification-tap navigation, preserving original
 * casing for `group:*` identifiers (which are case-sensitive in core).
 */
internal fun pushNotificationDeepLinkChatId(lookup: (String) -> String?): String? {
    for (key in PUSH_CHAT_ID_KEYS) {
        val raw = lookup(key)?.trim().orEmpty()
        if (raw.isEmpty()) continue
        return if (raw.startsWith(MOBILE_PUSH_GROUP_CHAT_PREFIX, ignoreCase = true)) {
            val groupId = raw.substring(MOBILE_PUSH_GROUP_CHAT_PREFIX.length)
            if (groupId.isEmpty()) continue
            "$MOBILE_PUSH_GROUP_CHAT_PREFIX$groupId"
        } else {
            raw.lowercase(Locale.ROOT)
        }
    }
    for (key in PUSH_GROUP_ID_KEYS) {
        val raw = lookup(key)?.trim().orEmpty()
        if (raw.isEmpty()) continue
        val groupId =
            if (raw.startsWith(MOBILE_PUSH_GROUP_CHAT_PREFIX, ignoreCase = true)) {
                raw.substring(MOBILE_PUSH_GROUP_CHAT_PREFIX.length)
            } else {
                raw
            }
        if (groupId.isNotEmpty()) {
            return "$MOBILE_PUSH_GROUP_CHAT_PREFIX$groupId"
        }
    }
    for (key in PUSH_SENDER_KEYS) {
        val raw = lookup(key)?.trim().orEmpty()
        if (raw.isNotEmpty()) {
            return raw.lowercase(Locale.ROOT)
        }
    }
    return null
}

internal fun notificationChatIdMatches(
    activeChatId: String,
    pushChatId: String,
): Boolean {
    if (activeChatId == pushChatId) {
        return true
    }
    val activeGroupId = activeChatId.removePrefix(MOBILE_PUSH_GROUP_CHAT_PREFIX)
        .takeIf { activeChatId.startsWith(MOBILE_PUSH_GROUP_CHAT_PREFIX) }
    val pushGroupId = pushChatId.removePrefix(MOBILE_PUSH_GROUP_CHAT_PREFIX)
        .takeIf { pushChatId.startsWith(MOBILE_PUSH_GROUP_CHAT_PREFIX) }
    return when {
        activeGroupId != null && pushGroupId != null -> activeGroupId == pushGroupId
        activeGroupId != null -> activeGroupId == pushChatId
        pushGroupId != null -> activeChatId == pushGroupId
        else -> false
    }
}

private fun normalizedNotificationId(value: String): String? =
    value
        .trim()
        .takeIf { it.isNotEmpty() }
        ?.lowercase(Locale.ROOT)
