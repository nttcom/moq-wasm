// Stream helpers: the pulled FFI objects as cold Flows. Cancelling a collector
// destroys the object, which unsubscribes and frees its Rust state.

package com.nttcom.moqwasm

import com.nttcom.moqwasm.ffi.Disposable
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.flow

/**
 * Emits each arrival and departure until the session ends or collection stops.
 * A watch that fails, such as one the relay refuses, throws a `MoqException`.
 */
fun BroadcastWatch.asFlow(): Flow<BroadcastEvent> = pulledFlow(this) { next() }

/** Emits each catalog until the catalog track or the session ends. */
fun CatalogStream.asFlow(): Flow<Catalog> = pulledFlow(this) { next() }

/** Emits each object of the followed track until the session ends. */
fun FollowedTrack.asFlow(): Flow<Object> = pulledFlow(this) { next() }

/** Emits each object until the publisher ends the track or collection stops. */
fun Subscription.asFlow(): Flow<Object> = pulledFlow(this) { next() }

/** Emits each log or span record until `close` or collection stops. */
fun LogStream.asFlow(): Flow<LogRecord> = pulledFlow(this) { next() }

/** Emits each key to rotate until the key ring is gone or collection stops. */
fun KeyRotationWatch.asFlow(): Flow<KeyRotationNeeded> = pulledFlow(this) { next() }

/** Emits each event timeline record, as JSON, until the session ends. */
fun RemoteEventTimeline.asFlow(): Flow<String> = pulledFlow(this) { next() }

private fun <T : Disposable, R> pulledFlow(source: T, next: suspend T.() -> R?): Flow<R> = flow {
    try {
        while (true) {
            val value = source.next() ?: break
            emit(value)
        }
    } finally {
        source.destroy()
    }
}
