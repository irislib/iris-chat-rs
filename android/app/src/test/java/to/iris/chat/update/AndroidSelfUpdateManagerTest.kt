package to.iris.chat.update

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.File
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AndroidSelfUpdateManagerTest {
    @Test
    fun versionIsNewerHandlesDateBasedTags() {
        // Iris ships date-based release tags. Only versions whose first part
        // crosses the dev/release threshold are considered comparable.
        assertTrue(versionIsNewer("v2026.5.18.6", "2026.5.18.5"))
        assertTrue(versionIsNewer("v2026.6.1", "v2026.5.18.5"))
        assertFalse(versionIsNewer("v2026.5.18.5", "2026.5.18.5"))
        assertFalse(versionIsNewer("v2026.5.18.4", "2026.5.18.5"))
    }

    @Test
    fun versionIsNewerTreatsPreReleaseVersionsAsDevPlaceholders() {
        // 0.x.y is the default versionName until a release config is applied.
        // The updater must not claim an update is available in that state.
        assertFalse(versionIsNewer("v2026.5.18.5", "0.1.0"))
        assertFalse(versionIsNewer("v2026.5.18.5", ""))
    }

    @Test
    fun resolveAssetUrlJoinsRelativePaths() {
        val manifest =
            "https://upload.iris.to/npub.../releases%2Firis-chat-rs/latest/release.json"
        val joined = resolveAssetUrl(manifest, "assets/iris-chat-v2026.5.18.5-android-arm64.apk")
        assertTrue(
            "expected joined URL to keep manifest base, got: $joined",
            joined.endsWith("/latest/assets/iris-chat-v2026.5.18.5-android-arm64.apk"),
        )
    }

    @Test
    fun formatDownloadProgressReportsPercentageAndMegabytes() {
        val large = formatDownloadProgress("v2026.11.17", 12_400_000L, 36_200_000L)
        assertEquals("Downloading v2026.11.17… 34%", large.status)
        assertEquals("12 MB of 36 MB", large.detail)
        assertEquals(0.3425f, large.progress ?: 0f, 0.001f)

        val small = formatDownloadProgress("v2026.11.17", 3_400_000L, 8_500_000L)
        assertEquals("Downloading v2026.11.17… 40%", small.status)
        assertEquals("3.4 MB of 8.5 MB", small.detail)
        assertEquals(0.4f, small.progress ?: 0f, 0.001f)

        val unknown = formatDownloadProgress("v2026.11.17", 5_200_000L, null)
        assertEquals("Downloading v2026.11.17… 5.2 MB", unknown.status)
        assertEquals("", unknown.detail)
        assertNull(unknown.progress)
    }

    @Test
    fun copyStreamWithProgressThrottlesAndEmitsFinalTick() {
        val payload = ByteArray(100_000) { (it % 251).toByte() }
        val out = ByteArrayOutputStream()
        var now = 1_000L
        val ticks = mutableListOf<Pair<Long, Long?>>()
        copyStreamWithProgress(
            input = ByteArrayInputStream(payload),
            output = out,
            contentLength = payload.size.toLong(),
            maxBytes = 1_000_000L,
            throttleMs = 150L,
            clockMs = {
                val current = now
                now += 100L
                current
            },
            onProgress = { done, total -> ticks.add(done to total) },
        )
        assertEquals(payload.size, out.size())
        assertEquals(0L to payload.size.toLong(), ticks.first())
        assertEquals(payload.size.toLong() to payload.size.toLong(), ticks.last())
        assertTrue("expected intermediate throttled tick, got $ticks", ticks.size >= 3)
    }

    @Test
    fun runSelfUpdateDownloadEmitsProgressVerifyingAndClearsOnFinishOrFailure() = runBlocking {
        val tempFile = File.createTempFile("iris-update-test", ".apk")
        tempFile.deleteOnExit()

        val state =
            MutableStateFlow(
                AndroidSelfUpdateState(
                    supported = true,
                    available = true,
                    version = "v2026.11.17",
                ),
            )
        var observedVerifying: AndroidSelfUpdateState? = null
        var observedHalfway: AndroidSelfUpdateState? = null
        val result =
            runSelfUpdateDownload(
                stateFlow = state,
                download = { onProgress ->
                    onProgress(0L, 10_000_000L)
                    onProgress(5_000_000L, 10_000_000L)
                    observedHalfway = state.value
                    onProgress(10_000_000L, 10_000_000L)
                    tempFile
                },
                verify = {
                    observedVerifying = state.value
                },
            )
        assertEquals(tempFile, result)
        assertEquals("Downloading v2026.11.17… 50%", observedHalfway?.status)
        assertEquals("5.0 MB of 10 MB", observedHalfway?.detail)
        assertEquals(0.5f, observedHalfway?.downloadProgress ?: 0f, 0.001f)
        assertEquals("Checking the download…", observedVerifying?.status)
        assertEquals("", observedVerifying?.detail)
        assertEquals(1f, observedVerifying?.downloadProgress ?: 0f, 0.001f)
        assertFalse(state.value.downloading)
        assertTrue(state.value.downloaded)
        assertEquals("Ready to install", state.value.status)
        assertEquals("", state.value.detail)
        assertNull(state.value.downloadProgress)

        val failingFile = File.createTempFile("iris-update-bad", ".apk")
        val failed =
            runSelfUpdateDownload(
                stateFlow = state,
                download = { onProgress ->
                    onProgress(1_000_000L, 10_000_000L)
                    failingFile
                },
                verify = { throw IllegalStateException("Bad signature") },
            )
        assertNull(failed)
        assertFalse(failingFile.exists())
        assertFalse(state.value.downloading)
        assertFalse(state.value.downloaded)
        assertEquals("Bad signature", state.value.status)
        assertEquals("", state.value.detail)
        assertNull(state.value.downloadProgress)
    }
}
