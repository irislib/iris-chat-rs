package to.iris.chat.calls

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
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
}
