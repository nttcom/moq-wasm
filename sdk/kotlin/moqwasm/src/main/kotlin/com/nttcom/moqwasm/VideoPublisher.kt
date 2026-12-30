package com.nttcom.moqwasm

import com.nttcom.moqwasm.ffi.MoqException as FfiMoqException

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecInfo.CodecProfileLevel
import android.media.MediaFormat
import android.os.Bundle
import android.view.Surface
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/** Options of [VideoPublisher]. */
data class VideoPublisherOptions(
    val width: Int = 1280,
    val height: Int = 720,
    val frameRate: Int = 30,
    val bitrate: Int = 1_500_000,
    val keyframeIntervalSeconds: Int = 2,
)

private class AvcLevel(val level: Int, val macroblocksPerSecond: Int, val macroblocks: Int, val kilobitsPerSecond: Int)

/** H.264 Table A-1, with the bitrate limits of the baseline and main profiles. */
private val AVC_LEVELS = listOf(
    AvcLevel(CodecProfileLevel.AVCLevel1, 1_485, 99, 64),
    AvcLevel(CodecProfileLevel.AVCLevel1b, 1_485, 99, 128),
    AvcLevel(CodecProfileLevel.AVCLevel11, 3_000, 396, 192),
    AvcLevel(CodecProfileLevel.AVCLevel12, 6_000, 396, 384),
    AvcLevel(CodecProfileLevel.AVCLevel13, 11_880, 396, 768),
    AvcLevel(CodecProfileLevel.AVCLevel2, 11_880, 396, 2_000),
    AvcLevel(CodecProfileLevel.AVCLevel21, 19_800, 792, 4_000),
    AvcLevel(CodecProfileLevel.AVCLevel22, 20_250, 1_620, 4_000),
    AvcLevel(CodecProfileLevel.AVCLevel3, 40_500, 1_620, 10_000),
    AvcLevel(CodecProfileLevel.AVCLevel31, 108_000, 3_600, 14_000),
    AvcLevel(CodecProfileLevel.AVCLevel32, 216_000, 5_120, 20_000),
    AvcLevel(CodecProfileLevel.AVCLevel4, 245_760, 8_192, 20_000),
    AvcLevel(CodecProfileLevel.AVCLevel41, 245_760, 8_192, 50_000),
    AvcLevel(CodecProfileLevel.AVCLevel42, 522_240, 8_704, 50_000),
    AvcLevel(CodecProfileLevel.AVCLevel5, 589_824, 22_080, 135_000),
    AvcLevel(CodecProfileLevel.AVCLevel51, 983_040, 36_864, 240_000),
    AvcLevel(CodecProfileLevel.AVCLevel52, 2_073_600, 36_864, 240_000),
)

/**
 * The lowest H.264 level, up to [highest], that fits the pictures and the
 * bitrate, as a `MediaCodecInfo.CodecProfileLevel.AVCLevel*`; null when none does.
 */
internal fun avcLevel(width: Int, height: Int, frameRate: Int, bitrate: Int, highest: Int): Int? {
    val across = (width + 15L) / 16
    val down = (height + 15L) / 16
    return AVC_LEVELS.firstOrNull {
        it.level <= highest &&
            across * down <= it.macroblocks &&
            // Neither side may exceed Sqrt(MaxFS * 8).
            maxOf(across, down) * maxOf(across, down) <= 8L * it.macroblocks &&
            across * down * frameRate <= it.macroblocksPerSecond &&
            bitrate <= it.kilobitsPerSecond * 1_000L
    }?.level
}

/**
 * A hardware H.264 encoder that feeds [source] with Annex B access units.
 * Draw frames into [inputSurface] at any rate; when the encoder falls behind,
 * drawing waits and the producer's frames are dropped. A keyframe request from
 * the source forces a keyframe.
 */
class VideoPublisher(
    private val source: MediaSource,
    private val options: VideoPublisherOptions = VideoPublisherOptions(),
) {
    private val _state = MutableStateFlow(SourceState(SourcePhase.Stopped))
    val state: StateFlow<SourceState> = _state

    /** The renderer of the current run, for [CameraSource], which draws into it; null while none runs. */
    internal val activeRenderer = MutableStateFlow<VideoRenderer?>(null)

    /** Guards [run] against concurrent [start] and [stop]. */
    private val lock = Any()

    @Volatile
    private var run: Run? = null

    /** The resources of one [start], released by [stop]. */
    private inner class Run(val codec: MediaCodec, val encoderInput: Surface) {
        val running = AtomicBoolean(true)
        val pendingKeyframe = AtomicBoolean(false)

        /** `System.nanoTime()` of a picture the encoder has given no output for, or 0. */
        val unansweredSince = AtomicLong(0)
        val scope = CoroutineScope(Dispatchers.Default)
        lateinit var renderer: VideoRenderer
        val drain = Thread({ drainLoop(this) }, "moq-video-encode")

        // Used on the drain thread only.
        var parameterSets: AvcParameterSets? = null
        var videoConfigured = false
        var lastTimestampMicros = Long.MIN_VALUE

        init {
            CaptureClock.publisherStarted()
        }

        /** True for the call that ends this run. */
        private fun end(): Boolean =
            running.compareAndSet(true, false).also { if (it) CaptureClock.publisherStopped() }

        fun fail(reason: String) {
            if (end()) {
                _state.value = failedState(reason)
                activeRenderer.value = null
            }
        }

        fun release() {
            end()
            scope.cancel()
            if (drain.isAlive && drain != Thread.currentThread()) drain.join(JOIN_TIMEOUT_MILLIS)
            if (::renderer.isInitialized) renderer.release()
            runCatching { codec.stop() }
            runCatching { codec.release() }
            encoderInput.release()
        }
    }

    /** The Surface to draw frames into; null unless started. */
    val inputSurface: Surface?
        get() = run?.renderer?.input

    internal val renderer: VideoRenderer?
        get() = run?.renderer

    /** Starts the encoder. Does nothing while it runs. */
    suspend fun start(): Unit = withContext(Dispatchers.Default) {
        synchronized(lock) {
            if (run?.running?.get() == true) return@synchronized
            if (options.width <= 0 || options.height <= 0 || options.frameRate <= 0 || options.bitrate <= 0) {
                throw FfiMoqException.InvalidArgument("width, height, frameRate and bitrate must be positive")
            }
            run?.release()
            run = null
            activeRenderer.value = null
            val created = try {
                openRun()
            } catch (error: Throwable) {
                val reason = "the video encoder could not start: ${describe(error)}"
                _state.value = failedState(reason)
                throw FfiMoqException.Other(reason)
            }
            run = created
            _state.value = SourceState(SourcePhase.Running)
            activeRenderer.value = created.renderer
            created.drain.start()
            created.scope.launch {
                try {
                    while (true) {
                        source.keyframeRequest()
                        created.pendingKeyframe.set(true)
                    }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (error: Throwable) {
                    created.fail("the media source stopped: ${describe(error)}")
                }
            }
        }
    }

    /** Stops the encoder and releases it and [inputSurface]. */
    fun stop() {
        synchronized(lock) {
            val current = run ?: return
            run = null
            activeRenderer.value = null
            current.release()
            if (_state.value.phase != SourcePhase.Failed) _state.value = SourceState(SourcePhase.Stopped)
        }
    }

    private fun openRun(): Run {
        val codec = createEncoder()
        val opened = try {
            Run(codec, codec.createInputSurface())
        } catch (error: Throwable) {
            codec.release()
            throw error
        }
        try {
            codec.start()
            opened.renderer = VideoRenderer(
                opened.encoderInput,
                options.width,
                options.height,
                onEncoderDraw = { opened.unansweredSince.compareAndSet(0, System.nanoTime()) },
                onError = { opened.fail("video rendering failed: ${describe(it)}") },
            )
        } catch (error: Throwable) {
            opened.release()
            throw error
        }
        return opened
    }

    private fun createEncoder(): MediaCodec {
        val encoder = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        try {
            val capabilities = encoder.codecInfo.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC)
            val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, options.width, options.height).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, options.bitrate)
                setInteger(MediaFormat.KEY_FRAME_RATE, options.frameRate)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, options.keyframeIntervalSeconds)
                // Both keys or neither: an OMX encoder refuses a profile without a level.
                val profile = chooseProfile(capabilities)
                val highest = capabilities.profileLevels.filter { it.profile == profile }.maxOf { it.level }
                avcLevel(options.width, options.height, options.frameRate, options.bitrate, highest)?.let {
                    setInteger(MediaFormat.KEY_PROFILE, profile)
                    setInteger(MediaFormat.KEY_LEVEL, it)
                }
                if (capabilities.encoderCapabilities?.isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR) == true) {
                    setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
                }
                // Low latency: realtime priority, no frame held back, no B-frames.
                setInteger(MediaFormat.KEY_PRIORITY, 0)
                setInteger(MediaFormat.KEY_LATENCY, 1)
                setInteger(MediaFormat.KEY_OPERATING_RATE, options.frameRate)
                setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
            }
            encoder.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            return encoder
        } catch (error: Throwable) {
            encoder.release()
            throw error
        }
    }

    private fun chooseProfile(capabilities: MediaCodecInfo.CodecCapabilities): Int {
        val offered = capabilities.profileLevels.map { it.profile }.toSet()
        return listOf(
            MediaCodecInfo.CodecProfileLevel.AVCProfileConstrainedBaseline,
            MediaCodecInfo.CodecProfileLevel.AVCProfileBaseline,
            MediaCodecInfo.CodecProfileLevel.AVCProfileMain,
        ).firstOrNull { it in offered }
            ?: throw IllegalStateException("the encoder has no H.264 baseline or main profile")
    }

    private fun drainLoop(run: Run) {
        val info = MediaCodec.BufferInfo()
        try {
            while (run.running.get()) {
                if (run.pendingKeyframe.getAndSet(false)) {
                    run.codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
                }
                val index = run.codec.dequeueOutputBuffer(info, 5_000)
                if (index >= 0) {
                    if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG == 0) run.unansweredSince.set(0)
                    val buffer = run.codec.getOutputBuffer(index)
                    val data = ByteArray(if (buffer == null) 0 else info.size)
                    buffer?.position(info.offset)
                    buffer?.get(data)
                    run.codec.releaseOutputBuffer(index, false)
                    publish(run, data, info.flags, info.presentationTimeUs)
                    continue
                }
                val since = run.unansweredSince.get()
                if (since != 0L && System.nanoTime() - since > NO_OUTPUT_NANOS) {
                    run.fail("the video encoder gave no output for 5 s although pictures were drawn")
                }
            }
        } catch (error: Throwable) {
            run.fail("video encoding failed: ${describe(error)}")
        }
    }

    private fun publish(run: Run, data: ByteArray, flags: Int, ptsMicros: Long) {
        if (data.isEmpty()) return
        if (flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) {
            extractParameterSets(data)?.let { run.parameterSets = it }
            return
        }
        val annexB = toAnnexB(data)
        val nalTypes = annexBNals(annexB).map(::nalType)
        val keyframe = (flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0) || 5 in nalTypes
        if (keyframe) {
            extractParameterSets(annexB)?.let { run.parameterSets = it }
        }
        val sets = run.parameterSets ?: return
        if (!run.videoConfigured) {
            source.configureVideo(sets.codec)
            run.videoConfigured = true
        }
        val output = if (keyframe && !(7 in nalTypes && 8 in nalTypes)) sets.bytes + annexB else annexB
        // Surface timestamps are monotonic nanoseconds; MediaCodec reports them as microseconds.
        val unixMicros = CaptureClock.toUnixMicros(ptsMicros * 1_000L)
        if (unixMicros > run.lastTimestampMicros) {
            source.pushVideo(output, unixMicros.toULong())
            run.lastTimestampMicros = unixMicros
        }
    }

    private companion object {
        const val JOIN_TIMEOUT_MILLIS = 1_000L
        const val NO_OUTPUT_NANOS = 5_000_000_000L
    }
}
