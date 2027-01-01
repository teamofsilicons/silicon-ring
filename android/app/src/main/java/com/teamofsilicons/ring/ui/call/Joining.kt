package com.teamofsilicons.ring.ui.call

import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import com.teamofsilicons.ring.AppGraph
import com.teamofsilicons.ring.R
import com.teamofsilicons.ring.call.RecordingNotice
import com.teamofsilicons.ring.data.Call
import com.teamofsilicons.ring.ui.CallPermissions
import com.teamofsilicons.ring.ui.Format
import com.teamofsilicons.ring.ui.components.PrimaryButton
import kotlinx.coroutines.launch

/**
 * Comes onto a call that goes on without this person, which opens its screen. Shown only while
 * [com.teamofsilicons.ring.call.CallController.canJoin].
 */
@Composable
fun JoinButton(graph: AppGraph, permissions: CallPermissions, call: Call, modifier: Modifier = Modifier, onError: (String?) -> Unit) {
    val scope = rememberCoroutineScope()
    val afterNotice = rememberRecordingNotice(graph)
    var joining by remember { mutableStateOf(false) }
    val with = Format.counterpart(call, graph.repo.myUuid.orEmpty()).first().label
    PrimaryButton(
        "Join",
        icon = R.drawable.ms_call_fill,
        enabled = !joining,
        modifier = modifier.semantics { contentDescription = "Join the call with $with" },
        onClick = {
            afterNotice(RecordingNotice.Action.Join(call.ringid)) {
                permissions.withMicrophone { granted ->
                    if (!granted) {
                        onError("Allow the microphone to join the call. Calls are recorded and transcribed.")
                        return@withMicrophone
                    }
                    joining = true
                    scope.launch {
                        val error = graph.calls.join(call.ringid)
                        joining = false
                        onError(error)
                    }
                }
            }
        },
    )
}
