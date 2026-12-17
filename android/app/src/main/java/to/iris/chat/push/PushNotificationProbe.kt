package to.iris.chat.push

import android.app.Notification
import android.app.NotificationManager
import android.content.Context
import java.security.MessageDigest
import org.json.JSONArray
import org.json.JSONObject
import to.iris.chat.BuildConfig
import to.iris.chat.rust.CallSnapshot
import to.iris.chat.rust.MobilePushNotificationResolution

object PushNotificationProbe {
    /** Local, opt-in diagnostics only; never enabled by a push or production preference. */
    @Synchronized
    fun armCallProbe(context: Context) {
        if (!BuildConfig.DEBUG) return
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit()
            .putBoolean(KEY_CALL_PROBE_ENABLED, true)
            .putString(KEY_CALL_EVENTS, "[]")
            .commit()
    }

    @Synchronized
    fun disarmCallProbe(context: Context) {
        if (!BuildConfig.DEBUG) return
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit()
            .putBoolean(KEY_CALL_PROBE_ENABLED, false).commit()
    }

    @Synchronized
    fun recordCallEvent(
        context: Context,
        stage: String,
        callId: String? = null,
        runtimeCall: CallSnapshot? = null,
        coreCall: CallSnapshot? = null,
        pendingCallId: String? = null,
        previewCall: CallSnapshot? = null,
        rawPayloadJson: String? = null,
        detail: String? = null,
        notificationId: Int? = null,
    ) {
        if (!BuildConfig.DEBUG) return
        // Diagnostics must never alter call delivery if storage is unavailable.
        runCatching {
            val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            if (!prefs.getBoolean(KEY_CALL_PROBE_ENABLED, false)) return
            val state = JSONObject()
                .put("runtime_call", callState(runtimeCall))
                .put("core_call", callState(coreCall))
                .put("pending_call_id", pendingCallId ?: JSONObject.NULL)
            val event = JSONObject()
                .put("stage", stage)
                .put("call_id", callId ?: JSONObject.NULL)
                .put("state", state)
                .put("state_sha256", sha256(state.toString()))
                .put("preview_call", callState(previewCall))
                .put("detail", detail ?: JSONObject.NULL)
                .put("notification_id", notificationId ?: JSONObject.NULL)
            rawPayloadJson?.let { raw ->
                event.put("raw_payload_json", raw).put("raw_payload_sha256", sha256(raw))
                val outer = JSONObject(raw).opt("event")
                val parsed = if (outer is String) JSONObject(outer) else outer as? JSONObject
                event.put("outer_event_id", parsed?.optString("id") ?: JSONObject.NULL)
            }
            val previous = JSONArray(prefs.getString(KEY_CALL_EVENTS, "[]"))
            val fingerprint = sha256(event.toString())
            if (previous.optJSONObject(previous.length() - 1)?.optString("record_sha256") == fingerprint) return
            event.put("record_sha256", fingerprint).put("at_ms", System.currentTimeMillis())
            val events = JSONArray()
            for (index in maxOf(0, previous.length() - MAX_CALL_EVENTS + 1) until previous.length()) {
                events.put(previous.get(index))
            }
            events.put(event)
            // Persist before FCM releases its wake lease or a test kills the process.
            prefs.edit().putString(KEY_CALL_EVENTS, events.toString()).commit()
        }
    }

    private fun callState(call: CallSnapshot?): Any = call?.let {
        JSONObject().put("call_id", it.callId).put("phase", it.phase)
            .put("outgoing", it.outgoing).put("video", it.video)
            .put("media_connected", it.mediaConnected).put("end_reason", it.endReason ?: JSONObject.NULL)
    } ?: JSONObject.NULL

    private fun sha256(value: String): String = MessageDigest.getInstance("SHA-256")
        .digest(value.toByteArray(Charsets.UTF_8)).joinToString("") { "%02x".format(it.toInt() and 0xff) }

    fun clear(context: Context) {
        if (!BuildConfig.DEBUG) return
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit().clear().apply()
        context.getSystemService(NotificationManager::class.java)?.cancelAll()
    }

    /** Wipes any stale debug-probe preferences on release builds (e.g. after an upgrade). */
    fun purgeInRelease(context: Context) {
        if (BuildConfig.DEBUG) return
        purgeIfRelease(AndroidPushProbeStore(context), debugBuild = false)
    }

    fun recordReceived(
        context: Context,
        rawPayloadJson: String,
        resolution: MobilePushNotificationResolution,
    ) {
        if (!BuildConfig.DEBUG) return
        recordReceived(
            store = AndroidPushProbeStore(context),
            rawPayloadJson = rawPayloadJson,
            resolution = resolution,
            debugBuild = BuildConfig.DEBUG,
        )
    }

    fun recordError(
        context: Context,
        rawPayloadJson: String,
        error: Throwable,
    ) {
        if (!BuildConfig.DEBUG) return
        recordError(
            store = AndroidPushProbeStore(context),
            rawPayloadJson = rawPayloadJson,
            error = error,
            debugBuild = BuildConfig.DEBUG,
        )
    }

    fun recordNotificationShown(
        context: Context,
        notificationId: Int,
    ) {
        if (!BuildConfig.DEBUG) return
        recordNotificationShown(
            store = AndroidPushProbeStore(context),
            notificationId = notificationId,
            debugBuild = BuildConfig.DEBUG,
        )
    }

    fun recordNotificationBlocked(
        context: Context,
        reason: String,
    ) {
        if (!BuildConfig.DEBUG) return
        recordNotificationBlocked(
            store = AndroidPushProbeStore(context),
            reason = reason,
            debugBuild = BuildConfig.DEBUG,
        )
    }

    fun snapshot(context: Context): JSONObject {
        if (!BuildConfig.DEBUG) return JSONObject()
        val store = AndroidPushProbeStore(context)
        val fields = snapshotFields(store, debugBuild = BuildConfig.DEBUG) ?: return JSONObject()
        val notificationId = fields[KEY_NOTIFICATION_ID] as Int
        val activeNotification = activeNotificationSnapshot(context, notificationId)
        return JSONObject()
            .put("received_at_ms", fields[KEY_RECEIVED_AT_MS])
            .put("shown_at_ms", fields[KEY_SHOWN_AT_MS])
            .put("notification_id", notificationId)
            .put("raw_payload_json", fields[KEY_RAW_PAYLOAD_JSON])
            .put("should_show", fields[KEY_SHOULD_SHOW])
            .put("title", fields[KEY_TITLE])
            .put("body", fields[KEY_BODY])
            .put("resolved_payload_json", fields[KEY_RESOLVED_PAYLOAD_JSON])
            .put("error", fields[KEY_ERROR])
            .put("blocked_reason", fields[KEY_BLOCKED_REASON])
            .put("active_notification", activeNotification)
            .put("call_probe_enabled", fields[KEY_CALL_PROBE_ENABLED])
            .put("call_events", JSONArray(fields[KEY_CALL_EVENTS] as String))
    }

    internal interface PushProbeStore {
        fun edit(block: Editor.() -> Unit)
        fun getLong(key: String, default: Long): Long
        fun getInt(key: String, default: Int): Int
        fun getBoolean(key: String, default: Boolean): Boolean
        fun getString(key: String, default: String): String
        fun clearAndDelete()

        interface Editor {
            fun putLong(key: String, value: Long)
            fun putInt(key: String, value: Int)
            fun putBoolean(key: String, value: Boolean)
            fun putString(key: String, value: String)
            fun remove(key: String)
        }
    }

    private class AndroidPushProbeStore(private val context: Context) : PushProbeStore {
        private val prefs
            get() = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

        override fun edit(block: PushProbeStore.Editor.() -> Unit) {
            val editor = prefs.edit()
            object : PushProbeStore.Editor {
                override fun putLong(key: String, value: Long) { editor.putLong(key, value) }
                override fun putInt(key: String, value: Int) { editor.putInt(key, value) }
                override fun putBoolean(key: String, value: Boolean) { editor.putBoolean(key, value) }
                override fun putString(key: String, value: String) { editor.putString(key, value) }
                override fun remove(key: String) { editor.remove(key) }
            }.block()
            editor.apply()
        }

        override fun getLong(key: String, default: Long): Long = prefs.getLong(key, default)
        override fun getInt(key: String, default: Int): Int = prefs.getInt(key, default)
        override fun getBoolean(key: String, default: Boolean): Boolean = prefs.getBoolean(key, default)
        override fun getString(key: String, default: String): String = prefs.getString(key, default) ?: default

        override fun clearAndDelete() {
            runCatching {
                prefs.edit().clear().commit()
                context.deleteSharedPreferences(PREFS_NAME)
            }
        }
    }

    internal fun purgeIfRelease(
        store: PushProbeStore,
        debugBuild: Boolean,
    ) {
        if (debugBuild) return
        store.clearAndDelete()
    }

    internal fun recordReceived(
        store: PushProbeStore,
        rawPayloadJson: String,
        resolution: MobilePushNotificationResolution,
        debugBuild: Boolean,
        nowMs: Long = System.currentTimeMillis(),
    ) {
        if (!debugBuild) return
        store.edit {
            putLong(KEY_RECEIVED_AT_MS, nowMs)
            putString(KEY_RAW_PAYLOAD_JSON, rawPayloadJson)
            putBoolean(KEY_SHOULD_SHOW, resolution.shouldShow)
            putString(KEY_TITLE, resolution.title)
            putString(KEY_BODY, resolution.body)
            putString(KEY_RESOLVED_PAYLOAD_JSON, resolution.payloadJson)
            remove(KEY_ERROR)
        }
    }

    internal fun recordError(
        store: PushProbeStore,
        rawPayloadJson: String,
        error: Throwable,
        debugBuild: Boolean,
        nowMs: Long = System.currentTimeMillis(),
    ) {
        if (!debugBuild) return
        store.edit {
            putLong(KEY_RECEIVED_AT_MS, nowMs)
            putString(KEY_RAW_PAYLOAD_JSON, rawPayloadJson)
            putString(KEY_ERROR, error.toString())
        }
    }

    internal fun recordNotificationShown(
        store: PushProbeStore,
        notificationId: Int,
        debugBuild: Boolean,
        nowMs: Long = System.currentTimeMillis(),
    ) {
        if (!debugBuild) return
        store.edit {
            putLong(KEY_SHOWN_AT_MS, nowMs)
            putInt(KEY_NOTIFICATION_ID, notificationId)
            remove(KEY_BLOCKED_REASON)
        }
    }

    internal fun recordNotificationBlocked(
        store: PushProbeStore,
        reason: String,
        debugBuild: Boolean,
    ) {
        if (!debugBuild) return
        store.edit {
            putString(KEY_BLOCKED_REASON, reason)
        }
    }

    internal fun snapshotFields(
        store: PushProbeStore,
        debugBuild: Boolean,
    ): Map<String, Any>? {
        if (!debugBuild) return null
        return mapOf(
            KEY_RECEIVED_AT_MS to store.getLong(KEY_RECEIVED_AT_MS, 0L),
            KEY_SHOWN_AT_MS to store.getLong(KEY_SHOWN_AT_MS, 0L),
            KEY_NOTIFICATION_ID to store.getInt(KEY_NOTIFICATION_ID, -1),
            KEY_RAW_PAYLOAD_JSON to store.getString(KEY_RAW_PAYLOAD_JSON, ""),
            KEY_SHOULD_SHOW to store.getBoolean(KEY_SHOULD_SHOW, false),
            KEY_TITLE to store.getString(KEY_TITLE, ""),
            KEY_BODY to store.getString(KEY_BODY, ""),
            KEY_RESOLVED_PAYLOAD_JSON to store.getString(KEY_RESOLVED_PAYLOAD_JSON, ""),
            KEY_ERROR to store.getString(KEY_ERROR, ""),
            KEY_BLOCKED_REASON to store.getString(KEY_BLOCKED_REASON, ""),
            KEY_CALL_PROBE_ENABLED to store.getBoolean(KEY_CALL_PROBE_ENABLED, false),
            KEY_CALL_EVENTS to store.getString(KEY_CALL_EVENTS, "[]"),
        )
    }

    private fun activeNotificationSnapshot(
        context: Context,
        notificationId: Int,
    ): JSONObject {
        if (notificationId < 0) {
            return JSONObject()
        }
        val manager = context.getSystemService(NotificationManager::class.java) ?: return JSONObject()
        val statusBarNotification =
            manager.activeNotifications.firstOrNull { it.id == notificationId } ?: return JSONObject()
        val notification = statusBarNotification.notification
        return JSONObject()
            .put("id", statusBarNotification.id)
            .put("tag", statusBarNotification.tag ?: "")
            .put("title", notification.extras.getCharSequence(Notification.EXTRA_TITLE)?.toString() ?: "")
            .put("text", notification.extras.getCharSequence(Notification.EXTRA_TEXT)?.toString() ?: "")
    }

    private const val PREFS_NAME = "iris_push_probe"
    private const val KEY_CALL_PROBE_ENABLED = "call_probe_enabled"
    private const val KEY_CALL_EVENTS = "call_events"
    private const val MAX_CALL_EVENTS = 128
    private const val KEY_RECEIVED_AT_MS = "received_at_ms"
    private const val KEY_SHOWN_AT_MS = "shown_at_ms"
    private const val KEY_NOTIFICATION_ID = "notification_id"
    private const val KEY_RAW_PAYLOAD_JSON = "raw_payload_json"
    private const val KEY_SHOULD_SHOW = "should_show"
    private const val KEY_TITLE = "title"
    private const val KEY_BODY = "body"
    private const val KEY_RESOLVED_PAYLOAD_JSON = "resolved_payload_json"
    private const val KEY_ERROR = "error"
    private const val KEY_BLOCKED_REASON = "blocked_reason"
}
