package com.teamofsilicons.ring.call

import android.content.Context
import android.graphics.Point
import android.hardware.display.DisplayManager
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.Display
import io.livekit.android.room.participant.VideoTrackPublishDefaults
import io.livekit.android.room.track.LocalScreencastVideoTrack
import io.livekit.android.room.track.ScreenSharePresets
import io.livekit.android.room.track.VideoCaptureParameter
import io.livekit.android.room.track.VideoCodec
import livekit.org.webrtc.RtpParameters
import livekit.org.webrtc.VideoFrame
import livekit.org.webrtc.VideoProcessor
import livekit.org.webrtc.VideoSink

/** How this device's screen goes out while it is shared, in place of the camera. */
object SharedScreen {
    private const val LONG_SIDE = 1920
    private const val SHORT_SIDE = 1080
    const val FPS = 15

    /** VP8 as for the camera, and one smaller copy for those who show it small. */
    val publish = VideoTrackPublishDefaults(
        videoEncoding = ScreenSharePresets.H1080_FPS15.encoding,
        simulcast = true,
        videoCodec = VideoCodec.VP8.codecName,
        degradationPreference = RtpParameters.DegradationPreference.MAINTAIN_RESOLUTION,
        simulcastLayers = listOf(ScreenSharePresets.H720_FPS15),
    )

    /** The whole screen in its own shape, no larger than 1920x1080 either way up. LiveKit takes the long side first. */
    fun capture(size: Point): VideoCaptureParameter {
        val (long, short) = fitted(maxOf(size.x, size.y), minOf(size.x, size.y))
        return VideoCaptureParameter(long, short, FPS, adaptOutputToDimensions = false)
    }

    /** The screen as it is held, and folded, right now. */
    fun size(context: Context): Point = Point().also {
        @Suppress("DEPRECATION")
        context.getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY).getRealSize(it)
    }

    /** In steps of 16, which the phone's own encoders need: another size would be scaled once more. */
    internal fun fitted(long: Int, short: Int): Pair<Int, Int> {
        val scale = minOf(1f, LONG_SIDE.toFloat() / long, SHORT_SIDE.toFloat() / short)
        fun side(length: Int) = ((length * scale + 0.5f).toInt() / 16 * 16).coerceAtLeast(16)
        return side(long) to side(short)
    }
}

/**
 * Keeps a shared screen in the shape of this device's own while it is turned or folded. LiveKit does
 * this only when the phone itself moves, and an app can turn the screen too.
 */
internal class ScreenShape(private val context: Context, private val track: LocalScreencastVideoTrack) : DisplayManager.DisplayListener {
    private val displays = context.getSystemService(DisplayManager::class.java)
    private var size = SharedScreen.size(context)

    fun follow() = displays.registerDisplayListener(this, Handler(Looper.getMainLooper()))

    fun stop() = displays.unregisterDisplayListener(this)

    override fun onDisplayChanged(displayId: Int) {
        val now = SharedScreen.size(context)
        if (displayId != Display.DEFAULT_DISPLAY || now == size) return
        size = now
        val capture = SharedScreen.capture(now)
        track.options = track.options.copy(captureParams = capture)
        val (width, height) = if (now.x > now.y) capture.width to capture.height else capture.height to capture.width
        runCatching { track.capturer.changeCaptureFormat(width, height, capture.maxFps) }
            .onFailure { Log.w("RingMedia", "The shared screen kept its old shape", it) }
    }

    override fun onDisplayAdded(displayId: Int) = Unit
    override fun onDisplayRemoved(displayId: Int) = Unit
}

/**
 * Paces the pictures of a shared screen. Android hands one over only when something on the screen
 * changes, and then as often as the screen refreshes. WebRTC would drop those that come too soon,
 * and with them the end of a change, so what the others see could stay one step behind. This sends
 * at most [SharedScreen.FPS] a second and always the newest, and sends it again about once a second
 * while the screen stands still: a silicon looks at the newest picture, and someone who joins sees
 * the screen at once.
 *
 * Everything but [setSink] runs on the capturer's own thread.
 */
internal class ScreenPace : VideoProcessor {
    @Volatile
    private var sink: VideoSink? = null
    private var handler: Handler? = null
    /** The newest picture, not sent yet. The capturer waits with the next one until this is let go. */
    private var next: VideoFrame? = null
    private var last: VideoFrame.I420Buffer? = null
    private var sentAt = 0L
    private val send = Runnable { send() }

    override fun setSink(sink: VideoSink?) {
        this.sink = sink
    }

    override fun onCapturerStarted(success: Boolean) = Unit

    override fun onFrameCaptured(frame: VideoFrame, parameters: VideoProcessor.FrameAdaptationParameters) = onFrameCaptured(frame)

    override fun onFrameCaptured(frame: VideoFrame) {
        val handler = handler ?: Handler(Looper.myLooper() ?: return).also { handler = it }
        frame.retain()
        next?.release()
        next = frame
        handler.removeCallbacks(send)
        val wait = sentAt + 1_000L / SharedScreen.FPS - SystemClock.uptimeMillis()
        if (wait <= 0) send() else handler.postDelayed(send, wait)
    }

    override fun onCapturerStopped() {
        handler?.removeCallbacks(send)
        next?.release()
        next = null
        last?.release()
        last = null
    }

    private fun send() {
        next?.let { frame ->
            next = null
            // Out of the capturer's one texture, which the next picture needs.
            val picture = frame.buffer.toI420()
            frame.release()
            if (picture != null) {
                last?.release()
                last = picture
            }
        }
        val picture = last ?: return
        picture.retain()
        val frame = VideoFrame(picture, 0, System.nanoTime())
        sink?.onFrame(frame)
        frame.release()
        sentAt = SystemClock.uptimeMillis()
        handler?.postDelayed(send, STILL_MS)
    }

    private companion object {
        const val STILL_MS = 900L
    }
}
