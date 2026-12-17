package to.iris.chat.ui.components

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class IrisAvatarDecodeTest {
    @Test
    fun avatarSamplingDownscalesSkinnyOversizedImagesAndClampsTextureAndMemoryBounds() {
        // Ultra-wide 20000x100 banner must still be sampled down (using ||, not &&).
        val sample = avatarSampleSize(width = 20_000, height = 100, targetSizePx = 128)
        assertTrue("expected aggressive downsampling, got $sample", sample >= 64)
        assertTrue(20_000 / sample <= 4096)

        val (clampedW, clampedH) =
            clampedBitmapDimensions(
                width = 8192,
                height = 200,
                byteCount = 8192 * 200 * 4,
            )
        assertEquals(4096, clampedW)
        assertEquals(100, clampedH)

        // 4096x4096 ARGB_8888 is 64 MB > 48 MB limit and must be scaled down.
        val (memW, memH) =
            clampedBitmapDimensions(
                width = 4096,
                height = 4096,
                byteCount = 4096 * 4096 * 4,
            )
        assertTrue(memW <= 4096 && memH <= 4096)
        assertTrue(memW.toLong() * memH.toLong() * 4L <= MAX_AVATAR_RENDER_BYTES)
    }
}
