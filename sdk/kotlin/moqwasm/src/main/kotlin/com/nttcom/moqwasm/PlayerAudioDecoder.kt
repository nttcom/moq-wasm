package com.nttcom.moqwasm

import android.media.AudioFormat
import android.media.MediaCodec
import android.media.MediaFormat
import com.nttcom.moqwasm.ffi.AudioStep
import com.nttcom.moqwasm.ffi.PlayerEngine
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * The samples an Opus encoder holds back (libopus's look-ahead, 6.5 ms at
 * 48 kHz): a packet stamped with its frame's capture time decodes to sound
 * captured this much earlier.
 */
private const val ENCODER_DELAY_MICROS = 6_500L
private const val SAMPLE_RATE = 48_000
private const val OUTPUT_WAIT_MICROS = 5_000L
/** The 20 ms a DTX packet stands for. */
private const val SILENT_FRAMES = 960

/** The Opus decoder of one player; decoded PCM goes to the engine with its capture time. */
internal class PlayerAudioDecoder(
    private val engine: PlayerEngine,
    onError: (String?) -> Unit,
) : DecoderThread<AudioStep>("audio", onError) {
    private var codec: MediaCodec? = null
    private var channels = 0

    /** Capture times of the packets the decoder holds, oldest first. */
    private val decoding = ArrayDeque<Long>()

    /** Capture times of DTX silences waiting for the sound before them. */
    private val silences = ArrayDeque<Long>()

    /** For tests: each decoded chunk as it goes to the engine. */
    @Volatile
    var tap: ((captureMicros: Long, pcm: FloatArray, channels: Int) -> Unit)? = null

    override val hasDecoder: Boolean
        get() = codec != null

    override fun apply(step: AudioStep): Boolean {
        when (step) {
            is AudioStep.Configure -> {
                releaseDecoder()
                channels = step.channels.toInt()
                createDecoder()
            }
            AudioStep.Flush -> {
                codec?.flush()
                forgetPackets()
            }
            is AudioStep.Decode -> {
                // An Opus DTX packet: decoded, it would be concealment, not the silence the engine expects.
                if (step.data.size <= 2) {
                    if (channels > 0) {
                        silences.addLast(step.captureMicros)
                        pushSilences()
                    }
                    return true
                }
                if (codec == null && channels > 0 && mayCreate()) createDecoder()
                val decoder = codec ?: return true
                val index = decoder.dequeueInputBuffer(0)
                if (index < 0) return false
                val input = checkNotNull(decoder.getInputBuffer(index)) { "no decoder input buffer" }
                input.clear()
                input.put(step.data)
                decoder.queueInputBuffer(index, 0, step.data.size, step.captureMicros, 0)
                decoding.addLast(step.captureMicros)
            }
        }
        return true
    }

    override fun drain() {
        val decoder = codec ?: return
        val info = MediaCodec.BufferInfo()
        var wait = OUTPUT_WAIT_MICROS
        while (true) {
            val index = decoder.dequeueOutputBuffer(info, wait)
            wait = 0
            if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) continue
            if (index < 0) return
            val buffer = checkNotNull(decoder.getOutputBuffer(index)) { "no decoder output buffer" }
            buffer.position(info.offset).limit(info.offset + info.size)
            val shorts = buffer.order(ByteOrder.nativeOrder()).asShortBuffer()
            val pcm = FloatArray(shorts.remaining()) { shorts.get(it) / 32_768f }
            val format = decoder.outputFormat
            val rate = format.getInteger(MediaFormat.KEY_SAMPLE_RATE)
            val count = format.getInteger(MediaFormat.KEY_CHANNEL_COUNT)
            decoder.releaseOutputBuffer(index, false)
            if (pcm.isNotEmpty()) {
                val captureMicros = info.presentationTimeUs - ENCODER_DELAY_MICROS
                tap?.invoke(captureMicros, pcm, count)
                engine.pushAudio(captureMicros, pcm.asList(), rate.toUInt(), count.toUShort())
                decoded()
            }
            while (decoding.isNotEmpty() && decoding.first() <= info.presentationTimeUs) decoding.removeFirst()
            pushSilences()
        }
    }

    /** Pushes the silences whose earlier packets have all come out of the decoder. */
    private fun pushSilences() {
        while (silences.isNotEmpty() && (decoding.isEmpty() || silences.first() < decoding.first())) {
            // The engine knows a silent packet by the capture time it gave, so no encoder delay here.
            val pcm = FloatArray(SILENT_FRAMES * channels)
            engine.pushAudio(silences.removeFirst(), pcm.asList(), SAMPLE_RATE.toUInt(), channels.toUShort())
        }
    }

    private fun forgetPackets() {
        decoding.clear()
        silences.clear()
    }

    private fun createDecoder() {
        val created = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
        try {
            val format = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, SAMPLE_RATE, channels)
            // OpusHead with no pre-skip, and no codec delay or seek pre-roll: every
            // decoded sample comes out, so a packet's timestamp stays its own.
            val head = ByteBuffer.allocate(19).order(ByteOrder.LITTLE_ENDIAN)
                .put("OpusHead".toByteArray(Charsets.US_ASCII))
                .put(1).put(channels.toByte()).putShort(0).putInt(SAMPLE_RATE).putShort(0).put(0)
            head.flip()
            format.setByteBuffer("csd-0", head)
            format.setByteBuffer("csd-1", zeroNanos())
            format.setByteBuffer("csd-2", zeroNanos())
            format.setInteger(MediaFormat.KEY_PCM_ENCODING, AudioFormat.ENCODING_PCM_16BIT)
            created.configure(format, null, null, 0)
            created.start()
        } catch (error: Throwable) {
            created.release()
            throw error
        }
        codec = created
        liveDecoders.incrementAndGet()
    }

    private fun zeroNanos(): ByteBuffer = ByteBuffer.allocate(Long.SIZE_BYTES).order(ByteOrder.nativeOrder())

    override fun releaseDecoder() {
        forgetPackets()
        codec?.let {
            codec = null
            runCatching { it.stop() }
            it.release()
            liveDecoders.decrementAndGet()
        }
    }
}
