package com.nttcom.moqwasm.example

import android.os.Bundle
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView
import com.nttcom.moqwasm.LivePlayer
import com.nttcom.moqwasm.PlayerView
import com.nttcom.moqwasm.Session
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

/** Plays the broadcast of the namespace. */
class WatchActivity : ScreenActivity() {
    private var player: LivePlayer? = null
    private var paused = false
    private var muted = false
    private var limit = 0

    private lateinit var view: PlayerView
    private lateinit var stats: TextView

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        view = PlayerView(this)
        stats = TextView(this)
        content.addView(view, weighted())
        content.addView(stats)
        val controls = LinearLayout(this)
        controls.addView(
            button("Pause") {
                paused = !paused
                if (paused) player?.pause() else player?.resume()
                it.text = if (paused) "Play" else "Pause"
            },
        )
        controls.addView(
            button("Mute") {
                muted = !muted
                player?.isMuted = muted
                it.text = if (muted) "Unmute" else "Mute"
            },
        )
        controls.addView(button("Quality: Auto") { nextLimit(it) })
        content.addView(controls)
        start()
    }

    private fun nextLimit(button: Button) {
        limit = (limit + 1) % LIMITS.size
        player?.setMaxVideoHeight(LIMITS[limit])
        button.text = "Quality: ${LIMITS[limit]?.let { "${it}p" } ?: "Auto"}"
    }

    override suspend fun run(session: Session) = coroutineScope {
        val playing = LivePlayer(session, intent.getStringExtra("namespace").orEmpty().toNamespace())
        try {
            playing.output = view
            playing.isMuted = muted
            playing.setMaxVideoHeight(LIMITS[limit])
            if (paused) playing.pause()
            player = playing
            launch {
                playing.states.collect { state ->
                    val size = if (state.width != null) " ${state.width}x${state.height}" else ""
                    val error = state.error?.let { "\n$it" }.orEmpty()
                    show("${state.status.name.lowercase().replaceFirstChar { it.uppercase() }}$size$error")
                }
            }
            while (true) {
                val now = playing.stats()
                stats.text = "buffer ${now.bufferMs ?: "-"} ms · video ${now.receivedVideoKbps.toInt()} kbps" +
                    " · audio ${now.receivedAudioKbps.toInt()} kbps"
                delay(500)
            }
        } finally {
            player = null
            playing.close()
        }
    }

    private companion object {
        val LIMITS = listOf(null, 720u, 360u, 180u)
    }
}
