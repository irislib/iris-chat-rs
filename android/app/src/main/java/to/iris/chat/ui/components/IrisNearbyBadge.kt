package to.iris.chat.ui.components

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Icon
import androidx.compose.runtime.Composable
import androidx.compose.runtime.compositionLocalOf
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import to.iris.chat.nearby.IrisNearbyService
import to.iris.chat.ui.theme.IrisTheme

val LocalNearbyAvatarOwners = compositionLocalOf<Set<String>> { emptySet() }
val NearbyActiveBlue = Color(0xFF2267F5)

fun nearbyAvatarOwners(snapshot: IrisNearbyService.Snapshot, enabled: Boolean, localOwner: String?): Set<String> {
    val normalizedLocal = localOwner?.trim()?.lowercase()?.takeIf { it.isNotEmpty() } ?: return emptySet()
    if (!enabled || (!snapshot.visible && !snapshot.localNetworkVisible)) return emptySet()
    return snapshot.peers.mapNotNull { peer ->
        peer.ownerPubkeyHex?.trim()?.lowercase()?.takeIf { owner -> owner.isNotEmpty() && owner != normalizedLocal }
    }.toSet()
}

@Composable
fun IrisNearbyBadge(size: Dp, modifier: Modifier = Modifier) {
    Icon(
        IrisIcons.Nearby,
        contentDescription = "Nearby",
        tint = Color.White,
        modifier = modifier.size(size)
            .background(NearbyActiveBlue, CircleShape)
            .border(1.5.dp, IrisTheme.palette.panel, CircleShape)
            .padding(size * 0.18f)
            .testTag("nearbyAvatarBadge"),
    )
}
