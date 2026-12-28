package com.nttcom.moqwasm

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class RisingCaptureNanosTest {
    @Test
    fun timesComeBackToTheDeviceClockAfterItSteppedBack() {
        // Arrange: 20 ms frames, and the clock steps 100 ms back at the fifth.
        val captured = (0..19).map { it * 20_000_000L - if (it >= 5) 100_000_000L else 0L }

        // Act
        var last = 0L
        val stamped = captured.map { risingCaptureNanos(it, last).also { time -> last = time } }

        // Assert
        assertTrue(stamped.zipWithNext().all { (a, b) -> b > a })
        assertEquals(captured.takeLast(10), stamped.takeLast(10))
    }
}
