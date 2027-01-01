package com.teamofsilicons.ring.call

import android.content.Context
import android.content.Intent
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.ParcelUuid
import android.util.Log
import androidx.core.telecom.CallEndpointCompat
import com.teamofsilicons.ring.data.MediaGrant
import io.livekit.android.AudioOptions
import io.livekit.android.AudioType
import io.livekit.android.LiveKit
import io.livekit.android.LiveKitOverrides
import io.livekit.android.RoomOptions
import io.livekit.android.audio.NoAudioHandler
import io.livekit.android.events.DisconnectReason
import io.livekit.android.events.RoomEvent
import io.livekit.android.events.collect
import io.livekit.android.renderer.TextureViewRenderer
import io.livekit.android.room.Room
import io.livekit.android.room.participant.AudioTrackPublishDefaults
import io.livekit.android.room.participant.VideoTrackPublishDefaults
import io.livekit.android.room.participant.VideoTrackPublishOptions
import io.livekit.android.room.track.CameraPosition
import io.livekit.android.room.track.LocalAudioTrackOptions
import io.livekit.android.room.track.LocalScreencastVideoTrack
import io.livekit.android.room.track.LocalVideoTrack
import io.livekit.android.room.track.LocalVideoTrackOptions
import io.livekit.android.room.track.Track
import io.livekit.android.room.track.VideoCodec
import io.livekit.android.room.track.VideoPreset169
import io.livekit.android.room.track.VideoTrack
import io.livekit.android.util.flow
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import java.util.UUID

/** What someone else shows: their camera, or their [screen] while they share it. */
data class Shown(val track: VideoTrack?, val screen: Boolean = false)

/** This device's camera while it is on; [mirrored] for the front camera, on this screen only. */
data class OwnCamera(val track: LocalVideoTrack, val mirrored: Boolean)

/**
 * One device's audio and video in a call: a LiveKit room with a single published microphone track
 * and at most one picture (the camera or the screen), that subscribes to everyone else. Telecom owns audio routing, so LiveKit's own audio handler is off;
 * [ownAudioMode] covers devices where the call could not be registered with Telecom, and then
 * this class also switches routes itself ([routes], [route], [selectRoute]).
 */
class CallMedia(
    private val context: Context,
    private val scope: CoroutineScope,
    private val onLost: (DisconnectReason) -> Unit,
) {
    enum class Status { Idle, Connecting, Connected, Reconnecting, Disconnected }

    private val _status = MutableStateFlow(Status.Idle)
    val status: StateFlow<Status> = _status.asStateFlow()

    /** LiveKit identities that are speaking right now (including this device's own). */
    private val _speakers = MutableStateFlow<Set<String>>(emptySet())
    val speakers: StateFlow<Set<String>> = _speakers.asStateFlow()

    /**
     * Everyone else whose camera is on or who shares a screen, by LiveKit identity: it is published
     * and not muted. The track is null until its video reaches this device.
     */
    private val _cameras = MutableStateFlow<Map<String, Shown>>(emptyMap())
    val cameras: StateFlow<Map<String, Shown>> = _cameras.asStateFlow()

    /** This device's own camera while it is on. */
    private val _ownCamera = MutableStateFlow<OwnCamera?>(null)
    val ownCamera: StateFlow<OwnCamera?> = _ownCamera.asStateFlow()

    /** This device's screen is going out to the others. */
    private val _sharing = MutableStateFlow(false)
    val sharing: StateFlow<Boolean> = _sharing.asStateFlow()

    var identity: String? = null
        private set

    private var room: Room? = null
    private var events: Job? = null
    private var standbyRoom: Room? = null
    private var standbyIdentity: String? = null
    private var standbyEvents: Job? = null
    private var standbyUnlocked: CompletableDeferred<Boolean>? = null
    private var standbyConnect: Job? = null
    private var closing = false
    private var muted = false
    /**
     * No microphone until this device agrees to the recording notice (a call answered from Telecom
     * or the notification before it did): nothing is started or published, pre-roll included, so
     * nothing this person says reaches the room. [releaseMicrophone] lifts it.
     */
    private var micHeld = false
    /** The microphone was not published because it was held; [releaseMicrophone] publishes it. */
    private var micWaiting = false
    /** A muted microphone is on its way to the room; a mute change waits until it is there. */
    private var publishingMuted = false
    private var preroll: Preroll? = null
    /** What [setCamera] was last asked for; one change runs at a time and the newest wins. */
    private var cameraOn = false
    private val cameraTurn = Mutex()
    /** This device's screen while it is shared. Changes in [cameraTurn] too, for a person shows one picture. */
    @Volatile
    private var screen: LocalScreencastVideoTrack? = null
    private var screenShape: ScreenShape? = null
    /** Follows which camera (front or back) the published track shows. */
    private var cameraFacing: Job? = null
    private var focus: AudioFocusRequest? = null
    private val localRoutes = LocalRoutes(context.getSystemService(AudioManager::class.java))

    /** True when this call set the audio mode itself because Telecom does not hold it. */
    val ownsAudio: Boolean get() = focus != null

    /** Routes this call can play through while it [ownsAudio]; Telecom reports them otherwise. */
    val routes: StateFlow<List<CallEndpointCompat>> = localRoutes.endpoints.asStateFlow()

    /** The route the call plays through while it [ownsAudio]. */
    val route: StateFlow<CallEndpointCompat?> = localRoutes.current.asStateFlow()

    /**
     * Pre-connects to LiveKit while a call rings, hidden and unable to hear or speak until
     * `accept` unlocks permissions. Audio focus and the microphone stay untouched while ringing.
     */
    suspend fun prepareStandby(grant: MediaGrant) {
        if (standbyRoom != null && standbyIdentity == grant.identity) return
        dropStandby()
        val room = createRoom()
        val unlocked = CompletableDeferred<Boolean>()
        standbyRoom = room
        standbyIdentity = grant.identity
        standbyUnlocked = unlocked
        standbyEvents = scope.launch {
            room.events.collect { event ->
                when (event) {
                    is RoomEvent.ParticipantPermissionsChanged ->
                        if (event.participant == room.localParticipant && event.newPermissions?.canPublish == true) {
                            unlocked.complete(true)
                        }
                    is RoomEvent.Disconnected -> unlocked.complete(false)
                    else -> Unit
                }
            }
        }
        val connectJob = scope.launch {
            try {
                room.connect(grant.url, grant.token)
                if (room.localParticipant.permissions?.canPublish == true) unlocked.complete(true)
            } catch (e: Exception) {
                Log.d(TAG, "Standby connect skipped: ${e.message}")
                if (standbyRoom === room) dropStandby()
            }
        }
        standbyConnect = connectJob
    }

    fun dropStandby() {
        standbyConnect?.cancel()
        standbyConnect = null
        standbyEvents?.cancel()
        standbyEvents = null
        standbyUnlocked?.complete(false)
        standbyUnlocked = null
        standbyIdentity = null
        standbyRoom?.let {
            runCatching { it.disconnect() }
            runCatching { it.release() }
        }
        standbyRoom = null
    }

    private fun createRoom(): Room = LiveKit.create(
        appContext = context.applicationContext,
        options = RoomOptions(
            // Only video uses these two: receive each camera at the size it is shown, and
            // send only the sizes someone is watching.
            adaptiveStream = true,
            dynacast = true,
            // The platform's voice processing (hardware echo cancellation and noise
            // suppression where the device has them, WebRTC's otherwise) plus automatic gain.
            audioTrackCaptureDefaults = LocalAudioTrackOptions(
                noiseSuppression = true,
                echoCancellation = true,
                autoGainControl = true,
                highPassFilter = true,
                typingNoiseDetection = true,
            ),
            // Mono Opus at 32 kbps with redundant audio (RED) for loss. DTX stays off: its
            // voice detection clips the start of words, which hurts the transcript and the
            // silicon on the other end more than the bandwidth it saves helps.
            audioTrackPublishDefaults = AudioTrackPublishDefaults(
                audioBitrate = PUBLISH_BITRATE,
                dtx = false,
                red = true,
            ),
            videoTrackCaptureDefaults = LocalVideoTrackOptions(
                position = CameraPosition.FRONT,
                captureParams = VideoPreset169.H720.capture,
            ),
            // VP8: every Ring client decodes it.
            videoTrackPublishDefaults = VideoTrackPublishDefaults(
                videoEncoding = VideoPreset169.H720.encoding,
                simulcast = true,
                videoCodec = VideoCodec.VP8.codecName,
            ),
        ),
        overrides = LiveKitOverrides(
            audioOptions = AudioOptions(
                audioOutputType = AudioType.CallAudioType(),
                audioHandler = NoAudioHandler(),
                // Capture full-band mono. WebRTC otherwise takes the device's output rate,
                // which some devices report as 16 kHz (8 kHz on emulators).
                javaAudioDeviceModuleCustomizer = { builder ->
                    builder.setInputSampleRate(CAPTURE_SAMPLE_RATE)
                    builder.setUseStereoInput(false)
                },
            ),
        ),
    )

    private fun observeRoomEvents(room: Room) {
        events = scope.launch {
            room.events.collect { event ->
                when (event) {
                    is RoomEvent.ActiveSpeakersChanged ->
                        _speakers.value = event.speakers.mapNotNull { it.identity?.value }.toSet()
                    is RoomEvent.Reconnecting -> _status.value = Status.Reconnecting
                    is RoomEvent.Reconnected -> {
                        _status.value = Status.Connected
                        refreshCameras(room)
                    }
                    is RoomEvent.TrackPublished, is RoomEvent.TrackUnpublished,
                    is RoomEvent.TrackSubscribed, is RoomEvent.TrackUnsubscribed,
                    is RoomEvent.TrackMuted, is RoomEvent.TrackUnmuted,
                    is RoomEvent.ParticipantDisconnected,
                    -> refreshCameras(room)
                    is RoomEvent.Disconnected -> {
                        _status.value = Status.Disconnected
                        _speakers.value = emptySet()
                        clearCameras()
                        if (!closing && event.reason != DisconnectReason.CLIENT_INITIATED) {
                            Log.i(TAG, "Media disconnected: ${event.reason}")
                            onLost(event.reason)
                        }
                    }
                    else -> Unit
                }
            }
        }
    }

    /**
     * Joins the room in [grant], reusing a warm standby room when unlocked in place. Returns false
     * when the connection failed. [held] keeps the microphone off, unpublished, until
     * [releaseMicrophone].
     */
    suspend fun connect(grant: MediaGrant, startMuted: Boolean, ownAudioMode: Boolean, held: Boolean = false): Boolean {
        val candidate = standbyRoom
        val candidateIdentity = standbyIdentity
        val candidateUnlocked = standbyUnlocked
        val candidateConnect = standbyConnect
        val candidateEvents = standbyEvents
        standbyRoom = null
        standbyIdentity = null
        standbyUnlocked = null
        standbyConnect = null
        standbyEvents = null

        disconnectRoom()
        closing = false
        // Set before waiting: a mute, or the end of the call, meanwhile counts.
        muted = startMuted
        micHeld = held
        micWaiting = false
        identity = grant.identity

        if (candidate != null && candidateIdentity == grant.identity) {
            // A room that is still being joined missed the unlocking, and is never let in with its token.
            val canPublish = candidate.state == Room.State.CONNECTED && (
                candidate.localParticipant.permissions?.canPublish == true ||
                    withTimeoutOrNull(700L) { candidateUnlocked?.await() } == true
                )
            candidateEvents?.cancel()
            if (canPublish && !closing && candidate.state == Room.State.CONNECTED) {
                if (ownAudioMode) takeAudioMode() else releaseAudioMode()
                this.room = candidate
                observeRoomEvents(candidate)
                if (micHeld) {
                    micWaiting = true
                    Log.i(TAG, "The microphone waits for the recording notice")
                } else {
                    publishMicrophone(candidate)
                }
                refreshCameras(candidate)
                _status.value = Status.Connected
                return true
            }
            candidateConnect?.cancel()
            candidateUnlocked?.complete(false)
            runCatching { candidate.disconnect() }
            runCatching { candidate.release() }
        } else if (candidate != null) {
            candidateConnect?.cancel()
            candidateEvents?.cancel()
            candidateUnlocked?.complete(false)
            runCatching { candidate.disconnect() }
            runCatching { candidate.release() }
        }
        // Hung up meanwhile.
        if (closing) return false

        if (ownAudioMode) takeAudioMode() else releaseAudioMode()
        val room = createRoom()
        this.room = room
        _status.value = Status.Connecting
        observeRoomEvents(room)
        return try {
            // The microphone starts now rather than once the room is joined: what it hears meanwhile
            // (often the first words after answering) is the pre-roll, which ring-media puts in
            // front of the published track. A held microphone has no pre-roll.
            val prerollTo = grant.prerollTo?.takeIf { !startMuted && !held }
            val preroll = prerollTo?.let { Preroll.start(room, scope) }
            this.preroll = preroll
            room.connect(grant.url, grant.token)
            if (prerollTo != null) preroll?.open(room, prerollTo)
            // Still held for the recording notice: nothing is published until releaseMicrophone. A
            // release while the room joined lands here unheld and publishes as usual.
            if (micHeld) {
                micWaiting = true
                Log.i(TAG, "The microphone waits for the recording notice")
            } else {
                publishMicrophone(room)
            }
            preroll?.published(room)
            refreshCameras(room)
            _status.value = Status.Connected
            true
        } catch (e: Exception) {
            Log.w(TAG, "Could not join the call media", e)
            _status.value = Status.Disconnected
            disconnectRoom()
            false
        }
    }

    /**
     * Publishes the microphone even when muted: voicemail recording and handoff expect a track. A
     * muted one goes out disabled, so nothing is heard before the room knows it is muted. Without microphone access (a call answered from a watch or headset before the permission
     * was granted) the call still plays; the other side just cannot hear this device.
     */
    private suspend fun publishMicrophone(room: Room) {
        try {
            if (muted) {
                val track = room.localParticipant.getOrCreateDefaultAudioTrack()
                track.enabled = false
                publishingMuted = true
                try {
                    room.localParticipant.publishAudioTrack(track)
                } finally {
                    publishingMuted = false
                }
                // The person may have unmuted meanwhile: the room never heard of a mute then.
                if (muted) room.localParticipant.setMicrophoneEnabled(false) else track.enabled = true
            } else {
                room.localParticipant.setMicrophoneEnabled(true)
                if (muted) room.localParticipant.setMicrophoneEnabled(false)
            }
        } catch (e: Exception) {
            Log.w(TAG, "Could not publish the microphone; the call continues without it", e)
        }
    }

    suspend fun setMuted(value: Boolean) {
        muted = value
        // Nothing more is heard once muted, pre-roll included.
        if (value) preroll?.stop()
        // Held for the recording notice: the mute is remembered for when the microphone is
        // released, and nothing starts now (enabling the microphone would publish it).
        if (micHeld || micWaiting || publishingMuted) return
        runCatching { room?.localParticipant?.setMicrophoneEnabled(!value) }
            .onFailure { Log.w(TAG, "Mute change failed", it) }
    }

    /**
     * The person agreed to the recording notice: the microphone starts and is published, muted if
     * they muted the call meanwhile. A room still joining publishes it itself.
     */
    suspend fun releaseMicrophone() {
        micHeld = false
        if (!micWaiting) return
        micWaiting = false
        val room = room ?: return
        publishMicrophone(room)
        Log.i(TAG, "The microphone was released after the recording notice")
    }

    /**
     * Turns this device's camera on or off in the room; false when it could not be turned on. The
     * app needs camera access and has to be in front. On, it takes the place of a shared screen.
     */
    suspend fun setCamera(on: Boolean): Boolean {
        cameraOn = on
        return cameraTurn.withLock {
            val room = room ?: return@withLock !on
            val want = cameraOn
            val ok = try {
                // Closing a camera that is still opening waits for it: not on the main thread.
                withContext(Dispatchers.Default) {
                    if (want) withdrawScreen()
                    room.localParticipant.setCameraEnabled(want)
                } || !want
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.w(TAG, "Could not turn the camera ${if (want) "on" else "off"}", e)
                !want
            }
            if (room === this.room) refreshCameras(room)
            ok
        }
    }

    /** Switches between the front and the back camera. */
    fun flipCamera() {
        scope.launch {
            cameraTurn.withLock {
                val own = _ownCamera.value ?: return@withLock
                val next = if (own.track.options.position == CameraPosition.BACK) CameraPosition.FRONT else CameraPosition.BACK
                // It asks the system for its cameras first, which can take a while.
                withContext(Dispatchers.Default) {
                    runCatching { own.track.switchCamera(position = next) }.onFailure { Log.w(TAG, "Could not switch the camera", it) }
                }
            }
        }
    }

    /**
     * Shares this device's screen, or the one app the person chose, in place of the camera; false
     * when that did not work. [consent] is the system's answer, good for one time, and the call
     * service has to say that it captures the screen by now. It ends with [stopSharing], with the
     * call, or outside Ring: in the system's own controls, or when the phone is locked.
     */
    suspend fun share(consent: Intent): Boolean {
        cameraOn = false
        return cameraTurn.withLock {
            val room = room ?: return@withLock false
            val ok = try {
                withContext(Dispatchers.Default) {
                    withdrawScreen()
                    room.localParticipant.setCameraEnabled(false)
                    val track = room.localParticipant.createScreencastTrack(
                        name = "screen",
                        mediaProjectionPermissionResultData = consent,
                        options = LocalVideoTrackOptions(isScreencast = true, captureParams = SharedScreen.capture(SharedScreen.size(context))),
                        videoProcessor = ScreenPace(),
                        onStop = { ended -> scope.launch { if (screen === ended) stopSharing() } },
                    )
                    screen = track
                    track.startCapture()
                    screenShape = ScreenShape(context, track).also { it.follow() }
                    room.localParticipant.publishVideoTrack(track, VideoTrackPublishOptions(null, SharedScreen.publish))
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Log.w(TAG, "Could not share the screen", e)
                false
            }
            // The call may have ended meanwhile, and the screen with it.
            if (!ok || screen == null || room !== this.room) {
                withContext(Dispatchers.Default) { withdrawScreen() }
                return@withLock false
            }
            refreshCameras(room)
            _sharing.value = true
            true
        }
    }

    /** Takes the screen off the call. */
    suspend fun stopSharing() {
        cameraTurn.withLock { withContext(Dispatchers.Default) { withdrawScreen() } }
    }

    /** Lets go of the screen, in the room and with the system. */
    private fun withdrawScreen() {
        val track = screen ?: return
        screen = null
        _sharing.value = false
        screenShape?.stop()
        screenShape = null
        runCatching { room?.localParticipant?.unpublishTrack(track) }.onFailure { Log.w(TAG, "Could not withdraw the screen", it) }
        // Unpublishing does not reach a track that is not published yet, and keeps what it holds.
        runCatching { track.stop() }
        runCatching { track.dispose() }
    }

    /** Prepares [view] to draw this room's video; false when the room is gone. */
    fun prepare(view: TextureViewRenderer): Boolean {
        val room = room ?: return false
        return runCatching { room.initVideoRenderer(view) }.onFailure { Log.w(TAG, "Could not prepare a video view", it) }.isSuccess
    }

    /** Reads who has a camera on from the room, which is the only place that knows. */
    private fun refreshCameras(room: Room) {
        _cameras.value = buildMap {
            room.remoteParticipants.forEach { (identity, participant) ->
                // The screen of somebody who has their camera on too.
                listOf(Track.Source.SCREEN_SHARE, Track.Source.CAMERA)
                    .firstNotNullOfOrNull { source -> participant.getTrackPublication(source)?.takeIf { !it.muted } }
                    ?.let { put(identity.value, Shown(it.track as? VideoTrack, screen = it.source == Track.Source.SCREEN_SHARE)) }
            }
        }
        val camera = room.localParticipant.getTrackPublication(Track.Source.CAMERA)?.takeIf { !it.muted }
        val track = camera?.track as? LocalVideoTrack
        if (track === _ownCamera.value?.track) return
        cameraFacing?.cancel()
        cameraFacing = null
        _ownCamera.value = track?.let { OwnCamera(it, mirrored = it.options.position != CameraPosition.BACK) }
        if (track != null) {
            cameraFacing = scope.launch {
                track::options.flow.collect { _ownCamera.value = OwnCamera(track, mirrored = it.position != CameraPosition.BACK) }
            }
        }
    }

    private fun clearCameras() {
        cameraFacing?.cancel()
        cameraFacing = null
        _cameras.value = emptyMap()
        _ownCamera.value = null
    }

    /** Plays the call through [endpoint] (one of [routes]); false when that did not work. */
    fun selectRoute(endpoint: CallEndpointCompat): Boolean = ownsAudio && localRoutes.select(endpoint)

    fun disconnect() {
        closing = true
        micHeld = false
        micWaiting = false
        disconnectRoom()
        releaseAudioMode()
        _status.value = Status.Idle
    }

    private fun disconnectRoom() {
        dropStandby()
        preroll?.stop()
        preroll = null
        events?.cancel()
        events = null
        withdrawScreen()
        room?.let {
            runCatching { it.disconnect() }
            runCatching { it.release() }
        }
        room = null
        cameraOn = false
        _speakers.value = emptySet()
        clearCameras()
    }

    private fun takeAudioMode() {
        if (focus != null) return
        val audio = context.getSystemService(AudioManager::class.java)
        val request = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT)
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                    .build(),
            )
            .build()
        audio.requestAudioFocus(request)
        audio.mode = AudioManager.MODE_IN_COMMUNICATION
        focus = request
        localRoutes.start()
    }

    private fun releaseAudioMode() {
        val request = focus ?: return
        localRoutes.stop()
        val audio = context.getSystemService(AudioManager::class.java)
        audio.abandonAudioFocusRequest(request)
        audio.mode = AudioManager.MODE_NORMAL
        focus = null
    }

    private companion object {
        const val TAG = "RingMedia"
        const val CAPTURE_SAMPLE_RATE = 48_000
        const val PUBLISH_BITRATE = 32_000
    }
}

/**
 * Earpiece, loudspeaker and headset routing through AudioManager, for a call Telecom does not
 * hold. Routes are reported as [CallEndpointCompat] so the call screen treats both paths alike.
 * Android 12+ picks any communication device; before that only the loudspeaker can be chosen.
 */
private class LocalRoutes(private val audio: AudioManager) {
    val endpoints = MutableStateFlow<List<CallEndpointCompat>>(emptyList())
    val current = MutableStateFlow<CallEndpointCompat?>(null)

    private val main = Handler(Looper.getMainLooper())
    private val devices = HashMap<ParcelUuid, AudioDeviceInfo>()
    private var started = false
    private var listener: AudioManager.OnCommunicationDeviceChangedListener? = null
    private val deviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>) = refresh()
        override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>) = refresh()
    }

    fun start() {
        if (started) return
        started = true
        if (Build.VERSION.SDK_INT >= 31) {
            val changed = AudioManager.OnCommunicationDeviceChangedListener { refresh() }
            audio.addOnCommunicationDeviceChangedListener({ main.post(it) }, changed)
            listener = changed
        }
        // Also reports the initial devices, which fills the lists.
        audio.registerAudioDeviceCallback(deviceCallback, main)
        refresh()
    }

    fun stop() {
        if (!started) return
        started = false
        audio.unregisterAudioDeviceCallback(deviceCallback)
        if (Build.VERSION.SDK_INT >= 31) {
            listener?.let { audio.removeOnCommunicationDeviceChangedListener(it) }
            listener = null
            audio.clearCommunicationDevice()
        } else {
            @Suppress("DEPRECATION")
            audio.isSpeakerphoneOn = false
        }
        devices.clear()
        endpoints.value = emptyList()
        current.value = null
    }

    fun select(endpoint: CallEndpointCompat): Boolean {
        if (!started) return false
        val ok = if (Build.VERSION.SDK_INT >= 31) {
            val device = devices[endpoint.identifier]
            device != null && audio.setCommunicationDevice(device)
        } else {
            @Suppress("DEPRECATION")
            audio.isSpeakerphoneOn = endpoint.type == CallEndpointCompat.TYPE_SPEAKER
            true
        }
        if (!ok) Log.w(TAG, "Could not route the call to ${endpoint.name}")
        refresh()
        return ok
    }

    private fun refresh() {
        if (!started) return
        if (Build.VERSION.SDK_INT >= 31) {
            devices.clear()
            val list = audio.availableCommunicationDevices.mapNotNull { device ->
                val type = endpointType(device.type) ?: return@mapNotNull null
                val id = ParcelUuid(UUID.nameUUIDFromBytes("${device.type}:${device.id}".toByteArray()))
                devices[id] = device
                CallEndpointCompat(endpointName(type, device), type, id)
            }.distinctBy { it.type to it.name.toString() }
            endpoints.value = list
            val now = audio.communicationDevice
            current.value = list.firstOrNull { devices[it.identifier]?.id == now?.id }
                ?: list.firstOrNull { it.type == now?.type?.let(::endpointType) }
        } else {
            @Suppress("DEPRECATION")
            val speakerOn = audio.isSpeakerphoneOn
            endpoints.value = listOf(EARPIECE, SPEAKER)
            current.value = if (speakerOn) SPEAKER else EARPIECE
        }
    }

    private fun endpointType(deviceType: Int): Int? = when (deviceType) {
        AudioDeviceInfo.TYPE_BUILTIN_EARPIECE -> CallEndpointCompat.TYPE_EARPIECE
        AudioDeviceInfo.TYPE_BUILTIN_SPEAKER -> CallEndpointCompat.TYPE_SPEAKER
        AudioDeviceInfo.TYPE_WIRED_HEADSET, AudioDeviceInfo.TYPE_WIRED_HEADPHONES, AudioDeviceInfo.TYPE_USB_HEADSET ->
            CallEndpointCompat.TYPE_WIRED_HEADSET
        AudioDeviceInfo.TYPE_BLUETOOTH_SCO, AudioDeviceInfo.TYPE_BLE_HEADSET, AudioDeviceInfo.TYPE_HEARING_AID ->
            CallEndpointCompat.TYPE_BLUETOOTH
        else -> null
    }

    private fun endpointName(type: Int, device: AudioDeviceInfo): String = when (type) {
        CallEndpointCompat.TYPE_EARPIECE -> "Phone"
        CallEndpointCompat.TYPE_SPEAKER -> "Speaker"
        CallEndpointCompat.TYPE_WIRED_HEADSET -> "Wired headset"
        else -> device.productName?.toString()?.takeIf { it.isNotBlank() } ?: "Bluetooth"
    }

    private companion object {
        const val TAG = "RingMedia"
        val EARPIECE = CallEndpointCompat("Phone", CallEndpointCompat.TYPE_EARPIECE, ParcelUuid(UUID.nameUUIDFromBytes("earpiece".toByteArray())))
        val SPEAKER = CallEndpointCompat("Speaker", CallEndpointCompat.TYPE_SPEAKER, ParcelUuid(UUID.nameUUIDFromBytes("speaker".toByteArray())))
    }
}
