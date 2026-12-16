package to.iris.chat.ui.screens

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Matrix
import androidx.exifinterface.media.ExifInterface
import java.io.ByteArrayInputStream
import java.io.File

private const val MaxRenderedBitmapDimension = 4096
private const val MaxRenderedBitmapBytes = 48 * 1024 * 1024

internal fun decodeChatAttachmentImage(
    path: String,
    maxPixelSize: Int?,
): Bitmap? {
    if (!File(path).exists()) {
        return null
    }
    val exif =
        try {
            ExifInterface(path)
        } catch (_: Exception) {
            null
        }
    val bitmap =
        decodeSampledBitmap(maxPixelSize) { options ->
            BitmapFactory.decodeFile(path, options)
        } ?: return null

    val oriented =
        applyExifOrientation(
            source = bitmap,
            isFlipped = exif?.isFlipped == true,
            rotationDegrees = exif?.rotationDegrees ?: 0,
        )
    return if (maxPixelSize != null) clampRenderedBitmap(oriented) else oriented
}

internal fun decodeChatAttachmentImage(
    data: ByteArray,
    maxPixelSize: Int?,
): Bitmap? {
    val exif =
        try {
            ByteArrayInputStream(data).use(::ExifInterface)
        } catch (_: Exception) {
            null
        }
    val bitmap =
        decodeSampledBitmap(maxPixelSize) { options ->
            BitmapFactory.decodeByteArray(data, 0, data.size, options)
        } ?: return null

    val oriented =
        applyExifOrientation(
            source = bitmap,
            isFlipped = exif?.isFlipped == true,
            rotationDegrees = exif?.rotationDegrees ?: 0,
        )
    return if (maxPixelSize != null) clampRenderedBitmap(oriented) else oriented
}

private fun decodeSampledBitmap(
    maxPixelSize: Int?,
    decode: (BitmapFactory.Options) -> Bitmap?,
): Bitmap? {
    var sampleSize = 1
    if (maxPixelSize != null) {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        decode(bounds)
        if (bounds.outWidth <= 0 || bounds.outHeight <= 0) {
            return null
        }
        sampleSize =
            chatAttachmentSampleSize(
                bounds.outWidth,
                bounds.outHeight,
                maxPixelSize,
            )
    }
    repeat(4) {
        val options =
            BitmapFactory.Options().apply {
                inSampleSize = sampleSize
                inPreferredConfig = Bitmap.Config.ARGB_8888
            }
        try {
            return decode(options)
        } catch (_: OutOfMemoryError) {
            sampleSize *= 2
        }
    }
    return null
}

private fun clampRenderedBitmap(source: Bitmap): Bitmap {
    val maxDim = maxOf(source.width, source.height)
    val bytes = source.byteCount
    if (maxDim <= MaxRenderedBitmapDimension && bytes <= MaxRenderedBitmapBytes) {
        return source
    }
    var scale = 1f
    if (maxDim > MaxRenderedBitmapDimension) {
        scale = minOf(scale, MaxRenderedBitmapDimension.toFloat() / maxDim.toFloat())
    }
    if (bytes > MaxRenderedBitmapBytes) {
        scale = minOf(scale, kotlin.math.sqrt(MaxRenderedBitmapBytes.toDouble() / bytes.toDouble()).toFloat())
    }
    val targetWidth = (source.width * scale).toInt().coerceAtLeast(1)
    val targetHeight = (source.height * scale).toInt().coerceAtLeast(1)
    if (targetWidth == source.width && targetHeight == source.height) {
        return source
    }
    val scaled = Bitmap.createScaledBitmap(source, targetWidth, targetHeight, true)
    if (scaled !== source) {
        source.recycle()
    }
    return scaled
}

private fun applyExifOrientation(
    source: Bitmap,
    isFlipped: Boolean,
    rotationDegrees: Int,
): Bitmap {
    if (!isFlipped && rotationDegrees == 0) {
        return source
    }
    val matrix = Matrix()
    if (isFlipped) {
        matrix.postScale(-1f, 1f)
    }
    if (rotationDegrees != 0) {
        matrix.postRotate(rotationDegrees.toFloat())
    }
    val oriented =
        Bitmap.createBitmap(
            source,
            0,
            0,
            source.width,
            source.height,
            matrix,
            true,
        )
    if (oriented !== source) {
        source.recycle()
    }
    return oriented
}

private fun chatAttachmentSampleSize(
    width: Int,
    height: Int,
    maxPixelSize: Int,
): Int {
    var sampleSize = 1
    while (
        width / (sampleSize * 2) >= maxPixelSize ||
            height / (sampleSize * 2) >= maxPixelSize
    ) {
        sampleSize *= 2
    }
    return sampleSize
}
