package com.nttcom.moqwasm

import com.nttcom.moqwasm.ffi.VideoDue
import com.nttcom.moqwasm.ffi.VideoStep
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

private const val MILLI = 1_000_000L

private fun frame(captureMillis: Long) = VideoStep.Decode(ByteArray(0), captureMillis * 1_000, keyframe = false)

private val configure = VideoStep.Configure("avc1.42001f", null, null)

/** Shows a frame 3 s after its capture time, on a clock that starts at 0. */
private fun schedule(due: (Long) -> VideoDue = { VideoDue.At(it + 3_000_000) }) = VideoSchedule(due)

private fun VideoSchedule.Entry.captureMillis() = (step as VideoStep.Decode).captureMicros / 1_000

class VideoScheduleTest {
    @Test
    fun aFrameWaitsUntilShortlyBeforeItsTime() {
        // Arrange
        val schedule = schedule()

        // Act
        schedule.add(frame(0), 0)

        // Assert
        assertNull(schedule.take(2_899 * MILLI))
        assertEquals(3_000 * MILLI, schedule.take(2_900 * MILLI)?.showAtNanos)
    }

    @Test
    fun aFrameDueSoonPullsTheOnesDecodedBeforeIt() {
        // Arrange: decoding order puts the frame captured later first.
        val schedule = schedule()
        schedule.add(frame(200), 0)
        schedule.add(frame(100), 0)

        // Act
        val first = schedule.take(3_000 * MILLI)

        // Assert
        assertEquals(200L, first?.captureMillis())
    }

    @Test
    fun aLateFrameIsDecodedAndNotShown() {
        // Arrange
        val schedule = schedule { VideoDue.Late }
        schedule.add(frame(0), 0)

        // Act
        val entry = schedule.take(0)

        // Assert
        assertEquals(0L, entry?.captureMillis())
        assertNull(entry?.showAtNanos)
    }

    @Test
    fun aWarmingClockIsAskedAgain() {
        // Arrange
        var warm = false
        val schedule = schedule { if (warm) VideoDue.At(500_000) else VideoDue.WarmingUp(400_000) }
        schedule.add(frame(0), 0)
        assertNull(schedule.take(399 * MILLI))

        // Act
        warm = true

        // Assert
        assertEquals(500 * MILLI, schedule.take(400 * MILLI)?.showAtNanos)
    }

    @Test
    fun aFlushDropsFramesAndKeepsTheConfiguration() {
        // Arrange
        val schedule = schedule()
        schedule.add(frame(0), 0)
        schedule.add(configure, 0)

        // Act
        schedule.flush()

        // Assert
        assertEquals(configure, schedule.take(0)?.step)
        assertNull(schedule.take(10_000 * MILLI))
    }

    @Test
    fun theOldestOfTooManyFramesIsDecodedAndNotShown() {
        // Arrange
        val schedule = schedule()
        for (millis in 0L..1_200L) schedule.add(frame(millis), 0)

        // Act
        val oldest = schedule.take(0)

        // Assert
        assertEquals(0L, oldest?.captureMillis())
        assertNull(oldest?.showAtNanos)
        assertNull(schedule.take(0))
    }

    @Test
    fun aPictureIsHandedOverShortlyBeforeItsTime() {
        // Arrange
        val pictures = PictureQueue()
        pictures.fed(captureMicros = 1, showAtNanos = 100 * MILLI)

        // Act: the decoder also gives out a frame that is not to be shown.
        val unused = pictures.decoded(index = 7, captureMicros = 2) + pictures.decoded(index = 8, captureMicros = 1)

        // Assert
        assertEquals(listOf(7), unused)
        assertNull(pictures.next(59 * MILLI))
        assertEquals(8, pictures.next(60 * MILLI)?.index)
        assertFalse(pictures.isShown(99 * MILLI))
        assertTrue(pictures.isShown(100 * MILLI))
    }

    @Test
    fun aFrameWaitingToBeDecodedIsNotShownAfterALaterOne() {
        // Arrange: the clock moves ahead by 1 s between the two frames.
        var offset = 3_000_000L
        val schedule = schedule { VideoDue.At(it + offset) }
        schedule.add(frame(0), 0)
        offset = 2_000_000
        schedule.add(frame(100), 0)

        // Act
        val older = schedule.take(2_000 * MILLI)
        val newer = schedule.take(2_000 * MILLI)

        // Assert: the older one is still decoded.
        assertEquals(0L, older?.captureMillis())
        assertNull(older?.showAtNanos)
        assertEquals(2_100 * MILLI, newer?.showAtNanos)
    }

    @Test
    fun aWaitingPictureIsNotShownAfterALaterOne() {
        // Arrange
        val pictures = PictureQueue()
        pictures.fed(captureMicros = 1, showAtNanos = 300 * MILLI)
        pictures.fed(captureMicros = 2, showAtNanos = 200 * MILLI)
        pictures.decoded(index = 7, captureMicros = 1)

        // Act
        val unused = pictures.decoded(index = 8, captureMicros = 2)

        // Assert
        assertEquals(listOf(7), unused)
        assertEquals(8, pictures.next(200 * MILLI)?.index)
    }
}
