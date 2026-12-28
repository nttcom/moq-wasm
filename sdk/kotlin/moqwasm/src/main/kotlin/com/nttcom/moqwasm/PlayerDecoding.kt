package com.nttcom.moqwasm

import android.util.Log
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.runInterruptible

/** MediaCodec decoders that players hold, for tests of release. */
internal val liveDecoders = AtomicInteger()

/**
 * A thread that owns one decoder. It takes the engine's steps through a small
 * queue, so a decoder that is busy holds the engine's own bounded queue back.
 *
 * A decoder that throws is released; the next step that can start one does, and
 * once it keeps failing only every [RETRY_NANOS] (see [mayCreate]).
 * [onError] reports a decoder that keeps failing, and null once it decodes again.
 */
internal abstract class DecoderThread<Step : Any>(
    private val name: String,
    private val onError: (String?) -> Unit,
) {
    private val steps = ArrayBlockingQueue<Step>(QUEUE_STEPS)

    @Volatile
    private var running = true
    private var failures = 0
    private var failedAtNanos = 0L
    private val thread = Thread(::loop, "moq-player-$name")

    fun start(scope: CoroutineScope, next: suspend () -> Step?) {
        thread.start()
        scope.launch {
            while (true) {
                val step = next() ?: break
                runInterruptible(Dispatchers.IO) { steps.put(step) }
            }
        }
    }

    fun stop() {
        running = false
        if (Thread.currentThread() != thread) thread.join(JOIN_TIMEOUT_MILLIS)
    }

    /** Applies [step]; false when the decoder cannot take it yet. */
    protected abstract fun apply(step: Step): Boolean

    /** Takes decoded output, waiting a few milliseconds when the decoder has none. */
    protected abstract fun drain()

    protected abstract fun releaseDecoder()

    /** Runs on the thread as it ends, after the last [releaseDecoder]. */
    protected open fun onThreadEnd() {}

    protected abstract val hasDecoder: Boolean

    /** Runs at the first of a row of failures. */
    protected open fun onFirstFailure() {}

    /** False for a while after a decoder that keeps failing, so that not every step tries a new one. */
    protected fun mayCreate(): Boolean =
        failures < FAILURES_BEFORE_ERROR || System.nanoTime() - failedAtNanos >= RETRY_NANOS

    protected fun decoded() {
        if (failures >= FAILURES_BEFORE_ERROR) onError(null)
        failures = 0
    }

    private fun loop() {
        var step: Step? = null
        try {
            while (running) {
                try {
                    if (step == null) {
                        step = steps.poll(if (hasDecoder) 0 else IDLE_MILLIS, TimeUnit.MILLISECONDS)
                    }
                    step?.let {
                        // Gone if it throws; kept if only draining does, or the frames after it lose their reference.
                        step = null
                        if (!apply(it)) step = it
                    }
                    drain()
                } catch (error: Exception) {
                    // MediaCodec also throws a checked IOException, when it cannot create a codec.
                    Log.w(TAG, "the $name decoder failed", error)
                    releaseDecoder()
                    failedAtNanos = System.nanoTime()
                    if (++failures == 1) onFirstFailure()
                    if (failures == FAILURES_BEFORE_ERROR) onError("the $name decoder failed: ${describe(error)}")
                }
            }
        } finally {
            releaseDecoder()
            onThreadEnd()
        }
    }

    private companion object {
        const val TAG = "PlayerDecoder"
        const val QUEUE_STEPS = 4
        const val IDLE_MILLIS = 10L
        const val FAILURES_BEFORE_ERROR = 3
        const val RETRY_NANOS = 1_000_000_000L
        const val JOIN_TIMEOUT_MILLIS = 1_000L
    }
}
