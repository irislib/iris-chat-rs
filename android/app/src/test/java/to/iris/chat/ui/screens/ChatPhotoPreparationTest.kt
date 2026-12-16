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
}
