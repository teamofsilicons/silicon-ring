package com.teamofsilicons.ring.call

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.telecom.DisconnectCause
import android.util.Log
import androidx.core.content.ContextCompat
import androidx.core.telecom.CallEndpointCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ProcessLifecycleOwner
import com.teamofsilicons.ring.data.Account
import com.teamofsilicons.ring.data.ApiException
import com.teamofsilicons.ring.data.Call
import com.teamofsilicons.ring.data.CallState
import com.teamofsilicons.ring.data.Device
import com.teamofsilicons.ring.data.DeviceRef
import com.teamofsilicons.ring.data.HandedOff
import com.teamofsilicons.ring.data.HandoffOffer
import com.teamofsilicons.ring.data.Invitation
import com.teamofsilicons.ring.data.InvitationState
import com.teamofsilicons.ring.data.MediaGrant
import com.teamofsilicons.ring.data.Realtime
import com.teamofsilicons.ring.data.RingApi
import com.teamofsilicons.ring.data.RingEvent
import com.teamofsilicons.ring.data.RingRepository
import com.teamofsilicons.ring.data.RingingStoppedReason
import com.teamofsilicons.ring.data.ServerFeature
import com.teamofsilicons.ring.data.parseInstant
import com.teamofsilicons.ring.ui.call.CallActivity
import io.livekit.android.events.DisconnectReason
import io.livekit.android.renderer.TextureViewRenderer
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.launch
import java.time.Duration
import java.time.Instant

/**
 * Every call on this device: incoming rings, the outgoing or active call, Telecom registration,
 * LiveKit media, the notification service, and moving calls to and from this person's other
 * devices. Runs on the main thread.
 */
class CallController(
    private val context: Context,
    private val api: RingApi,
    private val repo: RingRepository,
    private val realtime: Realtime,
    private val recordingNotice: RecordingNotice,
    private val scope: CoroutineScope,
) {
    private val runtimes = LinkedHashMap<String, Runtime>()
    private val ringer = Ringer(context)
    private val tones = Tones(context)

    private val _calls = MutableStateFlow<List<CallUi>>(emptyList())
    val calls: StateFlow<List<CallUi>> = _calls.asStateFlow()

    private val _primary = MutableStateFlow<CallUi?>(null)
    /** The call the call screen and the service notification show. */
    val primary: StateFlow<CallUi?> = _primary.asStateFlow()

    private val _elsewhere = MutableStateFlow<List<Call>>(emptyList())
    /** Live calls this account is on from another device (handoff candidates). */
    val elsewhere: StateFlow<List<Call>> = _elsewhere.asStateFlow()

    private val _movedAway = MutableStateFlow<String?>(null)
    /** "Moved to Mac" after this device handed a call off; cleared after a few seconds. */
    val movedAway: StateFlow<String?> = _movedAway.asStateFlow()

    private val _offer = MutableStateFlow<OfferedCall?>(null)
    /** A call another of this person's devices asks this one to take. */
    val offer: StateFlow<OfferedCall?> = _offer.asStateFlow()

    // Offers answered here, by call and expiry: the push for one can arrive after its event.
    private val settledOffers = mutableSetOf<Pair<String, Instant>>()
    private var offerExpiry: Job? = null

    /** This device's camera is running in a call. */
    val cameraInUse: Boolean get() = runtimes.values.any { it.cameraRunning }

    /** This device's screen is going out in a call, or about to. */
    val screenInUse: Boolean get() = runtimes.values.any { it.sharing != Sharing.Off }

    // Invitations answered or declined here and calls left here. Late events and reconnects must
    // not ring or rejoin them again.
    private val settledInvitations = mutableSetOf<String>()
    private val leftCalls = mutableSetOf<String>()
    private val missedNotified = mutableSetOf<String>()

    private val me: String? get() = repo.myUuid
    private val myDevice: String? get() = repo.myDeviceId

    init {
        // "Agree and continue", over the call or anywhere else: held microphones start.
        scope.launch { recordingNotice.accepted.collect { if (it) releaseHeldMicrophones() } }
    }

    // Events

    fun onEvent(event: RingEvent) {
        when (event) {
            is RingEvent.Ready -> reconcile()
            is RingEvent.CallIncoming -> onIncoming(event.call, event.invitation)
            is RingEvent.CallUpdated -> onCallUpdated(event.call)
            is RingEvent.CallEnded -> onCallUpdated(event.call)
            is RingEvent.RingingStopped -> onRingingStopped(event.ringid, event.invitationId, event.reason, event.from)
            is RingEvent.Handoff -> onHandoff(event.ringid, event.deviceId, event.device)
            is RingEvent.HandoffOffered -> onOffered(event.call, event.offer)
            is RingEvent.HandoffWithdrawn -> onOfferWithdrawn(event.ringid, event.by)
            is RingEvent.VoicemailReceived -> CallNotifications.voicemail(context, event.voicemail.voicemailId, event.voicemail.from, event.voicemail.transcript)
            is RingEvent.RecordingRestored -> CallNotifications.recordingRestored(context, event.ringid, emptyList())
            else -> Unit
        }
    }

    /** A `call.incoming` push, possibly waking a cold process. */
    fun onIncomingPush(ringid: String, invitationId: String, from: Account, alreadyOn: List<Account>, video: Boolean, expiresAt: Instant?) {
        if (repo.session.value == null) return
        if (expiresAt != null && expiresAt.isBefore(Instant.now())) return
        if (runtimes.containsKey(ringid) || invitationId in settledInvitations) return
        val rt = Runtime(ringid, incoming = true, peer = from).apply {
            this.invitationId = invitationId
            this.alreadyOnFromPush = alreadyOn
            this.video = video
            phase = CallPhase.Incoming
        }
        startIncoming(rt)
        // Fill in the full call (and make sure it is still ringing) once the network is up.
        scope.launch {
            try {
                onCallUpdated(api.call(ringid))
            } catch (e: ApiException) {
                Log.i(TAG, "Could not load pushed call: ${e.code}")
                if (e.status == 404 || e.status == 403) end(rt, DisconnectCause.MISSED, null)
            }
        }
    }

    fun onPushCancelled(ringid: String, invitationId: String?, reason: String) =
        onRingingStopped(ringid, invitationId.orEmpty(), reason, from = null)

    /** Posts the missed-call notification for [ringid] once, whichever signal arrives first. */
    fun notifyMissed(ringid: String, from: Account) {
        if (!missedNotified.add(ringid)) return
        CallNotifications.missed(context, ringid, from)
    }

    /**
     * Debug builds only: rings a local incoming call that has no server behind it, to exercise
     * Telecom, the call service, the CallStyle notification and the lock-screen UI on a device.
     */
    fun simulateIncomingForDebug(from: Account) {
        check(com.teamofsilicons.ring.BuildConfig.DEBUG) { "Debug builds only" }
        val rt = Runtime("ring_debug_${System.currentTimeMillis()}", incoming = true, peer = from).apply {
            invitationId = "inv_debug"
            phase = CallPhase.Incoming
        }
        startIncoming(rt)
    }

    private fun onIncoming(call: Call, invitation: Invitation) {
        val me = me ?: return
        if (invitation.to.uuid != me || !invitation.ringing || invitation.invitationId in settledInvitations) return
        val expires = parseInstant(invitation.expiresAt)
        if (expires != null && expires.isBefore(Instant.now())) return
        val existing = runtimes[call.ringid]
        if (existing != null) {
            existing.call = call
            existing.invitationId = invitation.invitationId
            existing.silenced = existing.silenced || invitation.silenced
            publish()
            return
        }
        if (repo.currentDevice.value?.ringEnabled == false) return
        val rt = Runtime(call.ringid, incoming = true, peer = invitation.from).apply {
            this.call = call
            invitationId = invitation.invitationId
            silenced = invitation.silenced
            phase = CallPhase.Incoming
        }
        startIncoming(rt)
    }

    private fun startIncoming(rt: Runtime) {
        runtimes[rt.ringid] = rt
        rt.telecom = Telecom.manager(context)?.let { manager ->
            TelecomCall(
                scope, manager, rt.peer.label, rt.peer.id, incoming = true, video = rt.video,
                onAnswerRequested = { video -> scope.launch { accept(rt.ringid, camera = video) } },
                onDisconnectRequested = { scope.launch { hangUp(rt.ringid) } },
            ).also { it.start() }
        }
        rt.observeTelecom()
        prepareStandby(rt)
        publish()
        if (isAppVisible()) openCallScreen()
    }

    /** Pre-connects silently while [rt] rings so answering unlocks without a new handshake. */
    private fun prepareStandby(rt: Runtime) {
        if (recordingNotice.needed || runtimes.values.any { it.joinedHere }) return
        val features = repo.meta.value?.features
        if (features != null && "standby" !in features) return
        val job = scope.launch {
            val result = runCatching { api.standby(rt.ringid, rt.invitationId) }.getOrNull() ?: return@launch
            val grant = result.media ?: return@launch
            if (rt.phase != CallPhase.Incoming || rt.accepted || runtimes[rt.ringid] !== rt) return@launch
            val media = rt.media ?: CallMedia(context, scope) { reason -> onMediaLost(rt, reason) }.also { rt.media = it }
            media.prepareStandby(grant)
        }
        rt.jobs += job
    }

    private fun onCallUpdated(call: Call) {
        updateElsewhere(call)
        val me = me ?: return
        // An offer to take the call goes with it, or with this person leaving it.
        if (call.state == CallState.ENDED || call.participant(me)?.joined != true) dismissOffer(call.ringid)
        val rt = runtimes[call.ringid]
        if (rt == null) {
            call.ringingInvitationFor(me)?.let { if (!it.silenced) onIncoming(call, it) }
            return
        }
        rt.call = call
        if (rt.phase == CallPhase.Ended) return publish()

        if (rt.incoming && !rt.accepted) {
            val invitation = call.invitations.firstOrNull { it.invitationId == rt.invitationId } ?: call.latestInvitationFor(me)
            when {
                // This device's own accept, reported before its response arrived: accept() finishes
                // it (and ends the call itself if another device won the race).
                invitation != null && invitation.state == InvitationState.ACCEPTED && rt.phase == CallPhase.Connecting -> {}
                invitation != null && !invitation.ringing -> {
                    val (cause, text) = endingFor(invitation.state)
                    end(rt, cause, text)
                    if (invitation.state == InvitationState.MISSED || invitation.state == InvitationState.CANCELLED) {
                        notifyMissed(call.ringid, rt.peer)
                    }
                }
                call.state == CallState.ENDED -> end(rt, DisconnectCause.MISSED, "MISSED")
                else -> {
                    rt.invitationId = invitation?.invitationId ?: rt.invitationId
                    rt.silenced = rt.silenced || invitation?.silenced == true
                }
            }
            return publish()
        }

        val mine = call.participant(me)
        when (call.state) {
            CallState.ENDED -> end(rt, DisconnectCause.REMOTE, endedText(call))
            CallState.VOICEMAIL -> {
                if (!rt.incoming && rt.phase != CallPhase.Voicemail) {
                    tones.stopRingback()
                    rt.phase = CallPhase.Voicemail
                    rt.notice = voicemailReason(call)
                    // Voicemail takes sound only.
                    rt.cameraOn = false
                    scope.launch { rt.telecom?.setActive() }
                }
            }
            CallState.ACTIVE -> when {
                mine != null && mine.joined && mine.device != null && myDevice != null && mine.device.deviceId != myDevice ->
                    moveAway(rt, mine.device.label)
                mine != null && !mine.joined && rt.phase != CallPhase.Connecting ->
                    if (mine.removed) end(rt, DisconnectCause.REMOTE, "REMOVED FROM THE CALL") else end(rt, DisconnectCause.LOCAL, "CALL ENDED")
                rt.phase == CallPhase.Calling || rt.phase == CallPhase.Ringing -> {
                    tones.stopRingback()
                    tones.connected()
                    rt.phase = CallPhase.Active
                    rt.notice = null
                    scope.launch { rt.telecom?.setActive() }
                }
            }
            CallState.RINGING -> if (!rt.incoming && rt.phase == CallPhase.Calling && rt.media?.status?.value == CallMedia.Status.Connected) {
                rt.phase = CallPhase.Ringing
                tones.startRingback()
            }
        }
        publish()
    }

    private fun onRingingStopped(ringid: String, invitationId: String, reason: String, from: Account?) {
        val missed = reason == RingingStoppedReason.MISSED || reason == RingingStoppedReason.CANCELLED
        val rt = runtimes[ringid]
        if (rt == null) {
            // Not ringing here (ringing off on this device, or the process restarted): the event
            // names the caller, so the missed call can still be noted.
            if (missed && from != null && invitationId !in settledInvitations) notifyMissed(ringid, from)
            return
        }
        if (!rt.incoming || rt.accepted || rt.phase != CallPhase.Incoming) return
        if (reason == RingingStoppedReason.SILENCED) {
            rt.silenced = true
            return publish()
        }
        val (cause, text) = when (reason) {
            RingingStoppedReason.ACCEPTED_ELSEWHERE -> DisconnectCause.ANSWERED_ELSEWHERE to "ANSWERED ON ANOTHER DEVICE"
            RingingStoppedReason.DECLINED -> DisconnectCause.REJECTED to "DECLINED"
            else -> DisconnectCause.MISSED to "MISSED"
        }
        end(rt, cause, text)
        if (missed) notifyMissed(ringid, from ?: rt.peer)
        publish()
    }

    private fun onHandoff(ringid: String, deviceId: String, device: DeviceRef?) {
        // Some device took the call: nobody is asked to any more.
        dismissOffer(ringid)
        val rt = runtimes[ringid]
        if (rt != null && deviceId.isNotEmpty() && deviceId != myDevice && rt.phase != CallPhase.Ended && rt.phase != CallPhase.Incoming) {
            val where = device?.label ?: rt.call?.participants?.firstOrNull { it.device?.deviceId == deviceId }?.device?.label
            moveAway(rt, where)
            publish()
        }
        scope.launch {
            runCatching { api.call(ringid) }.onSuccess { call ->
                // A server that leaves the device out of the event: name it from the fresh call.
                val moved = rt?.takeIf { it.phase == CallPhase.Ended && it.endedText == MOVED_SOMEWHERE }
                val label = call.participant(me.orEmpty())?.device?.takeIf { it.deviceId == deviceId }?.label
                if (moved != null && label != null) {
                    moved.endedText = "MOVED TO ${label.uppercase()}"
                    if (_movedAway.value != null) _movedAway.value = "Moved to $label"
                    publish()
                }
                onCallUpdated(call)
            }
        }
    }

    /** One of this person's devices was asked to take a call that is on another one. */
    private fun onOffered(call: Call, offer: HandoffOffer) {
        updateElsewhere(call)
        // The server only tells of offers that stand, so a clock that is off does not hide one.
        val expiresAt = Instant.now() + offerTime(offer.expiresAt)
        if (offer.to.deviceId == myDevice) {
            val others = call.joined().map { it.account }.filter { it.uuid != me }.ifEmpty { call.others(me.orEmpty()) }
            showOffer(OfferedCall(offer.ringid, others, offer.from, expiresAt), parseInstant(offer.expiresAt) ?: expiresAt)
            return
        }
        // A new offer replaces the one before it.
        dismissOffer(offer.ringid)
        val rt = runtimes[offer.ringid] ?: return
        if (!rt.joinedHere) return
        askingToMove(rt, offer.to.deviceId, offer.to.label ?: "another device", offerTime(offer.expiresAt))
        publish()
    }

    /** A `call.handoff` push: this device was asked to take a call while Ring was away. */
    fun onOfferPush(ringid: String, from: DeviceRef?, people: List<Account>, expiresAt: Instant?) {
        val expires = expiresAt ?: (Instant.now() + OFFER_TIME)
        if (repo.session.value == null || expires.isBefore(Instant.now())) return
        if (runtimes[ringid]?.joinedHere == true) return
        showOffer(OfferedCall(ringid, people, from, expires), expires)
    }

    /** The offer and its push are the same offer when the server gave them the same [stamp]. */
    private fun showOffer(offer: OfferedCall, stamp: Instant) {
        if (offer.ringid to stamp in settledOffers) return
        offerStamp = stamp
        _offer.value = offer
        // The socket says when it is over, also while Ring is in the background.
        realtime.hold(OFFER_HOLD)
        offerExpiry?.cancel()
        offerExpiry = scope.launch {
            delay(Duration.between(Instant.now(), offer.expiresAt).toMillis().coerceAtLeast(0))
            dismissOffer(offer.ringid)
        }
        if (!isAppVisible()) CallNotifications.offered(context, offer)
    }

    private var offerStamp: Instant? = null

    private fun dismissOffer(ringid: String) {
        if (_offer.value?.ringid != ringid) return
        offerStamp?.let { settledOffers += ringid to it }
        offerExpiry?.cancel()
        _offer.value = null
        realtime.release(OFFER_HOLD)
        CallNotifications.cancelOffered(context, ringid)
    }

    private fun onOfferWithdrawn(ringid: String, by: DeviceRef?) {
        dismissOffer(ringid)
        val rt = runtimes[ringid] ?: return
        val asking = rt.move as? CallMove.Asking ?: return
        if (by != null && by.deviceId == myDevice) rt.setMove(null) else rt.moveFailed(asking.device.asSentenceStart() + " didn't take the call")
        publish()
    }

    /** How much longer an offer stands, whatever this device's clock says: at most its full time. */
    private fun offerTime(expiresAt: String?): Duration {
        val left = parseInstant(expiresAt)?.let { Duration.between(Instant.now(), it) } ?: return OFFER_TIME
        return if (left.isNegative || left > OFFER_TIME) OFFER_TIME else left
    }

    /** Brings local state in line with the server after (re)connecting. */
    fun reconcile() {
        if (me == null) return
        scope.launch { reconcileNow() }
    }

    /** The app came to the foreground: reconcile, and let a live call keep the microphone. */
    fun onAppForeground() {
        reconcile()
        // The app shows an offered call itself.
        _offer.value?.let { CallNotifications.cancelOffered(context, it.ringid) }
        // Camera access may have been given in Settings meanwhile.
        if (cameraGranted()) runtimes.values.forEach { if (it.cameraTrouble == CameraTrouble.Denied) it.cameraTrouble = null }
        // A call rejoined while Ring was in the background could not claim the microphone
        // foreground-service type; now that Ring is visible it can.
        if (runtimes.values.any { it.joinedHere }) CallService.refresh(context)
    }

    /** Ring is no longer on screen: a call offered to this device shows as a notification. */
    fun onAppBackground() {
        _offer.value?.let { CallNotifications.offered(context, it) }
    }

    /**
     * Ring came to the front, or left it: the camera pauses while it is not there and comes back
     * on after, and the sound goes on. Android can take 10 s to stop a screen the person has left,
     * which is too long to keep filming, so this does not wait for [onAppBackground].
     */
    fun onAppFrontChanged() = publish()

    /**
     * The call service was restarted by the system after Ring's process died (a crash, or the
     * system reclaiming memory). If the server says this device still carries a call, rejoin it
     * within the server's 30 s grace; otherwise let the service stop.
     */
    fun resumeAfterRestart() {
        if (recovering || me == null) return
        recovering = true
        scope.launch {
            try {
                // The network can take a moment to come back with the process.
                for (attempt in 0 until 5) {
                    if (reconcileNow()) break
                    delay(2_000L * (attempt + 1))
                }
            } finally {
                recovering = false
                publish()
            }
        }
    }

    /** Returns false when the server could not be reached, so a caller may retry. */
    private suspend fun reconcileNow(): Boolean {
        val me = me ?: return true
        val live = try {
            api.calls(states = "${CallState.RINGING},${CallState.ACTIVE},${CallState.VOICEMAIL}", limit = 50).items
        } catch (e: ApiException) {
            Log.i(TAG, "Reconcile failed: ${e.code}")
            return !e.isNetwork && !e.retryable
        }
        val seen = live.map { it.ringid }.toSet()
        _elsewhere.value = emptyList()
        for (call in live) {
            val invitation = call.ringingInvitationFor(me)
            when {
                invitation != null && runtimes[call.ringid] == null -> onIncoming(call, invitation)
                runtimes[call.ringid] == null && isMineHere(call) && call.ringid !in leftCalls -> rejoin(call)
                else -> onCallUpdated(call)
            }
        }
        runtimes.values.filter { it.ringid !in seen && it.phase != CallPhase.Ended }.forEach { rt ->
            runCatching { api.call(rt.ringid) }
                .onSuccess { onCallUpdated(it) }
                .onFailure { end(rt, DisconnectCause.MISSED, null) }
        }
        publish()
        return true
    }

    // Actions

    /**
     * Calls [ref], with this device's camera on for a [video] call. Returns an error message, or
     * null once the call is ringing out.
     */
    suspend fun placeCall(ref: String, video: Boolean = false): String? {
        if (runtimes.values.any { it.joinedHere }) return "Hang up your current call first."
        val created = try {
            api.createCall(ref, video)
        } catch (e: ApiException) {
            return when (e.code) {
                "account_not_found" -> "No one uses that id."
                "forbidden" -> e.message
                else -> e.userMessage
            }
        }
        val call = created.call
        val rt = Runtime(call.ringid, incoming = false, peer = created.invitation.to).apply {
            this.call = call
            invitationId = created.invitation.invitationId
            phase = if (call.state == CallState.VOICEMAIL) CallPhase.Voicemail else CallPhase.Calling
            notice = if (call.state == CallState.VOICEMAIL) voicemailReason(call) else null
            this.video = video
            cameraOn = video && call.state != CallState.VOICEMAIL
        }
        runtimes[rt.ringid] = rt
        // The app asks before placing a call (RecordingNotice.before); this only guards a call
        // placed without asking.
        holdForNotice(rt)
        rt.telecom = Telecom.manager(context)?.let { manager ->
            TelecomCall(
                scope, manager, rt.peer.label, rt.peer.id, incoming = false, video = rt.cameraOn,
                onAnswerRequested = {},
                onDisconnectRequested = { scope.launch { hangUp(rt.ringid) } },
            ).also { it.start() }
        }
        rt.observeTelecom()
        publish()
        repo.upsertCall(call)
        val grant = created.media
        if (grant == null) {
            end(rt, DisconnectCause.ERROR, "COULD NOT CONNECT")
            return "Ring did not return call audio."
        }
        scope.launch {
            if (rt.phase == CallPhase.Voicemail) rt.telecom?.setActive()
            if (!connectMedia(rt, grant)) {
                if (rt.phase != CallPhase.Ended) {
                    runCatching { api.leave(rt.ringid) }
                    end(rt, DisconnectCause.ERROR, "COULD NOT CONNECT")
                }
            } else if (rt.phase == CallPhase.Calling) {
                if (rt.call?.state == CallState.ACTIVE) {
                    rt.phase = CallPhase.Active
                    rt.telecom?.setActive()
                } else {
                    rt.phase = CallPhase.Ringing
                    tones.startRingback()
                }
            }
            publish()
        }
        return null
    }

    /** Answers a ring; a video call with this device's camera on, unless [camera] is false. */
    fun accept(ringid: String, camera: Boolean = true) {
        val rt = runtimes[ringid] ?: return
        if (!rt.incoming || rt.accepted || rt.phase != CallPhase.Incoming || rt.working) return
        rt.working = true
        rt.cameraOn = rt.video && camera
        rt.phase = CallPhase.Connecting
        rt.notice = null
        publish()
        scope.launch {
            runtimes.values.filter { it !== rt && it.joinedHere }.forEach { hangUp(it.ringid) }
            val result = try {
                api.accept(ringid, rt.invitationId)
            } catch (e: ApiException) {
                rt.working = false
                when (e.code) {
                    "invitation_not_ringing" -> {
                        rt.invitationId?.let { settledInvitations += it }
                        end(rt, DisconnectCause.ANSWERED_ELSEWHERE, "ANSWERED ELSEWHERE")
                    }
                    "invitation_expired", "call_ended", "not_found" -> {
                        rt.invitationId?.let { settledInvitations += it }
                        end(rt, DisconnectCause.MISSED, "MISSED")
                    }
                    else -> {
                        rt.phase = CallPhase.Incoming
                        rt.cameraOn = false
                        rt.notice = e.userMessage
                    }
                }
                publish()
                return@launch
            }
            rt.accepted = true
            rt.working = false
            rt.invitationId?.let { settledInvitations += it }
            rt.call = result.call
            repo.upsertCall(result.call)
            if (rt.phase == CallPhase.Ended) {
                // Hung up while the answer was in flight.
                runCatching { api.leave(ringid) }
                return@launch publish()
            }
            // Answered from Telecom or the notification before this device agreed to the
            // recording notice: the call connects with the microphone held.
            holdForNotice(rt)
            publish()
            rt.telecom?.answer(video = rt.cameraOn)
            CallService.refresh(context)
            val grant = result.media
            if (grant == null || !connectMedia(rt, grant)) {
                if (rt.phase != CallPhase.Ended) {
                    runCatching { api.leave(ringid) }
                    end(rt, DisconnectCause.ERROR, "COULD NOT CONNECT")
                }
                return@launch publish()
            }
            rt.phase = CallPhase.Active
            tones.connected()
            publish()
        }
    }

    /** Declines a ringing call, with an optional reason (null declines with no reason). */
    fun decline(ringid: String, reason: String?) {
        val rt = runtimes[ringid] ?: return
        if (!rt.incoming || rt.accepted || rt.phase == CallPhase.Ended) return
        rt.invitationId?.let { settledInvitations += it }
        end(rt, DisconnectCause.REJECTED, if (reason.isNullOrBlank()) "DECLINED" else "DECLINED · $reason")
        publish()
        scope.launch {
            runCatching { api.decline(ringid, rt.invitationId, reason?.trim()) }
                .onFailure { Log.i(TAG, "Decline failed: ${(it as? ApiException)?.code}") }
        }
    }

    /** Stops the ringing on every device without declining. */
    fun silence(ringid: String) {
        val rt = runtimes[ringid] ?: return
        if (rt.phase != CallPhase.Incoming) return
        rt.silenced = true
        publish()
        scope.launch { runCatching { api.silence(ringid, rt.invitationId) } }
    }

    fun hangUp(ringid: String) {
        val rt = runtimes[ringid] ?: return
        if (rt.phase == CallPhase.Ended) return
        if (rt.incoming && !rt.accepted) {
            if (rt.phase != CallPhase.Connecting) return decline(ringid, null)
            // Answer in flight: accept() leaves the call when it completes.
            leftCalls += ringid
            end(rt, DisconnectCause.LOCAL, "CALL ENDED")
            return publish()
        }
        end(rt, DisconnectCause.LOCAL, if (rt.phase == CallPhase.Voicemail) "MESSAGE SENT" else "CALL ENDED")
        publish()
        leave(ringid)
    }

    /** Tells the server that this person left. From now on this device does not rejoin the call by itself. */
    private fun leave(ringid: String) {
        leftCalls += ringid
        scope.launch {
            for (attempt in 0 until 3) {
                try {
                    repo.upsertCall(api.leave(ringid).call)
                    return@launch
                } catch (e: ApiException) {
                    if (!e.retryable && !e.isNetwork) return@launch
                    delay(1_000L * (attempt + 1))
                }
            }
        }
    }

    fun setMuted(ringid: String, muted: Boolean) {
        val rt = runtimes[ringid] ?: return
        rt.muted = muted
        publish()
        scope.launch { rt.media?.setMuted(muted) }
        // Held for the recording notice, the microphone stays off whatever the mute says (the mute
        // applies once it is released): an unmute, from a headset or watch, brings the notice forward.
        if (!muted && rt.micHeld && isAppVisible()) openCallScreen()
    }

    /** The camera button. The call screen asks for access to the camera when it is first needed. */
    fun setCamera(ringid: String, on: Boolean) {
        val rt = runtimes[ringid] ?: return
        rt.cameraOn = on && rt.canUseCamera
        rt.cameraTrouble = null
        publish()
    }

    /** The person's answer about camera access. Without it the call goes on without their video. */
    fun onCameraPermission(ringid: String, granted: Boolean) {
        val rt = runtimes[ringid] ?: return
        if (!granted) rt.cameraFailed(CameraTrouble.Denied)
        publish()
    }

    /**
     * Shares this device's screen in place of the camera, as the system's [consent] allows. A person
     * shows one picture at a time; turning the camera on ends the sharing.
     */
    fun shareScreen(ringid: String, consent: Intent) {
        val rt = runtimes[ringid] ?: return
        val media = rt.media
        // The call ended, or everybody who could see it left, while the person chose.
        if (!rt.canShare || rt.sharing != Sharing.Off || media == null) return
        rt.cameraOn = false
        rt.shareFailed = false
        rt.startingToShare = true
        publish()
        // Android gives an app the screen only while its service says that it captures it.
        CallService.refresh(context)
        scope.launch {
            val ok = media.share(consent)
            rt.startingToShare = false
            if (!ok && rt.phase != CallPhase.Ended) return@launch shareFailed(ringid)
            publish()
        }
    }

    fun stopSharing(ringid: String) {
        val media = runtimes[ringid]?.media ?: return
        scope.launch { media.stopSharing() }
    }

    /** The screen could not be shared; the call goes on and its screen says so for a while. */
    fun shareFailed(ringid: String) {
        val rt = runtimes[ringid] ?: return
        rt.shareFailed = true
        publish()
        CallService.refresh(context)
        scope.launch {
            delay(TROUBLE_MS)
            rt.shareFailed = false
            publish()
        }
    }

    fun flipCamera(ringid: String) {
        runtimes[ringid]?.media?.flipCamera()
    }

    /** Prepares [view] to draw the video of a call; false when its media is gone. */
    fun prepareVideo(ringid: String, view: TextureViewRenderer): Boolean = runtimes[ringid]?.media?.prepare(view) == true

    fun showNotice(ringid: String, text: String) {
        val rt = runtimes[ringid] ?: return
        rt.notice = text
        publish()
    }

    /**
     * Plays the call through [route]: through Telecom when it holds the call, otherwise through
     * AudioManager. The call screen follows the route Telecom or AudioManager then reports.
     */
    fun setRoute(ringid: String, route: AudioRoute) {
        val rt = runtimes[ringid] ?: return
        rt.routeChosen = true
        scope.launch {
            if (!switchRoute(rt, route)) routeFailed(rt, route)
        }
    }

    private suspend fun switchRoute(rt: Runtime, route: AudioRoute): Boolean {
        val media = rt.media
        if (media != null && media.ownsAudio) return media.selectRoute(route.endpoint).also { publish() }
        return rt.telecom?.requestEndpoint(route.endpoint) == true
    }

    /**
     * Video is watched at arm's length: the sound moves from the earpiece to the loudspeaker,
     * unless a headset is connected or the person chose a route on this call.
     */
    private fun routeForVideo(rt: Runtime) {
        if (!rt.joinedHere || rt.routeChosen || rt.speakerTriedIn == rt.phase) return
        if (!rt.cameraOn && rt.sharing == Sharing.Off && rt.media?.cameras?.value.isNullOrEmpty()) return
        if (rt.route?.type != CallEndpointCompat.TYPE_EARPIECE) return
        val routes = rt.routes
        if (routes.any { it.type == CallEndpointCompat.TYPE_BLUETOOTH || it.type == CallEndpointCompat.TYPE_WIRED_HEADSET }) return
        val speaker = routes.firstOrNull { it.type == CallEndpointCompat.TYPE_SPEAKER } ?: return
        // One try in each phase: Telecom can refuse a route before the call is up.
        rt.speakerTriedIn = rt.phase
        scope.launch {
            if (switchRoute(rt, speaker)) {
                delay(1_000)
                rt.speakerTriedIn = null
            }
        }
    }

    /**
     * Runs the camera when the person wants it, Ring may use it and is in front, and pauses it
     * otherwise. Everyone on the call sees a paused camera as off.
     */
    private fun syncCamera(rt: Runtime) {
        val media = rt.media ?: return
        if (media.status.value != CallMedia.Status.Connected) return
        val run = rt.cameraOn && rt.takesVideo && !rt.micHeld && isAppInFront() && cameraGranted()
        if (run == rt.cameraRunning) return
        rt.cameraRunning = run
        // The call service takes the camera type while the camera runs. Only with Ring in front:
        // from the background a change of types could be refused, and nothing needs it there.
        if (isAppInFront()) CallService.refresh(context)
        scope.launch {
            if (!media.setCamera(run) && rt.cameraRunning && rt.phase != CallPhase.Ended) rt.cameraFailed(CameraTrouble.Failed)
            publish()
        }
    }

    private fun cameraGranted(): Boolean =
        ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

    /** Says for a moment that [route] could not be used, instead of the button doing nothing. */
    private fun routeFailed(rt: Runtime, route: AudioRoute) {
        Log.w(TAG, "Could not switch the call to ${route.name} (type ${route.type})")
        if (rt.phase == CallPhase.Ended || rt.rejoining) return
        val text = "COULD NOT SWITCH TO ${route.name.uppercase()}"
        rt.notice = text
        publish()
        scope.launch {
            delay(3_000)
            if (rt.notice == text) {
                rt.notice = null
                publish()
            }
        }
    }

    /** Invites [ref] into the call. Returns an error message or null. */
    suspend fun invite(ringid: String, ref: String): String? {
        val rt = runtimes[ringid] ?: return "The call has ended."
        return try {
            val result = api.invite(ringid, ref)
            rt.call = result.call
            repo.upsertCall(result.call)
            publish()
            null
        } catch (e: ApiException) {
            if (e.code == "account_not_found") "No one uses that id." else e.userMessage
        }
    }

    /** Takes [who] off the call, or stops it ringing for them. Returns an error message or null. */
    suspend fun remove(ringid: String, who: Account): String? {
        val rt = runtimes[ringid] ?: return "The call has ended."
        return try {
            val call = api.remove(ringid, who.uuid).call
            rt.call = call
            repo.upsertCall(call)
            publish()
            null
        } catch (e: ApiException) {
            e.userMessage
        }
    }

    /**
     * Whether [call] goes on without this person and they can come onto it: they missed it, declined
     * it or left. While it still rings here, answering is how to.
     */
    fun canJoin(call: Call): Boolean {
        val me = me ?: return false
        return repo.meta.value?.has(ServerFeature.JOIN) == true && call.canJoin(me) && !isHere(call.ringid)
    }

    /**
     * Comes onto a call that goes on without this person. Returns an error message or null. It
     * carries on when whoever asked goes away: the Join button does as soon as the server says that
     * this person is on the call, which can be before its answer to this.
     */
    suspend fun join(ringid: String): String? = scope.async { joinNow(ringid) }.await()

    private suspend fun joinNow(ringid: String): String? {
        if (runtimes[ringid]?.joinedHere == true) return null
        if (runtimes.values.any { it.joinedHere }) return "You're already on a call. Hang up first."
        // Reconciling meanwhile would find the call on this device already, and rejoin it.
        rejoinsInFlight += ringid
        val result = try {
            api.join(ringid)
        } catch (e: ApiException) {
            // Over by now, or not for this person any more: the list should say so too.
            scope.launch { runCatching { api.call(ringid) }.onSuccess { repo.upsertCall(it) } }
            return e.userMessage
        } finally {
            rejoinsInFlight -= ringid
        }
        // Left before, perhaps: from now on a restart picks it up again.
        leftCalls -= ringid
        repo.upsertCall(result.call)
        startJoined(result.call, result.media, handoff = null)
        return null
    }

    /**
     * Moves a call that is live on another of this account's devices to this one, whether this
     * device was asked to take it or not. It goes on here as it was there: muted, with the camera on.
     */
    suspend fun switchHere(ringid: String): String? {
        if (runtimes[ringid]?.joinedHere == true) return null
        if (runtimes.values.any { it.joinedHere }) return "Hang up your current call first."
        // Reconciling meanwhile would find the call on this device already and rejoin it, without
        // knowing how it was on the other one.
        rejoinsInFlight += ringid
        val result = try {
            api.media(ringid)
        } catch (e: ApiException) {
            if (e.code == "call_ended" || e.code == "not_found") dismissOffer(ringid)
            return e.userMessage
        } finally {
            rejoinsInFlight -= ringid
        }
        dismissOffer(ringid)
        CallNotifications.cancelOffered(context, ringid)
        _elsewhere.value = _elsewhere.value.filterNot { it.ringid == ringid }
        startJoined(result.call, result.media, result.handoff)
        return null
    }

    /** "Not now" on a call this device was asked to take. */
    fun refuseOffer(ringid: String): Job {
        dismissOffer(ringid)
        CallNotifications.cancelOffered(context, ringid)
        return scope.launch {
            runCatching { api.withdrawHandoff(ringid) }
                .onFailure { Log.i(TAG, "Refusing a call failed: ${(it as? ApiException)?.code}") }
        }
    }

    /** True when this device carries or rings [ringid]. */
    fun isHere(ringid: String): Boolean = runtimes[ringid]?.let { it.phase != CallPhase.Ended } == true

    /**
     * Whether this device was asked to take [ringid] and still is. Ring may just have been opened
     * for it, so this waits for the socket, which tells of a standing offer right after it connects.
     */
    suspend fun isOffered(ringid: String): Boolean {
        var connected = 0
        repeat(80) {
            if (_offer.value?.ringid == ringid) return true
            if (realtime.status.value == Realtime.Status.Connected && ++connected > 10) return false
            delay(100)
        }
        return false
    }

    /** This person's other devices, which could take a call from this one. */
    suspend fun otherDevices(): List<Device> =
        api.devices().filter { it.deviceId != myDevice && it.platform != "cli" }.sortedByDescending { it.online }

    /** Asks [device] to take the call. The call stays here until it does. */
    fun moveTo(ringid: String, device: Device) {
        val rt = runtimes[ringid] ?: return
        if (!rt.joinedHere) return
        askingToMove(rt, device.deviceId, device.label, OFFER_TIME)
        rt.offering = true
        publish()
        scope.launch {
            try {
                val offer = api.offerHandoff(ringid, device.deviceId).offer
                when {
                    // Cancelled before the server had it.
                    rt.move == null -> runCatching { api.withdrawHandoff(ringid) }
                    rt.move is CallMove.Asking && rt.moveTo == device.deviceId ->
                        askingToMove(rt, device.deviceId, offer.to.label ?: device.label, offerTime(offer.expiresAt))
                }
            } catch (e: ApiException) {
                if (rt.moveTo == device.deviceId && rt.move is CallMove.Asking) {
                    rt.moveFailed(
                        if (e.code == "device_offline") "${device.label.asSentenceStart()} isn't connected to Ring. Open the app there and try again."
                        else e.userMessage,
                    )
                }
            }
            rt.offering = false
            publish()
        }
    }

    /** "Cancel" while another device is asked to take the call. */
    fun cancelMove(ringid: String) {
        val rt = runtimes[ringid] ?: return
        if (rt.move !is CallMove.Asking) return
        rt.setMove(null)
        publish()
        // An offer still on its way is taken back once the server has it.
        if (!rt.offering) scope.launch { runCatching { api.withdrawHandoff(ringid) } }
    }

    private fun askingToMove(rt: Runtime, deviceId: String, label: String, time: Duration) {
        rt.moveTo = deviceId
        rt.setMove(CallMove.Asking(label), clearAfter = null)
        rt.moveTimer = scope.launch {
            delay(time.toMillis())
            rt.moveFailed(label.asSentenceStart() + " didn't take the call")
            publish()
        }
    }

    /** A device label can be a platform word ("the web"): it starts a sentence with a capital. */
    private fun String.asSentenceStart() = replaceFirstChar { it.uppercase() }

    private val rejoinsInFlight = mutableSetOf<String>()

    // True while the call service, restarted after a process death, waits for resumeAfterRestart.
    private var recovering = false

    /**
     * Picks up a call the server says this device carries but this process has no state for: the
     * app was restarted or crashed mid-call. Same path as a handoff (`POST /media`), and it has to
     * land within the server's 30 s grace, so network failures are retried briefly.
     */
    private suspend fun rejoin(call: Call) {
        if (runtimes.values.any { it.joinedHere }) return
        if (!rejoinsInFlight.add(call.ringid)) return
        try {
            for (attempt in 0 until 4) {
                try {
                    val result = api.media(call.ringid)
                    if (runtimes[call.ringid] == null && call.ringid !in leftCalls) {
                        Log.i(TAG, "Rejoining a call this device carried before the app restarted")
                        startJoined(result.call, result.media, result.handoff)
                    }
                    return
                } catch (e: ApiException) {
                    Log.i(TAG, "Rejoin failed: ${e.code}")
                    if (!e.isNetwork && !e.retryable) return
                    delay(1_500L * (attempt + 1))
                }
            }
        } finally {
            rejoinsInFlight -= call.ringid
        }
    }

    /** Connects this device to a call this person is on by now; [handoff] is how it was on the device it came from. */
    private fun startJoined(call: Call, grant: MediaGrant?, handoff: HandedOff?) {
        val me = me ?: return
        if (runtimes[call.ringid]?.joinedHere == true) return
        val peer = call.others(me).firstOrNull() ?: call.createdBy
        val rt = Runtime(call.ringid, incoming = !call.isOutgoing, peer = peer).apply {
            this.call = call
            accepted = true
            phase = when {
                call.state == CallState.VOICEMAIL -> CallPhase.Voicemail
                // Still ringing at the other end: it goes on ringing out from here.
                call.state == CallState.RINGING && call.isOutgoing -> CallPhase.Calling
                else -> CallPhase.Connecting
            }
            muted = handoff?.muted == true
            cameraOn = handoff?.camera == true && phase != CallPhase.Voicemail
        }
        runtimes[rt.ringid] = rt
        // Rejoining, after a restart, a call this device carried before it agreed.
        holdForNotice(rt)
        rt.telecom = Telecom.manager(context)?.let { manager ->
            TelecomCall(
                scope, manager, peer.label, peer.id, incoming = false, video = rt.cameraOn,
                onAnswerRequested = {},
                onDisconnectRequested = { scope.launch { hangUp(rt.ringid) } },
            ).also { it.start() }
        }
        rt.observeTelecom()
        publish()
        // Claims the microphone service type when the call service was already running (it was
        // restarted after a process death and holds a placeholder notification).
        CallService.refresh(context)
        if (isAppVisible()) openCallScreen()
        scope.launch {
            if (rt.phase != CallPhase.Calling) rt.telecom?.setActive()
            if (grant == null || !connectMedia(rt, grant)) {
                if (rt.phase != CallPhase.Ended) end(rt, DisconnectCause.ERROR, "COULD NOT CONNECT")
            } else {
                if (rt.phase == CallPhase.Connecting) rt.phase = CallPhase.Active
            }
            publish()
        }
    }

    // Internals

    private suspend fun connectMedia(rt: Runtime, grant: MediaGrant): Boolean {
        if (rt.phase == CallPhase.Ended) return false
        val media = rt.media ?: CallMedia(context, scope) { reason -> onMediaLost(rt, reason) }.also { rt.media = it }
        rt.observeMedia()
        // A new room starts with no camera in it.
        rt.cameraRunning = false
        rt.siliconsSee = grant.siliconVideo
        val ownAudio = rt.telecom == null || !rt.telecom!!.awaitReady()
        val connected = media.connect(grant, rt.muted, ownAudio, held = rt.micHeld)
        // The call may have been hung up while the room was connecting.
        if (rt.phase == CallPhase.Ended) {
            media.disconnect()
            return false
        }
        return connected
    }

    /**
     * A call goes on here before this device agreed to the recording notice (answered from Telecom
     * or the notification, or rejoined after a restart): it joins with the microphone held, so
     * none of this person's audio reaches the room, the recording, the transcription or a
     * representative, and the notice shows on its call screen. "Agree and continue" releases the
     * microphone ([releaseHeldMicrophones]); "Not now" ends the call.
     */
    private fun holdForNotice(rt: Runtime) {
        if (!recordingNotice.needed) return
        rt.micHeld = true
        recordingNotice.showOverCall()
    }

    /** This device agreed to the recording notice: held microphones start, with the person's own mute. */
    private fun releaseHeldMicrophones() {
        val held = runtimes.values.filter { it.micHeld }
        if (held.isEmpty()) return
        held.forEach { rt ->
            rt.micHeld = false
            scope.launch { rt.media?.releaseMicrophone() }
        }
        publish()
    }

    /** The room dropped us: rejoin within the server's 30 s grace unless the call moved or ended. */
    private fun onMediaLost(rt: Runtime, reason: DisconnectReason) {
        if (rt.phase == CallPhase.Ended || rt.rejoining) return
        if (reason == DisconnectReason.PARTICIPANT_REMOVED || reason == DisconnectReason.ROOM_DELETED ||
            reason == DisconnectReason.DUPLICATE_IDENTITY || reason == DisconnectReason.ROOM_CLOSED
        ) {
            scope.launch { runCatching { api.call(rt.ringid) }.onSuccess { onCallUpdated(it) } }
            return
        }
        rt.rejoining = true
        rt.notice = "RECONNECTING"
        publish()
        scope.launch {
            repeat(4) { attempt ->
                if (rt.phase == CallPhase.Ended) return@launch
                delay(1_500L * (attempt + 1))
                try {
                    val result = api.media(rt.ringid)
                    rt.call = result.call
                    if (result.media != null && connectMedia(rt, result.media)) {
                        rt.rejoining = false
                        rt.notice = null
                        publish()
                        return@launch
                    }
                } catch (e: ApiException) {
                    if (!e.isNetwork && !e.retryable) return@launch giveUp(rt)
                }
            }
            giveUp(rt)
        }
    }

    /**
     * This device cannot come back. Unless the call ended or is on another device of this person by now, that is
     * leaving it. LiveKit tells the server who is gone, but not when LiveKit itself is what broke.
     */
    private suspend fun giveUp(rt: Runtime) {
        runCatching { api.call(rt.ringid) }.onSuccess { onCallUpdated(it) }
        rt.rejoining = false
        if (rt.phase != CallPhase.Ended) {
            end(rt, DisconnectCause.ERROR, "CONNECTION LOST")
            leave(rt.ringid)
        }
        publish()
    }

    private var movedAwayClear: Job? = null

    /** The call moved to another of this account's devices; [where] is its name or platform word. */
    private fun moveAway(rt: Runtime, where: String?) {
        val place = where?.takeIf { it.isNotBlank() } ?: "another device"
        end(rt, DisconnectCause.LOCAL, if (where.isNullOrBlank()) MOVED_SOMEWHERE else "MOVED TO ${place.uppercase()}", playTone = false)
        _movedAway.value = "Moved to $place"
        movedAwayClear?.cancel()
        movedAwayClear = scope.launch {
            delay(6_000)
            _movedAway.value = null
        }
    }

    private fun end(rt: Runtime, cause: Int, text: String?, playTone: Boolean = true) {
        if (rt.phase == CallPhase.Ended) return
        val wasConnected = rt.phase == CallPhase.Active || rt.phase == CallPhase.Voicemail
        rt.phase = CallPhase.Ended
        rt.endedText = text
        rt.working = false
        rt.cameraOn = false
        rt.cameraRunning = false
        rt.setMove(null)
        tones.stopRingback()
        rt.media?.disconnect()
        rt.telecom?.disconnect(cause)
        rt.jobs.forEach { it.cancel() }
        if (wasConnected && playTone) tones.ended()
        CallNotifications.cancelIncoming(context, rt.ringid)
        scope.launch {
            delay(if (text == null) 0 else 2_500)
            if (runtimes[rt.ringid] === rt) runtimes.remove(rt.ringid)
            publish()
            scope.launch { runCatching { api.call(rt.ringid) }.onSuccess { repo.upsertCall(it) } }
        }
    }

    private fun updateElsewhere(call: Call) {
        val me = me ?: return
        val mine = call.participant(me)
        val elsewhere = call.state in setOf(CallState.ACTIVE, CallState.VOICEMAIL) &&
            mine != null && mine.joined && mine.device != null && mine.device.deviceId != myDevice &&
            runtimes[call.ringid]?.joinedHere != true
        val rest = _elsewhere.value.filterNot { it.ringid == call.ringid }
        _elsewhere.value = if (elsewhere) rest + call else rest
        // A recording notice waiting to move this call here goes with it (it ended or moved), and so
        // does one waiting to join it.
        if (!elsewhere) recordingNotice.dropIf { it is RecordingNotice.Action.SwitchHere && it.ringid == call.ringid }
        if (!canJoin(call)) recordingNotice.dropIf { it is RecordingNotice.Action.Join && it.ringid == call.ringid }
    }

    private fun isMineHere(call: Call): Boolean {
        val device = myDevice ?: return false
        val mine = call.participant(me ?: return false) ?: return false
        return call.state in setOf(CallState.ACTIVE, CallState.VOICEMAIL) && mine.joined && mine.device?.deviceId == device
    }

    private fun endingFor(state: String): Pair<Int, String> = when (state) {
        InvitationState.ACCEPTED -> DisconnectCause.ANSWERED_ELSEWHERE to "ANSWERED ON ANOTHER DEVICE"
        InvitationState.DECLINED -> DisconnectCause.REJECTED to "DECLINED"
        InvitationState.CANCELLED -> DisconnectCause.MISSED to "CALLER HUNG UP"
        else -> DisconnectCause.MISSED to "MISSED"
    }

    private fun endedText(call: Call): String = when (call.endReason) {
        "declined" -> call.invitations.firstOrNull { it.state == InvitationState.DECLINED }?.reason
            ?.let { "DECLINED · $it" } ?: "DECLINED"
        "missed" -> "NO ANSWER"
        "busy" -> "BUSY"
        "cancelled" -> "CANCELLED"
        "failed" -> "CALL FAILED"
        else -> "CALL ENDED"
    }

    private fun voicemailReason(call: Call): String {
        val invitation = call.invitations.lastOrNull()
        return when (invitation?.state) {
            InvitationState.BUSY -> "BUSY"
            InvitationState.DECLINED -> invitation.reason?.let { "DECLINED · $it" } ?: "DECLINED"
            InvitationState.MISSED -> "NO ANSWER"
            else -> "NO ANSWER"
        }
    }

    private fun isAppVisible(): Boolean =
        ProcessLifecycleOwner.get().lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)

    /** One of Ring's screens is the one in use, not only not stopped yet. */
    private fun isAppInFront(): Boolean =
        ProcessLifecycleOwner.get().lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)

    fun openCallScreen() {
        val intent = Intent(context, CallActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        runCatching { context.startActivity(intent) }
    }

    /** Ends everything locally (sign-out). */
    fun shutdown() {
        runtimes.values.toList().forEach { end(it, DisconnectCause.LOCAL, null, playTone = false) }
        runtimes.clear()
        settledInvitations.clear()
        leftCalls.clear()
        missedNotified.clear()
        _elsewhere.value = emptyList()
        _offer.value?.let { dismissOffer(it.ringid) }
        settledOffers.clear()
        publish()
    }

    private fun publish() {
        runtimes.values.toList().forEach {
            syncCamera(it)
            routeForVideo(it)
            // Everybody who could see the screen has left.
            if (it.sharing == Sharing.On && !it.canUseCamera) stopSharing(it.ringid)
        }
        val snapshots = runtimes.values.map { it.snapshot() }
        _calls.value = snapshots
        val primary = snapshots.firstOrNull { it.joined }
            ?: snapshots.firstOrNull { it.phase == CallPhase.Incoming }
            ?: snapshots.lastOrNull()
        _primary.value = primary

        // The service and its CallStyle notification come first: Telecom and the FCM exemption
        // give only a few seconds, and starting the ringtone can be slow.
        if (snapshots.isEmpty()) {
            // A rejoin after a restart keeps the (restarted) service until it knows the outcome.
            if (!recovering && rejoinsInFlight.isEmpty()) CallService.stop(context)
            if (holdingSocket) realtime.release(HOLD)
            holdingSocket = false
        } else {
            CallService.sync(context, primary)
            if (!holdingSocket) realtime.hold(HOLD)
            holdingSocket = true
        }
        // A second call ringing while on a call gets its own notification, until it becomes the
        // service's call.
        snapshots.filter { it.phase == CallPhase.Incoming && it !== primary }.forEach { CallNotifications.postIncoming(context, it) }
        primary?.takeIf { it.phase == CallPhase.Incoming }?.let { CallNotifications.cancelIncoming(context, it.ringid) }
        // A recording notice waiting to answer a ring goes with it: the caller hung up, another
        // device answered or declined, or it was answered here some other way.
        recordingNotice.dropIf { it is RecordingNotice.Action.Answer && runtimes[it.ringid]?.phase != CallPhase.Incoming }

        val anyJoined = snapshots.any { it.joined }
        val ringingHere = snapshots.filter { it.phase == CallPhase.Incoming && !it.silenced }
        when {
            ringingHere.isEmpty() -> ringer.stop()
            anyJoined -> ringer.callWaiting()
            else -> ringer.ring()
        }
    }

    private var holdingSocket = false

    /** Mutable per-call state; only touched on the main thread. */
    private inner class Runtime(val ringid: String, val incoming: Boolean, var peer: Account) {
        var call: Call? = null
            set(value) {
                field = value
                if (value != null) {
                    val me = me
                    video = video || value.video && phase == CallPhase.Incoming
                    val other = if (incoming) value.invitations.firstOrNull { it.to.uuid == me }?.from ?: value.createdBy
                    else value.invitations.firstOrNull { it.from.uuid == me }?.to
                    if (other != null && other.uuid != me) peer = other
                }
            }
        var phase = CallPhase.Incoming
        var invitationId: String? = null
        /** It rings, or was placed, as a video call. */
        var video = false
        var alreadyOnFromPush: List<Account> = emptyList()
        var accepted = false
        var silenced = false
        var muted = false
        /** The microphone waits for the recording notice ([holdForNotice]). */
        var micHeld = false
        /** The person wants their camera on; [syncCamera] runs it when it can. */
        var cameraOn = false
        var cameraRunning = false
        var cameraTrouble: CameraTrouble? = null
        /** The person chose what to share and it is on its way. */
        var startingToShare = false
        var shareFailed = false
        /** The person chose where the sound plays on this call. */
        var routeChosen = false
        /** The phase [routeForVideo] last asked for the loudspeaker in. */
        var speakerTriedIn: CallPhase? = null
        /** The person asked another device ([moveTo]) to take the call, or what became of that. */
        var move: CallMove? = null
            private set
        var moveTo: String? = null
        var moveTimer: Job? = null
        /** The server does not have the offer yet. */
        var offering = false
        var working = false
        var rejoining = false
        var notice: String? = null
        var endedText: String? = null
        var telecom: TelecomCall? = null
        var media: CallMedia? = null
        val jobs = mutableListOf<Job>()
        private var mediaObserved = false

        val joinedHere: Boolean
            get() = phase in setOf(CallPhase.Calling, CallPhase.Ringing, CallPhase.Connecting, CallPhase.Active, CallPhase.Voicemail)

        /** A phase a camera can be on in: voicemail takes sound only. */
        val takesVideo: Boolean get() = joinedHere && phase != CallPhase.Voicemail

        val sharing: Sharing
            get() = when {
                phase == CallPhase.Ended -> Sharing.Off
                media?.sharing?.value == true -> Sharing.On
                startingToShare -> Sharing.Starting
                else -> Sharing.Off
            }

        val canShare: Boolean
            get() = phase == CallPhase.Active && !micHeld && media?.status?.value == CallMedia.Status.Connected &&
                repo.meta.value?.has(ServerFeature.SCREEN_SHARE) == true && canUseCamera

        /** Silicons on the call see this device's camera or screen. */
        var siliconsSee = false

        /** Someone who can see it is on the call or ringing, and the server carries video. */
        val canUseCamera: Boolean
            get() {
                val me = me
                val call = call
                if (!takesVideo || !(video || call?.video == true || repo.meta.value?.has(ServerFeature.VIDEO) == true)) return false
                call ?: return repo.meta.value?.offersVideo(peer) ?: !peer.isSilicon
                val sees = { account: Account -> account.uuid != me && (!account.isSilicon || siliconsSee) }
                return call.joined().any { sees(it.account) } || call.invitations.any { it.ringing && sees(it.to) }
            }

        /** Where the sound can play and plays: Telecom's answer, or AudioManager's without Telecom. */
        val routes: List<AudioRoute>
            get() = (if (media?.ownsAudio == true) media?.routes?.value else telecom?.endpoints?.value).orEmpty().map { AudioRoute(it) }
        val route: AudioRoute?
            get() = (if (media?.ownsAudio == true) media?.route?.value else telecom?.endpoint?.value)?.let { AudioRoute(it) }

        /** The camera did not come on; the call goes on and its screen says why for a while. */
        fun cameraFailed(trouble: CameraTrouble) {
            cameraOn = false
            cameraRunning = false
            cameraTrouble = trouble
            jobs += scope.launch {
                delay(TROUBLE_MS)
                if (cameraTrouble == trouble) {
                    cameraTrouble = null
                    publish()
                }
            }
        }

        /** Sets [move], which clears itself after [clearAfter] ms. */
        fun setMove(value: CallMove?, clearAfter: Long? = null) {
            moveTimer?.cancel()
            moveTimer = null
            move = value
            if (value == null || clearAfter == null) return
            moveTimer = scope.launch {
                delay(clearAfter)
                move = null
                publish()
            }
        }

        fun moveFailed(text: String) = setMove(CallMove.Failed(text), clearAfter = TROUBLE_MS)

        fun observeTelecom() {
            val telecom = telecom ?: return
            jobs += scope.launch { telecom.endpoints.collect { publish() } }
            jobs += scope.launch { telecom.endpoint.collect { publish() } }
            jobs += scope.launch {
                // Not the state Telecom starts with: a call can move here muted.
                telecom.muted.drop(1).collect { systemMuted ->
                    // A headset or the system mute button changed the mute state.
                    if (systemMuted != muted && joinedHere) setMuted(ringid, systemMuted)
                }
            }
        }

        fun observeMedia() {
            if (mediaObserved) return
            val media = media ?: return
            mediaObserved = true
            jobs += scope.launch { media.speakers.collect { publish() } }
            jobs += scope.launch { media.cameras.collect { publish() } }
            jobs += scope.launch { media.ownCamera.collect { publish() } }
            jobs += scope.launch {
                media.sharing.collect {
                    publish()
                    // From the background the service keeps its type until Ring is in front again.
                    if (isAppInFront()) CallService.refresh(context)
                }
            }
            // Routes the call switches itself when Telecom does not hold it.
            jobs += scope.launch { media.routes.collect { publish() } }
            jobs += scope.launch { media.route.collect { publish() } }
            jobs += scope.launch {
                media.status.collect { status ->
                    // Outgoing calls start their ringback once the room is joined.
                    if (status == CallMedia.Status.Connected && !incoming && phase == CallPhase.Calling && call?.state == CallState.RINGING) {
                        phase = CallPhase.Ringing
                        tones.startRingback()
                    }
                    publish()
                }
            }
        }

        fun snapshot(): CallUi {
            val me = me
            val call = call
            val others = buildList {
                add(peer)
                call?.others(me.orEmpty())?.forEach { if (it.uuid != peer.uuid) add(it) }
            }
            val alreadyOn = call?.joined()?.map { it.account }?.filter { it.uuid != me && it.uuid != peer.uuid }
                ?: alreadyOnFromPush.filter { it.uuid != peer.uuid }
            val speakingUuids = media?.speakers?.value.orEmpty().mapNotNull { identityToUuid(it, call) }.toSet()
            return CallUi(
                ringid = ringid,
                incoming = incoming,
                phase = phase,
                call = call,
                peer = peer,
                others = others,
                alreadyOn = alreadyOn,
                invitationId = invitationId,
                silenced = silenced,
                muted = muted,
                speaking = speakingUuids,
                answeredAt = parseInstant(call?.answeredAt),
                route = route,
                routes = routes,
                working = working,
                notice = notice,
                endedText = endedText,
                waitsForNotice = micHeld,
                video = video,
                cameraOn = cameraOn,
                canUseCamera = canUseCamera,
                asksForCamera = cameraOn && takesVideo && !micHeld && !cameraGranted(),
                cameraTrouble = cameraTrouble,
                canShare = canShare,
                sharing = sharing,
                shareFailed = shareFailed,
                selfCamera = media?.ownCamera?.value,
                // Without this person's own other device, which stays in the room for a moment
                // after the call moved here.
                cameras = buildMap {
                    media?.cameras?.value?.forEach { (identity, shown) ->
                        identityToUuid(identity, call)?.takeIf { it != me }?.let { put(it, shown) }
                    }
                },
                siliconListens = call?.joined()?.any { it.account.isSilicon } == true,
                siliconsSee = siliconsSee,
                canMove = phase == CallPhase.Active && repo.meta.value?.has(ServerFeature.HANDOFF) == true,
                move = move,
            )
        }

        private fun identityToUuid(identity: String, call: Call?): String? {
            if (identity == media?.identity) return me
            call?.participants?.firstOrNull { it.mediaIdentity == identity }?.let { return it.account.uuid }
            val parts = identity.split(':')
            return when (parts.firstOrNull()) {
                "carbon", "rep" -> parts.getOrNull(1)
                else -> null
            }
        }
    }

    private companion object {
        const val TAG = "RingCalls"
        const val HOLD = "call"
        const val OFFER_HOLD = "offer"
        /** How long a device has to take a call it was offered. */
        val OFFER_TIME: Duration = Duration.ofSeconds(60)
        const val TROUBLE_MS = 8_000L
        const val MOVED_SOMEWHERE = "MOVED TO ANOTHER DEVICE"
    }
}
