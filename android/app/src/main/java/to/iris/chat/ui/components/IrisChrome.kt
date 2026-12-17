package to.iris.chat.ui.components

import to.iris.chat.core.AccountImageSession

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.automirrored.rounded.InsertDriveFile
import androidx.compose.material.icons.automirrored.rounded.KeyboardArrowLeft
import androidx.compose.material.icons.automirrored.rounded.KeyboardArrowRight
import androidx.compose.material.icons.automirrored.rounded.Logout
import androidx.compose.material.icons.automirrored.rounded.Send
import androidx.compose.material.icons.rounded.AddComment
import androidx.compose.material.icons.rounded.AttachFile
import androidx.compose.material.icons.rounded.Audiotrack
import androidx.compose.material.icons.rounded.Check
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.DeleteForever
import androidx.compose.material.icons.rounded.Devices
import androidx.compose.material.icons.rounded.DoneAll
import androidx.compose.material.icons.rounded.Edit
import androidx.compose.material.icons.rounded.Group
import androidx.compose.material.icons.rounded.Image
import androidx.compose.material.icons.rounded.IosShare
import androidx.compose.material.icons.rounded.Key
import androidx.compose.material.icons.rounded.MarkEmailRead
import androidx.compose.material.icons.rounded.MarkEmailUnread
import androidx.compose.material.icons.rounded.MoreHoriz
import androidx.compose.material.icons.rounded.Movie
import androidx.compose.material.icons.rounded.Notifications
import androidx.compose.material.icons.rounded.NotificationsOff
import androidx.compose.material.icons.rounded.Person
import androidx.compose.material.icons.rounded.PersonRemove
import androidx.compose.material.icons.rounded.PushPin
import androidx.compose.material.icons.rounded.QrCodeScanner
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Schedule
import androidx.compose.material.icons.rounded.Sensors
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.RectangleShape
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.toggleableState
import androidx.compose.ui.state.ToggleableState
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import to.iris.chat.rust.DeliveryState
import to.iris.chat.ui.theme.IrisTheme
import to.iris.chat.ui.theme.Sky500
import java.util.concurrent.ConcurrentHashMap
import kotlin.math.roundToInt

private val CardShape = RoundedCornerShape(8.dp)
private val PillShape = RoundedCornerShape(100.dp)

@Composable
fun IrisTopBar(
    title: String,
    personIdentity: String? = null,
    explicitName: String? = null,
    modifier: Modifier = Modifier,
    subtitle: String? = null,
    subtitleIcon: ImageVector? = null,
    onBack: (() -> Unit)? = null,
    backBadgeCount: ULong = 0uL,
    leading: (@Composable RowScope.() -> Unit)? = null,
    actions: @Composable RowScope.() -> Unit = {},
    titleAccessoryLeading: (@Composable () -> Unit)? = null,
    onTitleClick: (() -> Unit)? = null,
) {
    val presentedTitle = personName(title, personIdentity, explicitName)
    val palette = IrisTheme.palette
    val haptics = rememberIrisHapticFeedback()
    val titleInteractionSource = remember { MutableInteractionSource() }
    Column(
        modifier =
            modifier
                .fillMaxWidth(),
    ) {
        Surface(
            modifier =
                Modifier
                    .fillMaxWidth()
                    .statusBarsPadding(),
            color = palette.toolbar,
            contentColor = MaterialTheme.colorScheme.onSurface,
            tonalElevation = 0.dp,
            shadowElevation = 0.dp,
        ) {
            Row(
                modifier =
                    Modifier
                        .fillMaxWidth()
                        .height(64.dp)
                        .padding(
                            start = if (onBack != null) 4.dp else 16.dp,
                            end = 8.dp,
                        ),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                when {
                    onBack != null -> {
                        BadgedBox(
                            badge = {
                                if (backBadgeCount > 0uL) {
                                    Badge(
                                        containerColor = IrisTheme.palette.accent,
                                        contentColor = MaterialTheme.colorScheme.onPrimary,
                                    ) {
                                        Text(
                                            if (backBadgeCount > 99uL) "99+" else backBadgeCount.toString(),
                                            color = MaterialTheme.colorScheme.onPrimary,
                                        )
                                    }
                                }
                            },
                        ) {
                            IconButton(
                                onClick = {
                                    haptics.press()
                                    onBack()
                                },
                                modifier = Modifier.size(48.dp),
                            ) {
                                Icon(
                                    imageVector = Icons.AutoMirrored.Rounded.ArrowBack,
                                    contentDescription = "Back",
                                    modifier = Modifier.size(24.dp),
                                )
                            }
                        }
                    }

                    leading != null -> {
                        Row(
                            horizontalArrangement = Arrangement.spacedBy(4.dp),
                            content = leading,
                        )
                    }

                    else -> {
                        Spacer(modifier = Modifier.size(48.dp))
                    }
                }

                Row(
                    modifier =
                        Modifier
                            .weight(1f)
                            .let { base ->
                                if (onTitleClick != null) {
                                    base
                                        .clickable(
                                            interactionSource = titleInteractionSource,
                                            indication = null,
                                            onClick = {
                                                haptics.press()
                                                onTitleClick()
                                            },
                                        )
                                        .testTag("chatHeaderTitleButton")
                                } else {
                                    base
                                }
                            },
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    titleAccessoryLeading?.invoke()
                    Column(
                        modifier = Modifier.weight(1f),
                        verticalArrangement = Arrangement.spacedBy(1.dp),
                    ) {
                        Text(
                            text = presentedTitle.name,
                            fontStyle = presentedTitle.fontStyle,
                            style =
                                if (titleAccessoryLeading != null) {
                                    MaterialTheme.typography.titleMedium
                                } else {
                                    MaterialTheme.typography.titleLarge
                                },
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )

                        if (!subtitle.isNullOrBlank()) {
                            Row(
                                horizontalArrangement = Arrangement.spacedBy(4.dp),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                if (subtitleIcon != null) {
                                    Icon(
                                        imageVector = subtitleIcon,
                                        contentDescription = null,
                                        modifier = Modifier.size(12.dp),
                                        tint = palette.muted,
                                    )
                                }
                                Text(
                                    text = subtitle,
                                    style = MaterialTheme.typography.labelSmall,
                                    color = palette.muted,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                }

                Row(
                    horizontalArrangement = Arrangement.spacedBy(0.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    content = actions,
                )
            }
        }
    }
}

@Composable
fun IrisAvatar(
    socialConnection: to.iris.chat.rust.SocialConnectionSnapshot? = null,
    ownerPubkeyHex: String? = null,
    label: String = "",
    modifier: Modifier = Modifier,
    size: Dp = 40.dp,
    emphasize: Boolean = false,
    imageUrl: String? = null,
    imageRequest: ImageLoadRequest? = null,
    imageData: ByteArray? = null,
    showsNearbyBadge: Boolean = true,
) {
    val profiles = LocalUserProfiles.current
    val isPerson = !ownerPubkeyHex.isNullOrBlank()
    val profile = if (isPerson) profiles?.manager?.userProfile(ownerPubkeyHex!!) else null
    val resolvedLabel = if (isPerson) profile?.name?.name
        ?: to.iris.chat.rust.presentPersonName("", ownerPubkeyHex.orEmpty(), null).name else label
    val resolvedPicture = if (isPerson) profile?.pictureUrl else imageUrl
    // New identity/photo/account must never render an old async image for one frame.
    androidx.compose.runtime.key(profiles?.account, ownerPubkeyHex, resolvedPicture, LocalImagePreferences.current) {
        val profileData = if (isPerson && profiles != null) rememberNhashImageData(profiles.manager, resolvedPicture).value else null
        IrisAvatarImage(
            socialConnection = if (isPerson) profile?.socialConnection else socialConnection,
            ownerPubkeyHex = ownerPubkeyHex, label = resolvedLabel, modifier = modifier,
            size = size, emphasize = emphasize, imageUrl = if (isPerson && parseNhashUri(resolvedPicture) != null) null else resolvedPicture,
            imageRequest = if (isPerson) null else imageRequest,
            imageData = if (isPerson) profileData else imageData, showsNearbyBadge = showsNearbyBadge,
        )
    }
}

@Composable
private fun IrisAvatarImage(
    socialConnection: to.iris.chat.rust.SocialConnectionSnapshot? = null,
    ownerPubkeyHex: String? = null,
    label: String,
    modifier: Modifier = Modifier,
    size: Dp = 40.dp,
    emphasize: Boolean = false,
    imageUrl: String? = null,
    imageRequest: ImageLoadRequest? = null,
    imageData: ByteArray? = null,
    showsNearbyBadge: Boolean = true,
) {
    val palette = IrisTheme.palette
    val targetPx = with(LocalDensity.current) { (size.toPx() * 2f).roundToInt().coerceAtLeast(1) }
    val dataBitmap =
        produceState(
            initialValue =
                imageData?.let { data ->
                    IrisAvatarBitmapCache.get(IrisAvatarBitmapCache.dataKey(data, targetPx))
                },
            imageData,
            targetPx,
        ) {
            val data = imageData
            if (data == null || data.isEmpty()) {
                value = null
                return@produceState
            }
            val key = IrisAvatarBitmapCache.dataKey(data, targetPx)
            IrisAvatarBitmapCache.get(key)?.let { cached ->
                value = cached
                return@produceState
            }
            val generation = AccountImageSession.current()
            val bitmap = withContext(Dispatchers.Default) { decodeAvatarBitmap(data, targetPx) }
            if (!AccountImageSession.isCurrent(generation)) return@produceState
            if (bitmap != null) {
                IrisAvatarBitmapCache.put(key, bitmap, generation)
            }
            value = bitmap
        }
    val preferences = LocalImagePreferences.current
    val request = imageRequest ?: imageUrl?.let { url ->
        preferences?.let { imageLoadRequest(url, it, (targetPx / 2).toUInt(), (targetPx / 2).toUInt(), true) }
    }
    val avatarBitmap =
        produceState<Bitmap?>(initialValue = null, request, targetPx) {
            value = null
            if (request == null) return@produceState
            val generation = AccountImageSession.current()
            val loaded = withContext(Dispatchers.IO) {
                loadHttpImage(
                    request,
                    cached = { url -> IrisAvatarBitmapCache.get(IrisAvatarBitmapCache.urlKey(url, targetPx)) },
                    store = { url, bitmap ->
                        IrisAvatarBitmapCache.put(IrisAvatarBitmapCache.urlKey(url, targetPx), bitmap, generation)
                    },
                ) { data -> decodeAvatarBitmap(data, targetPx) }
            }
            if (AccountImageSession.isCurrent(generation)) value = loaded
        }
    Box(modifier = modifier.size(size)) {
    Box(
        modifier =
            Modifier
                .size(size)
                .clip(CircleShape)
                .background(if (emphasize) palette.accent else palette.panelAlt),
        contentAlignment = Alignment.Center,
    ) {
        dataBitmap.value?.let { bitmap ->
            Image(
                bitmap = bitmap.asImageBitmap(),
                contentDescription = null,
                contentScale = ContentScale.Crop,
                modifier = Modifier.size(size),
            )
        } ?: avatarBitmap.value?.let { bitmap ->
            Image(
                bitmap = bitmap.asImageBitmap(),
                contentDescription = null,
                contentScale = ContentScale.Crop,
                modifier = Modifier.size(size),
            )
        } ?: Text(
            text = label.take(1).uppercase(),
            style = MaterialTheme.typography.titleSmall,
            color = if (emphasize) MaterialTheme.colorScheme.onPrimary else MaterialTheme.colorScheme.onSurface,
            fontWeight = FontWeight.Bold,
        )
    }
        if (socialConnection?.isFavorite == true) {
            IrisFavoriteBadge((size * 0.3f).coerceIn(14.dp, 22.dp), Modifier.align(Alignment.TopStart))
        }
        socialConnection?.let { connection ->
            IrisSocialBadge(connection, Modifier.align(Alignment.TopEnd))
        }
        if (showsNearbyBadge && ownerPubkeyHex?.trim()?.lowercase()?.let { it in LocalNearbyAvatarOwners.current } == true) {
            IrisNearbyBadge((size * 0.36f).coerceIn(14.dp, 22.dp), Modifier.align(Alignment.BottomEnd))
        }
    }
}

internal const val MAX_AVATAR_RENDER_DIMENSION = 4096
internal const val MAX_AVATAR_RENDER_BYTES = 48 * 1024 * 1024

internal fun decodeAvatarBitmap(data: ByteArray, targetSizePx: Int): Bitmap? {
    if (data.isEmpty()) return null
    val safeTarget = targetSizePx.coerceIn(1, MAX_AVATAR_RENDER_DIMENSION)
    val bounds =
        BitmapFactory.Options().apply {
            inJustDecodeBounds = true
        }
    BitmapFactory.decodeByteArray(data, 0, data.size, bounds)
    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) {
        return null
    }
    var sampleSize = avatarSampleSize(bounds.outWidth, bounds.outHeight, safeTarget)
    for (attempt in 0 until 4) {
        val options =
            BitmapFactory.Options().apply {
                inPreferredConfig = Bitmap.Config.ARGB_8888
                inSampleSize = sampleSize
            }
        try {
            val bitmap = BitmapFactory.decodeByteArray(data, 0, data.size, options) ?: return null
            return clampAvatarBitmap(bitmap)
        } catch (_: OutOfMemoryError) {
            sampleSize = (sampleSize * 2).coerceAtLeast(2)
        }
    }
    return null
}

internal fun avatarSampleSize(
    width: Int,
    height: Int,
    targetSizePx: Int,
): Int {
    val safeTarget = targetSizePx.coerceAtLeast(1)
    var sampleSize = 1
    while (width / (sampleSize * 2) >= safeTarget || height / (sampleSize * 2) >= safeTarget) {
        sampleSize *= 2
    }
    return sampleSize
}

internal fun clampedBitmapDimensions(
    width: Int,
    height: Int,
    byteCount: Int,
    maxDimension: Int = MAX_AVATAR_RENDER_DIMENSION,
    maxBytes: Int = MAX_AVATAR_RENDER_BYTES,
): Pair<Int, Int> {
    val maxDim = maxOf(width, height)
    if (maxDim <= maxDimension && byteCount <= maxBytes) {
        return width to height
    }
    var scale = 1f
    if (maxDim > maxDimension && maxDim > 0) {
        scale = minOf(scale, maxDimension.toFloat() / maxDim.toFloat())
    }
    if (byteCount > maxBytes && byteCount > 0) {
        scale = minOf(scale, kotlin.math.sqrt(maxBytes.toDouble() / byteCount.toDouble()).toFloat())
    }
    val targetWidth = (width * scale).toInt().coerceAtLeast(1)
    val targetHeight = (height * scale).toInt().coerceAtLeast(1)
    return targetWidth to targetHeight
}

private fun clampAvatarBitmap(source: Bitmap): Bitmap? {
    val (targetWidth, targetHeight) = clampedBitmapDimensions(source.width, source.height, source.byteCount)
    if (targetWidth == source.width && targetHeight == source.height) {
        return source
    }
    return try {
        val scaled = Bitmap.createScaledBitmap(source, targetWidth, targetHeight, true)
        if (scaled !== source) {
            source.recycle()
        }
        scaled
    } catch (_: OutOfMemoryError) {
        source.recycle()
        null
    }
}

internal object IrisAvatarBitmapCache {
    private const val MaxEntries = 160
    private val bitmaps = ConcurrentHashMap<String, android.graphics.Bitmap>()
    init { AccountImageSession.register { bitmaps.clear() } }

    fun get(key: String): android.graphics.Bitmap? = bitmaps[key]

    fun dataKey(data: ByteArray, targetSizePx: Int): String =
        "data:${System.identityHashCode(data)}:${data.size}:$targetSizePx"

    fun urlKey(url: String, targetSizePx: Int): String = "url:$targetSizePx:$url"

    fun put(key: String, bitmap: android.graphics.Bitmap, generation: Long) {
        AccountImageSession.ifCurrent(generation) {
            bitmaps[key] = bitmap
            if (bitmaps.size > MaxEntries) {
                bitmaps.keys.firstOrNull()?.let { bitmaps.remove(it) }
            }
        }
    }
}

@Composable
fun IrisSectionCard(
    modifier: Modifier = Modifier,
    contentPadding: PaddingValues = PaddingValues(18.dp),
    content: @Composable ColumnScope.() -> Unit,
) {
    val palette = IrisTheme.palette
    Surface(
        modifier = modifier.fillMaxWidth(),
        color = palette.panel,
        shape = CardShape,
        shadowElevation = 0.dp,
        tonalElevation = 0.dp,
    ) {
        Column(
            modifier = Modifier.padding(contentPadding),
            verticalArrangement = Arrangement.spacedBy(14.dp),
            content = content,
        )
    }
}

@Composable
fun IrisListSection(
    modifier: Modifier = Modifier,
    content: @Composable ColumnScope.() -> Unit,
) {
    Surface(
        modifier = modifier.fillMaxWidth(),
        color = IrisTheme.palette.panel,
        shape = RectangleShape,
        tonalElevation = 0.dp,
        shadowElevation = 0.dp,
    ) {
        Column(content = content)
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun irisTextFieldColors(containerColor: Color = IrisTheme.palette.panelAlt) =
    TextFieldDefaults.colors(
        focusedTextColor = MaterialTheme.colorScheme.onSurface,
        unfocusedTextColor = MaterialTheme.colorScheme.onSurface,
        disabledTextColor = IrisTheme.palette.muted,
        focusedContainerColor = containerColor,
        unfocusedContainerColor = containerColor,
        disabledContainerColor = containerColor,
        cursorColor = MaterialTheme.colorScheme.onSurface,
        focusedIndicatorColor = Color.Transparent,
        unfocusedIndicatorColor = Color.Transparent,
        disabledIndicatorColor = Color.Transparent,
        focusedLabelColor = IrisTheme.palette.muted,
        unfocusedLabelColor = IrisTheme.palette.muted,
        disabledLabelColor = IrisTheme.palette.muted.copy(alpha = 0.54f),
        focusedPlaceholderColor = IrisTheme.palette.muted,
        unfocusedPlaceholderColor = IrisTheme.palette.muted,
        disabledPlaceholderColor = IrisTheme.palette.muted.copy(alpha = 0.54f),
    )

@Composable
fun IrisMenuRow(
    title: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    subtitle: String? = null,
    enabled: Boolean = true,
    titleMaxLines: Int = 1,
    subtitleMaxLines: Int = 1,
    icon: ImageVector? = null,
    leading: (@Composable () -> Unit)? = null,
    trailing: (@Composable RowScope.() -> Unit)? = null,
) {
    val haptics = rememberIrisHapticFeedback()
    val interactionSource = remember { MutableInteractionSource() }
    Row(
        modifier =
            modifier
                .fillMaxWidth()
                .clickable(
                    enabled = enabled,
                    interactionSource = interactionSource,
                    indication = null,
                    onClick = {
                        haptics.press()
                        onClick()
                    },
                )
                .heightIn(min = 56.dp)
                .padding(horizontal = 16.dp, vertical = 16.dp),
        horizontalArrangement = Arrangement.spacedBy(24.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        when {
            leading != null -> leading()
            icon != null -> {
                Icon(
                    imageVector = icon,
                    contentDescription = null,
                    tint = MaterialTheme.colorScheme.onSurface,
                    modifier = Modifier.size(24.dp),
                )
            }
        }
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = title,
                style = MaterialTheme.typography.bodyLarge,
                color = MaterialTheme.colorScheme.onSurface,
                maxLines = titleMaxLines,
                overflow = TextOverflow.Ellipsis,
            )
            if (!subtitle.isNullOrBlank()) {
                Text(
                    text = subtitle,
                    style = MaterialTheme.typography.bodyMedium,
                    color = IrisTheme.palette.muted,
                    maxLines = subtitleMaxLines,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        if (trailing != null) {
            Row(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
                content = trailing,
            )
        } else {
            Icon(
                imageVector = IrisIcons.ChevronRight,
                contentDescription = null,
                tint = IrisTheme.palette.muted,
                modifier = Modifier.size(24.dp),
            )
        }
    }
}

@Composable
fun IrisToggleRow(
    title: String,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
    modifier: Modifier = Modifier,
    subtitle: String? = null,
    enabled: Boolean = true,
    titleMaxLines: Int = 1,
    subtitleMaxLines: Int = 1,
) {
    val haptics = rememberIrisHapticFeedback()
    IrisMenuRow(
        title = title,
        subtitle = subtitle,
        enabled = enabled,
        titleMaxLines = titleMaxLines,
        subtitleMaxLines = subtitleMaxLines,
        onClick = { onCheckedChange(!checked) },
        modifier =
            modifier.semantics {
                toggleableState = if (checked) ToggleableState.On else ToggleableState.Off
            },
        trailing = {
            Switch(
                checked = checked,
                enabled = enabled,
                onCheckedChange = { value ->
                    haptics.press()
                    onCheckedChange(value)
                },
                colors =
                    SwitchDefaults.colors(
                        checkedThumbColor = MaterialTheme.colorScheme.onPrimary,
                        checkedTrackColor = MaterialTheme.colorScheme.primary,
                        checkedBorderColor = MaterialTheme.colorScheme.primary,
                        uncheckedThumbColor = IrisTheme.palette.muted,
                        uncheckedTrackColor = IrisTheme.palette.panelAlt,
                        uncheckedBorderColor = IrisTheme.palette.border,
                    ),
            )
        },
    )
}

@Composable
fun IrisPrimaryButton(
    text: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    icon: (@Composable () -> Unit)? = null,
) {
    val haptics = rememberIrisHapticFeedback()
    Button(
        onClick = {
            haptics.confirm()
            onClick()
        },
        enabled = enabled,
        modifier = modifier,
        shape = PillShape,
        contentPadding = PaddingValues(horizontal = 18.dp, vertical = 14.dp),
        colors =
            ButtonDefaults.buttonColors(
                containerColor = IrisTheme.palette.accent,
                contentColor = MaterialTheme.colorScheme.onPrimary,
            ),
    ) {
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            icon?.invoke()
            Text(text)
        }
    }
}

@Composable
fun IrisSecondaryButton(
    text: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    icon: (@Composable () -> Unit)? = null,
) {
    val haptics = rememberIrisHapticFeedback()
    OutlinedButton(
        onClick = {
            haptics.press()
            onClick()
        },
        enabled = enabled,
        modifier = modifier,
        shape = PillShape,
        border = BorderStroke(1.dp, IrisTheme.palette.border),
        contentPadding = PaddingValues(horizontal = 18.dp, vertical = 14.dp),
        colors =
            ButtonDefaults.outlinedButtonColors(
                containerColor = IrisTheme.palette.panel,
                contentColor = MaterialTheme.colorScheme.onSurface,
            ),
    ) {
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            icon?.invoke()
            Text(text)
        }
    }
}

@Composable
fun IrisInlineAction(
    text: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    icon: (@Composable () -> Unit)? = null,
) {
    IrisTextButton(onClick = onClick, modifier = modifier) {
        Row(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
            icon?.invoke()
            Text(text)
        }
    }
}

@Composable
fun IrisTextButton(
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    destructive: Boolean = false,
    confirm: Boolean = false,
    content: @Composable RowScope.() -> Unit,
) {
    val haptics = rememberIrisHapticFeedback()
    val contentColor =
        if (destructive) {
            MaterialTheme.colorScheme.error
        } else {
            MaterialTheme.colorScheme.onSurface
        }
    TextButton(
        onClick = {
            if (confirm || destructive) {
                haptics.confirm()
            } else {
                haptics.press()
            }
            onClick()
        },
        modifier = modifier,
        enabled = enabled,
        colors =
            ButtonDefaults.textButtonColors(
                contentColor = contentColor,
                disabledContentColor = contentColor.copy(alpha = 0.38f),
            ),
        content = content,
    )
}

@Composable
@OptIn(ExperimentalFoundationApi::class)
fun IrisChatListRow(
    socialConnection: to.iris.chat.rust.SocialConnectionSnapshot? = null,
    ownerPubkeyHex: String? = null,
    title: String,
    explicitName: String? = null,
    modifier: Modifier = Modifier,
    isMuted: Boolean = false,
    isPinned: Boolean = false,
    preview: String?,
    previewAuthor: String? = null,
    timeLabel: String?,
    imageUrl: String? = null,
    imageRequest: ImageLoadRequest? = null,
    imageData: ByteArray? = null,
    leadingContent: (@Composable () -> Unit)? = null,
    previewLeading: (@Composable () -> Unit)? = null,
    unreadCount: Long,
    lastMessageMine: Boolean,
    lastDelivery: DeliveryState?,
    onClick: () -> Unit,
    onLongClick: (() -> Unit)? = null,
) {
    val presentedTitle = personName(title, ownerPubkeyHex, explicitName)
    val previewStyle = MaterialTheme.typography.bodyMedium
    val previewHeight = with(LocalDensity.current) { previewStyle.lineHeight.toDp() * 2 }
    val palette = IrisTheme.palette
    val haptics = rememberIrisHapticFeedback()
    val interactionSource = remember { MutableInteractionSource() }
    // Signal-Android spec: 48dp avatar, BodyLarge title in onSurface,
    // BodyMedium preview in secondary tint, BodyMedium time in
    // tertiary tint, 16dp side gutter and 10dp top/bottom padding.
    // Reserve two preview lines, including empty/typing/draft states.
    Row(
        modifier =
            modifier
                .fillMaxWidth()
                .heightIn(min = 84.dp)
                .combinedClickable(
                    interactionSource = interactionSource,
                    indication = null,
                    hapticFeedbackEnabled = false,
                    onClick = {
                        haptics.press()
                        onClick()
                    },
                    onLongClick = onLongClick?.let { action ->
                        {
                            haptics.longPress()
                            action()
                        }
                    },
                )
                .padding(horizontal = 16.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        // 20dp matches Signal-Android's conversation_list_item_view
        // (16dp marginStart + 4dp implicit on the avatar's right
        // edge), so the row title lines up where Signal puts it.
        horizontalArrangement = Arrangement.spacedBy(20.dp),
    ) {
        if (leadingContent != null) {
            leadingContent()
        } else {
            IrisAvatar(socialConnection = socialConnection, ownerPubkeyHex = ownerPubkeyHex, label = title, size = 48.dp, imageUrl = imageUrl, imageRequest = imageRequest, imageData = imageData)
        }
        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Row(
                    modifier = Modifier.weight(1f),
                    horizontalArrangement = Arrangement.spacedBy(5.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        text = presentedTitle.name,
                        fontStyle = presentedTitle.fontStyle,
                        modifier = Modifier.weight(1f, fill = false),
                        style = MaterialTheme.typography.bodyLarge,
                        color = MaterialTheme.colorScheme.onSurface,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    if (isMuted) {
                        Icon(
                            imageVector = IrisIcons.NotificationsOff,
                            contentDescription = "muted",
                            modifier = Modifier.size(14.dp),
                            tint = palette.muted,
                        )
                    }
                    if (isPinned) {
                        Icon(
                            imageVector = IrisIcons.Pin,
                            contentDescription = "pinned",
                            modifier = Modifier.size(14.dp),
                            tint = palette.muted,
                        )
                    }
                }
                if (timeLabel != null) {
                    Text(
                        text = timeLabel,
                        style = MaterialTheme.typography.bodyMedium,
                        color = palette.muted,
                    )
                }
            }
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                if (previewLeading != null) {
                    previewLeading()
                }
                val previewText = preview.orEmpty()
                val formattedPreview =
                    if (!previewAuthor.isNullOrBlank() && previewText.isNotBlank()) {
                        buildAnnotatedString {
                            withStyle(SpanStyle(fontWeight = FontWeight.Medium)) {
                                append(previewAuthor.trim())
                            }
                            append(": ")
                            append(previewText)
                        }
                    } else {
                        AnnotatedString(previewText)
                    }
                Text(
                    text = formattedPreview,
                    modifier = Modifier.weight(1f).height(previewHeight),
                    style = previewStyle,
                    color = palette.muted,
                    minLines = 2,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
                if (lastMessageMine && lastDelivery != null) {
                    DeliveryGlyph(lastDelivery)
                }
                if (unreadCount > 0) {
                    Surface(
                        color = palette.accent,
                        contentColor = MaterialTheme.colorScheme.onPrimary,
                        shape = PillShape,
                    ) {
                        Text(
                            text = if (unreadCount > 99) "99+" else unreadCount.toString(),
                            modifier =
                                Modifier
                                    .heightIn(min = 18.dp)
                                    .widthIn(min = 18.dp)
                                    .padding(horizontal = 6.dp, vertical = 1.dp),
                            style = MaterialTheme.typography.labelMedium,
                            color = MaterialTheme.colorScheme.onPrimary,
                            textAlign = TextAlign.Center,
                        )
                    }
                }
            }
        }
    }
}

@Composable
fun DeliveryGlyph(
    delivery: DeliveryState,
    isOutgoing: Boolean = false,
) {
    // Match iOS: delivered uses double-check in the bubble's text colour;
    // seen escalates to the accent (sky/blue). Single-check stays muted while
    // a message is queued/pending/sent.
    val onBubble =
        if (isOutgoing) {
            MaterialTheme.colorScheme.onPrimary.copy(alpha = 0.72f)
        } else {
            IrisTheme.palette.muted
        }
    val tint =
        when (delivery) {
            DeliveryState.QUEUED -> onBubble
            DeliveryState.PENDING -> onBubble
            DeliveryState.SENT -> onBubble
            DeliveryState.RECEIVED -> onBubble
            DeliveryState.SEEN -> Sky500
            DeliveryState.FAILED -> MaterialTheme.colorScheme.error
        }
    val imageVector =
        when (delivery) {
            DeliveryState.QUEUED, DeliveryState.PENDING, DeliveryState.SENT -> Icons.Rounded.Check
            DeliveryState.RECEIVED -> Icons.Rounded.DoneAll
            DeliveryState.SEEN -> Icons.Rounded.DoneAll
            DeliveryState.FAILED -> Icons.Rounded.MoreHoriz
        }
    Icon(
        imageVector = imageVector,
        contentDescription = delivery.name,
        tint = tint,
        modifier = Modifier.size(14.dp),
    )
}

@Composable
fun IrisDivider(modifier: Modifier = Modifier) {
    Box(
        modifier =
            modifier
                .fillMaxWidth()
                .height(1.dp)
                .background(IrisTheme.palette.border),
    )
}

object IrisIcons {
    val NewChat = Icons.Rounded.AddComment
    val NewGroup = Icons.Rounded.Group
    val ScanQr = Icons.Rounded.QrCodeScanner
    val Send = Icons.AutoMirrored.Rounded.Send
    val Attach = Icons.Rounded.AttachFile
    val Copy = Icons.Rounded.ContentCopy
    val DeleteForever = Icons.Rounded.DeleteForever
    val MarkRead = Icons.Rounded.MarkEmailRead
    val MarkUnread = Icons.Rounded.MarkEmailUnread
    val Pin = Icons.Rounded.PushPin
    val Check = Icons.Rounded.Check
    val Person = Icons.Rounded.Person
    val Devices = Icons.Rounded.Devices
    val Edit = Icons.Rounded.Edit
    val File = Icons.AutoMirrored.Rounded.InsertDriveFile
    val Image = Icons.Rounded.Image
    val Key = Icons.Rounded.Key
    val Movie = Icons.Rounded.Movie
    val Audio = Icons.Rounded.Audiotrack
    val Notifications = Icons.Rounded.Notifications
    val NotificationsOff = Icons.Rounded.NotificationsOff
    val Close = Icons.Rounded.Close
    val RemoveMember = Icons.Rounded.PersonRemove
    val Logout = Icons.AutoMirrored.Rounded.Logout
    val Refresh = Icons.Rounded.Refresh
    val Share = Icons.Rounded.IosShare
    val Forward = Icons.AutoMirrored.Rounded.Send
    val ChevronLeft = Icons.AutoMirrored.Rounded.KeyboardArrowLeft
    val ChevronRight = Icons.AutoMirrored.Rounded.KeyboardArrowRight
    val Nearby = Icons.Rounded.Sensors
}
