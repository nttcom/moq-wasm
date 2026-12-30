package com.nttcom.moqwasm

import com.nttcom.moqwasm.ffi.NoHandle
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.awaitCancellation

/** A [MediaSource] without a relay: it keeps what a publisher hands it. */
internal class FakeMediaSource : MediaSource(NoHandle) {
    val videos = AtomicInteger()

    /** Each audio packet's LOC Audio Level and voice activity. */
    val levels = mutableListOf<Pair<Int?, Boolean>>()

    override fun configureVideo(codec: String) {}

    override fun configureAudio(codec: String, sampleRate: UInt, channels: UByte, description: ByteArray?) {}

    override suspend fun keyframeRequest() = awaitCancellation()

    override fun pushVideo(data: ByteArray, timestampMicros: ULong) {
        videos.incrementAndGet()
    }

    override fun pushAudio(data: ByteArray, timestampMicros: ULong, level: UByte?, voiceActivity: Boolean) {
        synchronized(levels) { levels.add(level?.toInt() to voiceActivity) }
    }
}
