package com.nttcom.moqwasm

import android.Manifest
import android.graphics.PixelFormat
import android.media.ImageReader
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.rule.GrantPermissionRule
import com.nttcom.moqwasm.ffi.BroadcastEvent as FfiBroadcastEvent
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import java.util.concurrent.atomic.AtomicInteger

@RunWith(AndroidJUnit4::class)
class CaptureRelayTest {
    @get:Rule
    val permissions: GrantPermissionRule =
        GrantPermissionRule.grant(Manifest.permission.CAMERA, Manifest.permission.RECORD_AUDIO)

    @Test
    fun cameraSourcePublishesTheEmulatorsCamera(): Unit = runBlocking {
        // Arrange
        val publisher = connectToRelay()
        val viewer = connectToRelay()
        val namespace = listOf("anon", "camera")
        val broadcast = publisher.createBroadcast(namespace).announce()
        val source = broadcast.addMediaSource(
            MediaSourceOptions(
                video = "video",
                audio = null,
                label = "camera",
                videoBitrate = 800_000uL,
                videoFramerate = 30u,
                onDemand = true,
                audioDelivery = AudioDelivery.SUBGROUP,
            ),
        )
        val width = 640
        val height = 360
        val video = VideoPublisher(source, VideoPublisherOptions(width = width, height = height, frameRate = 30, bitrate = 800_000, keyframeIntervalSeconds = 2))
        video.start()
        val watch = viewer.watchBroadcasts(namespace)
        val arrived = withTimeout(10_000) {
            watch.asFlow().first { it is FfiBroadcastEvent.Arrived } as FfiBroadcastEvent.Arrived
        }
        val remote = arrived.broadcast
        val objects = mutableListOf<Object>()
        val collector = launch(Dispatchers.Default) {
            val catalog = withTimeout(10_000) {
                remote.catalogs().asFlow().first { catalog -> catalog.tracks().any { it.name == "video" } }
            }
            Log.i("CaptureRelayTest", "camera catalog codec=${catalog.tracks().first { it.name == "video" }.codec}")
            remote.follow("video", FollowOptions(128u, null)).asFlow().collect {
                synchronized(objects) { objects.add(it) }
            }
        }
        val camera = CameraSource(
            CameraSourceOptions(position = CameraPosition.Back, width = width, height = height, frameRate = 30),
        )

        val previewThread = HandlerThread("preview").apply { start() }
        val preview = ImageReader.newInstance(320, 240, PixelFormat.RGBA_8888, 2)
        val previewFrames = AtomicInteger()
        preview.setOnImageAvailableListener(
            { reader -> reader.acquireLatestImage()?.use { previewFrames.incrementAndGet() } },
            Handler(previewThread.looper),
        )

        // Act: start the camera with a preview, and switch cameras halfway through about 3 s.
        withTimeout(10_000) { camera.start(video) { preview.surface } }
        delay(1_500)
        camera.switchCamera()
        val beforeSwitch = synchronized(objects) { objects.size }
        delay(1_500)
        val afterSwitch = synchronized(objects) { objects.size }
        Log.i("CaptureRelayTest", "camera state=${camera.state.value}, collected ${synchronized(objects) { objects.size }} objects")
        camera.stop()

        // Assert
        delay(300)
        collector.cancelAndJoin()
        val received = synchronized(objects) { objects.toList() }
        assertTrue("expected camera objects, got ${received.size}", received.size >= 10)
        assertTrue("no pictures after switching to the front camera", afterSwitch - beforeSwitch >= 5)
        val timestamps = received.mapNotNull { it.timestampMicros }.map { it.toLong() }
        assertTrue("camera objects without timestamps", timestamps.size == received.size)
        for (i in 1 until timestamps.size) {
            assertTrue("camera timestamps must rise", timestamps[i] > timestamps[i - 1])
        }
        val nowMicros = System.currentTimeMillis() * 1_000L
        assertTrue(
            "camera timestamps are not Unix capture time: ${timestamps.first()} vs $nowMicros",
            kotlin.math.abs(timestamps.first() - nowMicros) < 120_000_000L,
        )
        // The median: switching cameras leaves one long gap.
        val medianDelta = timestamps.zipWithNext { a, b -> b - a }.sorted()[timestamps.size / 2 - 1]
        assertTrue("camera frame interval $medianDelta us is not about 33 ms", medianDelta in 15_000L..80_000L)
        val firstKeyframe = received.indexOfFirst { PublishRelayTest.objectContainsKeyframe(it.payload) }
        assertTrue("no keyframe from the camera", firstKeyframe >= 0)
        val decoded = VideoTestDecoder.decode(width, height, received.drop(firstKeyframe))
        Log.i("CaptureRelayTest", "decoded ${decoded.size} camera frames; first=${decoded.firstOrNull()}")
        assertTrue("expected decoded camera frames, got ${decoded.size}", decoded.size >= 5)
        assertTrue("expected ${width}x$height frames", decoded.all { it.width == width && it.height == height })
        assertTrue("the camera frames are black", decoded.any { it.meanLuma > 2 })

        assertTrue("no preview pictures: ${previewFrames.get()}", previewFrames.get() >= 10)

        video.stop()
        preview.close()
        previewThread.quitSafely()
        broadcast.close()
        publisher.close()
        viewer.close()
    }

    @Test
    fun microphoneSourceStartsAndPublishes(): Unit = runBlocking {
        // Arrange
        val publisher = connectToRelay()
        val viewer = connectToRelay()
        val namespace = listOf("anon", "microphone")
        val broadcast = publisher.createBroadcast(namespace).announce()
        val source = broadcast.addMediaSource(
            MediaSourceOptions(
                video = "video",
                audio = "audio",
                label = "microphone",
                videoBitrate = null,
                videoFramerate = null,
                onDemand = false,
                audioDelivery = AudioDelivery.SUBGROUP,
            ),
        )
        val audio = AudioPublisher(source, AudioPublisherOptions(channels = 1, bitrate = 32_000))
        audio.start()
        val microphone = MicrophoneSource(MicrophoneSourceOptions(MicrophoneMode.Media))
        val watch = viewer.watchBroadcasts(namespace)
        val arrived = withTimeout(10_000) {
            watch.asFlow().first { it is FfiBroadcastEvent.Arrived } as FfiBroadcastEvent.Arrived
        }
        val remote = arrived.broadcast
        val objects = mutableListOf<Object>()
        val collector = launch(Dispatchers.Default) {
            val catalog = withTimeout(10_000) {
                remote.catalogs().asFlow().first { catalog -> catalog.tracks().any { it.name == "audio" } }
            }
            Log.i("CaptureRelayTest", "microphone catalog audio=${catalog.tracks().first { it.name == "audio" }.codec}")
            remote.follow("audio", FollowOptions(128u, null)).asFlow().collect {
                synchronized(objects) { objects.add(it) }
            }
        }

        // Act
        microphone.start(audio)
        delay(2_000)
        Log.i("CaptureRelayTest", "microphone state=${microphone.state.value}, collected ${synchronized(objects) { objects.size }} objects")
        microphone.stop()

        // Assert
        delay(300)
        collector.cancelAndJoin()
        val received = synchronized(objects) { objects.toList() }
        assertTrue("expected microphone objects, got ${received.size}", received.size >= 20)
        assertTrue("empty audio packets", received.all { it.payload.isNotEmpty() })
        val timestamps = received.mapNotNull { it.timestampMicros }.map { it.toLong() }
        assertTrue("audio objects without timestamps", timestamps.size == received.size)
        for (i in 1 until timestamps.size) {
            assertTrue("timestamps must rise", timestamps[i] > timestamps[i - 1])
        }
        val pcm = AudioTestDecoder.decodeOpus(received)
        assertTrue("the microphone packets did not decode: ${pcm.size} samples", pcm.size > 960 * 10)

        audio.stop()
        broadcast.close()
        publisher.close()
        viewer.close()
    }
}
