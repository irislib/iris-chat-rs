package to.iris.chat.ui.screens

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import to.iris.chat.rust.ChatKind
import to.iris.chat.rust.ChatThreadSnapshot

class ChatListPreviewAuthorTest {
    @Test fun groupAuthorShowsOnlyForNonEmptyMessagePreviews() {
        val group = thread(
            kind = ChatKind.GROUP,
            preview = "hi",
            author = "Remu",
        )
        assertEquals("Remu", group.chatListPreviewAuthor())
        assertEquals("You", group.copy(lastMessageAuthor = "You").chatListPreviewAuthor())
        assertNull(group.copy(draft = "unsent").chatListPreviewAuthor())
        assertNull(group.copy(isTyping = true).chatListPreviewAuthor())
        assertNull(group.copy(lastMessagePreview = "   ").chatListPreviewAuthor())
        assertNull(group.copy(lastMessagePreview = null).chatListPreviewAuthor())
        assertNull(group.copy(lastMessageAuthor = null).chatListPreviewAuthor())
    }

    @Test fun directChatHasNoAuthorPrefix() {
        val direct = thread(
            kind = ChatKind.DIRECT,
            preview = "on",
            author = null,
        )
        assertNull(direct.chatListPreviewAuthor())
    }

    private fun thread(
        kind: ChatKind,
        preview: String?,
        author: String?,
    ) = ChatThreadSnapshot(
        socialConnection = null,
        chatId = "chat-1",
        kind = kind,
        displayName = "Iris testers",
        nickname = null,
        contactNote = null,
        profileName = null,
        subtitle = null,
        pictureUrl = null,
        about = null,
        memberCount = 34u,
        lastMessagePreview = preview,
        lastMessageAuthor = author,
        lastMessageAtSecs = 100u,
        lastMessageIsOutgoing = false,
        lastMessageDelivery = null,
        unreadCount = 0u,
        isTyping = false,
        isMuted = false,
        isPinned = false,
        draft = "",
        isRequest = false,
    )
}
