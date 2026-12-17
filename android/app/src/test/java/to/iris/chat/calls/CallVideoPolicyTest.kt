package to.iris.chat.calls

import android.content.pm.ServiceInfo
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.webrtc.RendererCommon

class CallVideoPolicyTest {
    @Test fun encoderUsesThreeSecondKeyframeCadenceWithoutDoubleTriggering() {
        assertEquals(3, CallAvc.I_FRAME_INTERVAL_SECONDS)
        assertFalse(shouldRequestPeriodicKey(lastKeyAtMs = 0L, nowMs = 5_000L))
        assertFalse(shouldRequestPeriodicKey(lastKeyAtMs = 1_000L, nowMs = 2_000L))
        assertFalse(shouldRequestPeriodicKey(lastKeyAtMs = 1_000L, nowMs = 3_999L))
        assertTrue(shouldRequestPeriodicKey(lastKeyAtMs = 1_000L, nowMs = 4_000L))
    }

    @Test fun remoteVideoFitsWithoutCroppingWhileLocalPipFills() {
        assertEquals(RendererCommon.ScalingType.SCALE_ASPECT_FIT, callVideoScalingType(overlay = false))
        assertEquals(RendererCommon.ScalingType.SCALE_ASPECT_FILL, callVideoScalingType(overlay = true))
    }

    @Test fun mirrorsFrontFacingCameraAndUnmirrorsRearFallback() {
        assertTrue(shouldMirrorCamera(isFrontFacing = true))
        assertFalse(shouldMirrorCamera(isFrontFacing = false))
    }

    @Test fun callForegroundServiceTypesGateMicAndCameraOnGrantedPermissions() {
        val phoneCall = ServiceInfo.FOREGROUND_SERVICE_TYPE_PHONE_CALL
        val mic = ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        val cam = ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA

        assertEquals(
            phoneCall or mic or cam,
            resolveCallForegroundServiceTypes(34, "connected", video = true, hasMicrophonePermission = true, hasCameraPermission = true),
        )
        // Missing CAMERA degrades to PHONE_CALL|MICROPHONE instead of crashing Android 14+.
        assertEquals(
            phoneCall or mic,
            resolveCallForegroundServiceTypes(34, "connected", video = true, hasMicrophonePermission = true, hasCameraPermission = false),
        )
        // Missing RECORD_AUDIO falls back to PHONE_CALL alone.
        assertEquals(
            phoneCall,
            resolveCallForegroundServiceTypes(34, "outgoing", video = false, hasMicrophonePermission = false, hasCameraPermission = false),
        )
        assertEquals(
            phoneCall,
            resolveCallForegroundServiceTypes(34, "incoming", video = true, hasMicrophonePermission = true, hasCameraPermission = true),
        )
    }

    @Test fun transientForegroundSatisfiesStartForegroundContractBeforeEarlyDismiss() {
        assertTrue(requiresTransientForeground(isForegroundStart = true, action = null, alreadyForeground = false))
        assertTrue(requiresTransientForeground(isForegroundStart = true, action = IrisCallService.ACTION_END, alreadyForeground = false))
        assertFalse(requiresTransientForeground(isForegroundStart = false, action = IrisCallService.ACTION_END, alreadyForeground = false))
        assertFalse(requiresTransientForeground(isForegroundStart = true, action = null, alreadyForeground = true))
    }

    @Test fun cameraFlipSelectsPrimaryOppositeFacingAndSkipsAuxiliaryLenses() {
        val multiLens = listOf(
            CallCameraDevice("0", isFrontFacing = false, isBackFacing = true),
            CallCameraDevice("1", isFrontFacing = true, isBackFacing = false),
            CallCameraDevice("2", isFrontFacing = false, isBackFacing = true),
            CallCameraDevice("3", isFrontFacing = false, isBackFacing = true),
        )
        assertTrue(hasOpposingCallCameras(multiLens))
        val initial = selectInitialCallCamera(multiLens)
        assertEquals("1", initial?.name)
        assertEquals("0", selectOppositeCallCamera(multiLens, currentIsFrontFacing = true, currentCameraName = "1")?.name)
        assertEquals("1", selectOppositeCallCamera(multiLens, currentIsFrontFacing = false, currentCameraName = "0")?.name)

        val backOnlyMultiLens = listOf(
            CallCameraDevice("0", isFrontFacing = false, isBackFacing = true),
            CallCameraDevice("2", isFrontFacing = false, isBackFacing = true),
        )
        assertFalse(hasOpposingCallCameras(backOnlyMultiLens))
        assertNull(selectOppositeCallCamera(backOnlyMultiLens, currentIsFrontFacing = false, currentCameraName = "0"))
    }

    @Test fun flipCameraControlOnlyShowsWhileConnected() {
        assertFalse(shouldShowFlipCameraControl(videoCapable = true, videoAllowed = true, videoEnabled = true, canFlipCamera = true, phase = "outgoing"))
        assertFalse(shouldShowFlipCameraControl(videoCapable = true, videoAllowed = true, videoEnabled = true, canFlipCamera = true, phase = "ringing"))
        assertTrue(shouldShowFlipCameraControl(videoCapable = true, videoAllowed = true, videoEnabled = true, canFlipCamera = true, phase = "connected"))
    }
}
