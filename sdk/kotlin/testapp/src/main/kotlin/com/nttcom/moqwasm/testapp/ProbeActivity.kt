package com.nttcom.moqwasm.testapp

import android.app.Activity
import android.content.Context
import android.os.Bundle
import android.util.Log
import com.nttcom.moqwasm.CertificateVerification
import com.nttcom.moqwasm.ConnectOptions
import com.nttcom.moqwasm.connect
import kotlinx.coroutines.runBlocking

/** A minimal app entry point that connects with the minified library. */
class ProbeActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val relayUrl = intent.getStringExtra(EXTRA_RELAY_URL)
        val preferences = getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        preferences.edit().putString(KEY_RESULT, RUNNING).commit()
        Thread {
            val result = try {
                if (relayUrl == null) {
                    "error: missing relayUrl"
                } else {
                    runBlocking {
                        val system = try {
                            val session = connect(
                                relayUrl,
                                ConnectOptions(token = null, certificateVerification = CertificateVerification.SYSTEM),
                                null,
                            )
                            session.close()
                            "connected"
                        } catch (error: Throwable) {
                            error.message ?: error.toString()
                        }
                        val disabled = try {
                            val session = connect(
                                relayUrl,
                                ConnectOptions(token = null, certificateVerification = CertificateVerification.DISABLED),
                                null,
                            )
                            session.close()
                            session.closed().toString()
                        } catch (error: Throwable) {
                            "error: ${error.message ?: error}"
                        }
                        "system=$system disabled=$disabled"
                    }
                }
            } catch (error: Throwable) {
                "error: $error"
            }
            Log.i(TAG, "result: $result")
            preferences.edit().putString(KEY_RESULT, result).commit()
        }.start()
    }

    companion object {
        const val EXTRA_RELAY_URL = "relayUrl"
        const val PREFS = "probe"
        const val KEY_RESULT = "result"
        const val RUNNING = "running"
        const val TAG = "MoqProbe"
    }
}
