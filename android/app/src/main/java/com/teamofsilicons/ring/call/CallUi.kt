package com.teamofsilicons.ring.call

import androidx.core.telecom.CallEndpointCompat
import com.teamofsilicons.ring.data.Account
import com.teamofsilicons.ring.data.Call
import com.teamofsilicons.ring.data.DeviceRef
import java.time.Instant

enum class CallPhase {
    /** Ringing on this device, waiting for an answer. */
    Incoming,
    /** Placing an outgoing call: creating it and joining the room. */
    Calling,
    /** The callee's devices are ringing; ringback plays. */
    Ringing,
    /** Answered here, joining the media. */
    Connecting,
    Active,
    /** The callee did not take the call; the caller is leaving a message after the beep. */
    Voicemail,
    Ended,
}

data class AudioRoute(val endpoint: CallEndpointCompat) {
    val type: Int get() = endpoint.type
    val name: String get() = endpoint.name.toString()
}

/** Why the camera did not come on when it was asked for. */
enum class CameraTrouble { Denied, Failed }

/** This device's screen on a call. */
enum class Sharing { Off, Starting, On }

/** The person asked another of their devices to take the call. */
sealed interface CallMove {
    /** [device] was asked and has not answered yet. */
    data class Asking(val device: String) : CallMove
    /** It did not work out; [text] says why, for a moment. */
    data class Failed(val text: String) : CallMove
}

/** Another of this person's devices asks this one to take a call it carries. */
data class OfferedCall(
    val ringid: String,
    /** The others on the call. */
    val people: List<Account>,
    /** Where the call is now. */
    val from: DeviceRef?,
    val expiresAt: Instant,
) {
    /** "Continue your call with Alice here?" */
    val question: String get() = "Continue your call with ${names(people)} here?"

    private fun names(people: List<Account>): String = when (people.size) {
        0 -> "someone"
        1 -> people[0].label
        2 -> "${people[0].label} and ${people[1].label}"
        else -> "${people[0].label}, ${people[1].label} and ${people.size - 2} more"
    }
}

/** An immutable snapshot of one call on this device, for the UI and notifications. */
data class CallUi(
    val ringid: String,
    val incoming: Boolean,
    val phase: CallPhase,
    val call: Call?,
    val peer: Account,
    /** Everyone else on or invited to the call, peer first. */
    val others: List<Account>,
    /** People already on the call when it rings here ("WITH ALICE, BOB"). */
    val alreadyOn: List<Account>,
    val invitationId: String?,
    val silenced: Boolean,
    val muted: Boolean,
    val speaking: Set<String>,
    val answeredAt: Instant?,
    val route: AudioRoute?,
    val routes: List<AudioRoute>,
    val working: Boolean,
    val notice: String?,
    val endedText: String?,
    /**
     * The call went on here before this device agreed to the recording notice: the microphone is
     * held (off, unpublished) and the notice shows on the call screen until it is answered.
     * [muted] stays the person's own mute, which applies once the microphone is released.
     */
    val waitsForNotice: Boolean = false,
    /** It rings, or was placed, as a video call. */
    val video: Boolean = false,
    /** The person wants their camera on. It runs ([selfCamera]) while Ring is in front and may use it. */
    val cameraOn: Boolean = false,
    /** The camera can be turned on or off: another carbon is on the call or ringing. */
    val canUseCamera: Boolean = false,
    /** The camera is wanted and Ring has yet to ask for access to it. */
    val asksForCamera: Boolean = false,
    val cameraTrouble: CameraTrouble? = null,
    /** The screen can be shared in place of the camera: this server takes it and someone can see it. */
    val canShare: Boolean = false,
    val sharing: Sharing = Sharing.Off,
    /** The screen could not be shared just now. */
    val shareFailed: Boolean = false,
    /** This device's own camera, while it is running. */
    val selfCamera: OwnCamera? = null,
    /** Who else has a camera on or shares a screen, by account uuid; the track is null until its video arrives. */
    val cameras: Map<String, Shown> = emptyMap(),
    /** A silicon is on the call: it hears it and does not see it. */
    val siliconListens: Boolean = false,
    /** ...and can see this device's camera or screen. */
    val siliconsSee: Boolean = false,
    /** The call can be offered to another of this person's devices. */
    val canMove: Boolean = false,
    val move: CallMove? = null,
) {
    /** Someone's camera is on: the call shows as a video call. */
    val showsVideo: Boolean get() = selfCamera != null || cameras.isNotEmpty()
    val live: Boolean get() = phase != CallPhase.Ended
    val joined: Boolean get() = phase in setOf(CallPhase.Calling, CallPhase.Ringing, CallPhase.Connecting, CallPhase.Active, CallPhase.Voicemail)
}
