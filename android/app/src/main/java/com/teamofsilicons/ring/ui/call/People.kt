package com.teamofsilicons.ring.ui.call

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.teamofsilicons.ring.AppGraph
import com.teamofsilicons.ring.call.CallUi
import com.teamofsilicons.ring.data.Account
import com.teamofsilicons.ring.data.Call
import com.teamofsilicons.ring.data.ServerFeature
import com.teamofsilicons.ring.ui.components.Avatar
import com.teamofsilicons.ring.ui.components.CardGroup
import com.teamofsilicons.ring.ui.components.Divider
import com.teamofsilicons.ring.ui.components.GroupRow
import com.teamofsilicons.ring.ui.components.PixelId
import com.teamofsilicons.ring.ui.components.PixelLabel
import com.teamofsilicons.ring.ui.components.SectionHeader
import com.teamofsilicons.ring.ui.components.SiliconBadge
import com.teamofsilicons.ring.ui.components.TextAction
import com.teamofsilicons.ring.ui.dialer.DialerContent
import com.teamofsilicons.ring.ui.theme.Ring
import com.teamofsilicons.ring.ui.theme.RingType
import kotlinx.coroutines.launch

/**
 * The people on a call, with Remove for those this person may take off it, and the dialer below to
 * add somebody. A server without `remove` gets the dialer alone.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun PeopleSheet(ui: CallUi, graph: AppGraph, onDismiss: () -> Unit) {
    val scope = rememberCoroutineScope()
    val meta by graph.repo.meta.collectAsStateWithLifecycle()
    val me = graph.repo.myUuid.orEmpty()
    val lists = meta?.has(ServerFeature.REMOVE) == true
    var error by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }
    // Somebody who left, declined or was removed can be added again.
    val there = ui.call?.let { call -> (call.joined().map { it.account } + call.ringingPeople()).map { it.uuid }.toSet() }
        ?: ui.others.map { it.uuid }.toSet()
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = Ring.colors.surfaceRaised,
        shape = RoundedCornerShape(topStart = 12.dp, topEnd = 12.dp),
    ) {
        Box(if (lists) Modifier.fillMaxWidth().fillMaxHeight(0.92f) else Modifier.fillMaxWidth().height(560.dp)) {
            DialerContent(
                graph = graph,
                title = if (lists) "People on this call" else "Add person",
                actionLabel = "Add",
                prefill = null,
                externalError = error,
                busy = busy,
                onClose = onDismiss,
                exclude = there + me,
                above = ui.call?.takeIf { lists }?.let { call ->
                    {
                        PeopleOnCall(call, me) { person -> graph.calls.remove(ui.ringid, person) }
                        SectionHeader("Add somebody")
                    }
                },
                onPick = { account ->
                    busy = true
                    scope.launch {
                        error = graph.calls.invite(ui.ringid, account.id)
                        busy = false
                        if (error == null) onDismiss()
                    }
                },
            )
        }
    }
}

/** Who is on [call], or still being rung. [onRemove] returns an error message or null. */
@Composable
fun PeopleOnCall(call: Call, me: String, onRemove: suspend (Account) -> String?) {
    val c = Ring.colors
    val scope = rememberCoroutineScope()
    val ringing = call.ringingPeople()
    val people = call.joined().map { it.account }.filter { it.uuid != me }.distinctBy { it.uuid } + ringing
    var asking by remember { mutableStateOf<Account?>(null) }
    /** Being taken off right now. */
    var busy by remember { mutableStateOf<Set<String>>(emptySet()) }
    var error by remember { mutableStateOf<String?>(null) }
    val remove: (Account) -> Unit = { person ->
        busy = busy + person.uuid
        scope.launch {
            error = onRemove(person)
            busy = busy - person.uuid
        }
    }

    Column {
        SectionHeader("On the call")
        CardGroup {
            people.forEachIndexed { index, person ->
                val rings = ringing.any { it.uuid == person.uuid }
                if (index > 0) Divider(inset = 64.dp)
                GroupRow {
                    Avatar(person, 36.dp)
                    Column(Modifier.weight(1f)) {
                        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            Text(person.label, style = RingType.title, color = c.foreground, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f, fill = false))
                            SiliconBadge(person)
                        }
                        if (rings) PixelLabel("Ringing") else PixelId(person.id)
                    }
                    if (call.canRemove(person.uuid, me)) {
                        val taken = person.uuid in busy
                        TextAction(
                            if (rings) "Stop" else "Remove",
                            { if (!taken) if (rings) remove(person) else asking = person },
                            Modifier.semantics { contentDescription = if (rings) "Stop ringing ${person.label}" else "Remove ${person.label}" },
                            color = if (taken) c.textMuted else c.danger,
                        )
                    }
                }
            }
            if (people.isEmpty()) {
                GroupRow { Text("Only you", style = RingType.body, color = c.textMuted) }
            }
        }
        error?.let { Text(it, style = RingType.bodySmall, color = c.danger, modifier = Modifier.padding(top = 10.dp, start = 4.dp)) }
    }

    // Gone meanwhile, by themselves or taken off by somebody else: nothing is left to ask.
    asking?.takeIf { person -> people.any { it.uuid == person.uuid } }?.let { person ->
        AlertDialog(
            onDismissRequest = { asking = null },
            containerColor = c.surfaceRaised,
            shape = RoundedCornerShape(12.dp),
            title = { Text("Remove ${person.label} from the call?", style = RingType.heading, color = c.foreground) },
            text = { Text("They can come back only if somebody adds them again.", style = RingType.body, color = c.textSecondary) },
            confirmButton = {
                TextAction(
                    "Remove",
                    {
                        asking = null
                        remove(person)
                    },
                    color = c.danger,
                )
            },
            dismissButton = { TextAction("Cancel", { asking = null }, color = c.textSecondary) },
        )
    }
}
