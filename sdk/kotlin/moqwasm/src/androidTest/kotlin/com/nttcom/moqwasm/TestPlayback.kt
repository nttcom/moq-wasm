package com.nttcom.moqwasm

import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ImageFormat
import android.graphics.Paint
import android.media.ImageReader
import android.os.Handler
import android.os.HandlerThread
import java.util.concurrent.ConcurrentHashMap
import kotlin.math.PI
import kotlin.math.abs
import kotlin.math.sin
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.TimeoutCancellationException
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeout

internal const val PICTURE_WIDTH = 640
internal const val PICTURE_HEIGHT = 360
private const val FRAME_NANOS = 1_000_000_000L / 30
private const val AUDIO_FRAME_NANOS = 20_000_000L
private const val SECOND_NANOS = 1_000_000_000L
private const val COUNTER_BITS = 14
private const val BLOCK = 40

/** An Opus packet of a TOC byte alone (20 ms, CELT, mono): a frame the encoder did not send. */
private val DTX_PACKET = byteArrayOf(0xF8.toByte())

/** A white and a black guard block, then the frame counter as black and white blocks. */
private fun drawCounter(canvas: Canvas, counter: Int, paint: Paint) {
    canvas.drawColor(Color.BLACK)
    val bits = 1 or (counter shl 2)
    for (bit in 0 until COUNTER_BITS + 2) {
        if (bits and (1 shl bit) == 0) continue
        val x = (bit * BLOCK).toFloat()
        canvas.drawRect(x, 160f, x + BLOCK, 160f + BLOCK, paint)
    }
}

/** The counter in a picture of which [brightness] (0 to 255) gives a pixel; null without the guard blocks. */
internal fun readCounter(brightness: (x: Int, y: Int) -> Int): Int? {
    var bits = 0
    for (bit in 0 until COUNTER_BITS + 2) {
        if (brightness(bit * BLOCK + BLOCK / 2, 160 + BLOCK / 2) > 128) bits = bits or (1 shl bit)
    }
    return if (bits and 3 == 1) bits shr 2 else null
}

/**
 * Publishes a frame counter at 30 fps and silence with a 5 ms click at every
 * whole second, both stamped with their capture time. Audio is pushed
 * [audioLeadNanos] before its capture time.
 */
internal class TestPublisher private constructor(
    private val session: Session,
    private val broadcast: LocalBroadcast,
    val video: VideoPublisher,
    val audio: AudioPublisher,
    private val source: MediaSource,
    private val audioLeadNanos: Long,
) {
    /** When the first frame and the first click were captured. */
    val startNanos = System.nanoTime() + 200_000_000L + audioLeadNanos

    /** Each frame's capture time, `System.nanoTime()`. */
    val captured = ConcurrentHashMap<Int, Long>()

    /** While true, audio sends what an Opus encoder sends in silence: a 1-byte packet every 400 ms. */
    @Volatile
    var dtx = false

    /** How long after its place in the 30 fps schedule frame [counter] was captured. */
    fun lateNanos(counter: Int): Long = captured.getValue(counter) - (startNanos + counter * FRAME_NANOS)
    private val jobs = mutableListOf<Job>()

    private fun run(scope: CoroutineScope) {
        val surface = video.inputSurface!!
        val paint = Paint().apply { color = Color.WHITE }
        jobs += scope.launch(Dispatchers.IO) {
            var frame = 0
            while (isActive) {
                until(startNanos + frame * FRAME_NANOS)
                val canvas = surface.lockCanvas(null)
                try {
                    drawCounter(canvas, frame, paint)
                } finally {
                    captured[frame] = System.nanoTime()
                    surface.unlockCanvasAndPost(canvas)
                }
                frame++
            }
        }
        jobs += scope.launch(Dispatchers.IO) {
            var chunk = 0L
            val samples = ShortArray(960)
            var silentChunks = 0
            while (isActive) {
                val captureNanos = startNanos + chunk * AUDIO_FRAME_NANOS
                until(captureNanos - audioLeadNanos)
                if (dtx) {
                    if (silentChunks++ % 20 == 0) {
                        source.pushAudio(DTX_PACKET, CaptureClock.toUnixMicros(captureNanos).toULong(), null, false)
                    }
                    chunk++
                    continue
                }
                silentChunks = 0
                for (i in samples.indices) {
                    val inSecond = (chunk * AUDIO_FRAME_NANOS + i * SECOND_NANOS / 48_000) % SECOND_NANOS
                    // A 2 kHz burst that starts at the second.
                    samples[i] = if (inSecond < 5_000_000L) {
                        (sin(2 * PI * 2_000.0 * inSecond / 1e9 + PI / 2) * 24_000).toInt().toShort()
                    } else {
                        0
                    }
                }
                audio.pushPcm(samples, captureNanos)
                chunk++
            }
        }
    }

    private suspend fun until(nanos: Long) {
        while (System.nanoTime() < nanos) delay(1)
    }

    suspend fun close() {
        jobs.forEach { it.cancelAndJoin() }
        audio.stop()
        video.stop()
        broadcast.close()
        session.close()
        session.closed()
    }

    companion object {
        suspend fun start(scope: CoroutineScope, namespace: List<String>, audioLeadNanos: Long = 0): TestPublisher {
            val session = connectToRelay()
            val broadcast = session.createBroadcast(namespace).announce()
            val source = broadcast.addMediaSource(
                MediaSourceOptions(
                    video = "video",
                    audio = "audio",
                    label = "test",
                    videoBitrate = 800_000uL,
                    videoFramerate = 30u,
                    onDemand = false,
                    audioDelivery = AudioDelivery.SUBGROUP,
                ),
            )
            val video = VideoPublisher(source, VideoPublisherOptions(PICTURE_WIDTH, PICTURE_HEIGHT, 30, 800_000, 2))
            val audio = AudioPublisher(source)
            video.start()
            audio.start()
            return TestPublisher(session, broadcast, video, audio, source, audioLeadNanos).also { it.run(scope) }
        }
    }
}

/** A counter picture as a player handed it to its output. */
internal data class ShownPicture(val counter: Int, val dueNanos: Long, val seenNanos: Long)

/** A [VideoOutput] that reads each picture's counter and the time it was handed over for. */
internal class PictureSink : VideoOutput, AutoCloseable {
    private val thread = HandlerThread("test-pictures").apply { start() }
    private val reader = ImageReader.newInstance(PICTURE_WIDTH, PICTURE_HEIGHT, ImageFormat.YUV_420_888, 8)
    private val shown = mutableListOf<ShownPicture>()

    @Volatile
    var size: Pair<Int, Int>? = null

    init {
        reader.setOnImageAvailableListener({ source ->
            while (true) {
                val image = source.acquireNextImage() ?: break
                image.use {
                    val luma = it.planes[0]
                    val counter = readCounter { x, y ->
                        luma.buffer.get(y * luma.rowStride + x * luma.pixelStride).toInt() and 0xFF
                    } ?: return@use
                    synchronized(shown) { shown.add(ShownPicture(counter, it.timestamp, System.nanoTime())) }
                }
            }
        }, Handler(thread.looper))
    }

    override fun surface() = reader.surface

    override fun videoSizeChanged(width: Int, height: Int) {
        size = width to height
    }

    fun pictures(): List<ShownPicture> = synchronized(shown) { shown.toList() }

    override fun close() {
        thread.quitSafely()
        thread.join()
        reader.close()
    }
}

/** Where clicks start in the PCM that goes by, on the clock of its timestamps. */
internal class ClickDetector {
    private val found = mutableListOf<Long>()
    private var lastLoud = 0L

    /** [start] is the time of the first frame of [samples], in units of [perSecond]. */
    fun feed(samples: FloatArray, channels: Int, start: Long, perSecond: Long) {
        for (frame in 0 until samples.size / channels) {
            if (abs(samples[frame * channels]) < 0.2f) continue
            val time = start + frame * perSecond / 48_000
            synchronized(found) {
                if (time - lastLoud > perSecond / 2) found.add(time)
                lastLoud = time
            }
        }
    }

    fun clicks(): List<Long> = synchronized(found) { found.toList() }
}

internal suspend fun awaitTrue(what: String, timeoutMillis: Long = 10_000, condition: () -> Boolean) {
    try {
        withTimeout(timeoutMillis) {
            while (!condition()) delay(10)
        }
    } catch (error: TimeoutCancellationException) {
        throw AssertionError("timed out: $what")
    }
}
