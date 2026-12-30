package com.nttcom.moqwasm

import java.io.IOException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** A decoder thread whose steps below [failing] cannot create their decoder. */
private class FailingDecoder(
    private val failing: Int,
    errors: MutableList<String?> = mutableListOf(),
) : DecoderThread<Int>("test", { errors.add(it) }) {
    private val steps = Channel<Int>(Channel.UNLIMITED)
    private val scope = CoroutineScope(Dispatchers.Default + Job())
    val applied = CountDownLatch(1)
    var firstFailures = 0

    override fun onFirstFailure() {
        firstFailures++
    }

    override val hasDecoder: Boolean
        get() = false

    override fun apply(step: Int): Boolean {
        if (step < failing) throw IOException("no decoder")
        applied.countDown()
        return true
    }

    override fun drain() {}

    override fun releaseDecoder() {}

    fun creates(): Boolean = mayCreate()

    fun run(count: Int) {
        start(scope) { steps.receive() }
        repeat(count) { steps.trySend(it) }
    }

    fun end() {
        scope.cancel()
        stop()
    }
}

/** A decoder that takes its step only after draining failed once. */
private class FailingDrain : DecoderThread<Int>("test", {}) {
    private val scope = CoroutineScope(Dispatchers.Default + Job())
    private val steps = Channel<Int>(Channel.UNLIMITED)
    private var failed = false
    private var offered = false
    val applied = LinkedBlockingQueue<Int>()

    override val hasDecoder: Boolean
        get() = false

    override fun apply(step: Int): Boolean {
        offered = true
        if (failed) applied.add(step)
        return failed
    }

    override fun drain() {
        if (failed || !offered) return
        failed = true
        throw IllegalStateException("the decoder died")
    }

    override fun releaseDecoder() {}

    fun run(count: Int) {
        start(scope) { steps.receive() }
        repeat(count) { steps.trySend(it) }
    }

    fun end() {
        scope.cancel()
        stop()
    }
}

class DecoderThreadTest {
    @Test
    fun aStepThatWaitsOutlivesAFailureToDrain() {
        // Arrange
        val decoder = FailingDrain()

        // Act
        decoder.run(2)
        val first = decoder.applied.poll(5, TimeUnit.SECONDS)
        decoder.end()

        // Assert
        assertEquals(0, first)
    }

    @Test
    fun aCheckedExceptionDoesNotEndTheThread() {
        // Arrange
        val errors = mutableListOf<String?>()
        val decoder = FailingDecoder(failing = 3, errors)

        // Act
        decoder.run(4)

        // Assert: the step after the failures is still applied.
        assertTrue("the thread ended", decoder.applied.await(5, TimeUnit.SECONDS))
        decoder.end()
        assertEquals("the test decoder failed: no decoder", errors.single())
    }

    @Test
    fun theFirstOfARowOfFailuresIsReported() {
        // Arrange
        val decoder = FailingDecoder(failing = 3)

        // Act
        decoder.run(4)
        assertTrue(decoder.applied.await(5, TimeUnit.SECONDS))
        decoder.end()

        // Assert
        assertEquals(1, decoder.firstFailures)
    }

    @Test
    fun aDecoderThatKeepsFailingIsNotTriedForEveryStep() {
        // Arrange
        val decoder = FailingDecoder(failing = 3)
        assertTrue(decoder.creates())

        // Act
        decoder.run(4)
        assertTrue(decoder.applied.await(5, TimeUnit.SECONDS))

        // Assert
        assertFalse(decoder.creates())
        decoder.end()
    }
}
