package to.iris.chat.push

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import to.iris.chat.rust.MobilePushNotificationResolution

class PushNotificationProbeTest {
    @Test
    fun releaseModeNeverPersistsPlaintextReturnsEmptySnapshotAndPurgesStalePrefs() {
        val store = FakePushProbeStore()
        val resolution =
            MobilePushNotificationResolution(
                shouldShow = true,
                title = "Alice",
                body = "Secret plaintext",
                payloadJson = """{"chat_id":"abc"}""",
            )

        // Release builds must ignore all probe writes and return null/empty snapshots.
        PushNotificationProbe.recordReceived(store, """{"raw":1}""", resolution, debugBuild = false)
        PushNotificationProbe.recordError(store, """{"raw":1}""", IllegalStateException("boom"), debugBuild = false)
        PushNotificationProbe.recordNotificationShown(store, 42, debugBuild = false)
        PushNotificationProbe.recordNotificationBlocked(store, "active_chat_open", debugBuild = false)
        assertTrue(store.values.isEmpty())
        assertNull(PushNotificationProbe.snapshotFields(store, debugBuild = false))

        // Debug builds record normally and purgeIfRelease is a no-op in debug.
        PushNotificationProbe.recordReceived(store, """{"raw":1}""", resolution, debugBuild = true, nowMs = 123L)
        PushNotificationProbe.recordNotificationShown(store, 42, debugBuild = true, nowMs = 456L)
        val debugSnapshot = PushNotificationProbe.snapshotFields(store, debugBuild = true)
        assertNotNull(debugSnapshot)
        assertEquals("Secret plaintext", debugSnapshot?.get("body"))
        assertEquals(42, debugSnapshot?.get("notification_id"))

        PushNotificationProbe.purgeIfRelease(store, debugBuild = true)
        assertFalse(store.deleted)
        assertFalse(store.values.isEmpty())

        // Upgraded release startup wipes previously leaked plaintext preferences.
        PushNotificationProbe.purgeIfRelease(store, debugBuild = false)
        assertTrue(store.deleted)
        assertTrue(store.values.isEmpty())
    }

    private class FakePushProbeStore : PushNotificationProbe.PushProbeStore {
        val values = linkedMapOf<String, Any>()
        var deleted = false

        override fun edit(block: PushNotificationProbe.PushProbeStore.Editor.() -> Unit) {
            object : PushNotificationProbe.PushProbeStore.Editor {
                override fun putLong(key: String, value: Long) { values[key] = value }
                override fun putInt(key: String, value: Int) { values[key] = value }
                override fun putBoolean(key: String, value: Boolean) { values[key] = value }
                override fun putString(key: String, value: String) { values[key] = value }
                override fun remove(key: String) { values.remove(key) }
            }.block()
        }

        override fun getLong(key: String, default: Long): Long = values[key] as? Long ?: default
        override fun getInt(key: String, default: Int): Int = values[key] as? Int ?: default
        override fun getBoolean(key: String, default: Boolean): Boolean = values[key] as? Boolean ?: default
        override fun getString(key: String, default: String): String = values[key] as? String ?: default

        override fun clearAndDelete() {
            values.clear()
            deleted = true
        }
    }
}
