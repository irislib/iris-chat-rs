package to.iris.chat.audio

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class VoiceMessagePlaybackTest {
    @Test
    fun unknownDurationNeverProducesNegativeRangeOrSeekCrash() {
        assertEquals(0f, normalizedPlaybackDurationSeconds(-1), 0f)
        assertEquals(0f, normalizedPlaybackDurationSeconds(0), 0f)
        assertEquals(12.5f, normalizedPlaybackDurationSeconds(12_500), 0.001f)

        assertFalse(shouldResetBeforeStart(elapsedSeconds = 0f, durationSeconds = 0f))
        assertFalse(shouldResetBeforeStart(elapsedSeconds = 5f, durationSeconds = 10f))
        assertTrue(shouldResetBeforeStart(elapsedSeconds = 9.96f, durationSeconds = 10f))

        assertNull(clampedSeekSeconds(0f, durationSeconds = 0f))
        assertNull(clampedSeekSeconds(1f, durationSeconds = -0.001f))
        assertNull(clampedSeekSeconds(Float.NaN, durationSeconds = 10f))
        assertEquals(0f, clampedSeekSeconds(-2f, durationSeconds = 10f) ?: -1f, 0f)
        assertEquals(10f, clampedSeekSeconds(15f, durationSeconds = 10f) ?: -1f, 0f)
    }
}
