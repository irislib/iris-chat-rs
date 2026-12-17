package to.iris.chat.calls

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.media.AudioAttributes
import android.media.RingtoneManager
import android.net.Uri
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.Person
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import to.iris.chat.IrisChatApp
import to.iris.chat.MainActivity
import to.iris.chat.R
import to.iris.chat.push.PushNotificationProbe
import to.iris.chat.rust.AppAction

class IrisCallService : Service() {
    private var notificationCallId: String? = null
    private var isForeground = false
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val container = (application as IrisChatApp).container
        val call = container.callRuntime.snapshot()
        val isForegroundStart = intent?.getBooleanExtra(EXTRA_FOREGROUND_START, false) == true
        if (intent?.action == ACTION_END) {
            container.callRuntime.recordPushProbe("notification_end_action", intent.getStringExtra("callId"),
                if (call != null && call.phase != "ended" && intent.getStringExtra("callId") == call.callId)
                    "runtime_id_matches" else "runtime_id_rejected")
        }
        if (call == null || call.phase == "ended") {
            if (requiresTransientForeground(isForegroundStart, intent?.action, isForeground)) {
                startTransientForeground()
            }
            dismiss()
            return START_NOT_STICKY
        }
        if (intent?.action == ACTION_END && intent.getStringExtra("callId") == call.callId) {
            container.appManager.dispatch(AppAction.EndCall(call.callId))
            if (requiresTransientForeground(isForegroundStart, intent.action, isForeground)) {
                startTransientForeground()
            }
            dismiss()
            return START_NOT_STICKY
        }
        val incoming = call.phase == "incoming"
        val manager = getSystemService(NotificationManager::class.java)
        ensureChannels(manager)
        // The identity includes the call ID: an old OS action must never answer
        // or reject a newer call whose PendingIntent reused the same request code.
        val uri = Uri.fromParts("iris-call", call.callId, null)
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java)
            .setAction("to.iris.chat.SHOW_CALL").setData(uri).putExtra("callId", call.callId)
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        val end = PendingIntent.getService(this, 1, Intent(this, IrisCallService::class.java)
            .setAction(ACTION_END).setData(uri).putExtra("callId", call.callId), PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        val answer = PendingIntent.getActivity(this, 2, Intent(this, MainActivity::class.java)
            .setAction("to.iris.chat.ANSWER_CALL").setData(uri).putExtra("callId", call.callId)
            .putExtra(to.iris.chat.core.AppContainer.EXTRA_CALL_ANSWER_TOKEN, container.internalCallAnswerToken)
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        val person = Person.Builder().setName(call.peerName.ifBlank { "Iris call" }).setImportant(true).build()
        val notification = NotificationCompat.Builder(this, if (incoming) INCOMING_CALLS_CHANNEL_ID else ACTIVE_CALLS_CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle(call.peerName)
            .setContentText(if (incoming) "Incoming call" else if (call.phase == "connected") "Call in progress" else "Calling…")
            .setCategory(NotificationCompat.CATEGORY_CALL).setOngoing(true).setOnlyAlertOnce(true)
            .setVisibility(NotificationCompat.VISIBILITY_PUBLIC)
            .setContentIntent(open)
            .setFullScreenIntent(if (incoming) open else null, incoming)
            .setStyle(if (incoming) NotificationCompat.CallStyle.forIncomingCall(person, end, answer)
                .setIsVideo(call.videoCapable)
                else NotificationCompat.CallStyle.forOngoingCall(person, end))
            .build()
        if (incoming) notification.flags = notification.flags or Notification.FLAG_INSISTENT
        val hasMic = ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
        val hasCamera = ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
        val types = resolveCallForegroundServiceTypes(Build.VERSION.SDK_INT, call.phase, call.video, hasMic, hasCamera)
        val phoneCallOnlyType = phoneCallForegroundServiceType(Build.VERSION.SDK_INT)
        val started =
            try {
                ServiceCompat.startForeground(this, NOTIFICATION_ID, notification, types)
                true
            } catch (_: RuntimeException) {
                if (types != phoneCallOnlyType) {
                    runCatching {
                        ServiceCompat.startForeground(this, NOTIFICATION_ID, notification, phoneCallOnlyType)
                        true
                    }.getOrDefault(false)
                } else {
                    false
                }
            }
        if (started) {
            isForeground = true
            notificationCallId = call.callId
            PushNotificationProbe.recordCallEvent(this, "notification_shown", call.callId,
                call, container.appManager.call.value,
                detail = if (incoming) INCOMING_CALLS_CHANNEL_ID else ACTIVE_CALLS_CHANNEL_ID,
                notificationId = NOTIFICATION_ID)
            container.callRuntime.serviceStarted()
        } else {
            if (requiresTransientForeground(isForegroundStart, intent?.action, isForeground)) {
                startTransientForeground()
            }
            container.appManager.dispatch(AppAction.EndCall(call.callId))
            dismiss()
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        recordDismissal("service_destroyed")
        if (isForeground) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            isForeground = false
        }
        getSystemService(NotificationManager::class.java)?.cancel(NOTIFICATION_ID)
        (application as IrisChatApp).container.callRuntime.serviceStopped()
        super.onDestroy()
    }

    private fun ensureChannels(manager: NotificationManager?) {
        if (manager == null) return
        manager.createNotificationChannel(NotificationChannel(INCOMING_CALLS_CHANNEL_ID, "Incoming calls", NotificationManager.IMPORTANCE_HIGH).apply {
            setSound(RingtoneManager.getDefaultUri(RingtoneManager.TYPE_RINGTONE), AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE).build())
            enableVibration(true)
            lockscreenVisibility = Notification.VISIBILITY_PUBLIC
        })
        manager.createNotificationChannel(NotificationChannel(ACTIVE_CALLS_CHANNEL_ID, "Calls in progress", NotificationManager.IMPORTANCE_LOW))
    }

    private fun startTransientForeground() {
        if (isForeground) return
        ensureChannels(getSystemService(NotificationManager::class.java))
        val notification = NotificationCompat.Builder(this, ACTIVE_CALLS_CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_notification)
            .setContentTitle("Iris call")
            .setContentText("Ending call…")
            .setCategory(NotificationCompat.CATEGORY_CALL)
            .setOngoing(false)
            .setSilent(true)
            .build()
        runCatching {
            ServiceCompat.startForeground(this, NOTIFICATION_ID, notification, phoneCallForegroundServiceType(Build.VERSION.SDK_INT))
            isForeground = true
        }
    }

    private fun dismiss() {
        recordDismissal("dismiss")
        if (isForeground) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            isForeground = false
        }
        getSystemService(NotificationManager::class.java)?.cancel(NOTIFICATION_ID)
        stopSelf()
    }

    private fun recordDismissal(reason: String) {
        val container = (application as IrisChatApp).container
        PushNotificationProbe.recordCallEvent(this, "notification_dismissed", notificationCallId,
            container.callRuntime.snapshot(), container.appManager.call.value,
            detail = reason, notificationId = NOTIFICATION_ID)
        notificationCallId = null
    }

    companion object {
        internal const val ACTION_END = "end"
        internal const val EXTRA_FOREGROUND_START = "foregroundStart"
        private const val NOTIFICATION_ID = 7401
        private const val INCOMING_CALLS_CHANNEL_ID = "incoming-calls"
        private const val ACTIVE_CALLS_CHANNEL_ID = "active-calls"
    }
}

private val ACTIVE_CALL_MEDIA_PHASES = setOf("outgoing", "ringing", "connected")

internal fun phoneCallForegroundServiceType(sdkInt: Int): Int =
    if (sdkInt >= Build.VERSION_CODES.Q) ServiceInfo.FOREGROUND_SERVICE_TYPE_PHONE_CALL else 0

internal fun resolveCallForegroundServiceTypes(
    sdkInt: Int,
    phase: String,
    video: Boolean,
    hasMicrophonePermission: Boolean,
    hasCameraPermission: Boolean,
): Int {
    var types = phoneCallForegroundServiceType(sdkInt)
    // Reserve while-in-use access while the call's activity is visible, only
    // for permissions that are actually granted so Android 14+ never throws
    // SecurityException and missing camera degrades cleanly to voice.
    if (sdkInt >= Build.VERSION_CODES.R && phase in ACTIVE_CALL_MEDIA_PHASES) {
        if (hasMicrophonePermission) {
            types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        }
        if (video && hasCameraPermission) {
            types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
        }
    }
    return types
}

internal fun requiresTransientForeground(
    isForegroundStart: Boolean,
    action: String?,
    alreadyForeground: Boolean,
): Boolean = !alreadyForeground && (isForegroundStart || action != IrisCallService.ACTION_END)
