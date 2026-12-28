package com.nttcom.moqwasm

import android.media.AudioManager
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class AudioFocusStateTest {
    @Test
    fun aPermanentLossAfterATransientOneEndsWithANewGrantedRequest() {
        // Arrange
        val focus = AudioFocusState()

        // Act
        focus.onChange(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT)
        focus.onChange(AudioManager.AUDIOFOCUS_LOSS)

        // Assert: lost until a request is granted
        assertTrue(focus.interrupted && focus.lost)
        focus.request { AudioManager.AUDIOFOCUS_REQUEST_FAILED }
        assertTrue(focus.interrupted && focus.lost)
        focus.request { AudioManager.AUDIOFOCUS_REQUEST_GRANTED }
        assertFalse(focus.interrupted || focus.lost)
    }

    @Test
    fun aRefusedNewRequestDuringATransientLossLeavesNoGainToWaitFor() {
        // Arrange
        val focus = AudioFocusState()
        focus.onChange(AudioManager.AUDIOFOCUS_LOSS_TRANSIENT)

        // Act
        focus.request { AudioManager.AUDIOFOCUS_REQUEST_FAILED }

        // Assert
        assertTrue(focus.lost)
    }

    @Test
    fun aRefusedFirstRequestIsAnInterruptionForGood() {
        // Arrange
        val focus = AudioFocusState()

        // Act
        focus.request { AudioManager.AUDIOFOCUS_REQUEST_FAILED }

        // Assert
        assertTrue(focus.interrupted && focus.lost)
    }

    @Test
    fun aLossReportedWhileTheRequestIsMadeWinsOverItsGrant() {
        // Arrange
        val focus = AudioFocusState()

        // Act
        focus.request {
            focus.onChange(AudioManager.AUDIOFOCUS_LOSS)
            AudioManager.AUDIOFOCUS_REQUEST_GRANTED
        }

        // Assert
        assertTrue(focus.interrupted && focus.lost)
    }
}
