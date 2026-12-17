package to.iris.chat.ui.screens

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.os.Build
import android.util.Log
import java.io.File
import java.security.MessageDigest
import java.util.UUID

private const val PhotoPreparationLogTag = "IrisChat"
private const val MaxPreparedPhotoDimension = 32_768
private const val MaxPreparedPhotoPixels = 100_000_000L
private const val MaxCacheFilenameBytes = 255

private val supportedPhotoExtensions = setOf(
    "jpg", "jpeg", "jpe", "jfif", "png", "apng", "webp", "gif",
    "heic", "heif", "avif", "tif", "tiff", "bmp", "dng",
)

private val ftypImageBrands = setOf(
    "heic", "heix", "hevc", "hevx", "mif1", "msf1", "avif", "avis",
)

internal fun isCoreSupportedPhotoBytes(prefix: ByteArray): Boolean {
    if (prefix.size >= 2 && prefix[0] == 0xFF.toByte() && prefix[1] == 0xD8.toByte()) {
        return true
    }
    if (isPngHeader(prefix)) {
        // Apple-optimized CgBI PNGs put CgBI before IHDR and cannot be rewritten losslessly.
        return !isCgbiPngHeader(prefix)
    }
    if (
        prefix.size >= 12 &&
        prefix[0] == 'R'.code.toByte() &&
        prefix[1] == 'I'.code.toByte() &&
        prefix[2] == 'F'.code.toByte() &&
        prefix[3] == 'F'.code.toByte() &&
        prefix[8] == 'W'.code.toByte() &&
        prefix[9] == 'E'.code.toByte() &&
        prefix[10] == 'B'.code.toByte() &&
        prefix[11] == 'P'.code.toByte()
    ) {
        return true
    }
    if (prefix.size >= 6) {
        val header = String(prefix, 0, 6, Charsets.US_ASCII)
        if (header == "GIF87a" || header == "GIF89a") {
            return true
        }
    }
    return false
}

internal fun needsUnsupportedPhotoConversion(
    prefix: ByteArray,
    filename: String,
): Boolean {
    if (isCoreSupportedPhotoBytes(prefix)) {
        return false
    }
    if (isCgbiPngHeader(prefix)) {
        return true
    }
    if (isUnsupportedImageContainerBytes(prefix)) {
        return true
    }
    val ext = filename.substringAfterLast('.', "").trim().lowercase()
    return ext in supportedPhotoExtensions
}

internal fun sniffImageMimeType(data: ByteArray): String? {
    if (data.size >= 3 && data[0] == 0xFF.toByte() && data[1] == 0xD8.toByte() && data[2] == 0xFF.toByte()) {
        return "image/jpeg"
    }
    if (isPngHeader(data)) {
        return "image/png"
    }
    if (
        data.size >= 12 &&
        data[0] == 'R'.code.toByte() &&
        data[1] == 'I'.code.toByte() &&
        data[2] == 'F'.code.toByte() &&
        data[3] == 'F'.code.toByte() &&
        data[8] == 'W'.code.toByte() &&
        data[9] == 'E'.code.toByte() &&
        data[10] == 'B'.code.toByte() &&
        data[11] == 'P'.code.toByte()
    ) {
        return "image/webp"
    }
    if (data.size >= 6) {
        val header = String(data, 0, 6, Charsets.US_ASCII)
        if (header == "GIF87a" || header == "GIF89a") {
            return "image/gif"
        }
    }
    return null
}

/**
 * Convert still photos that the shared lossless metadata cleaner cannot rewrite
 * (HEIC/HEIF, AVIF, BMP, TIFF, DNG, Apple CgBI PNG, or misnamed photos) into a
 * fresh PNG or JPEG with orientation baked into the pixels and no camera/GPS
 * metadata. Supported JPEG/PNG/WebP/GIF files keep their original bytes.
 */
internal fun convertUnsupportedPhotoIfNeeded(
    sourceFile: File,
    displayName: String,
    outputDir: File,
): PickedAttachment? {
    val prefix = readFilePrefix(sourceFile, 32) ?: return null
    if (!needsUnsupportedPhotoConversion(prefix, displayName)) {
        return null
    }
    val bitmap = decodePreparedPhotoBitmap(sourceFile) ?: return null
    var convertedFile: File? = null
    return try {
        val usePng = bitmap.hasAlpha()
        val ext = if (usePng) "png" else "jpg"
        val convertedName = replaceFilenameExtension(displayName, ext)
        val destination = File(outputDir, boundedAttachmentCacheName(UUID.randomUUID().toString(), convertedName))
        convertedFile = destination
        val compressed =
            destination.outputStream().use { out ->
                if (usePng) {
                    bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)
                } else {
                    bitmap.compress(Bitmap.CompressFormat.JPEG, 95, out)
                }
            }
        if (!compressed || destination.length() <= 0L) {
            destination.delete()
            return null
        }
        sourceFile.delete()
        PickedAttachment(destination.absolutePath, convertedName)
    } catch (error: Exception) {
        convertedFile?.delete()
        Log.w(PhotoPreparationLogTag, "failed to convert unsupported photo", error)
        null
    } finally {
        bitmap.recycle()
    }
}

internal fun replaceFilenameExtension(
    filename: String,
    extension: String,
): String {
    val trimmed = filename.trim().ifEmpty { "photo" }
    val dot = trimmed.lastIndexOf('.')
    val stem = if (dot > 0) trimmed.substring(0, dot) else trimmed
    return "$stem.$extension"
}

internal fun boundedAttachmentCacheName(
    nhash: String,
    filename: String,
): String {
    val safeHash = safeAttachmentCacheComponent(nhash)
    val safeFile = safeAttachmentCacheComponent(filename)
    val candidate = "$safeHash-$safeFile"
    if (candidate.toByteArray(Charsets.UTF_8).size <= MaxCacheFilenameBytes) {
        return candidate
    }
    val hashTag = sha256Hex(candidate).take(16)
    val dot = safeFile.lastIndexOf('.')
    val ext =
        if (dot > 0 && dot < safeFile.lastIndex) {
            safeFile.substring(dot).takeIf { it.toByteArray(Charsets.UTF_8).size <= 17 } ?: ""
        } else {
            ""
        }
    val prefix = "${truncateUtf8(safeHash, 48).ifEmpty { "file" }}-$hashTag-"
    val stem = if (ext.isNotEmpty()) safeFile.substring(0, dot) else safeFile
    val budget = (MaxCacheFilenameBytes - prefix.toByteArray(Charsets.UTF_8).size - ext.toByteArray(Charsets.UTF_8).size).coerceAtLeast(1)
    val clippedStem = truncateUtf8(stem, budget).ifEmpty { "file" }
    return "$prefix$clippedStem$ext"
}

private fun decodePreparedPhotoBitmap(file: File): Bitmap? =
    try {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            val source = ImageDecoder.createSource(file)
            ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
                val width = info.size.width
                val height = info.size.height
                if (
                    width <= 0 ||
                    height <= 0 ||
                    width > MaxPreparedPhotoDimension ||
                    height > MaxPreparedPhotoDimension ||
                    width.toLong() * height.toLong() > MaxPreparedPhotoPixels
                ) {
                    throw IllegalArgumentException("photo dimensions out of bounds")
                }
                decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                decoder.isMutableRequired = false
            }
        } else {
            val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
            BitmapFactory.decodeFile(file.absolutePath, bounds)
            val width = bounds.outWidth
            val height = bounds.outHeight
            if (
                width <= 0 ||
                height <= 0 ||
                width > MaxPreparedPhotoDimension ||
                height > MaxPreparedPhotoDimension ||
                width.toLong() * height.toLong() > MaxPreparedPhotoPixels
            ) {
                null
            } else {
                decodeChatAttachmentImage(file.absolutePath, maxPixelSize = null)
            }
        }
    } catch (_: Exception) {
        null
    } catch (_: OutOfMemoryError) {
        null
    }

private fun readFilePrefix(file: File, maxBytes: Int): ByteArray? =
    runCatching {
        file.inputStream().use { input ->
            val buffer = ByteArray(maxBytes)
            val count = input.read(buffer)
            if (count <= 0) ByteArray(0) else buffer.copyOf(count)
        }
    }.getOrNull()

private fun isPngHeader(data: ByteArray): Boolean =
    data.size >= 8 &&
        data[0] == 0x89.toByte() &&
        data[1] == 'P'.code.toByte() &&
        data[2] == 'N'.code.toByte() &&
        data[3] == 'G'.code.toByte() &&
        data[4] == 0x0D.toByte() &&
        data[5] == 0x0A.toByte() &&
        data[6] == 0x1A.toByte() &&
        data[7] == 0x0A.toByte()

private fun isCgbiPngHeader(data: ByteArray): Boolean =
    isPngHeader(data) &&
        data.size >= 16 &&
        data[12] == 'C'.code.toByte() &&
        data[13] == 'g'.code.toByte() &&
        data[14] == 'B'.code.toByte() &&
        data[15] == 'I'.code.toByte()

private fun isUnsupportedImageContainerBytes(data: ByteArray): Boolean {
    if (data.size >= 4) {
        val tiffLe = data[0] == 'I'.code.toByte() && data[1] == 'I'.code.toByte() && data[2] == 0x2A.toByte() && data[3] == 0x00.toByte()
        val tiffBe = data[0] == 'M'.code.toByte() && data[1] == 'M'.code.toByte() && data[2] == 0x00.toByte() && data[3] == 0x2A.toByte()
        if (tiffLe || tiffBe) return true
    }
    if (data.size >= 2 && data[0] == 'B'.code.toByte() && data[1] == 'M'.code.toByte()) {
        return true
    }
    if (
        data.size >= 12 &&
        data[4] == 'f'.code.toByte() &&
        data[5] == 't'.code.toByte() &&
        data[6] == 'y'.code.toByte() &&
        data[7] == 'p'.code.toByte()
    ) {
        val brand = String(data, 8, 4, Charsets.US_ASCII)
        if (brand in ftypImageBrands) return true
    }
    return false
}

private fun sha256Hex(value: String): String =
    MessageDigest.getInstance("SHA-256")
        .digest(value.toByteArray(Charsets.UTF_8))
        .joinToString("") { byte -> "%02x".format(byte.toInt() and 0xFF) }

private fun truncateUtf8(value: String, maxBytes: Int): String {
    var used = 0
    val out = StringBuilder()
    var index = 0
    while (index < value.length) {
        val codePoint = value.codePointAt(index)
        val charCount = Character.charCount(codePoint)
        val slice = value.substring(index, index + charCount)
        val byteLen = slice.toByteArray(Charsets.UTF_8).size
        if (used + byteLen > maxBytes) break
        out.append(slice)
        used += byteLen
        index += charCount
    }
    return out.toString()
}
