package com.nttcom.moqwasm

import android.Manifest
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.rule.GrantPermissionRule
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertFalse
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class MicrophoneSourceTest {
    @get:Rule
    val permissions: GrantPermissionRule = GrantPermissionRule.grant(Manifest.permission.RECORD_AUDIO)

    @Test
    fun aMicrophoneThatFailsLeavesCallMode(): Unit = runBlocking {
        // Arrange
        val audio = AudioPublisher(FakeMediaSource())
        audio.start()
        val microphone = MicrophoneSource(MicrophoneSourceOptions(MicrophoneMode.Call))
        microphone.tap = { throw IllegalStateException("a read that fails") }

        // Act
        microphone.start(audio)
        awaitTrue("the microphone fails") { microphone.state.value.phase == SourcePhase.Failed }

        // Assert: without a call to stop()
        assertFalse(AudioMode.isCall)
        audio.stop()
    }
}
