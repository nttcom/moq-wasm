package com.nttcom.moqwasm

import android.content.Context
import android.util.AttributeSet
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.ViewGroup
import java.util.concurrent.TimeUnit
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/** How a picture of another shape fills a [PlayerView]. */
enum class ScaleMode {
    /** The whole picture, with bars. */
    Fit,

    /**
     * The whole view, with the picture cropped. The SurfaceView inside is made
     * larger than the [PlayerView] and draws outside its bounds, so views beside
     * it that are `SurfaceView`s too can be covered.
     */
    Fill,
}

/** A view that is a [VideoOutput]: set it as a [LivePlayer]'s `output`. */
class PlayerView @JvmOverloads constructor(
    context: Context,
    attributes: AttributeSet? = null,
) : ViewGroup(context, attributes), VideoOutput {
    private val surfaceView = SurfaceView(context)
    private var videoWidth = 0
    private var videoHeight = 0

    /*
     * The SurfaceView reuses one Surface object, so its callbacks, not its
     * identity, tell when it is destroyed. Nobody may use it once
     * `surfaceDestroyed` returned: that waits for the decoders that hold it.
     */
    private val surfaceLock = ReentrantLock()
    private val surfaceReleased = surfaceLock.newCondition()

    @Volatile
    private var surfaceAlive = false

    /** Changes with every creation and destruction of the Surface. */
    @Volatile
    internal var surfaceGeneration = 0
        private set

    /** The decoders that draw into the Surface. */
    internal var surfaceHolds = 0
        private set

    var scaleMode: ScaleMode = ScaleMode.Fit
        set(value) {
            field = value
            requestLayout()
        }

    init {
        surfaceView.holder.addCallback(
            object : SurfaceHolder.Callback {
                override fun surfaceCreated(holder: SurfaceHolder) = setSurfaceAlive(true)

                override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {}

                override fun surfaceDestroyed(holder: SurfaceHolder) = setSurfaceAlive(false)
            },
        )
        addView(surfaceView)
    }

    override fun surface(): Surface? =
        surfaceView.holder.surface?.takeIf { surfaceAlive && it.isValid }

    private fun setSurfaceAlive(alive: Boolean) {
        surfaceLock.withLock {
            surfaceAlive = alive
            surfaceGeneration++
            // Bounded: a decoder stuck in the codec must not block the main thread for long.
            var left = TimeUnit.MILLISECONDS.toNanos(SURFACE_RELEASE_TIMEOUT_MILLIS)
            while (!alive && surfaceHolds > 0 && left > 0) left = surfaceReleased.awaitNanos(left)
        }
    }

    /** The Surface to keep drawing into until [releaseSurface], with its generation; null while none is ready. */
    internal fun holdSurface(): Pair<Surface, Int>? = surfaceLock.withLock {
        surface()?.let {
            surfaceHolds++
            it to surfaceGeneration
        }
    }

    internal fun releaseSurface() {
        surfaceLock.withLock {
            surfaceHolds--
            surfaceReleased.signalAll()
        }
    }

    override fun videoSizeChanged(width: Int, height: Int) {
        post {
            videoWidth = width
            videoHeight = height
            requestLayout()
        }
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        setMeasuredDimension(
            getDefaultSize(suggestedMinimumWidth, widthMeasureSpec),
            getDefaultSize(suggestedMinimumHeight, heightMeasureSpec),
        )
    }

    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        val width = right - left
        val height = bottom - top
        var childWidth = width
        var childHeight = height
        if (videoWidth > 0 && videoHeight > 0) {
            val horizontal = width.toFloat() / videoWidth
            val vertical = height.toFloat() / videoHeight
            val scale = if (scaleMode == ScaleMode.Fit) min(horizontal, vertical) else max(horizontal, vertical)
            childWidth = (videoWidth * scale).roundToInt()
            childHeight = (videoHeight * scale).roundToInt()
        }
        surfaceView.measure(
            MeasureSpec.makeMeasureSpec(childWidth, MeasureSpec.EXACTLY),
            MeasureSpec.makeMeasureSpec(childHeight, MeasureSpec.EXACTLY),
        )
        val x = (width - childWidth) / 2
        val y = (height - childHeight) / 2
        surfaceView.layout(x, y, x + childWidth, y + childHeight)
    }

    private companion object {
        const val SURFACE_RELEASE_TIMEOUT_MILLIS = 200L
    }
}
