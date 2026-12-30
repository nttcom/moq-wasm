package com.nttcom.moqwasm

import android.Manifest
import android.content.Intent
import android.graphics.Color
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Debug
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.util.Log
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import androidx.test.ext.junit.rules.ActivityScenarioRule
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.rule.GrantPermissionRule
import kotlin.math.abs
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

private const val TAG = "PlayerRelayTest"
private const val NANOS = 1_000_000_000L

@RunWith(AndroidJUnit4::class)
class PlayerRelayTest {
    /** Players receive video only while the app has a started Activity. */
    @get:Rule
    val activity = ActivityScenarioRule(TestActivity::class.java)

    @get:Rule
    val permissions: GrantPermissionRule = GrantPermissionRule.grant(Manifest.permission.RECORD_AUDIO)

    /** A publisher, a viewer session, and whatever the test adds; all closed afterwards. */
    private class Stage(
        val scope: CoroutineScope,
        val namespace: List<String>,
        var publisher: TestPublisher,
        val viewer: Session,
    ) {
        private val opened = mutableListOf<AutoCloseable>()

        fun player(sink: PictureSink?): LivePlayer =
            LivePlayer(viewer, namespace).also {
                it.output = sink
                opened.add(it)
            }

        fun sink(): PictureSink = PictureSink().also(opened::add)

        suspend fun close() {
            // Players first: they draw into the sinks.
            opened.filterIsInstance<LivePlayer>().forEach { it.close() }
            opened.filterIsInstance<PictureSink>().forEach { it.close() }
            publisher.close()
            viewer.close()
        }
    }

    private fun onStage(name: String, test: suspend Stage.() -> Unit): Unit = runBlocking {
        val namespace = listOf("anon", "player-$name-${System.nanoTime()}")
        val stage = Stage(this, namespace, TestPublisher.start(this, namespace), connectToRelay())
        try {
            stage.test()
        } finally {
            stage.close()
        }
    }

    @Test
    fun aPlayerShowsAPictureSoonAndThenCountsAtRealTimeSpeed() = onStage("counter") {
        // Arrange: the publisher has been running for a while.
        awaitTrue("the publisher runs") { publisher.captured.size > 45 }
        val sink = sink()

        // Act
        val openedAt = System.nanoTime()
        val player = player(sink)
        awaitTrue("the first picture", 5_000) { sink.pictures().isNotEmpty() }
        val firstMillis = (sink.pictures().first().seenNanos - openedAt) / 1_000_000
        awaitTrue("5 s of pictures") { sink.pictures().size > 160 }

        // Assert
        val pictures = sink.pictures()
        val counters = pictures.map { it.counter }
        assertTrue("out of order: $counters", counters.zipWithNext().all { (a, b) -> b > a })
        // The last 4 s: the start catches up with the live edge.
        val steady = pictures.takeLast(120)
        val seconds = (steady.last().dueNanos - steady.first().dueNanos) / 1e9
        val rate = (steady.last().counter - steady.first().counter) / seconds
        Log.i(TAG, "first picture after $firstMillis ms, $rate counters/s, state ${player.states.value}, ${player.stats()}")
        assertTrue("the first picture took $firstMillis ms", firstMillis < 2_000)
        assertTrue("$rate counters per second", rate in 27.0..33.0)
        assertEquals(PICTURE_WIDTH to PICTURE_HEIGHT, sink.size)
        assertEquals(PlayerStatus.PLAYING, player.states.value.status)
    }

    @Test
    fun aMarkedPictureIsDueWhenItsClickIsHeard() = onStage("av") {
        // Arrange
        val sink = sink()
        val heard = ClickDetector()
        val player = player(sink)
        player.audio.tap = { samples, heardAt -> heard.feed(samples, 2, heardAt, NANOS) }

        // Act
        awaitTrue("8 s of clicks", 20_000) { heard.clicks().size > 8 }

        // Assert: the picture captured with a click is due when the click is heard.
        val clicks = heard.clicks().drop(2)
        val offsets = sink.pictures().filter { it.counter % 30 == 0 }.mapNotNull { picture ->
            // Without what the test itself drew late: the click was captured on time.
            val due = picture.dueNanos - publisher.lateNanos(picture.counter)
            val click = clicks.minByOrNull { abs(it - due) } ?: return@mapNotNull null
            (due - click).takeIf { abs(it) < NANOS / 2 }?.let { it / 1_000_000 }
        }
        Log.i(TAG, "A/V offsets (ms): $offsets, ${player.stats()}")
        assertTrue("too few marked pictures: $offsets", offsets.size >= 4)
        assertTrue("A/V offsets $offsets ms", offsets.all { abs(it) < 40 })
    }

    @Test
    fun aClickComesOutOfTheDecoderAtItsCaptureTime(): Unit = runBlocking {
        // Arrange: the broadcast stamps capture time plus the delay of the first
        // sample pushed; audio pushed ahead of its capture time has none.
        val namespace = listOf("anon", "player-decoder-${System.nanoTime()}")
        val publisher = TestPublisher.start(this, namespace, audioLeadNanos = 300_000_000L)
        val viewer = connectToRelay()
        val player = LivePlayer(viewer, namespace)
        val decoded = ClickDetector()

        // Act
        player.audioDecoder.tap = { captureMicros, pcm, channels -> decoded.feed(pcm, channels, captureMicros, 1_000_000L) }
        awaitTrue("5 decoded clicks", 20_000) { decoded.clicks().size > 5 }

        // Assert
        val firstClickMicros = CaptureClock.toUnixMicros(publisher.startNanos)
        val errors = decoded.clicks().drop(1).map { Math.floorMod(it - firstClickMicros + 500_000, 1_000_000L) - 500_000 }
        Log.i(TAG, "decoded click capture errors (us): $errors")
        assertTrue("decoder delay shifts capture times: $errors us", errors.all { abs(it) < 5_000 })
        player.close()
        publisher.close()
        viewer.close()
    }

    @Test
    fun steadyPlaybackForTwentySecondsHasNoAudioBreaks() = onStage("steady") {
        // Arrange
        val sink = sink()
        val player = player(sink)
        awaitTrue("playback") { sink.pictures().isNotEmpty() }

        // Act
        delay(20_000)

        // Assert
        val stats = player.stats()
        Log.i(TAG, "after 20 s: ${sink.pictures().size} pictures, $stats")
        assertEquals("audio breaks: $stats", 0u, stats.audioBreaks)
        // Advancing all along; a loaded emulator encodes fewer than 30 pictures a second.
        val advanced = sink.pictures().let { it.last().counter - it.first().counter }
        assertTrue("pictures advanced $advanced frames", advanced > 500)
    }

    @Test
    fun anOpusDtxSilenceIsNotAnAudioBreak() = onStage("dtx") {
        // Arrange
        val player = player(null)
        val heard = ClickDetector()
        player.audio.tap = { samples, heardAt -> heard.feed(samples, 2, heardAt, NANOS) }
        awaitTrue("sound", 20_000) { heard.clicks().size > 3 }

        // Act: 2 s of DTX, then sound again.
        // What the DTX does to playback is still to be played: the buffer holds the sound before it.
        publisher.dtx = true
        val breaksBefore = player.stats().audioBreaks
        delay(2_000)
        publisher.dtx = false
        val clicksBefore = heard.clicks().size
        awaitTrue("sound again") { heard.clicks().size > clicksBefore + 2 }

        // Assert
        val stats = player.stats()
        Log.i(TAG, "after the DTX silence: $stats")
        assertEquals("audio breaks: $stats", breaksBefore, stats.audioBreaks)
    }

    @Test
    fun playbackGoesOnByItselfWhenThePublisherComesBack() = onStage("restart") {
        // Arrange
        val sink = sink()
        val player = player(sink)
        val heard = ClickDetector()
        player.audio.tap = { samples, heardAt -> heard.feed(samples, 2, heardAt, NANOS) }
        awaitTrue("playback") { sink.pictures().size > 30 }

        // Act
        publisher.close()
        awaitTrue("the player notices", 15_000) { player.states.value.status == PlayerStatus.WAITING }
        val before = sink.pictures().size
        val clicksBefore = heard.clicks().size
        publisher = TestPublisher.start(scope, namespace)

        // Assert
        awaitTrue("pictures again", 15_000) { sink.pictures().size > before + 30 }
        awaitTrue("sound again") { heard.clicks().size > clicksBefore + 1 }
        assertEquals(PlayerStatus.PLAYING, player.states.value.status)
    }

    @Test
    fun resumeBringsTheSoundBackAfterAnotherAppTookTheFocusForGood() = onStage("focus") {
        // Arrange
        val player = player(null)
        val heard = ClickDetector()
        player.audio.tap = { samples, heardAt -> heard.feed(samples, 2, heardAt, NANOS) }
        awaitTrue("sound", 20_000) { heard.clicks().size > 1 }
        val manager = AudioMode.audioManager()
        val transient = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT)
            .setOnAudioFocusChangeListener {}.build()
        val permanent = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setOnAudioFocusChangeListener {}.build()

        // Act / Assert: a transient loss followed by a permanent one is reported.
        assertEquals(AudioManager.AUDIOFOCUS_REQUEST_GRANTED, manager.requestAudioFocus(transient))
        assertEquals(AudioManager.AUDIOFOCUS_REQUEST_GRANTED, manager.requestAudioFocus(permanent))
        awaitTrue("the loss is reported") { player.states.value.error?.contains("audio focus") == true }
        manager.abandonAudioFocusRequest(permanent)
        manager.abandonAudioFocusRequest(transient)

        // Act / Assert: a new request brings the sound back.
        player.resume()
        awaitTrue("the error is gone") { player.states.value.error == null }
    }

    @Test
    fun aRenderThatThrowsDoesNotEndTheAudio() = onStage("render") {
        // Arrange
        val player = player(null)
        val heard = ClickDetector()
        var thrown = false

        // Act
        player.audio.tap = { samples, heardAt ->
            if (!thrown) {
                thrown = true
                throw IllegalStateException("a render that fails")
            }
            heard.feed(samples, 2, heardAt, NANOS)
        }

        // Assert
        awaitTrue("sound after the failure", 20_000) { heard.clicks().size > 1 }
    }

    @Test
    fun resumingAfterAPauseIsLiveAgain() = onStage("pause") {
        // Arrange
        val sink = sink()
        val player = player(sink)
        awaitTrue("playback") { sink.pictures().size > 90 }
        // From capture to the time a picture is due, the median of the last second's.
        fun behindMillis() = sink.pictures().takeLast(30)
            .map { (it.dueNanos - publisher.captured.getValue(it.counter)) / 1_000_000 }
            .sorted()[15]
        val before = behindMillis()

        // Act
        player.pause()
        delay(500)
        val paused = sink.pictures().size
        delay(2_500)
        val whilePaused = sink.pictures().size - paused
        val resumedAt = System.nanoTime()
        player.resume()
        awaitTrue("pictures again") { sink.pictures().count { it.seenNanos > resumedAt } > 45 }

        // Assert
        val after = behindMillis()
        Log.i(TAG, "behind live: $before ms before the pause, $after ms after")
        assertEquals("pictures while paused", 0, whilePaused)
        // The buffer target is at most 1 s; a player that kept the pause would be 3 s behind.
        assertTrue("$after ms behind live, $before ms before the pause", after < 1_500)
    }

    @Test
    fun twoSessionsHoldACall(): Unit = runBlocking {
        // Arrange
        val manager = AudioMode.audioManager()
        val modeBefore = manager.mode
        val names = listOf("call-a", "call-b").map { listOf("anon", "$it-${System.nanoTime()}") }
        val publishers = names.map { TestPublisher.start(this, it) }
        // Muted call microphones: they put the process in call mode and send nothing.
        val microphones = publishers.map { publisher ->
            MicrophoneSource(MicrophoneSourceOptions(MicrophoneMode.Call)).also {
                it.isMuted = true
                it.start(publisher.audio)
            }
        }
        val viewers = listOf(connectToRelay(), connectToRelay())
        val sinks = listOf(PictureSink(), PictureSink())
        val heard = listOf(ClickDetector(), ClickDetector())

        // Act: each plays the other for 10 s.
        val players = listOf(names[1], names[0]).mapIndexed { i, name ->
            LivePlayer(viewers[i], name).also { player ->
                player.output = sinks[i]
                player.audio.tap = { samples, heardAt -> heard[i].feed(samples, 2, heardAt, NANOS) }
            }
        }
        delay(10_000)

        // Assert
        val stats = players.map { it.stats() }
        Log.i(TAG, "call: ${sinks.map { it.pictures().size }} pictures, ${heard.map { it.clicks().size }} clicks, $stats")
        assertEquals(AudioManager.MODE_IN_COMMUNICATION, manager.mode)
        // Advancing all along; a loaded emulator encodes fewer than 30 pictures a second.
        val advanced = sinks.map { sink -> sink.pictures().let { it.last().counter - it.first().counter } }
        assertTrue("pictures advanced $advanced frames", advanced.all { it > 200 })
        assertTrue("pictures: ${sinks.map { it.pictures().size }}", sinks.all { it.pictures().size > 60 })
        assertTrue("clicks: ${heard.map { it.clicks() }}", heard.all { it.clicks().size >= 7 })

        players.forEach { it.close() }
        microphones.forEach { it.stop() }
        sinks.forEach { it.close() }
        publishers.forEach { it.close() }
        viewers.forEach { it.close() }
        assertEquals(modeBefore, manager.mode)
    }

    @Test
    fun twentyPlayersInARowLeaveNothingBehind() = onStage("churn") {
        // Arrange
        fun playerThreads() = Thread.getAllStackTraces().keys.count { it.name.startsWith("moq-player") }
        fun memoryKb(): Long {
            Runtime.getRuntime().gc()
            Runtime.getRuntime().runFinalization()
            return Debug.getPss()
        }
        val memory = mutableListOf<Long>()

        // Act / Assert
        repeat(20) { round ->
            val sink = PictureSink()
            val player = LivePlayer(viewer, namespace).also { it.output = sink }
            awaitTrue("picture of player $round") { sink.pictures().isNotEmpty() }
            player.close()
            sink.close()
            assertEquals("decoders after player $round", 0, liveDecoders.get())
            awaitTrue("threads after player $round: ${playerThreads()}") { playerThreads() == 0 }
            memory.add(memoryKb())
        }

        // Assert
        Log.i(TAG, "PSS (kB) after each player: $memory")
        val growth = memory.takeLast(5).average() - memory.subList(5, 10).average()
        assertTrue("memory keeps rising: $memory", growth < 15_000)
    }

    @Test
    fun aPlayerViewShowsThePicturesAndVideoStopsInTheBackground() = onStage("view") {
        // Arrange
        val sink = sink()
        lateinit var view: PlayerView
        activity.scenario.onActivity {
            view = PlayerView(it)
            it.setContentView(view)
        }
        val player = player(null)

        // Act / Assert: the white and black guard blocks are on the screen, where Fit puts them.
        player.output = view
        awaitTrue("the picture on the screen") { counterOnScreen(view) != null }

        // Act / Assert: the view draws again after the background destroyed its Surface.
        activity.scenario.onActivity { it.moveTaskToBack(true) }
        awaitTrue("the Surface is gone") { view.surface() == null }
        bringToFront()
        awaitTrue("the Surface is back") { view.surface() != null }
        var last: Int? = null
        awaitTrue("moving pictures on the screen") {
            val counter = counterOnScreen(view) ?: return@awaitTrue false
            val before = last ?: counter.also { last = it }
            counter > before + 30
        }

        // Act / Assert: Fill covers the whole view and crops.
        activity.scenario.onActivity { view.scaleMode = ScaleMode.Fill }
        awaitTrue("a cropped picture") { view.getChildAt(0).width > view.width && view.getChildAt(0).height == view.height }

        // Act / Assert: no video while no Activity is started.
        activity.scenario.onActivity { it.moveTaskToBack(true) }
        player.output = sink
        // What was already received is still drawn, so the pictures stop once the buffer is empty.
        var drawn = sink.pictures().size
        var lastPictureAt = SystemClock.elapsedRealtime()
        awaitTrue("no more pictures in the background", 20_000) {
            val now = SystemClock.elapsedRealtime()
            val pictures = sink.pictures().size
            if (pictures != drawn) {
                drawn = pictures
                lastPictureAt = now
            }
            now - lastPictureAt >= 1_500
        }

        // Act / Assert: video is back in the foreground.
        bringToFront()
        awaitTrue("pictures in the foreground again") { sink.pictures().size > drawn + 30 }
    }

    @Test
    fun aViewsSurfaceIsLetGoBeforeItIsDestroyed() = onStage("surface") {
        // Arrange
        lateinit var view: PlayerView
        activity.scenario.onActivity {
            view = PlayerView(it)
            it.setContentView(view)
        }
        val holds = mutableListOf<Int>()
        activity.scenario.onActivity {
            // Runs after the view's own callback.
            (view.getChildAt(0) as SurfaceView).holder.addCallback(object : SurfaceHolder.Callback {
                override fun surfaceCreated(holder: SurfaceHolder) {}
                override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {}
                override fun surfaceDestroyed(holder: SurfaceHolder) {
                    holds.add(view.surfaceHolds)
                }
            })
        }
        val player = player(null)
        player.output = view
        awaitTrue("the picture on the screen") { counterOnScreen(view) != null }

        // Act: destroy and create the Surface, one right after the other.
        repeat(5) {
            activity.scenario.onActivity { view.getChildAt(0).visibility = View.GONE }
            InstrumentationRegistry.getInstrumentation().waitForIdleSync()
            activity.scenario.onActivity { view.getChildAt(0).visibility = View.VISIBLE }
            var first: Int? = null
            awaitTrue("moving pictures after round $it") {
                val counter = counterOnScreen(view) ?: return@awaitTrue false
                counter > (first ?: counter.also { seen -> first = seen }) + 10
            }
        }

        // Assert
        assertTrue("the Surface was never destroyed", holds.isNotEmpty())
        assertTrue("held while destroyed: $holds", holds.all { it == 0 })
        assertEquals(null, player.states.value.error)
    }

    /** Through the shell: Android 10 refuses the test's own start from the background. */
    private fun bringToFront() {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        val activity = "${instrumentation.targetContext.packageName}/${TestActivity::class.java.name}"
        // As a launcher does: the task comes back with the same Activity and its views.
        val launch = "am start -W -a ${Intent.ACTION_MAIN} -c ${Intent.CATEGORY_LAUNCHER} -f 0x10200000 -n $activity"
        val output = instrumentation.uiAutomation.executeShellCommand(launch)
        ParcelFileDescriptor.AutoCloseInputStream(output).use { it.readBytes() }
    }

    /** The counter a screenshot shows where Fit puts the picture in [view]; null without its guard blocks. */
    private fun counterOnScreen(view: PlayerView): Int? {
        val screenshot = InstrumentationRegistry.getInstrumentation().uiAutomation.takeScreenshot() ?: return null
        val corner = IntArray(2)
        view.getLocationOnScreen(corner)
        val scale = view.width.toFloat() / PICTURE_WIDTH
        val top = corner[1] + (view.height - PICTURE_HEIGHT * scale) / 2
        return readCounter { x, y ->
            Color.red(screenshot.getPixel(corner[0] + (x * scale).toInt(), (top + y * scale).toInt()))
        }
    }

    @Test
    fun theOutputCanGoAwayComeBackAndChange() = onStage("output") {
        // Arrange
        val first = sink()
        val second = sink()
        val player = player(first)
        awaitTrue("playback") { first.pictures().size > 30 }

        // Act / Assert: none, while decoding goes on
        player.output = null
        delay(500)
        val gone = first.pictures().size
        delay(1_000)
        assertEquals(gone, first.pictures().size)

        // Act / Assert: back
        player.output = first
        awaitTrue("pictures again", 3_000) { first.pictures().size > gone + 30 }

        // Act / Assert: another
        player.output = second
        awaitTrue("pictures on the other output", 3_000) { second.pictures().size > 30 }
        assertEquals(PICTURE_WIDTH to PICTURE_HEIGHT, second.size)
        assertEquals(null, player.states.value.error)
    }
}
