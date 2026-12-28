package com.nttcom.moqwasm.example

import android.Manifest
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Build
import android.os.Bundle
import android.view.View
import android.widget.FrameLayout
import android.widget.TextView
import com.nttcom.moqwasm.LivePlayer
import com.nttcom.moqwasm.MicrophoneMode
import com.nttcom.moqwasm.PlayerView
import com.nttcom.moqwasm.Session
import com.nttcom.moqwasm.asFlow
import com.nttcom.moqwasm.ffi.BroadcastEvent
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.launch
import kotlin.random.Random

/**
 * A call: publishes `<room>/<own id>` and plays every other `<room>/<id>`, the
 * layout of the browser meeting example.
 */
class CallActivity : ScreenActivity() {
    private val actions = MainScope()
    private val media = LocalMedia(this, MicrophoneMode.Call)
    private lateinit var self: Tile

    private class Tile(val view: PlayerView, val label: TextView, val root: View)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        self = addTile()
        content.addView(mediaControls(actions, media, "Leave"))
        start()
    }

    private fun addTile(): Tile {
        val view = PlayerView(this)
        val label = TextView(this)
        val root = FrameLayout(this).apply {
            addView(view)
            addView(label, FrameLayout.LayoutParams(-2, -2))
        }
        // Above the controls, which are the last child once they are added.
        content.addView(root, maxOf(content.childCount - 1, 2), weighted())
        return Tile(view, label, root)
    }

    override suspend fun run(session: Session) {
        show("Camera and microphone access is needed for the call")
        requestAccess(Manifest.permission.CAMERA, Manifest.permission.RECORD_AUDIO)
        val room = intent.getStringExtra("room").orEmpty().toNamespace()
        // A new id for every join, so a namespace is never published twice.
        val own = room + "android-%04x".format(Random.nextInt(0x10000))
        self.label.text = own.last()
        media.publish(session, own, self.view, ::show) {
            val speaker = Loudspeaker(getSystemService(AudioManager::class.java))
            try {
                watch(session, room, own)
            } finally {
                speaker.release()
            }
        }
    }

    private suspend fun watch(session: Session, room: List<String>, own: List<String>) = coroutineScope {
        val others = mutableMapOf<List<String>, Pair<LivePlayer, Tile>>()
        fun leave(namespace: List<String>) {
            val (player, tile) = others.remove(namespace) ?: return
            player.close()
            content.removeView(tile.root)
        }
        fun report() = show("In ${room.joinToString("/")}, ${others.size} other(s)")
        try {
            report()
            session.watchBroadcasts(room).asFlow().collect { event ->
                when (event) {
                    is BroadcastEvent.Arrived -> {
                        val namespace = event.broadcast.namespace()
                        event.destroy()
                        // Deeper namespaces are not participants, such as a bot's.
                        if (namespace == own || namespace.size != room.size + 1) return@collect
                        leave(namespace)
                        val player = LivePlayer(session, namespace)
                        val tile = addTile()
                        tile.label.text = namespace.last()
                        player.output = tile.view
                        others[namespace] = player to tile
                        launch {
                            player.states.collect { state ->
                                tile.label.text = listOfNotNull(namespace.last(), state.error).joinToString("\n")
                            }
                        }
                    }

                    is BroadcastEvent.Departed -> leave(event.namespace)
                }
                report()
            }
        } finally {
            others.keys.toList().forEach(::leave)
        }
    }

    override fun onDestroy() {
        actions.cancel()
        super.onDestroy()
    }
}

/** Android routes a call to the earpiece; this moves it to the loudspeaker while no headset is connected. */
private class Loudspeaker(private val audio: AudioManager) : AudioDeviceCallback() {
    init {
        // Also reports the devices that are connected now.
        audio.registerAudioDeviceCallback(this, null)
    }

    override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>) = route()

    override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>) = route()

    private fun route() {
        val headset = audio.getDevices(AudioManager.GET_DEVICES_OUTPUTS).any { it.type in HEADSETS }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            val speaker = audio.availableCommunicationDevices
                .firstOrNull { it.type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER }
            if (headset) audio.clearCommunicationDevice() else speaker?.let(audio::setCommunicationDevice)
        } else {
            @Suppress("DEPRECATION")
            audio.isSpeakerphoneOn = !headset
        }
    }

    fun release() {
        audio.unregisterAudioDeviceCallback(this)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            audio.clearCommunicationDevice()
        } else {
            @Suppress("DEPRECATION")
            audio.isSpeakerphoneOn = false
        }
    }

    private companion object {
        val HEADSETS = setOf(
            AudioDeviceInfo.TYPE_WIRED_HEADSET,
            AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
            AudioDeviceInfo.TYPE_USB_HEADSET,
            AudioDeviceInfo.TYPE_BLUETOOTH_SCO,
            AudioDeviceInfo.TYPE_BLE_HEADSET,
        )
    }
}
