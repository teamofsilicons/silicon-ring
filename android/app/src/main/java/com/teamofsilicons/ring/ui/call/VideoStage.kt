package com.teamofsilicons.ring.ui.call

import android.content.Context
import android.hardware.camera2.CameraManager
import androidx.compose.animation.core.animate
import androidx.compose.animation.core.spring
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.BoxWithConstraintsScope
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.min
import androidx.compose.ui.viewinterop.AndroidView
import com.teamofsilicons.ring.AppGraph
import com.teamofsilicons.ring.R
import com.teamofsilicons.ring.call.CallUi
import com.teamofsilicons.ring.call.OwnCamera
import com.teamofsilicons.ring.data.Account
import com.teamofsilicons.ring.ui.components.Avatar
import com.teamofsilicons.ring.ui.components.RingIcon
import com.teamofsilicons.ring.ui.components.hairline
import com.teamofsilicons.ring.ui.theme.MarkColors
import com.teamofsilicons.ring.ui.theme.Ring
import com.teamofsilicons.ring.ui.theme.RingType
import io.livekit.android.renderer.TextureViewRenderer
import io.livekit.android.room.track.VideoTrack
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import livekit.org.webrtc.RendererCommon
import kotlin.math.roundToInt

private val gap = 8.dp
private val tileShape = RoundedCornerShape(16.dp)
/** Behind words and buttons that sit on video. */
private val scrim = MarkColors.ink.copy(alpha = 0.72f)

/**
 * The people on a call with a camera on or a screen shared: a tile for each, a shared screen as large
 * as it can be, and this device's own camera in a corner.
 */
@Composable
fun VideoStage(ui: CallUi, graph: AppGraph, people: List<Account>, modifier: Modifier) {
    BoxWithConstraints(modifier) {
        Tiles(ui, graph, people)
        // Above the names in the last row.
        ui.selfCamera?.let { SelfView(it, ui.ringid, graph, bottomInset = 24.dp) }
    }
}

/**
 * One fills the space, two to four share it, and more than that scroll. Somebody who shares their
 * screen gets most of it, with the others in a strip below.
 */
@Composable
private fun BoxWithConstraintsScope.Tiles(ui: CallUi, graph: AppGraph, people: List<Account>) {
    val wide = maxWidth > maxHeight
    // The first of them, when more than one does.
    val presenter = people.firstOrNull { ui.cameras[it.uuid]?.screen == true }
    if (presenter != null) {
        val others = people.filter { it.uuid != presenter.uuid }
        Column(Modifier.fillMaxSize(), verticalArrangement = Arrangement.spacedBy(gap)) {
            key(presenter.uuid) { Tile(ui, graph, presenter, Modifier.weight(1f).fillMaxWidth()) }
            if (others.isNotEmpty()) {
                LazyRow(horizontalArrangement = Arrangement.spacedBy(gap), modifier = Modifier.height(93.dp)) {
                    items(others, key = { it.uuid }) { Tile(ui, graph, it, Modifier.size(124.dp, 93.dp), small = true) }
                }
            }
        }
        return
    }
    if (people.size > 4) {
        LazyVerticalGrid(
            GridCells.Fixed(if (wide) 3 else 2),
            horizontalArrangement = Arrangement.spacedBy(gap),
            verticalArrangement = Arrangement.spacedBy(gap),
            modifier = Modifier.fillMaxSize(),
        ) {
            items(people, key = { it.uuid }) { Tile(ui, graph, it, Modifier.fillMaxWidth().aspectRatio(if (wide) 4f / 3f else 0.9f)) }
        }
        return
    }
    val rows = if (people.size == 2 && !wide) people.map { listOf(it) } else people.chunked(2)
    Column(Modifier.fillMaxSize(), verticalArrangement = Arrangement.spacedBy(gap)) {
        rows.forEach { row ->
            Row(Modifier.weight(1f).fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(gap)) {
                row.forEach { person ->
                    key(person.uuid) {
                        Tile(ui, graph, person, Modifier.weight(1f).fillMaxSize())
                    }
                }
            }
        }
    }
}

/** Someone on the call: their video or the screen they share, or their avatar while their camera is off or on its way. */
@Composable
private fun Tile(ui: CallUi, graph: AppGraph, person: Account, modifier: Modifier, small: Boolean = false) {
    val c = Ring.colors
    val shown = ui.cameras[person.uuid]
    val track = shown?.track
    val speaking = person.uuid in ui.speaking
    BoxWithConstraints(
        modifier
            .clip(tileShape)
            .background(if (track != null) MarkColors.ink else c.surface)
            .border(if (speaking) 1.5.dp else hairline, if (speaking) c.accent else c.border, tileShape),
        contentAlignment = Alignment.Center,
    ) {
        // Under the video too: there is nothing to draw until its first frame, and again for a
        // moment after Ring comes back to the front.
        Avatar(person, min(min(maxWidth, maxHeight) * 0.4f, 120.dp))
        if (track != null) Video(track, mirrored = false, ui.ringid, graph, Modifier.fillMaxSize(), whole = shown.screen)
        Text(
            person.label,
            style = RingType.bodySmall,
            color = MarkColors.cream,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier
                .align(Alignment.BottomStart)
                .padding(if (small) 4.dp else 8.dp)
                .clip(RoundedCornerShape(8.dp))
                .background(scrim)
                .padding(horizontal = 8.dp, vertical = 3.dp),
        )
        // Over the video, which covers the tile's own border.
        if (speaking && track != null) Box(Modifier.fillMaxSize().border(1.5.dp, c.accent, tileShape))
    }
}

/**
 * This device's own camera: a small tile in a corner that can be dragged to another one. The front
 * camera is mirrored here only; the others see it as it is.
 */
@Composable
fun BoxWithConstraintsScope.SelfView(camera: OwnCamera, ringid: String, graph: AppGraph, bottomInset: Dp = 0.dp) {
    val context = LocalContext.current
    val density = LocalDensity.current
    val scope = rememberCoroutineScope()
    var right by rememberSaveable { mutableStateOf(true) }
    var bottom by rememberSaveable { mutableStateOf(false) }
    var aspect by remember { mutableStateOf(9f / 16f) }
    var drag by remember { mutableStateOf(Offset.Zero) }
    val settling = remember { arrayOfNulls<Job>(1) }

    val height = min(min(maxHeight * 0.42f, 168.dp), min(maxWidth * 0.42f, 168.dp) / aspect)
    val width = height * aspect
    val inset = 12.dp
    val reachX = with(density) { (maxWidth - width - inset * 2).toPx() }.coerceAtLeast(0f)
    val reachY = with(density) { (maxHeight - height - inset * 2 - bottomInset).toPx() }.coerceAtLeast(0f)
    // The drag gesture below outlives changes of the stage's size.
    val reach by rememberUpdatedState(Offset(reachX, reachY))
    val shape = RoundedCornerShape(12.dp)

    Box(
        Modifier
            .padding(inset)
            .offset {
                IntOffset(
                    ((if (right) reach.x else 0f) + drag.x).coerceIn(0f, reach.x).roundToInt(),
                    ((if (bottom) reach.y else 0f) + drag.y).coerceIn(0f, reach.y).roundToInt(),
                )
            }
            .size(width, height)
            .clip(shape)
            .background(MarkColors.ink)
            .semantics { contentDescription = "Your camera" }
            .pointerInput(Unit) {
                detectDragGestures(
                    onDragStart = { settling[0]?.cancel() },
                    onDrag = { change, amount ->
                        change.consume()
                        drag += amount
                    },
                    onDragEnd = {
                        // It stays where it is and slides on to the nearest corner.
                        val x = ((if (right) reach.x else 0f) + drag.x).coerceIn(0f, reach.x)
                        val y = ((if (bottom) reach.y else 0f) + drag.y).coerceIn(0f, reach.y)
                        right = x > reach.x / 2
                        bottom = y > reach.y / 2
                        val from = Offset(x - if (right) reach.x else 0f, y - if (bottom) reach.y else 0f)
                        drag = from
                        settling[0] = scope.launch {
                            animate(1f, 0f, animationSpec = spring(dampingRatio = 1f, stiffness = 500f)) { value, _ -> drag = from * value }
                        }
                    },
                    onDragCancel = { drag = Offset.Zero },
                )
            },
    ) {
        Video(camera.track, camera.mirrored, ringid, graph, Modifier.fillMaxSize(), onAspect = { aspect = it })
        Box(Modifier.matchParentSize().border(1.dp, MarkColors.cream.copy(alpha = 0.35f), shape))
        val cameras = remember {
            runCatching { (context.getSystemService(Context.CAMERA_SERVICE) as CameraManager).cameraIdList.size }.getOrDefault(0)
        }
        if (cameras > 1) {
            Box(
                Modifier
                    .align(Alignment.BottomEnd)
                    .size(44.dp)
                    .clickable(role = Role.Button) { graph.calls.flipCamera(ringid) },
                contentAlignment = Alignment.Center,
            ) {
                Box(Modifier.size(32.dp).clip(CircleShape).background(scrim), contentAlignment = Alignment.Center) {
                    RingIcon(R.drawable.ms_flip_camera, "Switch camera", tint = MarkColors.cream, size = 20.dp)
                }
            }
        }
    }
}

/**
 * Draws [track], cropped at most as far as WebRTC's balanced scaling goes, so a landscape camera on
 * a tall screen stays recognisable, and not at all when it is to show [whole]. [onAspect] tells of
 * the video's shape, from its first frame on.
 */
@Composable
private fun Video(
    track: VideoTrack,
    mirrored: Boolean,
    ringid: String,
    graph: AppGraph,
    modifier: Modifier,
    whole: Boolean = false,
    onAspect: (Float) -> Unit = {},
) {
    BoxWithConstraints(modifier, contentAlignment = Alignment.Center) {
        var aspect by remember(track) { mutableStateOf<Float?>(null) }
        val size = aspect?.let {
            val scaling = if (whole) RendererCommon.ScalingType.SCALE_ASPECT_FIT else RendererCommon.ScalingType.SCALE_ASPECT_BALANCED
            RendererCommon.getDisplaySize(scaling, it, constraints.maxWidth, constraints.maxHeight)
        }
        val fit = if (size == null) Modifier.fillMaxSize() else with(LocalDensity.current) { Modifier.size(size.x.toDp(), size.y.toDp()) }
        key(track) {
            AndroidView(
                factory = { context ->
                    VideoView(context, track, onAspect = {
                        aspect = it
                        onAspect(it)
                    }).also { it.ready = graph.calls.prepareVideo(ringid, it) }
                },
                update = { it.setMirror(mirrored) },
                onRelease = { if (it.ready) it.release() },
                modifier = fit,
            )
        }
    }
}

/**
 * LiveKit's renderer, attached to [track] while it is in a window. It tells the track about size
 * and visibility at once, so that the server sends the right layer without LiveKit's 2 s delay.
 */
private class VideoView(context: Context, private val track: VideoTrack, private val onAspect: (Float) -> Unit) : TextureViewRenderer(context) {
    /** Set up to draw; without it there is nothing to attach or to release. */
    var ready = false

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        if (ready) track.addRenderer(this)
    }

    override fun onDetachedFromWindow() {
        if (ready) track.removeRenderer(this)
        super.onDetachedFromWindow()
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        report()
    }

    override fun onWindowVisibilityChanged(visibility: Int) {
        super.onWindowVisibilityChanged(visibility)
        report()
    }

    private fun report() {
        post { viewVisibility?.recalculate() }
    }

    override fun onFrameResolutionChanged(videoWidth: Int, videoHeight: Int, rotation: Int) {
        super.onFrameResolutionChanged(videoWidth, videoHeight, rotation)
        val upright = rotation % 180 == 0
        val aspect = if (upright) videoWidth.toFloat() / videoHeight else videoHeight.toFloat() / videoWidth
        post { onAspect(aspect) }
    }
}
