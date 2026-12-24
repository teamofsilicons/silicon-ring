package com.teamofsilicons.ring.ui.call

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.teamofsilicons.ring.AppGraph
import com.teamofsilicons.ring.R
import com.teamofsilicons.ring.call.CallMove
import com.teamofsilicons.ring.call.OfferedCall
import com.teamofsilicons.ring.call.RecordingNotice
import com.teamofsilicons.ring.data.ApiException
import com.teamofsilicons.ring.data.Call
import com.teamofsilicons.ring.data.Device
import com.teamofsilicons.ring.ui.CallPermissions
import com.teamofsilicons.ring.ui.Format
import com.teamofsilicons.ring.ui.Navigator
import com.teamofsilicons.ring.ui.components.Banner
import com.teamofsilicons.ring.ui.components.Divider
import com.teamofsilicons.ring.ui.components.GroupRow
import com.teamofsilicons.ring.ui.components.PixelLabel
import com.teamofsilicons.ring.ui.components.PrimaryButton
import com.teamofsilicons.ring.ui.components.RingIcon
import com.teamofsilicons.ring.ui.components.TextAction
import com.teamofsilicons.ring.ui.components.hairline
import com.teamofsilicons.ring.ui.rememberCallPermissions
import com.teamofsilicons.ring.ui.theme.Ring
import com.teamofsilicons.ring.ui.theme.RingType
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/**
 * Moves a call from another device to this one: the recording notice, the microphone, then the
 * call and its screen. [onError] gets what went wrong, or null.
 */
@Composable
fun rememberSwitchHere(graph: AppGraph, permissions: CallPermissions, onError: (String?) -> Unit): (ringid: String) -> Unit {
    val scope = rememberCoroutineScope()
    val afterNotice = rememberRecordingNotice(graph)
    return { ringid ->
        afterNotice(RecordingNotice.Action.SwitchHere(ringid)) {
            permissions.withMicrophone { granted ->
                if (!granted) {
                    onError("Allow the microphone to take the call here. Calls are recorded and transcribed.")
                    return@withMicrophone
                }
                scope.launch {
                    val error = graph.calls.switchHere(ringid)
                    onError(error)
                    if (error == null) graph.calls.openCallScreen()
                }
            }
        }
    }
}

/**
 * "On a call with Alice on iPhone. Switch to this phone" for the calls this person has on other
 * devices, or only for [ringid]. A call this device was asked to take has its own banner.
 */
@Composable
fun ElsewhereBanners(graph: AppGraph, permissions: CallPermissions, ringid: String? = null) {
    val elsewhere by graph.calls.elsewhere.collectAsStateWithLifecycle()
    val offer by graph.calls.offer.collectAsStateWithLifecycle()
    var error by remember { mutableStateOf<String?>(null) }
    val switchHere = rememberSwitchHere(graph, permissions) { error = it }
    val me = graph.repo.myUuid.orEmpty()
    val thisDevice = if (LocalConfiguration.current.smallestScreenWidthDp >= 600) "this tablet" else "this phone"

    elsewhere.filter { (ringid == null || it.ringid == ringid) && it.ringid != offer?.ringid }.forEach { call: Call ->
        val device = call.participant(me)?.device?.label ?: "another device"
        val with = call.others(me).firstOrNull()?.label ?: "someone"
        Banner(text = "On a call with $with on $device", action = "Switch to $thisDevice", onAction = { switchHere(call.ringid) })
    }
    error?.let { Text(it, style = RingType.bodySmall, color = Ring.colors.danger) }
}

/**
 * Over the whole app: another device asks this one to take its call. "Take call" on the
 * notification and a link to an offered call arrive as [Navigator.taking] and take it at once.
 */
@Composable
fun TakeCallHost(graph: AppGraph, nav: Navigator) {
    val permissions = rememberCallPermissions()
    var error by remember { mutableStateOf<String?>(null) }
    val switchHere = rememberSwitchHere(graph, permissions) { error = it }
    LaunchedEffect(nav.taking) {
        val ringid = nav.taking ?: return@LaunchedEffect
        nav.taking = null
        error = null
        switchHere(ringid)
    }
    // What went wrong stays for a moment, also when the offer is gone with it.
    LaunchedEffect(error) {
        if (error == null) return@LaunchedEffect
        delay(8_000)
        error = null
    }
    OfferedCallHost(
        graph,
        onTake = {
            error = null
            switchHere(it)
        },
        error = error,
    )
}

/** The banner of a call this device is asked to take, over everything else on screen. */
@Composable
fun OfferedCallHost(graph: AppGraph, onTake: (ringid: String) -> Unit, error: String? = null) {
    val offer by graph.calls.offer.collectAsStateWithLifecycle()
    // Kept while the banner slides away.
    var last by remember { mutableStateOf<OfferedCall?>(null) }
    LaunchedEffect(offer) { offer?.let { last = it } }
    Box(Modifier.fillMaxSize().safeDrawingPadding().padding(12.dp), contentAlignment = Alignment.TopCenter) {
        AnimatedVisibility(
            visible = offer != null || error != null,
            enter = slideInVertically(tween(220)) { -it } + fadeIn(tween(220)),
            exit = slideOutVertically(tween(160)) { -it } + fadeOut(tween(160)),
        ) {
            OfferCard((offer ?: last.takeIf { error == null })?.question, error, onTake = { offer?.let { onTake(it.ringid) } }, onNotNow = { offer?.let { graph.calls.refuseOffer(it.ringid) } })
        }
    }
}

/** [question] is null when only the reason a call could not be taken is left to say. */
@Composable
private fun OfferCard(question: String?, error: String?, onTake: () -> Unit, onNotNow: () -> Unit) {
    val c = Ring.colors
    val shape = RoundedCornerShape(12.dp)
    Column(
        Modifier
            .widthIn(max = 480.dp)
            .fillMaxWidth()
            .shadow(if (c.dark) 0.dp else 8.dp, shape)
            .clip(shape)
            .background(c.beige)
            .border(hairline, c.borderStrong, shape)
            .padding(16.dp)
            .semantics { liveRegion = LiveRegionMode.Polite },
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        question?.let { Text(it, style = RingType.title, color = c.foreground) }
        error?.let { Text(it, style = RingType.bodySmall, color = c.danger) }
        if (question != null) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                PrimaryButton("Take call", onClick = onTake, icon = R.drawable.ms_call_fill)
                TextAction("Not now", onNotNow, color = c.foreground)
            }
        }
    }
}

/** While another device is asked to take the call, or did not take it. */
@Composable
fun MoveBanner(move: CallMove, onCancel: () -> Unit, modifier: Modifier = Modifier) {
    when (move) {
        is CallMove.Asking -> Banner("Asking ${move.device}…", action = "Cancel", onAction = onCancel, modifier = modifier)
        is CallMove.Failed -> Banner(move.text, action = null, onAction = {}, modifier = modifier)
    }
}

/** "Move call": this person's other devices, of which one is asked to take the call. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun MoveCallSheet(graph: AppGraph, onPick: (Device) -> Unit, onDismiss: () -> Unit) {
    val c = Ring.colors
    var devices by remember { mutableStateOf<List<Device>?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    LaunchedEffect(Unit) {
        try {
            devices = graph.calls.otherDevices()
        } catch (e: ApiException) {
            error = e.userMessage
        }
    }
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = c.surfaceRaised,
        shape = RoundedCornerShape(topStart = 12.dp, topEnd = 12.dp),
    ) {
        Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).navigationBarsPadding().padding(bottom = 16.dp)) {
            Text("Move call", style = RingType.heading, color = c.foreground, modifier = Modifier.padding(horizontal = 16.dp))
            Spacer(Modifier.height(8.dp))
            val list = devices
            when {
                error != null -> Hint(error.orEmpty(), danger = true)
                list == null -> Box(Modifier.fillMaxWidth().padding(24.dp), contentAlignment = Alignment.Center) {
                    CircularProgressIndicator(Modifier.size(24.dp), strokeWidth = 2.dp, color = c.accent)
                }
                list.isEmpty() -> Hint("Sign in to Ring on another device to move calls to it.")
                else -> list.forEachIndexed { index, device ->
                    if (index > 0) Divider(inset = 48.dp)
                    DeviceRow(device) { onPick(device) }
                }
            }
        }
    }
}

@Composable
private fun DeviceRow(device: Device, onClick: () -> Unit) {
    val c = Ring.colors
    val handheld = device.platform == "ios" || device.platform == "ipados" || device.platform == "android"
    GroupRow(onClick = onClick) {
        RingIcon(if (handheld) R.drawable.ms_smartphone else R.drawable.ms_computer, null, tint = c.textSecondary, size = 20.dp)
        Column(Modifier.weight(1f)) {
            Text(device.label, style = RingType.body, color = c.foreground, maxLines = 1, overflow = TextOverflow.Ellipsis)
            PixelLabel(if (device.online) "Online" else device.lastSeenAt?.let { "Seen ${Format.whenShort(it)}" } ?: "Offline")
        }
    }
}

@Composable
private fun Hint(text: String, danger: Boolean = false) {
    val c = Ring.colors
    Text(text, style = RingType.body, color = if (danger) c.danger else c.textMuted, modifier = Modifier.padding(horizontal = 16.dp, vertical = 12.dp))
}
