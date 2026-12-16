package to.iris.chat.ui.screens

import to.iris.chat.ui.components.rememberNhashImageData

import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.ui.unit.dp
import to.iris.chat.core.AppManager
import to.iris.chat.rust.AppAction
import to.iris.chat.rust.PreferencesSnapshot
import to.iris.chat.rust.ChatKind
import to.iris.chat.rust.MessageSearchHit
import to.iris.chat.rust.ChatThreadSnapshot
import to.iris.chat.rust.FollowedUserSearchResult
import to.iris.chat.ui.components.ImageLoadRequest
import to.iris.chat.ui.components.imageLoadRequest
import to.iris.chat.ui.components.IrisChatListRow
import to.iris.chat.ui.components.formatRelativeTime
import to.iris.chat.ui.theme.IrisTheme

@Composable
internal fun SearchSectionHeader(title: String) {
    Text(
        text = title,
        modifier =
            Modifier
                .fillMaxWidth()
                .padding(start = 20.dp, end = 20.dp, top = 16.dp, bottom = 4.dp),
        style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
        color = IrisTheme.palette.muted,
    )
}

@Composable
internal fun SearchChatRow(
    appManager: AppManager,
    preferences: PreferencesSnapshot,
    chat: ChatThreadSnapshot,
) {
    val avatarData by rememberNhashImageData(appManager, chat.pictureUrl)
    IrisChatListRow(
        socialConnection = chat.socialConnection, ownerPubkeyHex = chat.chatId.takeIf { chat.kind == to.iris.chat.rust.ChatKind.DIRECT }, title = chat.displayName,
        explicitName = to.iris.chat.ui.components.explicitPersonName(chat.nickname, chat.profileName),
        isMuted = chat.isMuted,
        isPinned = chat.isPinned,
        preview = chat.chatListPreview(),
        previewAuthor = chat.chatListPreviewAuthor(),
        timeLabel = formatRelativeTime(chat.lastMessageAtSecs?.toLong(), System.currentTimeMillis()),
        imageRequest = proxiedAvatarUrl(chat.pictureUrl, preferences),
        imageData = avatarData,
        unreadCount = chat.unreadCount.toLong(),
        lastMessageMine = chat.lastMessageIsOutgoing == true,
        lastDelivery = chat.lastMessageDelivery,
        onClick = { appManager.openChat(chat.chatId) },
    )
}

@Composable
internal fun FollowedPersonSearchRow(
    appManager: AppManager,
    preferences: PreferencesSnapshot,
    person: FollowedUserSearchResult,
) {
    val avatarData by rememberNhashImageData(appManager, person.pictureUrl)
    val preview = person.profileLabel
        ?.takeIf { !it.equals(person.displayLabel, ignoreCase = true) }
        ?: person.about
        ?: ""
    IrisChatListRow(
        socialConnection = person.socialConnection, ownerPubkeyHex = person.ownerPubkeyHex, title = person.displayLabel,
        preview = preview,
        timeLabel = null,
        imageRequest = proxiedAvatarUrl(person.pictureUrl, preferences),
        imageData = avatarData,
        unreadCount = 0,
        lastMessageMine = false,
        lastDelivery = null,
        onClick = { appManager.dispatch(AppAction.CreateChat(person.ownerPubkeyHex)) },
        modifier = Modifier.testTag("personRow-${person.ownerPubkeyHex.take(12)}"),
    )
}

private fun proxiedAvatarUrl(pictureUrl: String?, preferences: PreferencesSnapshot): ImageLoadRequest? =
    pictureUrl
        ?.takeIf { it.startsWith("http://") || it.startsWith("https://") }
        ?.let { url ->
            imageLoadRequest(
                originalSrc = url,
                preferences = preferences,
                width = 84u,
                height = 84u,
                square = true,
            )
        }

@Composable
internal fun MessageSearchHitRow(
    appManager: AppManager,
    preferences: PreferencesSnapshot,
    hit: MessageSearchHit,
) {
    val avatarData by rememberNhashImageData(appManager, hit.chatPictureUrl)
    val avatarUrl =
        hit.chatPictureUrl
            ?.takeIf { it.startsWith("http://") || it.startsWith("https://") }
            ?.let { url ->
                imageLoadRequest(
                    originalSrc = url,
                    preferences = preferences,
                    width = 84u,
                    height = 84u,
                    square = true,
                )
            }
    IrisChatListRow(
        ownerPubkeyHex = hit.chatId.takeIf { hit.chatKind == ChatKind.DIRECT },
        title = hit.chatDisplayName,
        isMuted = false,
        isPinned = false,
        preview = hit.body,
        timeLabel = formatRelativeTime(hit.createdAtSecs.toLong(), System.currentTimeMillis()),
        imageRequest = avatarUrl,
        imageData = avatarData,
        unreadCount = 0L,
        lastMessageMine = false,
        lastDelivery = null,
        onClick = { appManager.openChatAtMessage(hit.chatId, hit.messageId) },
        modifier = Modifier.testTag("messageHit-${hit.messageId.take(12)}"),
    )
}
