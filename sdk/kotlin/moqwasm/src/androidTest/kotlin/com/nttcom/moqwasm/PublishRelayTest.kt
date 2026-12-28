package com.nttcom.moqwasm

import android.graphics.Color
import android.graphics.Paint
import android.util.Log
import androidx.test.ext.junit.runners.AndroidJUnit4
import com.nttcom.moqwasm.ffi.BroadcastEvent as FfiBroadcastEvent
import com.nttcom.moqwasm.ffi.Retention as FfiRetention
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.isActive
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.filterIsInstance
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.take
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import kotlin.math.PI
import kotlin.math.abs
import kotlin.math.sin

@RunWith(AndroidJUnit4::class)
class PublishRelayTest {
    private fun sourceOptions(onDemand: Boolean = true) = MediaSourceOptions(
        video = "video",
        audio = "audio",
        label = "test",
        videoBitrate = 800_000uL,
        videoFramerate = 30u,
        onDemand = onDemand,
        audioDelivery = AudioDelivery.SUBGROUP,
    )

    @Test
    fun publishesGeneratedVideoAndAudioAndASecondSessionDecodesThem(): Unit = runBlocking {
        // Arrange
        val publisher = connectToRelay()
        val viewer = connectToRelay()
        val namespace = listOf("anon", "kotlin")
        val broadcast = publisher.createBroadcast(namespace).announce()
        val source = broadcast.addMediaSource(sourceOptions(onDemand = false))
        val videoOptions = VideoPublisherOptions(width = 640, height = 360, frameRate = 30, bitrate = 800_000, keyframeIntervalSeconds = 2)
        val video = VideoPublisher(source, videoOptions)
        val audio = AudioPublisher(source, AudioPublisherOptions(channels = 1, bitrate = 32_000))
        val watch = viewer.watchBroadcasts(namespace)
        val arrived = withTimeout(10_000) {
            watch.asFlow().first { it is FfiBroadcastEvent.Arrived } as FfiBroadcastEvent.Arrived
        }
        val remote = arrived.broadcast
        video.start()
        audio.start()

        val videoObjects = mutableListOf<Object>()
        val audioObjects = mutableListOf<Object>()
        val catalogCodec = arrayOfNulls<String>(1)
        val collector = launch(Dispatchers.Default) {
            val catalog = withTimeout(10_000) {
                remote.catalogs().asFlow().first { catalog ->
                    catalog.tracks().any { it.name == "video" } && catalog.tracks().any { it.name == "audio" }
                }
            }
            val videoTrack = catalog.tracks().first { it.name == "video" }
            catalogCodec[0] = videoTrack.codec
            Log.i("PublishRelayTest", "catalog video codec=${videoTrack.codec} size=${videoTrack.width}x${videoTrack.height}")
            val followedVideo = remote.follow("video", FollowOptions(128u, null))
            val followedAudio = remote.follow("audio", FollowOptions(128u, null))
            coroutineScope {
                launch {
                    followedVideo.asFlow().collect { synchronized(videoObjects) { videoObjects.add(it) } }
                }
                launch {
                    followedAudio.asFlow().collect { synchronized(audioObjects) { audioObjects.add(it) } }
                }
            }
        }

        // Act: publish generated pictures and a 440 Hz tone for about 5 s.
        val surface = video.inputSurface!!
        val width = videoOptions.width
        val height = videoOptions.height
        val paint = Paint().apply { color = Color.WHITE }
        val publishStart = System.nanoTime()
        val durationNanos = 5_000_000_000L
        var frames = 0
        var audioSent = 0
        // Audio has its own thread, as a microphone does: drawing must not delay it.
        val tone = launch(Dispatchers.IO) {
            val samples = ShortArray(960)
            while (audioSent * 20_000_000L < durationNanos) {
                while (System.nanoTime() - publishStart < audioSent * 20_000_000L) delay(1)
                for (i in samples.indices) {
                    val t = (audioSent * 960 + i) / 48_000.0
                    samples[i] = (sin(2 * PI * 440.0 * t) * 12_000).toInt().toShort()
                }
                audio.pushPcm(samples, publishStart + audioSent * 20_000_000L)
                audioSent++
            }
        }
        while (System.nanoTime() - publishStart < durationNanos) {
            if (System.nanoTime() - publishStart >= frames * 33_333_333L) {
                val canvas = surface.lockCanvas(null)
                try {
                    canvas.drawColor(Color.BLACK)
                    val barWidth = width / 5f
                    val x = (frames * width / 30f) % (width - barWidth)
                    canvas.drawRect(x, height * 0.1f, x + barWidth, height * 0.3f, paint)
                } finally {
                    surface.unlockCanvasAndPost(canvas)
                }
                frames++
            }
            delay(1)
        }
        tone.join()
        val publishEnd = System.nanoTime()
        Log.i("PublishRelayTest", "published $frames video frames and $audioSent audio frames in ${(publishEnd - publishStart) / 1_000_000} ms")
        delay(1_000)
        video.stop()
        audio.stop()
        collector.cancelAndJoin()
        Log.i("PublishRelayTest", "collected video=${videoObjects.size} audio=${audioObjects.size}")

        // Assert: catalog and objects arrived.
        val codec = catalogCodec[0]
        assertTrue("expected an avc1 codec from SPS, got $codec", codec != null && codec.startsWith("avc1."))
        val videos = synchronized(videoObjects) { videoObjects.toList() }
        val audios = synchronized(audioObjects) { audioObjects.toList() }
        assertTrue("expected video objects, got ${videos.size}", videos.size >= 60)
        assertTrue("expected audio objects, got ${audios.size}", audios.size >= 100)

        // Assert: video timestamps rise at real-time speed.
        val videoTimestamps = videos.mapNotNull { it.timestampMicros }.map { it.toLong() }
        assertTrue("video objects without timestamps", videoTimestamps.size == videos.size)
        for (i in 1 until videoTimestamps.size) {
            assertTrue("video timestamps must rise: ${videoTimestamps[i - 1]} -> ${videoTimestamps[i]}", videoTimestamps[i] > videoTimestamps[i - 1])
        }
        val wallSeconds = (publishEnd - publishStart) / 1_000_000_000.0
        val videoSpanSeconds = (videoTimestamps.last() - videoTimestamps.first()) / 1_000_000.0
        assertTrue("video timestamp span $videoSpanSeconds s is not real time over $wallSeconds s", abs(videoSpanSeconds - wallSeconds) < 0.75)

        // Assert: audio timestamps rise in steps of 20 ms frames (the publisher drops frames while its
        // encoder is behind), at real-time speed.
        val audioTimestamps = audios.mapNotNull { it.timestampMicros }.map { it.toLong() }
        assertTrue("audio objects without timestamps", audioTimestamps.size == audios.size)
        for (i in 1 until audioTimestamps.size) {
            val delta = audioTimestamps[i] - audioTimestamps[i - 1]
            val frames = (delta + 10_000) / 20_000
            assertTrue("audio timestamp delta $delta us is not whole 20 ms frames", frames >= 1 && abs(delta - frames * 20_000) <= 5_000)
        }
        val audioSpanSeconds = (audioTimestamps.last() - audioTimestamps.first()) / 1_000_000.0
        assertTrue("audio timestamp span $audioSpanSeconds s is not real time over $wallSeconds s", abs(audioSpanSeconds - wallSeconds) < 0.75)

        // Assert: the platform decoder decodes the pictures; size, movement and upright position.
        val firstKeyframe = videos.indexOfFirst { objectContainsKeyframe(it.payload) }
        assertTrue("no video keyframe was received", firstKeyframe >= 0)
        val decoded = VideoTestDecoder.decode(width, height, videos.drop(firstKeyframe))
        Log.i("PublishRelayTest", "decoded ${decoded.size} video frames; first=${decoded.firstOrNull()}")
        assertTrue("expected at least 30 decoded frames, got ${decoded.size}", decoded.size >= 30)
        assertTrue("expected size ${width}x$height", decoded.all { it.width == width && it.height == height })
        val brightFrames = decoded.filter { it.brightPixels > 1000 }
        assertTrue("the white bar was not decoded", brightFrames.isNotEmpty())
        val meanBrightY = brightFrames.map { it.brightY }.average()
        assertTrue("the picture is not upright: bar y=$meanBrightY", meanBrightY < height * 0.5)
        val brightXs = brightFrames.map { it.brightX }
        val distinctPositions = brightXs.map { (it / 10).toInt() }.toSet()
        assertTrue("the bar did not move: positions $distinctPositions", distinctPositions.size > 10)
        assertTrue("the bar did not move", brightXs.max() - brightXs.min() > width * 0.2)

        // Assert: the platform Opus decoder decodes the tone near 440 Hz.
        val pcm = AudioTestDecoder.decodeOpus(audios)
        Log.i("PublishRelayTest", "decoded ${pcm.size} pcm samples")
        assertTrue("expected decoded audio, got ${pcm.size} samples", pcm.size > 96_000)
        var rmsSum = 0.0
        for (sample in pcm) rmsSum += sample.toDouble() * sample
        val rms = kotlin.math.sqrt(rmsSum / pcm.size)
        assertTrue("the tone is silent (rms $rms)", rms > 500)
        val start = 14_400
        val end = minOf(pcm.size, start + 144_000)
        var crossings = 0
        for (i in start + 1 until end) {
            if (pcm[i - 1] < 0 && pcm[i] >= 0) crossings++
        }
        val frequency = crossings * 48_000.0 / (end - start)
        Log.i("PublishRelayTest", "tone frequency=$frequency Hz rms=$rms")
        assertTrue("expected about 440 Hz, got $frequency", abs(frequency - 440.0) < 30.0)

        broadcast.close()
        publisher.close()
        viewer.close()
    }


    @Test
    fun audioTimestampsKeepTheCaptureClockAcrossAGap(): Unit = runBlocking {
        // Arrange
        val publisher = connectToRelay()
        val viewer = connectToRelay()
        val namespace = listOf("anon", "gap")
        val broadcast = publisher.createBroadcast(namespace).announce()
        val source = broadcast.addMediaSource(sourceOptions(onDemand = false))
        val audio = AudioPublisher(source)
        audio.start()
        val watch = viewer.watchBroadcasts(namespace)
        val remote = withTimeout(10_000) {
            watch.asFlow().filterIsInstance<FfiBroadcastEvent.Arrived>().first().broadcast
        }
        val objects = Channel<Object>(Channel.UNLIMITED)
        val collector = launch(Dispatchers.Default) {
            withTimeout(10_000) { remote.catalogs().asFlow().first { it.tracks().any { track -> track.name == "audio" } } }
            remote.follow("audio", FollowOptions(128u, null)).asFlow().collect { objects.send(it) }
        }
        val start = System.nanoTime()
        val frame = ShortArray(960)

        // Act: 1 s of audio, then 1 s more that was captured after a 3 s gap, as after a mute.
        for (i in 0 until 50) {
            audio.pushPcm(frame, start + i * 20_000_000L)
            delay(20)
        }
        for (i in 200 until 250) {
            audio.pushPcm(frame, start + i * 20_000_000L)
            delay(20)
        }

        // Assert
        val timestamps = withTimeout(10_000) { List(90) { objects.receive().timestampMicros!!.toLong() } }
        val largestStep = timestamps.zipWithNext { a, b -> b - a }.max()
        assertTrue("the 3 s gap became a step of $largestStep us", largestStep in 2_900_000..3_100_000)

        collector.cancelAndJoin()
        audio.stop()
        broadcast.close()
        publisher.close()
        viewer.close()
    }

    @Test
    fun startTwiceAndStopDuringStartLeaveOneOrNoEncoder(): Unit = runBlocking {
        // Arrange
        val publisher = connectToRelay()
        val broadcast = publisher.createBroadcast(listOf("anon", "lifecycle")).announce()
        val source = broadcast.addMediaSource(sourceOptions())
        val video = VideoPublisher(source, VideoPublisherOptions(width = 640, height = 360))
        val audio = AudioPublisher(source)

        // Act / Assert: concurrent starts give one encoder, and stop releases it.
        listOf(launch(Dispatchers.IO) { video.start() }, launch(Dispatchers.IO) { video.start() }).joinAll()
        val surface = video.inputSurface!!
        video.start()
        assertEquals(surface, video.inputSurface)
        video.stop()
        video.stop()
        assertTrue("stop left the Surface", video.inputSurface == null && !surface.isValid)

        // A stop that overlaps a start leaves a publisher that stop() can still release.
        repeat(5) {
            val starting = launch(Dispatchers.IO) {
                video.start()
                audio.start()
            }
            video.stop()
            audio.stop()
            starting.join()
            video.stop()
            audio.stop()
            assertEquals(SourcePhase.Stopped, video.state.value.phase)
            assertEquals(SourcePhase.Stopped, audio.state.value.phase)
            assertTrue(video.inputSurface == null)
        }

        broadcast.close()
        publisher.close()
    }

    @Test
    fun aKeyframeRequestGivesAKeyframeWithin500ms(): Unit = runBlocking {
        // Arrange
        val publisher = connectToRelay()
        val viewer = connectToRelay()
        val namespace = listOf("anon", "keyframe")
        val broadcast = publisher.createBroadcast(namespace).announce()
        val source = broadcast.addMediaSource(sourceOptions())
        val videoOptions = VideoPublisherOptions(width = 640, height = 360, frameRate = 30, bitrate = 800_000, keyframeIntervalSeconds = 10)
        val video = VideoPublisher(source, videoOptions)
        video.start()
        val surface = video.inputSurface!!
        val paint = Paint().apply { color = Color.WHITE }
        val drawing = launch(Dispatchers.IO) {
            var frame = 0
            while (isActive) {
                val canvas = surface.lockCanvas(null)
                try {
                    canvas.drawColor(Color.BLACK)
                    val x = (frame * 15f) % (videoOptions.width - 100f)
                    canvas.drawRect(x, videoOptions.height * 0.1f, x + 100f, videoOptions.height * 0.3f, paint)
                } finally {
                    surface.unlockCanvasAndPost(canvas)
                }
                frame++
                delay(33)
            }
        }
        delay(800)

        // Act: a new subscriber asks for a keyframe; nothing periodic is due for 10 s.
        val start = System.nanoTime()
        val latencyNanos = withTimeout(5_000) {
            val subscription = viewer.subscribe(
                namespace,
                "video",
                SubscribeOptions(
                    filter = SubscribeFilter.LARGEST_OBJECT,
                    forward = true,
                    priority = 128u,
                    deliveryTimeoutMs = null,
                ),
            )
            try {
                var found = -1L
                while (found < 0) {
                    val obj = subscription.next()
                        ?: throw AssertionError("the subscription ended before a keyframe")
                    if (objectContainsKeyframe(obj.payload)) {
                        found = System.nanoTime() - start
                    }
                }
                found
            } finally {
                runCatching { subscription.destroy() }
            }
        }
        val latencyMs = latencyNanos / 1_000_000

        // Assert
        Log.i("PublishRelayTest", "keyframe arrived in ${latencyMs}ms")
        assertTrue("a keyframe took ${latencyMs}ms", latencyMs <= 500)

        drawing.cancelAndJoin()
        video.stop()
        broadcast.close()
        publisher.close()
        viewer.close()
    }

    @Test
    fun streamHelpersUnsubscribeAndDropTheirObjectOnCancel(): Unit = runBlocking {
        // Arrange: a raw track and a broadcast for subscriptions and watches.
        val publisher = connectToRelay()
        val viewer = connectToRelay()
        val namespace = listOf("anon", "cancel")
        val broadcast = publisher.createBroadcast(namespace).announce()
        val remoteWatch = viewer.watchBroadcasts(namespace)
        val arrived = withTimeout(10_000) {
            remoteWatch.asFlow().first { it is FfiBroadcastEvent.Arrived } as FfiBroadcastEvent.Arrived
        }
        val remote = arrived.broadcast

        // Subscription: collect one object, cancel the flow, and see the publisher lose its subscriber.
        val writer = publisher.publishTrack(
            namespace,
            "track",
            PublishTrackOptions(
                retention = FfiRetention.ForMs(1_000uL),
                publish = false,
                datagram = false,
                priority = 128u,
                onDemand = false,
            ),
        )
        val subscription = viewer.subscribe(
            namespace,
            "track",
            SubscribeOptions(SubscribeFilter.LARGEST_OBJECT, true, 128u, null),
        )
        val received = kotlinx.coroutines.CompletableDeferred<Unit>()
        val subscriptionCollector = launch(Dispatchers.Default) {
            subscription.asFlow().collect {
                if (!received.isCompleted) received.complete(Unit)
            }
        }
        withTimeout(5_000) {
            while (!received.isCompleted) {
                writer.writeGroup(byteArrayOf(1))
                delay(50)
            }
        }
        subscriptionCollector.cancelAndJoin()
        assertTrue("the subscription object was not destroyed", subscription.uniffiIsDestroyed)
        var unsubscribed = false
        val deadline = System.nanoTime() + 3_000_000_000L
        while (System.nanoTime() < deadline) {
            val taken = writer.writeGroup(byteArrayOf(2))
            if (taken == null) {
                unsubscribed = true
                break
            }
            delay(50)
        }
        assertTrue("the publisher still has a subscriber after cancelling the flow", unsubscribed)

        // CatalogStream.
        val catalogStream = remote.catalogs()
        val catalogJob = launch(Dispatchers.Default, start = CoroutineStart.UNDISPATCHED) {
            catalogStream.asFlow().collect {}
        }
        catalogJob.cancelAndJoin()
        assertTrue("CatalogStream was not destroyed", catalogStream.uniffiIsDestroyed)

        // FollowedTrack.
        val followed = remote.follow("video", FollowOptions(128u, null))
        val followedJob = launch(Dispatchers.Default, start = CoroutineStart.UNDISPATCHED) {
            followed.asFlow().collect {}
        }
        followedJob.cancelAndJoin()
        assertTrue("FollowedTrack was not destroyed", followed.uniffiIsDestroyed)

        // BroadcastWatch: cancel a watch that is suspended in next().
        val cancelledWatch = viewer.watchBroadcasts(listOf("anon", "cancel-none"))
        val watchJob = launch(Dispatchers.Default, start = CoroutineStart.UNDISPATCHED) {
            cancelledWatch.asFlow().collect {}
        }
        watchJob.cancelAndJoin()
        assertTrue("BroadcastWatch was not destroyed", cancelledWatch.uniffiIsDestroyed)

        // LogStream.
        val logs = setLogSink(LogLevel.INFO, false)
        val logJob = launch(Dispatchers.Default, start = CoroutineStart.UNDISPATCHED) {
            logs.asFlow().collect {}
        }
        logJob.cancelAndJoin()
        assertTrue("LogStream was not destroyed", logs.uniffiIsDestroyed)

        remoteWatch.destroy()
        broadcast.close()
        publisher.close()
        viewer.close()
    }

    companion object {
        fun objectContainsKeyframe(payload: ByteArray): Boolean {
            for (nal in annexBNals(payload)) {
                if ((nal[0].toInt() and 0x1F) == 5) return true
            }
            return false
        }
    }
}
