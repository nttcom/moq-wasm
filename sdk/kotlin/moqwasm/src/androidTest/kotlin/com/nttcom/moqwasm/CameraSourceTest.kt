package com.nttcom.moqwasm

import android.Manifest
import android.content.Intent
import android.os.ParcelFileDescriptor
import androidx.test.ext.junit.rules.ActivityScenarioRule
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.rule.GrantPermissionRule
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

/** The emulator's camera feeding a publisher; no relay is needed. */
@RunWith(AndroidJUnit4::class)
class CameraSourceTest {
    @get:Rule
    val permissions: GrantPermissionRule = GrantPermissionRule.grant(Manifest.permission.CAMERA)

    @get:Rule
    val activity = ActivityScenarioRule(TestActivity::class.java)

    private val source = FakeMediaSource()
    private val video = VideoPublisher(source, VideoPublisherOptions(width = 640, height = 360))
    private val camera = CameraSource(CameraSourceOptions(width = 640, height = 360))

    @After
    fun close() {
        shell("cmd media.camera reset-uid-state $packageName")
        camera.stop()
        video.stop()
    }

    private val packageName: String
        get() = InstrumentationRegistry.getInstrumentation().targetContext.packageName

    private fun shell(command: String) {
        val output = InstrumentationRegistry.getInstrumentation().uiAutomation.executeShellCommand(command)
        ParcelFileDescriptor.AutoCloseInputStream(output).use { it.readBytes() }
    }

    private fun bringToFront() {
        val component = "$packageName/${TestActivity::class.java.name}"
        shell("am start -W -a ${Intent.ACTION_MAIN} -c ${Intent.CATEGORY_LAUNCHER} -f 0x10200000 -n $component")
    }

    private suspend fun startPublishing() {
        video.start()
        camera.start(video)
        awaitTrue("camera pictures") { source.videos.get() > 10 }
    }

    private suspend fun awaitMorePictures(what: String) {
        val before = source.videos.get()
        awaitTrue(what) { source.videos.get() > before + 10 }
    }

    /** Waits until the Activity stopped: brought back before that, the app never left. */
    private suspend fun leaveForeground() {
        activity.scenario.onActivity { it.moveTaskToBack(true) }
        awaitTrue("the app is in the background") { !AppForeground.isForeground }
    }

    /** As the camera service does to an app that stays in the background. */
    private suspend fun disableCamera() {
        shell("cmd media.camera set-uid-state $packageName idle")
        awaitTrue("the camera is closed", 20_000) { camera.state.value.phase == SourcePhase.Failed }
    }

    @Test
    fun aCameraClosedInTheBackgroundStartsAgainInTheForeground(): Unit = runBlocking {
        // Arrange
        startPublishing()
        leaveForeground()
        disableCamera()

        // Act
        shell("cmd media.camera reset-uid-state $packageName")
        bringToFront()

        // Assert
        awaitTrue("the camera runs again", 20_000) { camera.state.value.phase == SourcePhase.Running }
        awaitMorePictures("pictures after the restart")
    }

    @Test
    fun aStopRightAfterReturningToTheForegroundKeepsTheCameraStopped(): Unit = runBlocking {
        // Arrange: registered after the camera's listener, so it runs while the restart is pending.
        startPublishing()
        leaveForeground()
        disableCamera()
        shell("cmd media.camera reset-uid-state $packageName")
        val stopOnForeground: (Boolean) -> Unit = { foreground -> if (foreground) camera.stop() }
        InstrumentationRegistry.getInstrumentation().runOnMainSync { AppForeground.observe(stopOnForeground) }

        // Act
        bringToFront()

        // Assert
        awaitTrue("the camera is stopped") { camera.state.value.phase == SourcePhase.Stopped }
        delay(1_000)
        assertEquals(SourcePhase.Stopped, camera.state.value.phase)
        AppForeground.stopObserving(stopOnForeground)
    }

    @Test
    fun aRestartInTheForegroundWithoutAPublisherSaysWhy(): Unit = runBlocking {
        // Arrange
        startPublishing()
        leaveForeground()
        disableCamera()
        video.stop()
        shell("cmd media.camera reset-uid-state $packageName")

        // Act
        bringToFront()

        // Assert
        awaitTrue("the reason") { camera.state.value.error?.contains("VideoPublisher") == true }
        assertEquals(SourcePhase.Failed, camera.state.value.phase)
    }

    @Test
    fun theCameraDrawsIntoARestartedPublisher(): Unit = runBlocking {
        // Arrange
        startPublishing()

        // Act
        video.stop()
        video.start()

        // Assert
        awaitMorePictures("pictures from the restarted publisher")
        assertEquals(SourcePhase.Running, camera.state.value.phase)
    }

    @Test
    fun aStartAfterACameraErrorStaysRunning(): Unit = runBlocking {
        // Arrange
        startPublishing()
        disableCamera()
        shell("cmd media.camera reset-uid-state $packageName")
        camera.stop()

        // Act
        camera.start(video)

        // Assert: the error of the run before does not end this one.
        awaitMorePictures("pictures after the second start")
        delay(500)
        assertEquals(SourcePhase.Running, camera.state.value.phase)
    }
}
