package com.nttcom.moqwasm

/** Whether a live source is stopped, running, or stopped by an error. */
enum class SourcePhase {
    Stopped,
    Running,
    Failed,
}

/** The flat state of a publisher or capture source; `error` is set in `Failed`. */
data class SourceState(
    val phase: SourcePhase,
    val error: String? = null,
)

internal fun failedState(reason: String) = SourceState(SourcePhase.Failed, reason)

internal fun describe(error: Throwable): String = error.message ?: error::class.java.simpleName
