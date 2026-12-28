package com.nttcom.moqwasm

import org.junit.Assert.assertEquals
import org.junit.Test

class AudioLevelTest {
    @Test
    fun theLevelIsTheRmsBelowFullScale() {
        // Act / Assert
        assertEquals(127, audioLevel(ShortArray(960)))
        assertEquals(6, audioLevel(ShortArray(960) { 16_384 }))
        assertEquals(40, audioLevel(ShortArray(960) { if (it % 2 == 0) 328 else -328 }))
        assertEquals(0, audioLevel(ShortArray(960) { Short.MIN_VALUE }))
    }
}
