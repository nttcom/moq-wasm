package com.nttcom.moqwasm

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import org.junit.Assert.assertEquals
import org.junit.Test

class ClosedCameraWatchTest {
    private val later = CompletableDeferred<Unit>()
    private val watch = ClosedCameraWatch(CoroutineScope(Dispatchers.Unconfined)) { later.await() }
    private var ended = 0

    @Test
    fun aCameraThatStaysClosedEnded() {
        // Arrange
        watch.closed(isStillClosed = { true }) { ended++ }
        assertEquals(0, ended)

        // Act
        later.complete(Unit)

        // Assert
        assertEquals(1, ended)
    }

    @Test
    fun aCameraThatOpenedAgainDidNotEnd() {
        // Arrange
        watch.closed(isStillClosed = { false }) { ended++ }

        // Act
        later.complete(Unit)

        // Assert
        assertEquals(0, ended)
    }

    @Test
    fun aCancelledCheckDoesNothing() {
        // Arrange
        watch.closed(isStillClosed = { true }) { ended++ }

        // Act: a stop, a switch or a new capture.
        watch.cancel()
        later.complete(Unit)

        // Assert
        assertEquals(0, ended)
    }
}
