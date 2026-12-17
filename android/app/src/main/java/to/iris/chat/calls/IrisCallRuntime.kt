package to.iris.chat.calls

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import androidx.core.content.ContextCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import to.iris.chat.core.AppManager
import to.iris.chat.push.PushNotificationProbe
import to.iris.chat.rust.AppAction
import to.iris.chat.rust.AppUpdate
import to.iris.chat.rust.CallSnapshot

class IrisCallRuntime(private val context: Context, private val app: AppManager, private val scope: CoroutineScope) {
    private val mutableRemoteVideo = MutableStateFlow<CallVideoStream?>(null)
    private val mutableLocalVideo = MutableStateFlow<CallVideoStream?>(null)
    private val mutableError = MutableStateFlow<String?>(null)
    private val mutableAnswerRequest = MutableStateFlow<String?>(null)
    val remoteVideo = mutableRemoteVideo.asStateFlow()
    val localVideo = mutableLocalVideo.asStateFlow()
    val error = mutableError.asStateFlow()
    private val mutableAudioDevices = MutableStateFlow(CallAudioDevices())
    val audioDevices = mutableAudioDevices.asStateFlow()
    val answerRequest = mutableAnswerRequest.asStateFlow()
    val canFlipCamera: Boolean by lazy { CallVideoMedia.canFlipCamera(context) }
    @Volatile private var current: CallSnapshot? = null
    @Volatile private var audio: CallAudio? = null
    @Volatile private var video: CallVideoMedia? = null
    private val tones = CallTones(context)
    private var connectedSent = false
    @Volatile private var mediaCallId: String? = null
    private var announcedId: String? = null
    @Volatile private var failedCallId: String? = null
    private var pendingPushCallId: String? = null
    private var pushRecoveryJob: kotlinx.coroutines.Job? = null
    private var serviceReady = false
    private var telecomReady = false
    private val receivedAudio = java.util.concurrent.atomic.AtomicBoolean(false)
    private val decodedVideo = java.util.concurrent.atomic.AtomicBoolean(false)
    private val sentAudio = java.util.concurrent.atomic.AtomicBoolean(false)
    private val receivedPacket = java.util.concurrent.atomic.AtomicBoolean(false)

    init {
        app.setCallMediaReceiver(::receive)
        scope.launch(Dispatchers.Main.immediate) {
            combine(app.call, app.preferences) { call, _ -> call }.collect { update(it) }
        }
    }

    fun receivePushInvite(invite: CallSnapshot) {
        // The core handles busy responses; a second invitation must not replace
        // the system call or stop media for the call already in progress.
        if (current?.let { it.phase != "ended" } == true) return
        update(invite)
        pendingPushCallId = invite.callId
        pushRecoveryJob?.cancel()
        pushRecoveryJob = scope.launch(Dispatchers.Main) {
            kotlinx.coroutines.delay(5_000)
            if (pendingPushCallId != invite.callId) return@launch
            pendingPushCallId = null
            app.dispatch(AppAction.EndCall(invite.callId))
            update(null)
        }
    }

    private fun update(call: CallSnapshot?) {
        if (pendingPushCallId != null) {
            if (call == null) return
            pendingPushCallId = null
            pushRecoveryJob?.cancel()
        }
        val wasIdle = current == null && announcedId == null && !serviceReady && !telecomReady &&
            audio == null && video == null
        current = call
        to.iris.chat.audio.VoiceMessagePlayback.setCallActive(call != null && call.phase != "ended")
        if (call == null || call.phase == "ended") {
            if (call == null && wasIdle) return
            mutableAnswerRequest.value = null
            stopMedia()
            IrisConnectionService.finishCurrent()
            context.stopService(Intent(context, IrisCallService::class.java))
            announcedId = null
            serviceReady = false
            telecomReady = false
            mutableAudioDevices.value = CallAudioDevices()
            return
        }
        if (announcedId != call.callId) {
            stopMedia()
            failedCallId = null
            mutableError.value = null
            announcedId = call.callId
            IrisConnectionService.announce(context, call)
        }
        if (call.phase == "connected") tones.stop()
        IrisConnectionService.updateCurrent(call)
        try {
            val serviceIntent = Intent(context, IrisCallService::class.java)
                .putExtra(IrisCallService.EXTRA_FOREGROUND_START, true)
            ContextCompat.startForegroundService(context, serviceIntent)
        } catch (_: RuntimeException) {
            // Some devices reject a background start; the call stays answerable in the app.
            if (call.phase == "connected") fail("Audio unavailable")
        }
        if (serviceReady) syncMedia()
    }

    internal fun serviceStarted() { serviceReady = true; syncMedia() }
    internal fun serviceStopped() { serviceReady = false; stopMedia() }
    internal fun telecomFocusChanged(ready: Boolean) {
        telecomReady = ready
        // Telecom owns the initial route and preserves connected headsets.
        if (ready && serviceReady) syncMedia() else if (!ready) stopMedia()
    }
    internal fun snapshot() = current

    internal fun recordPushProbe(stage: String, callId: String? = null, detail: String? = null) {
        PushNotificationProbe.recordCallEvent(context, stage, callId, current, app.call.value,
            pendingPushCallId, detail = detail)
    }

    private fun syncMedia() {
        val call = current ?: return
        tones.update(call.takeIf { telecomReady && failedCallId != it.callId })
        if (call.phase != "connected" || failedCallId == call.callId || !telecomReady) return
        val quality = CallQuality(app.preferences.value.callQuality, call.maxBitrateBps.toInt())
        if (mediaCallId != call.callId) {
            stopMedia()
            mediaCallId = call.callId
            if (!granted(Manifest.permission.RECORD_AUDIO)) { fail("Microphone unavailable"); return }
            try {
                audio = CallAudio(context,
                    send = { bytes, timestamp -> if (isActive(call.callId)) {
                        if (sentAudio.compareAndSet(false, true)) to.iris.chat.IrisDebugLog.d("IrisCall", "First encoded microphone frame sent")
                        app.dispatch(AppAction.SendCallMedia(call.callId, 1u, timestamp, false, bytes))
                    } },
                    failed = { if (isActive(call.callId)) fail("Audio unavailable") },
                    played = { samples -> if (samples.any { it.toInt() != 0 } && receivedAudio.compareAndSet(false, true))
                        to.iris.chat.IrisDebugLog.d("IrisCall", "First non-silent remote audio played") })
                audio?.start(call.muted)
                if (call.videoCapable) video = CallVideoMedia(context,
                    send = { bytes, timestamp, key -> if (isActive(call.callId)) app.dispatch(AppAction.SendCallMedia(call.callId, 2u, timestamp, key, bytes)) },
                    requestKey = { if (isActive(call.callId)) app.dispatch(AppAction.RequestCallKeyFrame(call.callId)) },
                    cameraFailed = { if (isActive(call.callId)) failCamera() },
                    decoded = { if (decodedVideo.compareAndSet(false, true)) to.iris.chat.IrisDebugLog.d("IrisCall", "First remote video decoded") })
                markConnected(call.callId)
            } catch (error: Exception) {
                android.util.Log.e("IrisCall", "Media startup failed", error)
                fail("Couldn’t connect call"); return
            }
        }
        audio?.muted = call.muted
        val cameraGranted = granted(Manifest.permission.CAMERA)
        if (call.video && !cameraGranted) failCamera()
        video?.update(call.video && cameraGranted, quality, call.targetBitrateBps.toInt(), call.keyFrameGeneration)
        mutableLocalVideo.value = video?.localVideo?.takeIf { call.video && cameraGranted }
        mutableRemoteVideo.value = video?.remoteVideo?.takeIf { call.remoteVideo }
    }

    private fun receive(media: AppUpdate.CallMedia) {
        if (!isActive(media.callId)) return
        when (media.kind.toInt()) {
            1 -> {
                if (receivedPacket.compareAndSet(false, true)) to.iris.chat.IrisDebugLog.d("IrisCall", "First remote audio packet queued")
                audio?.receive(media.sequence, media.data)
            }
            2 -> video?.receive(media.sequence, media.data, media.timestampUs, media.keyFrame)
        }
    }

    private fun markConnected(id: String) { scope.launch(Dispatchers.Main.immediate) {
        if (isActive(id) && !connectedSent) {
            connectedSent = true
            app.dispatch(AppAction.SetCallMediaConnected(id, true))
        }
    } }

    private fun isActive(id: String) = current?.let { it.callId == id && it.phase == "connected" && failedCallId != id && mediaCallId == id } == true

    private fun fail(message: String) { scope.launch(Dispatchers.Main.immediate) {
        failedCallId = current?.callId
        mutableError.value = message
        stopMedia()
        current?.takeIf { it.phase != "ended" }?.let { app.dispatch(AppAction.EndCall(it.callId)) }
    } }

    private fun failCamera() { scope.launch(Dispatchers.Main.immediate) {
        mutableLocalVideo.value = null
        mutableError.value = "Camera unavailable"
        if (current?.video == true) app.dispatch(AppAction.SetCallVideoEnabled(false))
    } }

    internal fun audioDevicesChanged(devices: CallAudioDevices) {
        mutableAudioDevices.value = devices
    }
    fun selectAudioDevice(id: String) {
        if (mutableAudioDevices.value.available.none { it.id == id }) return
        IrisConnectionService.selectAudioDevice(context, id) {
            android.widget.Toast.makeText(context, "Couldn’t switch audio", android.widget.Toast.LENGTH_SHORT).show()
        }
    }
    fun flipCamera() {
        val call = current ?: return
        if (!canFlipCamera || call.phase != "connected" || !call.video) return
        video?.flipCamera {
            scope.launch(Dispatchers.Main) {
                android.widget.Toast.makeText(context, "Couldn’t flip camera", android.widget.Toast.LENGTH_SHORT).show()
            }
        }
    }
    fun requestAnswer(callId: String) {
        recordPushProbe("answer_requested", callId)
        mutableAnswerRequest.value = callId
    }
    fun clearAnswerRequest() { mutableAnswerRequest.value = null }
    private fun granted(permission: String) = ContextCompat.checkSelfPermission(context, permission) == PackageManager.PERMISSION_GRANTED

    private fun stopMedia() {
        tones.stop()
        audio?.close(); audio = null
        video?.close(); video = null
        connectedSent = false
        mediaCallId = null
        receivedAudio.set(false); decodedVideo.set(false); sentAudio.set(false)
        receivedPacket.set(false)
        mutableRemoteVideo.value = null
        mutableLocalVideo.value = null
    }
}
