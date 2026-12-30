package com.nttcom.moqwasm

import androidx.test.platform.app.InstrumentationRegistry
import kotlinx.coroutines.withTimeout
import org.junit.Assume.assumeTrue

/** The `relayUrl` instrumentation argument; a test that asks for it is skipped without it. */
internal fun relayUrl(): String {
    val url = InstrumentationRegistry.getArguments().getString("relayUrl")
    assumeTrue("pass -e relayUrl moqt://... to run relay tests", !url.isNullOrBlank())
    return url!!
}

/** A session on the test relay, whose certificate is self-signed. */
internal suspend fun connectToRelay(): Session {
    val url = relayUrl()
    return withTimeout(15_000) {
        connect(url, ConnectOptions(null, CertificateVerification.DISABLED), null)
    }
}
