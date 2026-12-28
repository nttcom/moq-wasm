package com.nttcom.moqwasm

import android.os.SystemClock
import kotlin.math.abs

/**
 * One process-wide offset between the platform's monotonic capture clock
 * (`System.nanoTime()`) and Unix time. Audio and video timestamps go through
 * it, so both tracks share a clock.
 *
 * The monotonic clock stops while the device sleeps, so the offset is taken
 * again when a publisher starts while no other one runs. It only grows: after
 * the wall clock went back, smaller timestamps would end the track.
 */
internal object CaptureClock {
    /** Replaced by tests. */
    var wallClockMillis: () -> Long = System::currentTimeMillis

    @Volatile
    private var offsetNanos = measureOffset()
    private var publishers = 0

    private fun measureOffset(): Long = wallClockMillis() * 1_000_000L - System.nanoTime()

    @Synchronized
    fun publisherStarted() {
        if (publishers++ == 0) offsetNanos = maxOf(offsetNanos, measureOffset())
    }

    @Synchronized
    fun publisherStopped() {
        publishers--
    }

    /**
     * A picture's timestamp on the monotonic clock. Some cameras stamp frames
     * with the boot clock (`SENSOR_INFO_TIMESTAMP_SOURCE_REALTIME`), which
     * runs ahead of it by the time the device slept.
     */
    fun toMonotonicNanos(timestampNanos: Long): Long {
        val monotonic = System.nanoTime()
        val boot = SystemClock.elapsedRealtimeNanos()
        return if (abs(boot - timestampNanos) < abs(monotonic - timestampNanos)) {
            timestampNanos - (boot - monotonic)
        } else {
            timestampNanos
        }
    }

    /** Converts a monotonic capture time in nanoseconds to Unix microseconds. */
    fun toUnixMicros(monotonicNanos: Long): Long = (monotonicNanos + offsetNanos) / 1_000L
}
