package com.nttcom.moqwasm

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** Longer than a camera whose graph is rebuilt stays closed. */
private const val CLOSED_MILLIS = 1_000L

/**
 * Finds a camera that ended without saying why. CameraX follows the error that
 * ends a camera with a `CLOSED` without one at once, and LiveData may deliver
 * only the latter.
 */
internal class ClosedCameraWatch(
    private val scope: CoroutineScope,
    private val pause: suspend () -> Unit = { delay(CLOSED_MILLIS) },
) {
    private var check: Job? = null

    /** The camera is closed without an error: [ended] runs if it [isStillClosed] after a while. */
    fun closed(isStillClosed: () -> Boolean, ended: () -> Unit) {
        cancel()
        check = scope.launch {
            pause()
            if (isStillClosed()) ended()
        }
    }

    /** The camera left that state, or is no longer this source's. */
    fun cancel() {
        check?.cancel()
        check = null
    }
}
