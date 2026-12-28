package com.nttcom.moqwasm

import android.media.MediaCodecInfo.CodecProfileLevel
import org.junit.Assert.assertEquals
import org.junit.Test

class AvcLevelTest {
    @Test
    fun theLowestLevelThatFitsSizeRateAndBitrateIsChosen() {
        // Arrange
        val highest = CodecProfileLevel.AVCLevel52

        // Act / Assert
        assertEquals(CodecProfileLevel.AVCLevel31, avcLevel(1280, 720, 30, 1_500_000, highest))
        assertEquals(CodecProfileLevel.AVCLevel3, avcLevel(640, 360, 30, 800_000, highest))
        assertEquals(CodecProfileLevel.AVCLevel31, avcLevel(640, 360, 30, 12_000_000, highest))
        assertEquals(CodecProfileLevel.AVCLevel4, avcLevel(1080, 1920, 30, 4_000_000, highest))
    }

    @Test
    fun noLevelIsChosenWhenTheEncoderOffersNoneThatFits() {
        // Act / Assert
        assertEquals(null, avcLevel(1280, 720, 30, 1_500_000, CodecProfileLevel.AVCLevel3))
    }
}
