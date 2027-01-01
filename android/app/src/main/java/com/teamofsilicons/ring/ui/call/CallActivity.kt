package com.teamofsilicons.ring.ui.call

import android.app.KeyguardManager
import android.content.Intent
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.telecom.CallEndpointCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.teamofsilicons.ring.call.CallPhase
import com.teamofsilicons.ring.call.CallUi
import com.teamofsilicons.ring.call.RecordingNotice
import com.teamofsilicons.ring.call.Sharing
import com.teamofsilicons.ring.data.Appearance
import com.teamofsilicons.ring.ring
import com.teamofsilicons.ring.ui.MainActivity
import com.teamofsilicons.ring.ui.rememberCallPermissions
import com.teamofsilicons.ring.ui.theme.RingTheme

/**
 * The incoming, outgoing and in-call screen. It shows over the lock screen and turns the screen
 * on, so a call can be answered and carried on without unlocking.
 */
class CallActivity : ComponentActivity() {

    /**
     * An answer to carry out; [inApp] when it came from the call screen rather than the
     * notification. A video call turns the camera on, unless [camera] is false.
     */
    private class PendingAnswer(val ringid: String, val inApp: Boolean, val camera: Boolean = true)

    private var pendingAnswer by mutableStateOf<PendingAnswer?>(null)
    private var proximity: PowerManager.WakeLock? = null

    /** The system asks what to share, the whole screen or one app, each time. */
    private val screenConsent = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val consent = result.data
        val ringid = ring.calls.primary.value?.ringid
        if (result.resultCode == RESULT_OK && consent != null && ringid != null) ring.calls.shareScreen(ringid, consent)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        showOverLockScreen()
        val dark = SystemBarStyle.dark(android.graphics.Color.TRANSPARENT)
        enableEdgeToEdge(statusBarStyle = dark, navigationBarStyle = dark)
        val graph = ring
        setContent {
            val appearance by graph.prefs.appearance.collectAsStateWithLifecycle()
            val primary by graph.calls.primary.collectAsStateWithLifecycle()
            val notice by graph.recordingNotice.request.collectAsStateWithLifecycle()
            val permissions = rememberCallPermissions()
            val afterNotice = rememberRecordingNotice(graph)

            // The incoming screen is ink in both themes; the others follow the appearance. The
            // status and navigation bar icons have to contrast with whichever is showing.
            val systemDark = isSystemInDarkTheme()
            val darkScreen = primary?.phase == CallPhase.Incoming || when (appearance) {
                Appearance.System -> systemDark
                Appearance.Light -> false
                Appearance.Dark -> true
            }
            LaunchedEffect(darkScreen) {
                val transparent = android.graphics.Color.TRANSPARENT
                val style = if (darkScreen) SystemBarStyle.dark(transparent) else SystemBarStyle.light(transparent, transparent)
                enableEdgeToEdge(statusBarStyle = style, navigationBarStyle = style)
            }

            LaunchedEffect(primary == null) { if (primary == null) finishAndRemoveTask() }
            LaunchedEffect(primary?.phase, primary?.route, primary?.showsVideo, primary?.cameraOn, primary?.sharing) { primary?.let(::updateProximity) ?: releaseProximity() }
            LaunchedEffect(pendingAnswer) {
                val answer = pendingAnswer ?: return@LaunchedEffect
                pendingAnswer = null
                val ringid = answer.ringid
                val accept = {
                    permissions.withMicrophone { granted ->
                        if (granted) {
                            graph.calls.accept(ringid, answer.camera)
                        } else {
                            graph.calls.showNotice(ringid, "Allow the microphone in Settings to answer calls. Calls are recorded and transcribed.")
                        }
                    }
                }
                when {
                    // Answering on the call screen: the recording notice first, until this device agrees.
                    answer.inApp -> afterNotice(RecordingNotice.Action.Answer(ringid), accept)
                    // The notification's Answer before this device agreed: the call goes ahead with
                    // the microphone held and the notice over it; agreeing asks for the microphone.
                    graph.recordingNotice.needed -> graph.calls.accept(ringid, answer.camera)
                    else -> accept()
                }
            }

            // Access to the camera is asked for when it is first needed. The call goes on meanwhile,
            // and without this person's video if they say no.
            val asksForCamera = primary?.takeIf { it.asksForCamera }?.ringid
            LaunchedEffect(asksForCamera) {
                val ringid = asksForCamera ?: return@LaunchedEffect
                permissions.withCamera { graph.calls.onCameraPermission(ringid, it) }
            }

            val ui = primary ?: return@setContent
            RingTheme(appearance, forceDark = ui.phase == CallPhase.Incoming) {
                CallScreen(
                    ui = ui,
                    graph = graph,
                    onAnswer = { camera -> pendingAnswer = PendingAnswer(ui.ringid, inApp = true, camera) },
                    // Over a call that went on before this device agreed: the microphone prompt, if
                    // access is undecided, follows the notice that says what it is for.
                    onAgreeToNotice = { permissions.withMicrophone { graph.recordingNotice.agree() } },
                    onOpenSettings = permissions::openAppSettings,
                    onShareScreen = { askForScreen(ui.ringid) },
                    onMinimize = { moveTaskToBack(true) },
                )
                // Taking a call goes through the app, which shows the notice and asks for the microphone.
                OfferedCallHost(graph, onTake = { startActivity(MainActivity.intentForTakingCall(this, it)) })
                (notice?.action as? RecordingNotice.Action.Answer)
                    ?.takeIf { it.ringid == ui.ringid && ui.phase == CallPhase.Incoming }
                    ?.let { RecordingNoticeDialog(it, onAgree = graph.recordingNotice::agree, onNotNow = graph.recordingNotice::notNow) }
            }
        }
        handle(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handle(intent)
    }

    override fun onDestroy() {
        releaseProximity()
        super.onDestroy()
    }

    private fun handle(intent: Intent?) {
        if (intent?.action == ACTION_ANSWER) {
            val ringid = intent.getStringExtra(EXTRA_RINGID) ?: ring.calls.primary.value?.ringid
            pendingAnswer = ringid?.let { PendingAnswer(it, inApp = false) }
            // The CallStyle notification goes away once the call is answered.
            intent.action = ACTION_SHOW
        }
    }

    /** The system's question does not show over the lock screen, and locking the phone ends the sharing. */
    private fun askForScreen(ringid: String) {
        val ask = {
            runCatching { screenConsent.launch(getSystemService(MediaProjectionManager::class.java).createScreenCaptureIntent()) }
                .onFailure { ring.calls.shareFailed(ringid) }
            Unit
        }
        val keyguard = getSystemService(KeyguardManager::class.java)
        if (!keyguard.isKeyguardLocked) return ask()
        keyguard.requestDismissKeyguard(this, object : KeyguardManager.KeyguardDismissCallback() {
            override fun onDismissSucceeded() = ask()
        })
    }

    private fun showOverLockScreen() {
        if (Build.VERSION.SDK_INT >= 27) {
            setShowWhenLocked(true)
            setTurnScreenOn(true)
        } else {
            @Suppress("DEPRECATION")
            window.addFlags(WindowManager.LayoutParams.FLAG_SHOW_WHEN_LOCKED or WindowManager.LayoutParams.FLAG_TURN_SCREEN_ON)
        }
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
    }

    /** Turns the screen off at the ear while the call plays through the earpiece. */
    private fun updateProximity(ui: CallUi) {
        val atEar = ui.joined && ui.phase != CallPhase.Ended && !ui.showsVideo && !ui.cameraOn && ui.sharing == Sharing.Off &&
            (ui.route?.type ?: CallEndpointCompat.TYPE_EARPIECE) == CallEndpointCompat.TYPE_EARPIECE
        if (!atEar) return releaseProximity()
        if (proximity?.isHeld == true) return
        val power = getSystemService(PowerManager::class.java)
        if (!power.isWakeLockLevelSupported(PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK)) return
        proximity = power.newWakeLock(PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK, "ring:proximity").also { it.acquire(4 * 60 * 60 * 1000L) }
    }

    private fun releaseProximity() {
        proximity?.let { if (it.isHeld) it.release(PowerManager.RELEASE_FLAG_WAIT_FOR_NO_PROXIMITY) }
        proximity = null
    }

    companion object {
        const val ACTION_SHOW = "com.teamofsilicons.ring.action.SHOW_CALL"
        const val ACTION_ANSWER = "com.teamofsilicons.ring.action.ANSWER"
        const val EXTRA_RINGID = "ringid"
    }
}
