package com.nttcom.moqwasm

import android.graphics.SurfaceTexture
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Build
import android.view.Surface
import com.nttcom.moqwasm.ffi.PlayerEngine
import com.nttcom.moqwasm.ffi.VideoStep

private const val OUTPUT_WAIT_MICROS = 5_000L

/**
 * The video decoder of one player. It decodes each frame shortly before the
 * time the engine gives it and draws to the current [VideoOutput] then, or to a
 * placeholder while there is none, so decoding goes on.
 */
internal class PlayerVideoDecoder(
    private val engine: PlayerEngine,
    private val output: () -> VideoOutput?,
    /** Subscribes the video again, which starts at a keyframe. */
    private val resubscribe: () -> Unit,
    onError: (String?) -> Unit,
) : DecoderThread<VideoStep>("video", onError) {
    private var codec: MediaCodec? = null
    private var adaptive = false
    private var configured: VideoStep.Configure? = null

    /** The end of the stream went into the decoder, and came out of it. */
    private var ending = false
    private var ended = false

    private val frames = VideoSchedule(engine::videoDue)
    private val pictures = PictureQueue()

    /** Something due waits for the decoder: no further step is taken. */
    private var blocked = false

    private var surface: Surface? = null

    /** The view whose Surface [surface] is, held until the codec drew elsewhere. */
    private var held: PlayerView? = null
    private var heldGeneration = 0
    private var sizedOutput: VideoOutput? = null
    private var size: Pair<Int, Int>? = null
    private var placeholderTexture: SurfaceTexture? = null
    private var placeholder: Surface? = null

    override val hasDecoder: Boolean
        get() = codec != null

    // The publisher's next keyframe may be far away.
    override fun onFirstFailure() = resubscribe()

    override fun apply(step: VideoStep): Boolean {
        updateOutput()
        if (step == VideoStep.Flush) {
            frames.flush()
            blocked = false
            codec?.let {
                pictures.clear()
                ending = false
                ended = false
                it.flush()
            }
            return true
        }
        // Taking no step holds the engine back, whose own limit then drops frames.
        if (blocked) return false
        frames.add(step, System.nanoTime())
        return true
    }

    override fun drain() {
        updateOutput()
        blocked = !feed()
        val decoder = codec ?: return
        val info = MediaCodec.BufferInfo()
        var wait = OUTPUT_WAIT_MICROS
        while (true) {
            val index = decoder.dequeueOutputBuffer(info, wait)
            wait = 0
            if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                reportSize(decoder.outputFormat)
                continue
            }
            if (index < 0) break
            if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) ended = true
            pictures.decoded(index, info.presentationTimeUs).forEach { decoder.releaseOutputBuffer(it, false) }
            decoded()
        }
        release(decoder)
    }

    /** Gives the decoder what is due; false while something due has to wait for it. */
    private fun feed(): Boolean {
        while (true) {
            val entry = frames.take(System.nanoTime()) ?: return true
            when (val step = entry.step) {
                is VideoStep.Configure -> {
                    val old = codec
                    if (old != null && !adaptive && !finish(old)) {
                        frames.putBack(entry)
                        return false
                    }
                    if (!adaptive) releaseDecoder()
                    configured = step
                    if (codec == null) createDecoder(step)
                }
                is VideoStep.Decode -> {
                    // After a failure the next keyframe starts a new decoder.
                    if (codec == null && step.keyframe) configured?.let(::createDecoder)
                    val decoder = codec ?: continue
                    val index = decoder.dequeueInputBuffer(0)
                    if (index < 0) {
                        frames.putBack(entry)
                        return false
                    }
                    val input = checkNotNull(decoder.getInputBuffer(index)) { "no decoder input buffer" }
                    input.clear()
                    input.put(step.data)
                    decoder.queueInputBuffer(index, 0, step.data.size, step.captureMicros, 0)
                    entry.showAtNanos?.let { pictures.fed(step.captureMicros, it) }
                }
                VideoStep.Flush -> Unit
            }
        }
    }

    /** True once a decoder that cannot change size showed what it held, so it can go. */
    private fun finish(decoder: MediaCodec): Boolean {
        if (!ending) {
            val index = decoder.dequeueInputBuffer(0)
            if (index >= 0) {
                decoder.queueInputBuffer(index, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                ending = true
            }
            return false
        }
        return ended && pictures.isShown(System.nanoTime())
    }

    private fun release(decoder: MediaCodec) {
        while (true) {
            val picture = pictures.next(System.nanoTime()) ?: return
            if (surface != null) {
                decoder.releaseOutputBuffer(picture.index, picture.dueNanos)
            } else {
                decoder.releaseOutputBuffer(picture.index, false)
            }
        }
    }

    private fun updateOutput() {
        val target = output()
        val view = held
        if (view != null && (view !== target || view.surfaceGeneration != heldGeneration)) {
            drawInto(null)
            letGo()
        }
        if (target !is PlayerView) {
            drawInto(target?.surface()?.takeIf { it.isValid })
        } else if (held == null) {
            val (next, generation) = target.holdSurface() ?: (null to 0)
            if (next != null) {
                held = target
                heldGeneration = generation
            }
            drawInto(next)
        }
        if (target !== sizedOutput) {
            sizedOutput = target
            size?.let { target?.videoSizeChanged(it.first, it.second) }
        }
    }

    private fun drawInto(next: Surface?) {
        if (next === surface) return
        surface = next
        try {
            codec?.setOutputSurface(next ?: placeholder())
        } catch (error: RuntimeException) {
            // Not every decoder can move; a new one starts at the keyframe.
            releaseDecoder()
            resubscribe()
        }
    }

    private fun letGo() {
        held?.releaseSurface()
        held = null
    }

    override fun onThreadEnd() = letGo()

    private fun reportSize(format: MediaFormat) {
        val width = if (format.containsKey("crop-right")) {
            format.getInteger("crop-right") - format.getInteger("crop-left") + 1
        } else {
            format.getInteger(MediaFormat.KEY_WIDTH)
        }
        val height = if (format.containsKey("crop-bottom")) {
            format.getInteger("crop-bottom") - format.getInteger("crop-top") + 1
        } else {
            format.getInteger(MediaFormat.KEY_HEIGHT)
        }
        size = width to height
        sizedOutput?.videoSizeChanged(width, height)
    }

    private fun createDecoder(step: VideoStep.Configure) {
        val created = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        try {
            val format = MediaFormat.createVideoFormat(
                MediaFormat.MIMETYPE_VIDEO_AVC,
                step.width?.toInt() ?: DEFAULT_WIDTH,
                step.height?.toInt() ?: DEFAULT_HEIGHT,
            )
            format.setInteger(MediaFormat.KEY_PRIORITY, 0)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            created.configure(format, surface ?: placeholder(), null, 0)
            created.start()
            // A size change then needs no new decoder: it follows the SPS of the next keyframe.
            adaptive = created.codecInfo.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC)
                .isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_AdaptivePlayback)
        } catch (error: Throwable) {
            created.release()
            throw error
        }
        codec = created
        liveDecoders.incrementAndGet()
    }

    /** A Surface nobody reads: nothing is ever drawn into it. */
    private fun placeholder(): Surface = placeholder ?: run {
        val texture = SurfaceTexture(false)
        placeholderTexture = texture
        Surface(texture).also { placeholder = it }
    }

    override fun releaseDecoder() {
        pictures.clear()
        ending = false
        ended = false
        codec?.let {
            codec = null
            runCatching { it.stop() }
            it.release()
            liveDecoders.decrementAndGet()
        }
        placeholder?.release()
        placeholder = null
        placeholderTexture?.release()
        placeholderTexture = null
    }

    private companion object {
        const val DEFAULT_WIDTH = 1280
        const val DEFAULT_HEIGHT = 720
    }
}
