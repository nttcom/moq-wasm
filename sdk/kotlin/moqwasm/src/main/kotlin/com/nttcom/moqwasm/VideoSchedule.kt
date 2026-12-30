package com.nttcom.moqwasm

import com.nttcom.moqwasm.ffi.VideoDue
import com.nttcom.moqwasm.ffi.VideoStep

/** How long before its time a frame is given to the decoder. */
private const val DECODE_AHEAD_NANOS = 100_000_000L

/** Frames that wait at once; beyond it the oldest is decoded and not shown. */
private const val WAITING_FRAMES_LIMIT = 1_200

/** How long before its time a picture is handed to the Surface, which shows it then. */
private const val RELEASE_AHEAD_NANOS = 40_000_000L

/**
 * The steps that wait for the video decoder, in decoding order. Frames wait
 * compressed until shortly before their time, so a long buffer holds no pile of
 * decoded pictures.
 */
internal class VideoSchedule(private val videoDue: (captureMicros: Long) -> VideoDue) {
    class Entry(val step: VideoStep) {
        /** When to show the frame, or when to ask again while [warming]. */
        var atNanos = 0L
        var warming = false
        var hidden = false

        /** Set by [take]: when to show the frame, null when it is only decoded. */
        var showAtNanos: Long? = null
    }

    private val entries = ArrayDeque<Entry>()

    /** Takes a `Configure` or a `Decode`. */
    fun add(step: VideoStep, nowNanos: Long) {
        val entry = Entry(step)
        if (step is VideoStep.Decode) ask(entry, step.captureMicros, nowNanos)
        entries.addLast(entry)
    }

    /** Drops the waiting frames: the next one is a keyframe. */
    fun flush() {
        entries.removeAll { it.step is VideoStep.Decode }
    }

    /** Takes the oldest step if it, or a frame behind it, is due soon. */
    fun take(nowNanos: Long): Entry? {
        for (entry in entries) {
            val step = entry.step
            if (step is VideoStep.Decode && entry.warming && entry.atNanos <= nowNanos) {
                ask(entry, step.captureMicros, nowNanos)
                // Still warming: the engine's time may round to now.
                if (entry.warming && entry.atNanos <= nowNanos) entry.atNanos = nowNanos + 1_000_000
            }
        }
        val head = entries.firstOrNull() ?: return null
        val overflow = entries.size > WAITING_FRAMES_LIMIT
        val isDue = head.step !is VideoStep.Decode || overflow ||
            entries.any { it.step is VideoStep.Decode && !it.warming && it.atNanos - DECODE_AHEAD_NANOS <= nowNanos }
        if (!isDue) return null
        entries.removeFirst()
        head.showAtNanos = head.atNanos.takeUnless { head.hidden || head.warming || overflow }
        return head
    }

    /** Puts back what the decoder could not take yet. */
    fun putBack(entry: Entry) = entries.addFirst(entry)

    private fun ask(entry: Entry, captureMicros: Long, nowNanos: Long) {
        entry.warming = false
        when (val due = videoDue(captureMicros)) {
            is VideoDue.At -> {
                entry.atNanos = due.localMicros * 1_000
                overtake(captureMicros, entry.atNanos)
            }
            is VideoDue.WarmingUp -> {
                entry.atNanos = due.warmAtMicros * 1_000
                entry.warming = true
            }
            VideoDue.Late -> {
                entry.atNanos = nowNanos
                entry.hidden = true
            }
        }
    }

    /**
     * The engine moved its clock ahead: waiting frames captured before this one
     * but due after it are only decoded, so that none is shown after it.
     */
    private fun overtake(captureMicros: Long, atNanos: Long) {
        for (entry in entries) {
            val step = entry.step
            if (step is VideoStep.Decode && !entry.warming && step.captureMicros < captureMicros && entry.atNanos > atNanos) {
                entry.hidden = true
            }
        }
    }
}

/**
 * The pictures between the decoder's input and the Surface. A picture is named
 * by the index of its output buffer.
 */
internal class PictureQueue {
    class Picture(val index: Int, val captureMicros: Long, val dueNanos: Long)

    /** The times of the frames the decoder holds, by capture time. */
    private val dues = HashMap<Long, Long>()

    /** Decoded pictures that wait for their time, in output order. */
    private val waiting = ArrayDeque<Picture>()

    /** The latest time of a picture handed to the Surface. */
    private var handedUntilNanos = 0L

    /** Whether nothing decoded is left to show. */
    fun isShown(nowNanos: Long) = waiting.isEmpty() && nowNanos >= handedUntilNanos

    /** A frame that is to be shown at [showAtNanos] went into the decoder. */
    fun fed(captureMicros: Long, showAtNanos: Long) {
        dues[captureMicros] = showAtNanos
    }

    /** Takes a picture the decoder gave out; returns the buffers that are not shown. */
    fun decoded(index: Int, captureMicros: Long): List<Int> {
        val due = dues.remove(captureMicros) ?: return listOf(index)
        // One captured earlier and due later is never shown after this one.
        val overtaken = waiting.filter { it.captureMicros < captureMicros && it.dueNanos > due }
        waiting.removeAll(overtaken.toSet())
        waiting.addLast(Picture(index, captureMicros, due))
        return overtaken.map { it.index }
    }

    /** The next picture to hand to the Surface. */
    fun next(nowNanos: Long): Picture? {
        val head = waiting.firstOrNull() ?: return null
        if (head.dueNanos - RELEASE_AHEAD_NANOS > nowNanos) return null
        handedUntilNanos = maxOf(handedUntilNanos, head.dueNanos)
        return waiting.removeFirst()
    }

    /** Forgets every picture, as the decoder did. */
    fun clear() {
        dues.clear()
        waiting.clear()
    }
}
