package com.nttcom.moqwasm.example

import android.Manifest
import android.os.Bundle
import android.widget.LinearLayout
import com.nttcom.moqwasm.MicrophoneMode
import com.nttcom.moqwasm.PlayerView
import com.nttcom.moqwasm.Session
import com.nttcom.moqwasm.ffi.MoqException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch

/** Publishes the camera and microphone under the namespace. */
class PublishActivity : ScreenActivity() {
    private val actions = MainScope()
    private val media = LocalMedia(this, MicrophoneMode.Media)
    private lateinit var preview: PlayerView

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        preview = PlayerView(this)
        content.addView(preview, weighted())
        content.addView(mediaControls(actions, media, "Stop"))
        start()
    }

    override suspend fun run(session: Session) {
        show("Camera and microphone access is needed to send your video and voice")
        requestAccess(Manifest.permission.CAMERA, Manifest.permission.RECORD_AUDIO)
        val namespace = intent.getStringExtra("namespace").orEmpty()
        media.publish(session, namespace.toNamespace(), preview, ::show) { show("Publishing $namespace") }
    }

    override fun onDestroy() {
        actions.cancel()
        super.onDestroy()
    }
}

/** Switch camera, mute, and [leave], which closes the screen. */
fun ScreenActivity.mediaControls(
    scope: CoroutineScope,
    media: LocalMedia,
    leave: String,
) = LinearLayout(this).apply {
    addView(
        button("Switch camera") {
            scope.launch {
                try {
                    media.switchCamera()
                } catch (error: MoqException) {
                    report(error)
                }
            }
        },
    )
    addView(
        button("Mute mic") {
            media.isMuted = !media.isMuted
            it.text = if (media.isMuted) "Unmute mic" else "Mute mic"
        },
    )
    addView(button(leave) { finish() })
}
