package com.nttcom.moqwasm

import com.nttcom.moqwasm.ffi.MoqException as FfiMoqException

import android.media.AudioFormat
import android.media.MediaCodec
import android.media.MediaFormat
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.withContext
import java.nio.ByteOrder
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.log10
import kotlin.math.roundToInt
import kotlin.math.sqrt

/** Options of [AudioPublisher]. */
data class AudioPublisherOptions(
    val channels: Int = 1,
    val bitrate: Int = 32_000,
)

private class PcmFrame(val samples: ShortArray, val captureNanos: Long)

/** What a frame's packet is sent with. */
private class SentFrame(val captureMicros: Long, val level: Int)

/**
 * The LOC Audio Level of PCM samples: their RMS in -dBov, from 0 (full scale)
 * to 127 (silence), as the Swift SDK and `AudioFramer` of the Rust SDK rate it.
 */
internal fun audioLevel(samples: ShortArray): Int {
    var sum = 0.0
    for (sample in samples) {
        val value = sample / 32_768.0
        sum += value * value
    }
    if (sum == 0.0) return 127
    return (-20 * log10(sqrt(sum / samples.size))).roundToInt().coerceIn(0, 127)
}

/**
 * An Opus encoder (48 kHz, 20 ms frames) that feeds [source] with encoded
 * packets. PCM from any origin is accepted through [pushPcm]; when the
 * encoder is behind, input frames are dropped.
 */
class AudioPublisher(
    private val source: MediaSource,
    private val options: AudioPublisherOptions = AudioPublisherOptions(),
) {
    private val _state = MutableStateFlow(SourceState(SourcePhase.Stopped))
    val state: StateFlow<SourceState> = _state

    /** Guards [run] against concurrent [start] and [stop]. */
    private val lock = Any()

    @Volatile
    private var run: Run? = null

    /** The resources of one [start], released by [stop]. */
    private inner class Run(val codec: MediaCodec) {
        val running = AtomicBoolean(true)
        val queue = ArrayBlockingQueue<PcmFrame>(QUEUE_FRAMES)
        val encode = Thread({ encodeLoop(this) }, "moq-audio-encode")

        /**
         * The frames in the encoder, in order; used on the encode thread only.
         * Their capture times are kept here: the platform's Opus encoder
         * counts samples from its first timestamp, so it would lose every gap.
         */
        val encoding = ArrayDeque<SentFrame>()

        // The frame pushPcm is filling; guarded by this Run.
        var pending = ShortArray(SAMPLES_PER_FRAME * options.channels)
        var pendingCount = 0
        var pendingStartNanos = 0L

        init {
            CaptureClock.publisherStarted()
        }

        /** True for the call that ends this run. */
        private fun end(): Boolean =
            running.compareAndSet(true, false).also { if (it) CaptureClock.publisherStopped() }

        fun fail(reason: String) {
            if (end()) _state.value = failedState(reason)
        }

        fun release() {
            end()
            if (encode.isAlive && encode != Thread.currentThread()) encode.join(JOIN_TIMEOUT_MILLIS)
            runCatching { codec.stop() }
            runCatching { codec.release() }
        }
    }

    internal val channels: Int
        get() = options.channels

    internal val isRunning: Boolean
        get() = run?.running?.get() == true

    /** Starts the encoder; [source] is configured for Opus at 48 kHz. Does nothing while it runs. */
    suspend fun start(): Unit = withContext(Dispatchers.Default) {
        synchronized(lock) {
            if (isRunning) return@synchronized
            if (options.channels !in 1..2) throw FfiMoqException.InvalidArgument("channels must be 1 or 2")
            if (options.bitrate <= 0) throw FfiMoqException.InvalidArgument("bitrate must be positive")
            run?.release()
            run = null
            try {
                source.configureAudio("opus", SAMPLE_RATE.toUInt(), options.channels.toUByte(), null)
            } catch (error: FfiMoqException) {
                _state.value = failedState(describe(error))
                throw error
            }
            val created = try {
                Run(createEncoder())
            } catch (error: Throwable) {
                val reason = "the Opus encoder could not start: ${describe(error)}"
                _state.value = failedState(reason)
                throw FfiMoqException.Other(reason)
            }
            run = created
            _state.value = SourceState(SourcePhase.Running)
            created.encode.start()
        }
    }

    /**
     * Encodes interleaved PCM samples. [captureTimeNanos] is the monotonic
     * capture time (`System.nanoTime()` timebase) of the first sample. Samples
     * are grouped into 20 ms frames; frames past the bounded queue are dropped.
     */
    fun pushPcm(samples: ShortArray, captureTimeNanos: Long) {
        val current = run?.takeIf { it.running.get() } ?: return
        synchronized(current) {
            var offset = 0
            while (offset < samples.size) {
                if (current.pendingCount == 0) {
                    val frames = (offset / options.channels).toLong()
                    current.pendingStartNanos = captureTimeNanos + frames * 1_000_000_000L / SAMPLE_RATE
                }
                val take = minOf(current.pending.size - current.pendingCount, samples.size - offset)
                samples.copyInto(current.pending, current.pendingCount, offset, offset + take)
                current.pendingCount += take
                offset += take
                if (current.pendingCount == current.pending.size) {
                    current.queue.offer(PcmFrame(current.pending, current.pendingStartNanos))
                    current.pending = ShortArray(current.pending.size)
                    current.pendingCount = 0
                }
            }
        }
    }

    /** Stops the encoder and releases it. */
    fun stop() {
        synchronized(lock) {
            val current = run ?: return
            run = null
            current.release()
            if (_state.value.phase != SourcePhase.Failed) _state.value = SourceState(SourcePhase.Stopped)
        }
    }

    private fun createEncoder(): MediaCodec {
        val encoder = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
        try {
            val format = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, SAMPLE_RATE, options.channels).apply {
                setInteger(MediaFormat.KEY_BIT_RATE, options.bitrate)
                setInteger(MediaFormat.KEY_PCM_ENCODING, AudioFormat.ENCODING_PCM_16BIT)
            }
            encoder.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            encoder.start()
            return encoder
        } catch (error: Throwable) {
            encoder.release()
            throw error
        }
    }

    private fun encodeLoop(run: Run) {
        val info = MediaCodec.BufferInfo()
        var frame: PcmFrame? = null
        try {
            while (run.running.get()) {
                drainOutput(run, info)
                if (frame == null) frame = run.queue.poll(5, TimeUnit.MILLISECONDS)
                val current = frame ?: continue
                val index = run.codec.dequeueInputBuffer(2_000)
                if (index < 0) continue
                val input = checkNotNull(run.codec.getInputBuffer(index)) { "no encoder input buffer" }
                input.clear()
                input.order(ByteOrder.LITTLE_ENDIAN).asShortBuffer().put(current.samples)
                val captureMicros = CaptureClock.toUnixMicros(current.captureNanos)
                run.codec.queueInputBuffer(index, 0, current.samples.size * Short.SIZE_BYTES, captureMicros, 0)
                run.encoding.addLast(SentFrame(captureMicros, audioLevel(current.samples)))
                frame = null
            }
        } catch (error: Throwable) {
            run.fail("audio encoding failed: ${describe(error)}")
        }
    }

    private fun drainOutput(run: Run, info: MediaCodec.BufferInfo) {
        val encoder = run.codec
        while (true) {
            val index = encoder.dequeueOutputBuffer(info, 0)
            if (index == MediaCodec.INFO_TRY_AGAIN_LATER) return
            if (index < 0) continue
            val buffer = encoder.getOutputBuffer(index)
            val bytes = ByteArray(if (buffer == null) 0 else info.size)
            buffer?.position(info.offset)
            buffer?.get(bytes)
            encoder.releaseOutputBuffer(index, false)
            // The OpusHead codec-config buffer carries pre-skip; it is not a packet.
            if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0 || bytes.isEmpty()) continue
            // One packet per 20 ms input frame.
            val sent = run.encoding.removeFirst()
            source.pushAudio(bytes, sent.captureMicros.toULong(), sent.level.toUByte(), sent.level <= VOICE_LEVEL)
        }
    }

    private companion object {
        const val SAMPLE_RATE = 48_000
        const val SAMPLES_PER_FRAME = 960

        /** A frame at this level or louder counts as voice. */
        const val VOICE_LEVEL = 50

        /** 200 ms: a producer's burst passes, a stuck encoder does not grow the queue. */
        const val QUEUE_FRAMES = 10
        const val JOIN_TIMEOUT_MILLIS = 1_000L
    }
}
