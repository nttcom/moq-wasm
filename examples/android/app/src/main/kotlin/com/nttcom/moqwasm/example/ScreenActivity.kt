package com.nttcom.moqwasm.example

import android.app.Activity
import android.content.Context
import android.content.pm.PackageManager
import android.os.Bundle
import android.util.Log
import android.view.View
import android.view.WindowManager
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import com.nttcom.moqwasm.CertificateVerification
import com.nttcom.moqwasm.ConnectOptions
import com.nttcom.moqwasm.MoqException
import com.nttcom.moqwasm.Session
import com.nttcom.moqwasm.connect
import com.nttcom.moqwasm.ffi.SessionEnd
import com.nttcom.moqwasm.reason
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Job
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.cancel
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

fun Context.column() = LinearLayout(this).apply {
    orientation = LinearLayout.VERTICAL
    val padding = (16 * resources.displayMetrics.density).toInt()
    setPadding(padding, padding, padding, padding)
}

fun Context.button(label: String, onClick: (Button) -> Unit) = Button(this).apply {
    text = label
    isAllCaps = false
    setOnClickListener { onClick(this) }
}

/** `a/b` as a track namespace. */
fun String.toNamespace() = split('/').filter { it.isNotEmpty() }

/** Takes the rest of a vertical layout, shared with other views that do the same. */
fun weighted() = LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f)

/**
 * One connection for as long as the screen is open. When it ends or fails, the
 * reason is shown and Reconnect starts over.
 */
abstract class ScreenActivity : Activity() {
    private val scope = MainScope()
    private var connection: Job? = null
    private var permissionAnswer: CompletableDeferred<Unit>? = null

    protected lateinit var content: LinearLayout
    private lateinit var status: TextView
    private lateinit var reconnect: Button

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        content = column()
        status = TextView(this)
        reconnect = button("Reconnect") { start() }
        content.addView(status)
        content.addView(reconnect)
        setContentView(
            FrameLayout(this).apply {
                fitsSystemWindows = true
                addView(content)
            },
        )
    }

    /** Sets up the screen on [session] and suspends; releases it all when cancelled. */
    protected abstract suspend fun run(session: Session)

    protected fun show(text: String) {
        Log.i("MoqExample", text)
        status.text = text
    }

    fun report(error: Throwable) =
        show("${error.javaClass.simpleName}: ${(error as? MoqException)?.reason ?: error.message}")

    protected fun start() {
        reconnect.visibility = View.GONE
        connection = scope.launch {
            try {
                show("Connecting")
                serve()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                report(error)
            }
            reconnect.visibility = View.VISIBLE
        }
    }

    private suspend fun serve() {
        val verification =
            if (intent.getBooleanExtra("insecure", false)) CertificateVerification.DISABLED
            else CertificateVerification.SYSTEM
        val token = intent.getStringExtra("token")?.ifEmpty { null }
        val session = connect(intent.getStringExtra("url").orEmpty(), ConnectOptions(token, verification))
        try {
            coroutineScope {
                show("Connected")
                val screen = launch { run(session) }
                val end = session.closed()
                screen.cancelAndJoin()
                show(
                    when (end) {
                        is SessionEnd.ConnectionLost -> "Connection ended: ${end.reason}"
                        SessionEnd.TokenExpired -> "Connection ended: the token expired"
                        SessionEnd.Closed -> "Connection ended"
                    },
                )
            }
        } finally {
            withContext(NonCancellable) { session.close() }
        }
    }

    /** Asks for [permissions] and returns when the user answered; a refusal shows as the SDK's error. */
    protected suspend fun requestAccess(vararg permissions: String) {
        if (permissions.all { checkSelfPermission(it) == PackageManager.PERMISSION_GRANTED }) return
        val answer = CompletableDeferred<Unit>()
        permissionAnswer = answer
        requestPermissions(permissions, 0)
        answer.await()
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        // An empty result means the request was interrupted, not answered.
        if (grantResults.isNotEmpty()) permissionAnswer?.complete(Unit)
    }

    override fun onDestroy() {
        scope.cancel()
        super.onDestroy()
    }
}
