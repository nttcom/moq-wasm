package com.nttcom.moqwasm

import com.nttcom.moqwasm.ffi.MoqException as FfiMoqException

import android.Manifest
import android.annotation.SuppressLint
import android.content.pm.PackageManager
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.AudioTimestamp
import android.media.audiofx.AudioEffect
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.withContext

/** Options of [MicrophoneSource]. */
data class MicrophoneSourceOptions(
    val mode: MicrophoneMode = MicrophoneMode.Media,
)

/**
 * [captured], or just after [last] when the device's clock stepped back. Times
 * advance by less than the frames do until [captured] is ahead again.
 */
internal fun risingCaptureNanos(captured: Long, last: Long): Long = maxOf(captured, last + 1_000)

/**
 * Microphone capture that feeds an [AudioPublisher]. In [MicrophoneMode.Call]
 * the platform echo cancellation, noise suppression and gain control run;
 * when [isMuted] is true nothing is sent. Needs the `RECORD_AUDIO` permission.
 */
class MicrophoneSource(
    private val options: MicrophoneSourceOptions = MicrophoneSourceOptions(),
) {
    private val _state = MutableStateFlow(SourceState(SourcePhase.Stopped))
    val state: StateFlow<SourceState> = _state

    @Volatile
    var isMuted: Boolean = false

    /** For tests: runs after each read, on the capture thread. */
    @Volatile
    internal var tap: (() -> Unit)? = null

    /** Guards [run] against concurrent [start] and [stop]. */
    private val lock = Any()
    private var run: Run? = null

    /** The resources of one [start], released by [stop]. */
    private inner class Run(
        val record: AudioRecord,
        val effects: List<AudioEffect>,
        publisher: AudioPublisher,
    ) {
        @Volatile
        var running = true
        val read = Thread({ readLoop(this, publisher) }, "moq-microphone")

        fun release() {
            running = false
            // Unblocks the blocking read.
            runCatching { record.stop() }
            if (read.isAlive && read != Thread.currentThread()) read.join(JOIN_TIMEOUT_MILLIS)
            AudioMode.releaseCaptureEffects(effects)
            record.release()
            if (options.mode == MicrophoneMode.Call) AudioMode.endCall()
        }
    }

    /** Starts capturing and feeding [publisher], which must already be started. Does nothing while it runs. */
    suspend fun start(publisher: AudioPublisher): Unit = withContext(Dispatchers.IO) {
        synchronized(lock) {
            if (run?.running == true) return@synchronized
            val context = MoqContext.require()
            if (context.checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED) {
                val reason = "the RECORD_AUDIO permission is required"
                _state.value = failedState(reason)
                throw FfiMoqException.Other(reason)
            }
            if (!publisher.isRunning) {
                throw FfiMoqException.InvalidArgument("start the AudioPublisher first")
            }
            run?.release()
            run = null
            val created = try {
                openRun(publisher)
            } catch (error: Throwable) {
                val reason = "the microphone could not start: ${describe(error)}"
                _state.value = failedState(reason)
                throw FfiMoqException.Other(reason)
            }
            run = created
            _state.value = SourceState(SourcePhase.Running)
            created.read.start()
        }
    }

    /** Stops capturing and releases the microphone. */
    fun stop() {
        synchronized(lock) {
            val current = run ?: return
            run = null
            current.release()
            if (_state.value.phase != SourcePhase.Failed) _state.value = SourceState(SourcePhase.Stopped)
        }
    }

    @SuppressLint("MissingPermission")
    private fun openRun(publisher: AudioPublisher): Run {
        val channels = publisher.channels
        val channelMask = if (channels == 2) AudioFormat.CHANNEL_IN_STEREO else AudioFormat.CHANNEL_IN_MONO
        val minimum = AudioRecord.getMinBufferSize(SAMPLE_RATE, channelMask, AudioFormat.ENCODING_PCM_16BIT)
        val record = AudioRecord(
            AudioMode.captureSource(options.mode),
            SAMPLE_RATE,
            channelMask,
            AudioFormat.ENCODING_PCM_16BIT,
            maxOf(minimum, 4 * FRAME_SAMPLES * channels * Short.SIZE_BYTES),
        )
        var effects = emptyList<AudioEffect>()
        try {
            check(record.state == AudioRecord.STATE_INITIALIZED) { "the recorder was not initialized" }
            effects = AudioMode.enableCaptureEffects(record.audioSessionId, options.mode)
            record.startRecording()
            check(record.recordingState == AudioRecord.RECORDSTATE_RECORDING) { "recording did not start" }
        } catch (error: Throwable) {
            AudioMode.releaseCaptureEffects(effects)
            record.release()
            throw error
        }
        if (options.mode == MicrophoneMode.Call) AudioMode.beginCall()
        return Run(record, effects, publisher)
    }

    private fun readLoop(run: Run, publisher: AudioPublisher) {
        val channels = publisher.channels
        val buffer = ShortArray(FRAME_SAMPLES * channels)
        val timestamp = AudioTimestamp()
        var framesRead = 0L
        var anchorFrame = 0L
        // Until the device reports a timestamp, count from when recording started.
        var anchorNanos = System.nanoTime()
        var lastCaptureNanos = 0L
        try {
            while (run.running) {
                val read = run.record.read(buffer, 0, buffer.size, AudioRecord.READ_BLOCKING)
                if (!run.running) break
                check(read >= 0) { "reading failed with $read" }
                tap?.invoke()
                if (run.record.getTimestamp(timestamp, AudioTimestamp.TIMEBASE_MONOTONIC) == AudioRecord.SUCCESS) {
                    anchorFrame = timestamp.framePosition
                    anchorNanos = timestamp.nanoTime
                }
                val captured = anchorNanos + (framesRead - anchorFrame) * 1_000_000_000L / SAMPLE_RATE
                val captureNanos = risingCaptureNanos(captured, lastCaptureNanos)
                lastCaptureNanos = captureNanos
                framesRead += (read / channels).toLong()
                if (!isMuted) publisher.pushPcm(buffer.copyOf(read), captureNanos)
            }
        } catch (error: Throwable) {
            if (run.running) fail(run, "microphone capture failed: ${describe(error)}")
        }
    }

    /** Releases the microphone and call mode of a [run] that cannot go on. */
    private fun fail(run: Run, reason: String) {
        synchronized(lock) {
            // [stop] or a new [start] may have released it meanwhile.
            if (this.run !== run) return
            this.run = null
            run.release()
            _state.value = failedState(reason)
        }
    }

    private companion object {
        const val SAMPLE_RATE = 48_000
        const val FRAME_SAMPLES = 960
        const val JOIN_TIMEOUT_MILLIS = 1_000L
    }
}
