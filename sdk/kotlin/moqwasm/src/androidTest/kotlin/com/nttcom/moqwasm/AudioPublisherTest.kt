package com.nttcom.moqwasm

import androidx.test.ext.junit.runners.AndroidJUnit4
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class AudioPublisherTest {
    @Test
    fun everyPacketCarriesTheLevelOfItsFrame(): Unit = runBlocking {
        // Arrange
        val source = FakeMediaSource()
        val audio = AudioPublisher(source)
        audio.start()
        val loud = ShortArray(960) { 16_384 }
        val silent = ShortArray(960)

        // Act
        val start = System.nanoTime()
        audio.pushPcm(loud, start)
        audio.pushPcm(silent, start + 20_000_000L)
        // An encoder gives a packet out once it has more input.
        for (i in 2 until 8) audio.pushPcm(silent, start + i * 20_000_000L)
        awaitTrue("two packets") { synchronized(source.levels) { source.levels.size >= 2 } }
        audio.stop()

        // Assert
        val levels = synchronized(source.levels) { source.levels.take(2) }
        assertEquals(listOf(6 to true, 127 to false), levels)
    }
}
