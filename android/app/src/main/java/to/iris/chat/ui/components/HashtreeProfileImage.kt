package to.iris.chat.ui.components

import android.util.LruCache
import androidx.compose.runtime.Composable
import androidx.compose.runtime.produceState
import to.iris.chat.core.AccountImageSession
import to.iris.chat.core.AppManager

@Composable
internal fun rememberNhashImageData(
    appManager: AppManager,
    pictureUrl: String?,
) = produceState(
    initialValue = parseNhashUri(pictureUrl)?.let { NhashImageDataCache.get(it) },
    pictureUrl,
) {
    val nhash = parseNhashUri(pictureUrl)
    if (nhash == null) {
        value = null
        return@produceState
    }
    NhashImageDataCache.get(nhash)?.let {
        value = it
        return@produceState
    }
    val generation = AccountImageSession.current()
    val loaded = appManager.resolveHashtreePictureBytes(nhash)
    if (AccountImageSession.isCurrent(generation)) {
        loaded?.let { NhashImageDataCache.put(nhash, it, generation) }
        value = loaded
    }
}

internal object NhashImageDataCache {
    private const val MaxCacheKb = 12 * 1024
    private val images =
        object : LruCache<String, ByteArray>(MaxCacheKb) {
            override fun sizeOf(key: String, value: ByteArray): Int =
                (value.size / 1024).coerceAtLeast(1)
        }
    init { AccountImageSession.register { images.evictAll() } }

    fun get(nhash: String): ByteArray? = images.get(nhash)

    fun put(nhash: String, data: ByteArray, generation: Long) {
        AccountImageSession.ifCurrent(generation) { images.put(nhash, data) }
    }
}

internal fun parseNhashUri(value: String?): String? {
    val trimmed = value?.trim().orEmpty()
    val prefix = when {
        trimmed.startsWith("htree://") -> "htree://"
        trimmed.startsWith("nhash://") -> "nhash://"
        else -> return null
    }
    return trimmed
        .removePrefix(prefix)
        .substringBefore("/")
        .takeIf(String::isNotBlank)
}

