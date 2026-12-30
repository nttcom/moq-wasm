package com.nttcom.moqwasm

import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class CaptureClockTest {
    @After
    fun restore() {
        CaptureClock.wallClockMillis = System::currentTimeMillis
    }

    @Test
    fun theOffsetIsTakenAgainOnlyWhenNoPublisherRuns() {
        // Arrange
        val start = aheadMillis()
        CaptureClock.wallClockMillis = { start }
        CaptureClock.publisherStarted()
        val first = CaptureClock.toUnixMicros(0)

        // Act / Assert: the wall clock runs ahead, as after deep sleep; a second publisher keeps the offset.
        CaptureClock.wallClockMillis = { start + 1_000_000 }
        CaptureClock.publisherStarted()
        assertEquals(first, CaptureClock.toUnixMicros(0))

        // Act / Assert: after both stopped, the next one takes it again.
        CaptureClock.publisherStopped()
        CaptureClock.publisherStopped()
        CaptureClock.publisherStarted()
        val jumped = CaptureClock.toUnixMicros(0) - first
        CaptureClock.publisherStopped()
        assertEquals(1_000_000_000.0, jumped.toDouble(), 5_000_000.0)
    }

    @Test
    fun aWallClockThatWentBackDoesNotMoveTimestampsBack() {
        // Arrange
        val start = aheadMillis()
        CaptureClock.wallClockMillis = { start }
        CaptureClock.publisherStarted()
        val before = CaptureClock.toUnixMicros(System.nanoTime())
        CaptureClock.publisherStopped()

        // Act
        CaptureClock.wallClockMillis = { start - 60_000 }
        CaptureClock.publisherStarted()
        val after = CaptureClock.toUnixMicros(System.nanoTime())
        CaptureClock.publisherStopped()

        // Assert
        assertTrue("$after < $before", after >= before)
    }

    /** A wall clock ahead of the process's offset, which only moves forward. */
    private fun aheadMillis(): Long = CaptureClock.toUnixMicros(System.nanoTime()) / 1_000 + 1_000_000
}
