package to.iris.chat.core

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class AppNotificationRoutingTest {
    @Test
    fun groupPayloadDoesNotMatchSenderDmSuppressionWhileDmFallbackStillWorks() {
        val alice = "a".repeat(64)
        val groupPayload = mapOf(
            "group_id" to "TeamAlpha42",
            "sender_pubkey" to alice,
        )
        val groupCandidates = pushNotificationChatCandidates { groupPayload[it] }
        assertEquals(setOf("group:teamalpha42"), groupCandidates)
        assertFalse(groupCandidates.any { notificationChatIdMatches(alice, it) })
        assertTrue(groupCandidates.any { notificationChatIdMatches("group:teamalpha42", it) })

        val dmWithoutChatId = mapOf("sender_pubkey" to alice.uppercase())
        assertEquals(setOf(alice), pushNotificationChatCandidates { dmWithoutChatId[it] })
    }

    @Test
    fun deepLinkPreservesMixedCaseGroupIdsAndNormalizesDirectChatIds() {
        val withGroupChatId = mapOf("chat_id" to "group:MixedCaseGroup_9X", "sender_pubkey" to "a".repeat(64))
        assertEquals("group:MixedCaseGroup_9X", pushNotificationDeepLinkChatId { withGroupChatId[it] })

        val withBareGroupId = mapOf("group_id" to "MixedCaseGroup_9X", "sender_pubkey" to "a".repeat(64))
        assertEquals("group:MixedCaseGroup_9X", pushNotificationDeepLinkChatId { withBareGroupId[it] })

        val dmPayload = mapOf("chat_id" to "ABCD".repeat(16))
        assertEquals("abcd".repeat(16), pushNotificationDeepLinkChatId { dmPayload[it] })
    }
}
