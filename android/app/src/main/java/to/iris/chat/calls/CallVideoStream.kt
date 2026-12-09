package to.iris.chat.calls

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.wrapContentSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.viewinterop.AndroidView
import java.util.concurrent.CopyOnWriteArrayList
import org.webrtc.EglBase
import org.webrtc.RendererCommon
import org.webrtc.SurfaceViewRenderer
import org.webrtc.VideoFrame
import org.webrtc.VideoSink

/** Decoded and captured frames share the same native surface renderer. */
class CallVideoStream internal constructor(internal val egl: EglBase.Context, mirror: Boolean) : VideoSink {
    @Volatile private var mirrored = mirror
    private val sinks = CopyOnWriteArrayList<VideoSink>()
    internal val mirror: Boolean get() = mirrored
    internal fun setMirror(enabled: Boolean) {
        mirrored = enabled
        sinks.forEach { sink -> (sink as? SurfaceViewRenderer)?.setMirror(enabled) }
    }
    internal fun add(sink: VideoSink) {
        (sink as? SurfaceViewRenderer)?.setMirror(mirrored)
        sinks.add(sink)
    }
    internal fun remove(sink: VideoSink) { sinks.remove(sink) }
    internal fun close() { sinks.clear() }
    override fun onFrame(frame: VideoFrame) { sinks.forEach { it.onFrame(frame) } }
}

@Composable
internal fun CallVideo(stream: CallVideoStream, modifier: Modifier = Modifier, overlay: Boolean = false) {
    val context = LocalContext.current
    val renderer = remember(stream, overlay) {
        SurfaceViewRenderer(context).apply {
            init(stream.egl, null)
            setMirror(stream.mirror)
            setEnableHardwareScaler(true)
            setScalingType(callVideoScalingType(overlay))
            setZOrderMediaOverlay(overlay)
        }
    }
    DisposableEffect(stream, renderer) {
        stream.add(renderer)
        onDispose { stream.remove(renderer); renderer.release() }
    }
    if (overlay) {
        AndroidView(factory = { renderer }, modifier = modifier)
    } else {
        // Let SurfaceViewRenderer.onMeasure receive AT_MOST bounds so SCALE_ASPECT_FIT
        // preserves the full remote aspect ratio instead of center-cropping to fillMaxSize.
        Box(modifier = modifier, contentAlignment = Alignment.Center) {
            AndroidView(factory = { renderer }, modifier = Modifier.wrapContentSize())
        }
    }
}

internal fun callVideoScalingType(overlay: Boolean): RendererCommon.ScalingType =
    if (overlay) RendererCommon.ScalingType.SCALE_ASPECT_FILL
    else RendererCommon.ScalingType.SCALE_ASPECT_FIT

internal fun shouldMirrorCamera(isFrontFacing: Boolean): Boolean = isFrontFacing
