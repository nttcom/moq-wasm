package com.nttcom.moqwasm

import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioTimestamp
import android.media.AudioTrack
import android.os.Process
import android.util.Log
import java.util.concurrent.CopyOnWriteArrayList
import kotlin.math.abs
import kotlin.math.max

/** One player's share of the audio device. */
internal class PlayerAudio(private val engine: com.nttcom.moqwasm.ffi.PlayerEngine) {
    @Volatile
    var volume = 1f

    @Volatile
    var isMuted = false

    /** Told when the audio focus is lost for good, and when it is back. */
    @Volatile
    var onFocusLost: (Boolean) -> Unit = {}

    /** For tests: the samples this player adds to the device and when they are heard. */
    @Volatile
    var tap: ((stereo: FloatArray, heardAtNanos: Long) -> Unit)? = null

    private var latencyMicros = 0L

    /** Renders [frames] stereo frames into [mix], which the device plays from [heardAtNanos]. */
    fun mixInto(mix: FloatArray, frames: Int, heardAtNanos: Long, latencyNanos: Long) {
        val latency = latencyNanos / 1_000
        if (abs(latency - latencyMicros) > LATENCY_STEP_MICROS) {
            latencyMicros = latency
            engine.setOutputLatency((latency / 1_000).coerceAtLeast(0).toUInt())
        }
        val samples = engine.renderAudio(frames.toUInt(), heardAtNanos / 1_000)
        if (samples.isEmpty()) return
        val channels = samples.size / frames
        val gain = if (isMuted) 0f else volume
        val observer = tap
        val own = if (observer != null) FloatArray(frames * 2) else null
        for (frame in 0 until frames) {
            val left = samples[frame * channels] * gain
            val right = samples[frame * channels + channels - 1] * gain
            mix[frame * 2] += left
            mix[frame * 2 + 1] += right
            own?.let {
                it[frame * 2] = left
                it[frame * 2 + 1] = right
            }
        }
        if (own != null) observer?.invoke(own, heardAtNanos)
    }

    private companion object {
        const val LATENCY_STEP_MICROS = 5_000L
    }
}

/**
 * What the audio focus changes mean for playback. [interrupted]: play nothing.
 * [lost]: no `GAIN` will follow, so only a new request brings the sound back.
 */
internal class AudioFocusState {
    @Volatile
    var interrupted = false
        private set

    @Volatile
    var lost = false
        private set

    private var losses = 0

    /** Applies an `AudioManager.AUDIOFOCUS_*` change; true when the sound just came back. */
    @Synchronized
    fun onChange(change: Int): Boolean {
        if (change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT || change == AudioManager.AUDIOFOCUS_LOSS) losses++
        when (change) {
            AudioManager.AUDIOFOCUS_LOSS_TRANSIENT -> interrupted = true
            AudioManager.AUDIOFOCUS_LOSS -> {
                interrupted = true
                lost = true
            }
            AudioManager.AUDIOFOCUS_GAIN -> if (interrupted) {
                interrupted = false
                lost = false
                return true
            }
        }
        return false
    }

    /**
     * Makes a new request with [ask], which returns its result and replaces the
     * one before. Changes are reported on another thread: a loss reported while
     * [ask] ran wins over its grant.
     */
    fun request(ask: () -> Int) {
        val before = synchronized(this) { losses }
        // Not under the lock: `ask` is a call into the system.
        onRequested(ask(), before)
    }

    @Synchronized
    private fun onRequested(result: Int, lossesBefore: Int) {
        if (result != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) {
            // Refused: no `GAIN` will follow.
            interrupted = true
            lost = true
        } else if (losses == lossesBefore) {
            interrupted = false
            lost = false
        }
    }
}

/**
 * The one audio device all players share. A thread of our own renders each
 * player, mixes them and writes 10 ms at a time, keeping as little queued as
 * plays without underruns. It runs while there is a player.
 */
internal object PlayerAudioOutput {
    private const val TAG = "PlayerAudioOutput"
    private const val SAMPLE_RATE = 48_000
    private const val CHUNK_FRAMES = 480
    private const val ROUTE_CHECK_CHUNKS = 50
    private const val JOIN_TIMEOUT_MILLIS = 1_000L

    private val sources = CopyOnWriteArrayList<PlayerAudio>()

    /** Held while sources render, so [remove] returns after the source's last render. */
    private val renderLock = Any()
    private var feeder: Feeder? = null

    /** Held while players are told the focus, so that the last one told is the newest. */
    private val focusLock = Any()

    fun add(source: PlayerAudio) {
        val current = synchronized(this) {
            sources.add(source)
            feeder ?: Feeder().also {
                feeder = it
                it.start()
            }
        }
        // Outside this object's lock: a player takes its own lock here, and calls in while holding it.
        reportFocus(current.focusState, listOf(source))
    }

    private fun reportFocus(state: AudioFocusState, to: List<PlayerAudio>) {
        synchronized(focusLock) {
            val lost = state.lost
            for (source in to) source.onFocusLost(lost)
        }
    }

    /** Asks for the audio focus again if it was lost for good. */
    @Synchronized
    fun regainFocus() {
        val current = feeder ?: return
        if (current.focusState.lost) current.refocus = true
    }

    fun remove(source: PlayerAudio) {
        synchronized(renderLock) { sources.remove(source) }
        val idle = synchronized(this) {
            if (sources.isNotEmpty()) return
            feeder.also { feeder = null }
        }
        idle?.shutDown()
    }

    /** An AudioTrack for one audio mode and route; used on the feeder thread only. */
    private class Device(val call: Boolean) {
        val track: AudioTrack = run {
            val format = AudioFormat.Builder()
                .setSampleRate(SAMPLE_RATE)
                .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                .setEncoding(AudioFormat.ENCODING_PCM_FLOAT)
                .build()
            val minimum = AudioTrack.getMinBufferSize(
                SAMPLE_RATE,
                AudioFormat.CHANNEL_OUT_STEREO,
                AudioFormat.ENCODING_PCM_FLOAT,
            )
            AudioTrack.Builder()
                .setAudioAttributes(AudioMode.playbackAttributes(call))
                .setAudioFormat(format)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                .setBufferSizeInBytes(max(minimum, 10 * CHUNK_FRAMES * 2 * Float.SIZE_BYTES))
                .build()
        }
        private val timestamp = AudioTimestamp()
        private var written = 0L
        private var underruns = 0
        private var routed: AudioDeviceInfo? = null
        private var chunks = 0
        var lost = false

        init {
            // Start with two chunks queued; grows on underrun.
            track.setBufferSizeInFrames(2 * CHUNK_FRAMES)
            track.play()
        }

        /** When the next frame written reaches the speaker, on the `System.nanoTime()` clock. */
        fun heardAtNanos(now: Long): Long {
            if (track.getTimestamp(timestamp) && timestamp.framePosition > 0) {
                val ahead = (written - timestamp.framePosition) * 1_000_000_000L / SAMPLE_RATE
                return max(now, timestamp.nanoTime + ahead)
            }
            val queued = written - (track.playbackHeadPosition.toLong() and 0xFFFF_FFFFL)
            return now + max(0, queued) * 1_000_000_000L / SAMPLE_RATE
        }

        fun write(samples: FloatArray) {
            val result = track.write(samples, 0, samples.size, AudioTrack.WRITE_BLOCKING)
            if (result < 0) {
                lost = true
                return
            }
            written += result / 2
            val count = track.underrunCount
            if (count > underruns) {
                underruns = count
                track.setBufferSizeInFrames(track.bufferSizeInFrames + CHUNK_FRAMES)
            }
        }

        /** True once the platform moved the track to another device, such as after a headset was unplugged. */
        fun rerouted(): Boolean {
            if (chunks++ % ROUTE_CHECK_CHUNKS != 0) return false
            val device = track.routedDevice ?: return false
            val before = routed
            routed = device
            return before != null && before.id != device.id
        }

        fun release() {
            runCatching { track.pause() }
            runCatching { track.flush() }
            track.release()
        }
    }

    private class Feeder : Thread("moq-player-audio-output") {
        @Volatile
        private var running = true

        /** Whether another app or a phone call holds the audio focus. */
        val focusState = AudioFocusState()

        @Volatile
        var refocus = false

        @Volatile
        private var restart = false

        fun shutDown() {
            running = false
            if (currentThread() != this) join(JOIN_TIMEOUT_MILLIS)
        }

        override fun run() {
            Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
            var device: Device? = null
            var focus: AudioFocusRequest? = null
            val mix = FloatArray(CHUNK_FRAMES * 2)
            fun requestFocus(call: Boolean) {
                focus?.let { AudioMode.audioManager().abandonAudioFocusRequest(it) }
                val request = AudioMode.focusRequest(call, ::onFocusChange)
                focus = request
                focusState.request { AudioMode.audioManager().requestAudioFocus(request) }
                tellPlayers()
            }
            var focusCall: Boolean? = null
            try {
                while (running) {
                    val call = AudioMode.isCall
                    var current = device
                    // Once per audio mode or resume(), not for every attempt to open a
                    // device: each request takes the focus from other apps.
                    val again = refocus
                    if (again || focusCall != call) {
                        if (again) refocus = false
                        focusCall = call
                        requestFocus(call)
                        if (again && !focusState.interrupted) restart = true
                    }
                    if (current == null || current.call != call || current.lost || restart || current.rerouted()) {
                        restart = false
                        current?.release()
                        device = null
                        current = try {
                            Device(call)
                        } catch (error: RuntimeException) {
                            Log.w(TAG, "the audio device could not be opened", error)
                            sleep(RETRY_MILLIS)
                            continue
                        }
                        device = current
                    }
                    try {
                        val now = System.nanoTime()
                        val heardAt = current.heardAtNanos(now)
                        mix.fill(0f)
                        synchronized(renderLock) {
                            for (source in sources) source.mixInto(mix, CHUNK_FRAMES, heardAt, heardAt - now)
                        }
                        // Keep rendering while interrupted, so playback stays live.
                        if (focusState.interrupted) mix.fill(0f)
                        for (i in mix.indices) mix[i] = mix[i].coerceIn(-1f, 1f)
                        current.write(mix)
                    } catch (error: Exception) {
                        // The thread must go on: an uncaught exception would end the app.
                        Log.w(TAG, "the audio could not be played", error)
                        current.lost = true
                        sleep(RETRY_MILLIS)
                    }
                }
            } finally {
                device?.release()
                focus?.let { AudioMode.audioManager().abandonAudioFocusRequest(it) }
            }
        }

        private fun onFocusChange(change: Int) {
            if (focusState.onChange(change)) restart = true
            tellPlayers()
        }

        /** Not once stopping: the players there are by then belong to a new thread. */
        private fun tellPlayers() {
            if (running) reportFocus(focusState, sources)
        }

        private companion object {
            const val RETRY_MILLIS = 200L
        }
    }
}
