package com.nttcom.moqwasm

import androidx.test.ext.junit.runners.AndroidJUnit4
import com.nttcom.moqwasm.ffi.MoqException as FfiMoqException
import com.nttcom.moqwasm.ffi.SessionEnd as FfiSessionEnd
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class SessionRelayTest {
    private fun options(verification: CertificateVerification) = ConnectOptions(
        token = null,
        certificateVerification = verification,
    )

    @Test
    fun connectsAndCloses(): Unit = runBlocking {
        // Arrange
        val url = relayUrl()

        // Act
        val session = withTimeout(15_000) { connect(url, options(CertificateVerification.DISABLED), null) }
        session.close()
        val ended = withTimeout(5_000) { session.closed() }

        // Assert
        assertEquals(FfiSessionEnd.Closed, ended)
    }

    @Test
    fun aWrongPortFailsWithConnect(): Unit = runBlocking {
        // Arrange
        relayUrl()
        val wrong = "moqt://127.0.0.1:1"

        // Act
        val error = try {
            withTimeout(65_000) { connect(wrong, options(CertificateVerification.DISABLED), null) }
            null
        } catch (error: FfiMoqException) {
            error
        }

        // Assert
        assertTrue("expected Connect, got $error", error is FfiMoqException.Connect)
    }

    @Test
    fun systemVerificationRefusesTheSelfSignedRelayWithACertificateError(): Unit = runBlocking {
        // Arrange
        val url = relayUrl()

        // Act
        val error = try {
            val session = withTimeout(15_000) { connect(url, options(CertificateVerification.SYSTEM), null) }
            session.close()
            null
        } catch (error: FfiMoqException) {
            error
        }

        // Assert: the JNI initialisation and the Kotlin verifier ran; not a panic or InvalidArgument.
        assertTrue("expected Connect, got $error", error is FfiMoqException.Connect)
        val reason = (error as FfiMoqException.Connect).reason
        assertTrue(
            "expected a certificate error, got: $reason",
            reason.contains("certificate", ignoreCase = true) ||
                reason.contains("UnknownIssuer", ignoreCase = true) ||
                reason.contains("invalid peer cert", ignoreCase = true) ||
                reason.contains("Cert", ignoreCase = true),
        )

        // And Disabled still connects on the same URL.
        val session = withTimeout(15_000) { connect(url, options(CertificateVerification.DISABLED), null) }
        session.close()
        withTimeout(5_000) { session.closed() }
    }
}
