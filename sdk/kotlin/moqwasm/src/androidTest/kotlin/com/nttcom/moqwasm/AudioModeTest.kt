package com.nttcom.moqwasm

import android.media.AudioManager
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class AudioModeTest {
    @Test
    fun endingACallDoesNotKeepTheModeThatWasInEffectBefore() {
        // Arrange: a call mode is in effect already, as during another app's call.
        val manager = AudioMode.audioManager()
        manager.mode = AudioManager.MODE_IN_COMMUNICATION
        AudioMode.beginCall()

        // Act
        AudioMode.endCall()

        // Assert
        assertEquals(AudioManager.MODE_NORMAL, manager.mode)
    }
}
