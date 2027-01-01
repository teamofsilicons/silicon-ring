package com.teamofsilicons.ring.ui.call

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.expandVertically
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.telecom.CallEndpointCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.teamofsilicons.ring.AppGraph
import com.teamofsilicons.ring.R
import com.teamofsilicons.ring.call.AudioRoute
import com.teamofsilicons.ring.call.CallPhase
import com.teamofsilicons.ring.call.CallUi
import com.teamofsilicons.ring.call.CameraTrouble
import com.teamofsilicons.ring.call.Sharing
import com.teamofsilicons.ring.data.Account
import com.teamofsilicons.ring.data.ServerFeature
import com.teamofsilicons.ring.ui.Format
import com.teamofsilicons.ring.ui.components.Avatar
import com.teamofsilicons.ring.ui.components.Banner
import com.teamofsilicons.ring.ui.components.ExpandingRings
import com.teamofsilicons.ring.ui.components.IconAction
import com.teamofsilicons.ring.ui.components.PixelId
import com.teamofsilicons.ring.ui.components.PixelLabel
import com.teamofsilicons.ring.ui.components.PrimaryButton
import com.teamofsilicons.ring.ui.components.RingIcon
import com.teamofsilicons.ring.ui.components.RoundButton
import com.teamofsilicons.ring.ui.components.SiliconBadge
import com.teamofsilicons.ring.ui.components.SlideToAnswer
import com.teamofsilicons.ring.ui.components.SpeakingRing
import com.teamofsilicons.ring.ui.components.TextAction
import com.teamofsilicons.ring.ui.theme.MarkColors
import com.teamofsilicons.ring.ui.theme.Ring
import com.teamofsilicons.ring.ui.theme.RingType
import kotlinx.coroutines.delay
import java.time.Instant

@Composable
fun CallScreen(
    ui: CallUi,
    graph: AppGraph,
    onAnswer: (camera: Boolean) -> Unit,
    onAgreeToNotice: () -> Unit,
    onOpenSettings: () -> Unit,
    onShareScreen: () -> Unit,
    onMinimize: () -> Unit,
) {
    if (ui.phase == CallPhase.Incoming) {
        IncomingCallScreen(
            ui = ui,
            onAnswer = onAnswer,
            onDecline = { reason -> graph.calls.decline(ui.ringid, reason) },
            onSilence = { graph.calls.silence(ui.ringid) },
        )
    } else {
        ActiveCallScreen(ui, graph, onAgreeToNotice, onOpenSettings, onShareScreen, onMinimize)
    }
}

private val declineReasons = listOf("Can't talk right now", "In a meeting", "Call you back soon", "Text me instead")

/**
 * Incoming call: ink in both themes, slide to answer, decline with optional reasons, silence. A
 * video call is answered with the camera on, or without it from the button below the slider.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun IncomingCallScreen(
    ui: CallUi,
    onAnswer: (camera: Boolean) -> Unit,
    onDecline: (String?) -> Unit,
    onSilence: () -> Unit,
    startWithReasons: Boolean = false,
) {
    val cream = MarkColors.cream
    val muted = MarkColors.creamMuted
    val danger = Color(0xFFF2706A)
    var declineOpen by remember { mutableStateOf(startWithReasons) }
    var custom by remember { mutableStateOf("") }

    Column(
        Modifier
            .fillMaxSize()
            .background(MarkColors.ink)
            .safeDrawingPadding()
            .imePadding()
            .padding(horizontal = 24.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Spacer(Modifier.height(24.dp))
        PixelLabel("Ring", color = muted)
        Spacer(Modifier.weight(1f))
        ExpandingRings(120.dp, cream, active = !declineOpen) { Avatar(ui.peer, 120.dp) }
        Spacer(Modifier.height(8.dp))
        CallerIdentity(ui.peer, cream, muted, 36)
        Spacer(Modifier.height(18.dp))
        val calling = if (ui.video) "Is video calling" else "Is calling"
        PixelLabel(if (ui.silenced) "Silenced · $calling" else calling, color = cream, style = RingType.pixelLarge)
        if (ui.alreadyOn.isNotEmpty()) {
            Spacer(Modifier.height(6.dp))
            PixelLabel("With " + ui.alreadyOn.joinToString(", ") { it.label }, color = muted)
        }
        ui.notice?.let {
            Spacer(Modifier.height(12.dp))
            Text(it, style = RingType.bodySmall, color = danger, textAlign = TextAlign.Center)
        }
        Spacer(Modifier.weight(1f))

        AnimatedVisibility(declineOpen, enter = fadeIn() + expandVertically(), exit = fadeOut() + shrinkVertically()) {
            Column(Modifier.fillMaxWidth().padding(bottom = 20.dp)) {
                PixelLabel("Decline with a reason", color = muted)
                Spacer(Modifier.height(10.dp))
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    declineReasons.forEach { reason ->
                        Text(
                            reason,
                            style = RingType.bodySmall,
                            color = cream,
                            modifier = Modifier
                                .clip(RoundedCornerShape(16.dp))
                                .background(cream.copy(alpha = 0.10f))
                                .border(1.dp, cream.copy(alpha = 0.18f), RoundedCornerShape(16.dp))
                                .clickable { onDecline(reason) }
                                .padding(horizontal = 14.dp, vertical = 9.dp),
                        )
                    }
                }
                Spacer(Modifier.height(12.dp))
                OutlinedTextField(
                    value = custom,
                    onValueChange = { if (it.codePointCount(0, it.length) <= 200) custom = it },
                    singleLine = true,
                    placeholder = { Text("Something else…", style = RingType.body, color = muted) },
                    textStyle = RingType.body.copy(color = cream),
                    shape = RoundedCornerShape(8.dp),
                    keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                    keyboardActions = KeyboardActions(onSend = { if (custom.isNotBlank()) onDecline(custom.trim()) }),
                    trailingIcon = {
                        IconAction(R.drawable.ms_send, "Decline with this reason", { if (custom.isNotBlank()) onDecline(custom.trim()) }, tint = if (custom.isBlank()) muted else cream, enabled = custom.isNotBlank())
                    },
                    colors = OutlinedTextFieldDefaults.colors(
                        focusedBorderColor = cream.copy(alpha = 0.5f),
                        unfocusedBorderColor = cream.copy(alpha = 0.2f),
                        cursorColor = cream,
                        focusedContainerColor = Color.Transparent,
                        unfocusedContainerColor = Color.Transparent,
                    ),
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        }

        SlideToAnswer(onAnswer = { onAnswer(true) }, enabled = !ui.working, resetKey = ui.notice, modifier = Modifier.widthIn(max = 420.dp))
        if (ui.video) {
            Spacer(Modifier.height(8.dp))
            TextAction("Answer without video", { if (!ui.working) onAnswer(false) }, color = cream)
            Spacer(Modifier.height(8.dp))
        } else {
            Spacer(Modifier.height(20.dp))
        }
        Row(Modifier.fillMaxWidth().widthIn(max = 420.dp), verticalAlignment = Alignment.CenterVertically) {
            if (!ui.silenced) TextAction("Silence", onSilence, color = cream) else Spacer(Modifier.size(1.dp))
            Spacer(Modifier.weight(1f))
            Column(horizontalAlignment = Alignment.CenterHorizontally) {
                RoundButton(
                    icon = R.drawable.ms_call_end_fill,
                    contentDescription = if (declineOpen) "Decline without a reason" else "Decline",
                    onClick = { if (declineOpen) onDecline(null) else declineOpen = true },
                    size = 64.dp,
                    background = Color(0xFFC8322B),
                    tint = Color.White,
                )
                Spacer(Modifier.height(6.dp))
                PixelLabel(if (declineOpen) "No reason" else "Decline", color = muted, style = RingType.pixelSmall)
            }
        }
        Spacer(Modifier.height(24.dp))
    }
}

@Composable
private fun CallerIdentity(account: Account, nameColor: Color, idColor: Color, nameSize: Int) {
    Column(horizontalAlignment = Alignment.CenterHorizontally) {
        Text(
            account.label,
            style = RingType.displayName.copy(fontSize = nameSize.sp, lineHeight = (nameSize * 1.18f).sp),
            color = nameColor,
            textAlign = TextAlign.Center,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
        )
        Spacer(Modifier.height(6.dp))
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (account.displayName?.isNotBlank() == true) PixelId(account.id, color = idColor, style = RingType.pixelLarge)
            SiliconBadge(account)
        }
    }
}

/**
 * Outgoing, voicemail and in-call screen. Paper in light mode, ink in dark mode. A call that went
 * on before this device agreed to the recording notice shows the notice over the people, with the
 * microphone off until it is answered ([onAgreeToNotice]). With anyone's camera on or screen shared,
 * the people give way to the [VideoStage]. [onShareScreen] asks the system for this device's screen.
 */
@Composable
fun ActiveCallScreen(
    ui: CallUi,
    graph: AppGraph,
    onAgreeToNotice: () -> Unit = {},
    onOpenSettings: () -> Unit = {},
    onShareScreen: () -> Unit = {},
    onMinimize: () -> Unit,
) {
    val c = Ring.colors
    var now by remember { mutableStateOf(Instant.now()) }
    var showsPeople by remember { mutableStateOf(false) }
    var moving by remember { mutableStateOf(false) }
    LaunchedEffect(ui.phase) {
        while (ui.phase == CallPhase.Active) {
            now = Instant.now()
            delay(1_000)
        }
    }
    val status = when (ui.phase) {
        CallPhase.Calling -> "Calling…"
        CallPhase.Ringing -> "Ringing"
        CallPhase.Connecting -> "Connecting…"
        CallPhase.Active -> ui.notice ?: Format.elapsed(ui.answeredAt, now)
        CallPhase.Voicemail -> "Voicemail"
        CallPhase.Ended -> ui.endedText ?: "Call ended"
        CallPhase.Incoming -> ""
    }

    Column(
        Modifier
            .fillMaxSize()
            .background(c.background)
            .safeDrawingPadding()
            .padding(horizontal = 20.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Row(Modifier.fillMaxWidth().padding(top = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            IconAction(R.drawable.ms_arrow_back, "Back to Ring", onMinimize, tint = c.textSecondary)
            Spacer(Modifier.weight(1f))
            Column(horizontalAlignment = Alignment.CenterHorizontally) {
                PixelLabel(status, color = if (ui.phase == CallPhase.Ended) c.textMuted else c.foreground, style = RingType.pixelLarge)
                Spacer(Modifier.height(4.dp))
                RecordingIndicator()
            }
            Spacer(Modifier.weight(1f))
            if (ui.canMove && !ui.waitsForNotice) {
                IconAction(R.drawable.ms_devices, "Move call to another device", { moving = true }, tint = c.textSecondary)
            } else {
                Spacer(Modifier.size(40.dp))
            }
        }

        val heldForNotice = ui.waitsForNotice && ui.phase != CallPhase.Ended
        BoxWithConstraints(Modifier.weight(1f).fillMaxWidth()) {
            // Under the recording notice the people are out of reach, for TalkBack too.
            Column(
                Modifier.fillMaxSize().then(if (heldForNotice) Modifier.clearAndSetSemantics {} else Modifier),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                if (ui.phase == CallPhase.Active && ui.showsVideo) {
                    Spacer(Modifier.height(12.dp))
                    VideoStage(ui, graph, ui.onCall, Modifier.weight(1f).fillMaxWidth())
                    RingingOthers(ui)
                    // While this device shares its screen, the banner below says so about that.
                    if (ui.siliconListens && ui.sharing != Sharing.On) {
                        Text(
                            if (ui.siliconsSee) "Silicons on this call can see your video." else "Silicons hear this call but don't see video.",
                            style = RingType.bodySmall,
                            color = c.textMuted,
                            textAlign = TextAlign.Center,
                            modifier = Modifier.padding(top = 8.dp),
                        )
                    }
                } else if (ui.phase == CallPhase.Active) {
                    Spacer(Modifier.weight(1f))
                    Participants(ui)
                    Spacer(Modifier.weight(1f))
                } else {
                    Spacer(Modifier.weight(1f))
                    val ringing = ui.phase == CallPhase.Calling || ui.phase == CallPhase.Ringing || ui.phase == CallPhase.Connecting
                    ExpandingRings(120.dp, if (ui.phase == CallPhase.Voicemail) c.danger else c.ink, active = ringing || ui.phase == CallPhase.Voicemail) {
                        Avatar(ui.peer, 120.dp)
                    }
                    Spacer(Modifier.height(8.dp))
                    CallerIdentity(ui.peer, c.foreground, c.textMuted, 36)
                    if (ui.phase == CallPhase.Voicemail) {
                        Spacer(Modifier.height(18.dp))
                        ui.notice?.let { PixelLabel(it, color = c.textMuted) }
                        Spacer(Modifier.height(6.dp))
                        PixelLabel("Leave a message after the beep", color = c.danger, style = RingType.pixelLarge)
                    } else if (ui.notice != null && ui.phase != CallPhase.Ended) {
                        Spacer(Modifier.height(14.dp))
                        PixelLabel(ui.notice, color = c.textMuted)
                    }
                    Spacer(Modifier.weight(1f))
                }
            }
            // Your own video while the call rings out; the stage has it once someone answers.
            if (ui.phase != CallPhase.Active) ui.selfCamera?.let { SelfView(it, ui.ringid, graph) }
            // A call that went on before this device agreed to the recording notice: the notice
            // covers the people, and the controls stay in reach below it.
            if (heldForNotice) {
                RecordingNoticeOverCall(
                    onAgree = onAgreeToNotice,
                    onNotNow = {
                        graph.recordingNotice.notNow()
                        graph.calls.hangUp(ui.ringid)
                    },
                )
            }
        }

        if (ui.phase != CallPhase.Ended) {
            ui.move?.let { MoveBanner(it, onCancel = { graph.calls.cancelMove(ui.ringid) }) }
            if (ui.sharing == Sharing.On) SharingBanner(ui, onStop = { graph.calls.stopSharing(ui.ringid) })
            if (ui.shareFailed) Banner("Ring couldn't share your screen.", action = null, onAction = {})
            when (ui.cameraTrouble) {
                CameraTrouble.Denied -> Banner("Allow the camera in Settings to show your video.", action = "Settings", onAction = onOpenSettings)
                CameraTrouble.Failed -> Banner("The camera isn't available right now.", action = null, onAction = {})
                null -> Unit
            }
            Spacer(Modifier.height(16.dp))
            Controls(ui, graph, onPeople = { showsPeople = true }, onShareScreen = onShareScreen)
        } else {
            Spacer(Modifier.height(96.dp))
        }
        Spacer(Modifier.height(28.dp))
    }

    if (moving && ui.phase == CallPhase.Active) {
        MoveCallSheet(
            graph,
            onPick = { device ->
                moving = false
                graph.calls.moveTo(ui.ringid, device)
            },
            onDismiss = { moving = false },
        )
    }
    if (showsPeople && ui.phase == CallPhase.Active) PeopleSheet(ui, graph, onDismiss = { showsPeople = false })
}

/** The others who are on the call now. */
private val CallUi.onCall: List<Account>
    get() = others.filter { other -> call?.participants?.any { it.account.uuid == other.uuid && it.joined } ?: (other.uuid == peer.uuid) }
        .ifEmpty { listOf(peer) }

@Composable
private fun Participants(ui: CallUi) {
    val c = Ring.colors
    val people = ui.onCall
    val size: Dp = when (people.size) {
        1 -> 120.dp
        2 -> 88.dp
        else -> 64.dp
    }
    Row(horizontalArrangement = Arrangement.spacedBy(12.dp, Alignment.CenterHorizontally), modifier = Modifier.fillMaxWidth()) {
        people.take(4).forEach { person ->
            Column(horizontalAlignment = Alignment.CenterHorizontally, modifier = Modifier.weight(1f, fill = false).widthIn(max = 160.dp)) {
                SpeakingRing(size, c.accent, speaking = person.uuid in ui.speaking) { Avatar(person, size) }
                Text(
                    person.label,
                    style = RingType.serifName.copy(fontSize = if (people.size == 1) 26.sp else 18.sp, lineHeight = if (people.size == 1) 31.sp else 21.sp),
                    color = c.foreground,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    textAlign = TextAlign.Center,
                )
                if (people.size == 1) {
                    Spacer(Modifier.height(4.dp))
                    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        if (person.displayName?.isNotBlank() == true) PixelId(person.id)
                        SiliconBadge(person)
                    }
                }
            }
        }
    }
    RingingOthers(ui)
}

@Composable
private fun RingingOthers(ui: CallUi) {
    val invited = ui.call?.invitations?.filter { it.ringing }.orEmpty()
    if (invited.isNotEmpty()) {
        Spacer(Modifier.height(8.dp))
        PixelLabel("Ringing " + invited.joinToString(", ") { it.to.label }, color = Ring.colors.textMuted)
    }
}

/**
 * While this device's screen is on the call. In words, not as a picture: a screen that shows itself
 * goes on for ever.
 */
@Composable
private fun SharingBanner(ui: CallUi, onStop: () -> Unit) {
    val silicons = when {
        !ui.siliconListens -> ""
        ui.siliconsSee -> " Silicons on this call can see it."
        else -> " Silicons hear this call but don't see it."
    }
    Banner("You're sharing your screen." + silicons, action = "Stop sharing", onAction = onStop, accent = true)
}

@Composable
private fun Controls(ui: CallUi, graph: AppGraph, onPeople: () -> Unit, onShareScreen: () -> Unit) {
    val c = Ring.colors
    val idle = if (c.dark) c.beige else c.surface
    val outline = BorderStroke(1.dp, c.border)
    if (ui.phase == CallPhase.Voicemail) {
        Row(horizontalArrangement = Arrangement.spacedBy(20.dp), verticalAlignment = Alignment.CenterVertically) {
            MuteButton(ui, graph, idle, outline)
            PrimaryButton("Done", onClick = { graph.calls.hangUp(ui.ringid) }, icon = R.drawable.ms_check, modifier = Modifier.widthIn(min = 160.dp))
        }
        return
    }
    val meta by graph.repo.meta.collectAsStateWithLifecycle()
    val camera = ui.canUseCamera || ui.cameraOn
    val share = ui.canShare || ui.sharing != Sharing.Off
    val people = ui.phase == CallPhase.Active
    // What this person sends first, then the rest.
    val sends: List<@Composable (Dp) -> Unit> = buildList {
        add { MuteButton(ui, graph, idle, outline, it) }
        if (camera) add { CameraButton(ui, graph, idle, outline, it) }
        if (share) add { ShareButton(ui, graph, idle, outline, it, onShareScreen) }
    }
    val rest: List<@Composable (Dp) -> Unit> = buildList {
        add { size -> RouteButton(ui, idle, outline, size) { graph.calls.setRoute(ui.ringid, it) } }
        if (people) add { size ->
            val lists = meta?.has(ServerFeature.REMOVE) == true
            RoundButton(
                if (lists) R.drawable.ms_group else R.drawable.ms_person_add,
                if (lists) "People on this call" else "Add person",
                onPeople, size = size, background = idle, tint = c.foreground, border = outline,
            )
        }
        add { size ->
            RoundButton(
                icon = R.drawable.ms_call_end_fill,
                contentDescription = "Hang up",
                onClick = { graph.calls.hangUp(ui.ringid) },
                size = size + 4.dp,
                background = Color(0xFFC8322B),
                tint = Color.White,
            )
        }
    }
    BoxWithConstraints(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) {
        // With the camera and the screen there are more than a narrow phone has room for at full size.
        val count = sends.size + rest.size
        val spacing = ((maxWidth - 60.dp * count - 4.dp) / (count - 1)).coerceIn(10.dp, 18.dp)
        val size = ((maxWidth - 4.dp - spacing * (count - 1)) / count).coerceAtMost(60.dp)
        if (size >= 48.dp) {
            Row(horizontalArrangement = Arrangement.spacedBy(spacing), verticalAlignment = Alignment.CenterVertically) {
                (sends + rest).forEach { it(size) }
            }
        } else {
            // Too small to hit: three and three, as on the phone's own call screen.
            Column(verticalArrangement = Arrangement.spacedBy(14.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                listOf(sends, rest).forEach { row ->
                    Row(horizontalArrangement = Arrangement.spacedBy(28.dp), verticalAlignment = Alignment.CenterVertically) { row.forEach { it(60.dp) } }
                }
            }
        }
    }
}

/** This device's screen, in place of the camera. The system asks what to share, every time. */
@Composable
private fun ShareButton(ui: CallUi, graph: AppGraph, idle: Color, outline: BorderStroke, size: Dp, onShare: () -> Unit) {
    val c = Ring.colors
    val on = ui.sharing != Sharing.Off
    RoundButton(
        icon = if (on) R.drawable.ms_screen_share_fill else R.drawable.ms_screen_share,
        contentDescription = if (on) "Stop sharing" else "Share screen",
        onClick = { if (on) graph.calls.stopSharing(ui.ringid) else onShare() },
        size = size,
        background = if (on) c.ink else idle,
        tint = if (on) c.background else c.foreground,
        border = if (on) null else outline,
        enabled = ui.sharing != Sharing.Starting,
    )
}

/** This device's camera, on or off; off until the person agrees to the recording notice. */
@Composable
private fun CameraButton(ui: CallUi, graph: AppGraph, idle: Color, outline: BorderStroke, size: Dp) {
    val c = Ring.colors
    val on = ui.cameraOn && !ui.waitsForNotice
    RoundButton(
        icon = if (on) R.drawable.ms_videocam_fill else R.drawable.ms_videocam,
        contentDescription = if (on) "Turn camera off" else "Turn camera on",
        onClick = { graph.calls.setCamera(ui.ringid, !ui.cameraOn) },
        size = size,
        background = if (on) c.ink else idle,
        tint = if (on) c.background else c.foreground,
        border = if (on) null else outline,
        enabled = !ui.waitsForNotice,
    )
}

/**
 * Mute and unmute. While the call waits for the recording notice the microphone is off and this
 * button can't turn it on; the notice over the call does.
 */
@Composable
private fun MuteButton(ui: CallUi, graph: AppGraph, idle: Color, outline: BorderStroke, size: Dp = 60.dp) {
    val c = Ring.colors
    val off = ui.muted || ui.waitsForNotice
    RoundButton(
        icon = if (off) R.drawable.ms_mic_off_fill else R.drawable.ms_mic,
        contentDescription = when {
            ui.waitsForNotice -> "Microphone off until you agree to the recording notice"
            ui.muted -> "Unmute"
            else -> "Mute"
        },
        onClick = { graph.calls.setMuted(ui.ringid, !ui.muted) },
        size = size,
        background = if (off) c.ink else idle,
        tint = if (off) c.background else c.foreground,
        border = if (off) null else outline,
        enabled = !ui.waitsForNotice,
    )
}

/**
 * Speaker toggle, or a list of routes when a headset or Bluetooth device is connected. It shows
 * the route the system reports. A device with nothing to switch to (a tablet without an
 * earpiece) shows its one route as current, with the button disabled.
 */
@Composable
private fun RouteButton(ui: CallUi, idle: Color, outline: BorderStroke, size: Dp, onSelect: (AudioRoute) -> Unit) {
    val c = Ring.colors
    var open by remember { mutableStateOf(false) }
    val type = ui.route?.type ?: ui.routes.singleOrNull()?.type ?: CallEndpointCompat.TYPE_EARPIECE
    val speaker = type == CallEndpointCompat.TYPE_SPEAKER
    val icon = when (type) {
        CallEndpointCompat.TYPE_BLUETOOTH -> R.drawable.ms_bluetooth
        CallEndpointCompat.TYPE_WIRED_HEADSET -> R.drawable.ms_headphones
        CallEndpointCompat.TYPE_SPEAKER -> R.drawable.ms_volume_up
        else -> R.drawable.ms_phone_in_talk
    }
    val rich = ui.routes.any { it.type == CallEndpointCompat.TYPE_BLUETOOTH || it.type == CallEndpointCompat.TYPE_WIRED_HEADSET } || ui.routes.size > 2
    Box {
        RoundButton(
            icon = icon,
            contentDescription = "Audio route: ${ui.route?.name ?: ui.routes.singleOrNull()?.name ?: "phone"}",
            enabled = ui.routes.size > 1,
            onClick = {
                if (rich) {
                    open = true
                } else {
                    val target = ui.routes.firstOrNull { if (speaker) it.type != CallEndpointCompat.TYPE_SPEAKER else it.type == CallEndpointCompat.TYPE_SPEAKER }
                    target?.let(onSelect)
                }
            },
            size = size,
            background = if (speaker) c.ink else idle,
            tint = if (speaker) c.background else c.foreground,
            border = if (speaker) null else outline,
        )
        DropdownMenu(expanded = open, onDismissRequest = { open = false }, containerColor = c.surfaceRaised) {
            ui.routes.forEach { route ->
                DropdownMenuItem(
                    text = { Text(route.name, style = RingType.body, color = c.foreground) },
                    leadingIcon = {
                        RingIcon(
                            when (route.type) {
                                CallEndpointCompat.TYPE_BLUETOOTH -> R.drawable.ms_bluetooth
                                CallEndpointCompat.TYPE_WIRED_HEADSET -> R.drawable.ms_headphones
                                CallEndpointCompat.TYPE_SPEAKER -> R.drawable.ms_volume_up
                                else -> R.drawable.ms_phone_in_talk
                            },
                            null,
                            size = 20.dp,
                        )
                    },
                    trailingIcon = { if (route.endpoint.identifier == ui.route?.endpoint?.identifier) RingIcon(R.drawable.ms_check, "Current", tint = c.accent, size = 18.dp) },
                    onClick = {
                        open = false
                        onSelect(route)
                    },
                )
            }
        }
    }
}
