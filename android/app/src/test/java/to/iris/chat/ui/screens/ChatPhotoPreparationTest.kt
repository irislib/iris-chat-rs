package to.iris.chat.ui.screens

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ChatPhotoPreparationTest {
    private val standardPng = byteArrayOf(
        0x89.toByte(), 'P'.code.toByte(), 'N'.code.toByte(), 'G'.code.toByte(),
        0x0D, 0x0A, 0x1A, 0x0A,
        0x00, 0x00, 0x00, 0x0D,
        'I'.code.toByte(), 'H'.code.toByte(), 'D'.code.toByte(), 'R'.code.toByte(),
    )

    private val cgbiPng = byteArrayOf(
        0x89.toByte(), 'P'.code.toByte(), 'N'.code.toByte(), 'G'.code.toByte(),
        0x0D, 0x0A, 0x1A, 0x0A,
        0x00, 0x00, 0x00, 0x04,
        'C'.code.toByte(), 'g'.code.toByte(), 'B'.code.toByte(), 'I'.code.toByte(),
    )

    private val jpegHeader = byteArrayOf(0xFF.toByte(), 0xD8.toByte(), 0xFF.toByte(), 0xE0.toByte())
    private val webpHeader = "RIFF\u0020\u0000\u0000\u0000WEBP".toByteArray(Charsets.ISO_8859_1)
    private val gifHeader = "GIF89a".toByteArray(Charsets.US_ASCII)
    private val heicHeader = "\u0000\u0000\u0000\u0018ftypheic".toByteArray(Charsets.ISO_8859_1)
    private val avifHeader = "\u0000\u0000\u0000\u0018ftypavif".toByteArray(Charsets.ISO_8859_1)
    private val tiffLeHeader = byteArrayOf('I'.code.toByte(), 'I'.code.toByte(), 0x2A, 0x00)
    private val tiffBeHeader = byteArrayOf('M'.code.toByte(), 'M'.code.toByte(), 0x00, 0x2A)
    private val bmpHeader = byteArrayOf('B'.code.toByte(), 'M'.code.toByte(), 0x36, 0x00)
    private val pdfHeader = "%PDF-1.7\n".toByteArray(Charsets.US_ASCII)

    @Test
    fun coreSupportedPhotoBytesRecognizesCleanableFormatsOnly() {
        assertTrue(isCoreSupportedPhotoBytes(jpegHeader))
        assertTrue(isCoreSupportedPhotoBytes(standardPng))
        assertTrue(isCoreSupportedPhotoBytes(webpHeader))
        assertTrue(isCoreSupportedPhotoBytes(gifHeader))

        assertFalse(isCoreSupportedPhotoBytes(cgbiPng))
        assertFalse(isCoreSupportedPhotoBytes(heicHeader))
        assertFalse(isCoreSupportedPhotoBytes(avifHeader))
        assertFalse(isCoreSupportedPhotoBytes(tiffLeHeader))
        assertFalse(isCoreSupportedPhotoBytes(tiffBeHeader))
        assertFalse(isCoreSupportedPhotoBytes(bmpHeader))
        assertFalse(isCoreSupportedPhotoBytes(pdfHeader))
    }

    @Test
    fun unsupportedPhotoConversionSkipsCoreFormatsAndOrdinaryFiles() {
        assertFalse(needsUnsupportedPhotoConversion(standardPng, "Screenshot 2026-04-12.png"))
        assertFalse(needsUnsupportedPhotoConversion(jpegHeader, "photo.heic"))
        assertFalse(needsUnsupportedPhotoConversion(webpHeader, "sticker.webp"))
        assertFalse(needsUnsupportedPhotoConversion(gifHeader, "loop.gif"))
        assertFalse(needsUnsupportedPhotoConversion(pdfHeader, "report.pdf"))
        assertFalse(needsUnsupportedPhotoConversion("hello".toByteArray(), "notes.txt"))

        assertTrue(needsUnsupportedPhotoConversion(heicHeader, "IMG_0001.HEIC"))
        assertTrue(needsUnsupportedPhotoConversion(heicHeader, "Screenshot.png"))
        assertTrue(needsUnsupportedPhotoConversion(avifHeader, "photo.avif"))
        assertTrue(needsUnsupportedPhotoConversion(tiffLeHeader, "scan.tif"))
        assertTrue(needsUnsupportedPhotoConversion(tiffBeHeader, "scan.bin"))
        assertTrue(needsUnsupportedPhotoConversion(bmpHeader, "diagram.png"))
        assertTrue(needsUnsupportedPhotoConversion(cgbiPng, "ios-asset.png"))
        assertTrue(needsUnsupportedPhotoConversion("not a png".toByteArray(), "broken.png"))
    }

    @Test
    fun sniffImageMimeTypeMatchesMagicHeaders() {
        assertEquals("image/jpeg", sniffImageMimeType(jpegHeader))
        assertEquals("image/png", sniffImageMimeType(standardPng))
        assertEquals("image/webp", sniffImageMimeType(webpHeader))
        assertEquals("image/gif", sniffImageMimeType(gifHeader))
        assertNull(sniffImageMimeType(pdfHeader))
        assertNull(sniffImageMimeType(ByteArray(0)))
    }

    @Test
    fun replaceFilenameExtensionHandlesCommonAndEdgeNames() {
        assertEquals("photo.jpg", replaceFilenameExtension("photo.HEIC", "jpg"))
        assertEquals("Screenshot 2026.04.12.png", replaceFilenameExtension("Screenshot 2026.04.12.tiff", "png"))
        assertEquals("clipboard.jpg", replaceFilenameExtension("clipboard", "jpg"))
        assertEquals("photo.jpg", replaceFilenameExtension("   ", "jpg"))
    }

    @Test
    fun boundedAttachmentCacheNameKeepsShortNamesAndCapsLongMultibyteNames() {
        val nhash = "nhash1" + "a".repeat(110)
        assertEquals(
            "$nhash-Screenshot.png",
            boundedAttachmentCacheName(nhash, "Screenshot.png"),
        )

        val longFinnishA = "Näyttökuva_" + "äö".repeat(120) + "_a.png"
        val longFinnishB = "Näyttökuva_" + "äö".repeat(120) + "_b.png"
        val cachedA = boundedAttachmentCacheName(nhash, longFinnishA)
        val cachedB = boundedAttachmentCacheName(nhash, longFinnishB)

        assertTrue(cachedA.toByteArray(Charsets.UTF_8).size <= 255)
        assertTrue(cachedB.toByteArray(Charsets.UTF_8).size <= 255)
        assertTrue(cachedA.endsWith(".png"))
        assertTrue(cachedB.endsWith(".png"))
        assertNotEquals(cachedA, cachedB)
    }

    @Test
    fun attachmentCacheNamesSanitizeDotSegmentsAndBoundMultibytePrefixes() {
        assertEquals("attachment", safeAttachmentCacheComponent("."))
        assertEquals("attachment", safeAttachmentCacheComponent(".."))
        assertEquals("attachment", safeAttachmentCacheComponent("  ..  "))

        val dotName = boundedAttachmentCacheName("prefix", "..")
        assertFalse(dotName == "." || dotName == ".." || dotName.endsWith("-.."))

        val longEmojiPrefix = "😀".repeat(80)
        val longName = boundedAttachmentCacheName(longEmojiPrefix, "ä".repeat(120) + ".jpg")
        assertTrue(longName.toByteArray(Charsets.UTF_8).size <= 255)
        assertTrue(longName.endsWith(".jpg"))
    }

    @Test
    fun pendingCameraPhotoRoundTripsAndCleansTempFileOnLaunchFailure() {
        val tempFile = java.io.File.createTempFile("iris-cam-", ".jpg")
        assertTrue(tempFile.exists())
        val saved = serializePendingCameraPhoto("content://to.iris.chat.fileprovider/photo.jpg", PickedAttachment(tempFile.absolutePath, "photo.jpg"))
        val restored = restorePendingCameraPhoto(saved)
        assertEquals("content://to.iris.chat.fileprovider/photo.jpg", restored?.first)
        assertEquals(tempFile.absolutePath, restored?.second?.path)

        val launched = launchCameraCaptureOrCleanUp(tempFile.absolutePath) {
            throw SecurityException("missing camera permission")
        }
        assertFalse(launched)
        assertFalse(tempFile.exists())
    }

    @Test
    fun temporaryAttachmentCleanupPrunesStaleAndOverBudgetWhilePreservingProtectedAndDownloaded() {
        val cacheDir = java.nio.file.Files.createTempDirectory("iris-temp-cache-").toFile()
        try {
            val now = 100_000_000L
            val outgoing = java.io.File(cacheDir, "attachments/outgoing").apply { mkdirs() }
            val share = java.io.File(cacheDir, "attachments/share").apply { mkdirs() }
            val downloaded = java.io.File(cacheDir, "attachments/downloaded").apply { mkdirs() }
            val staleDirect = java.io.File(cacheDir, "attachments/direct-old").apply { mkdirs() }

            val expiredOutgoing = java.io.File(outgoing, "expired.jpg").apply { writeBytes(ByteArray(32)); setLastModified(now - 50_000L) }
            val protectedOutgoing = java.io.File(outgoing, "active.jpg").apply { writeBytes(ByteArray(32)); setLastModified(now - 50_000L) }
            val lruShare = java.io.File(share, "old-share.png").apply { writeBytes(ByteArray(40)); setLastModified(now - 5_000L) }
            val freshShare = java.io.File(share, "fresh-share.png").apply { writeBytes(ByteArray(40)); setLastModified(now - 100L) }
            val directFile = java.io.File(staleDirect, "doc.pdf").apply { writeBytes(ByteArray(24)); setLastModified(now - 50_000L) }
            staleDirect.setLastModified(now - 50_000L)
            val downloadedFile = java.io.File(downloaded, "keep.jpg").apply { writeBytes(ByteArray(64)); setLastModified(now - 50_000L) }
            val outsideFile = java.io.File(cacheDir, "outside.txt").apply { writeBytes(ByteArray(8)) }

            assertFalse(deleteCachedOutgoingAttachment(cacheDir, outsideFile.absolutePath))
            assertTrue(outsideFile.exists())

            pruneTemporaryAttachmentCache(
                cacheDir = cacheDir,
                protectedPaths = setOf(protectedOutgoing.absolutePath),
                nowMs = now,
                maxAgeMs = 10_000L,
                recentGraceMs = 1_000L,
                maxTotalBytes = 50L,
            )

            assertFalse(expiredOutgoing.exists())
            assertFalse(staleDirect.exists())
            assertFalse(directFile.exists())
            assertFalse(lruShare.exists())
            assertTrue(protectedOutgoing.exists())
            assertTrue(freshShare.exists())
            assertTrue(downloadedFile.exists())

            assertTrue(deleteCachedOutgoingAttachment(cacheDir, protectedOutgoing.absolutePath))
            assertFalse(protectedOutgoing.exists())
        } finally {
            cacheDir.deleteRecursively()
        }
    }
}
