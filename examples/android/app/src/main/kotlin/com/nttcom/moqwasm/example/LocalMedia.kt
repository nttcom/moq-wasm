package com.nttcom.moqwasm.example

import android.content.res.Configuration
import com.nttcom.moqwasm.AudioDelivery
import com.nttcom.moqwasm.AudioPublisher
import com.nttcom.moqwasm.CameraPosition
import com.nttcom.moqwasm.CameraSource
import com.nttcom.moqwasm.CameraSourceOptions
import com.nttcom.moqwasm.LocalBroadcast
import com.nttcom.moqwasm.MediaSourceOptions
import com.nttcom.moqwasm.MicrophoneMode
import com.nttcom.moqwasm.MicrophoneSource
import com.nttcom.moqwasm.MicrophoneSourceOptions
import com.nttcom.moqwasm.PlayerView
import com.nttcom.moqwasm.Session
import com.nttcom.moqwasm.SourcePhase
import com.nttcom.moqwasm.VideoPublisher
import com.nttcom.moqwasm.VideoPublisherOptions
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.flow.merge
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** The camera and microphone, published as one broadcast. */
class LocalMedia(
    private val activity: ScreenActivity,
    private val mode: MicrophoneMode,
) {
    private val camera = CameraSource(CameraSourceOptions(position = CameraPosition.Front))
    private val microphone = MicrophoneSource(MicrophoneSourceOptions(mode))

    var isMuted: Boolean
        get() = microphone.isMuted
        set(value) {
            microphone.isMuted = value
        }

    /** Fails until the camera runs. */
    suspend fun switchCamera() = camera.switchCamera()

    /**
     * Publishes [namespace] with a preview in [preview] and suspends until
     * cancelled. [onFailure] gets the error of a source or publisher that
     * stopped, [onStarted] runs once the microphone does.
     */
    suspend fun publish(
        session: Session,
        namespace: List<String>,
        preview: PlayerView,
        onFailure: (String) -> Unit,
        onStarted: suspend () -> Unit = {},
    ): Unit = coroutineScope {
        var broadcast: LocalBroadcast? = null
        var video: VideoPublisher? = null
        var audio: AudioPublisher? = null
        try {
            val announced = session.createBroadcast(namespace).announce().also { broadcast = it }
            val source = announced.addMediaSource(
                MediaSourceOptions(
                    video = "video",
                    audio = "audio",
                    label = "camera",
                    videoBitrate = 1_500_000uL,
                    videoFramerate = 30u,
                    onDemand = true,
                    audioDelivery = AudioDelivery.SUBGROUP,
                ),
            )
            val portrait = activity.resources.configuration.orientation == Configuration.ORIENTATION_PORTRAIT
            val pictures = VideoPublisher(
                source,
                if (portrait) VideoPublisherOptions(width = 720, height = 1280)
                else VideoPublisherOptions(width = 1280, height = 720),
            ).also { video = it }
            val sound = AudioPublisher(source).also { audio = it }
            launch {
                merge(pictures.state, sound.state, camera.state, microphone.state)
                    .filter { it.phase == SourcePhase.Failed }
                    .collect { onFailure(it.error.orEmpty()) }
            }
            pictures.start()
            sound.start()
            camera.start(pictures, preview)
            microphone.start(sound)
            onStarted()
            awaitCancellation()
        } finally {
            microphone.stop()
            camera.stop()
            audio?.stop()
            video?.stop()
            withContext(NonCancellable) { broadcast?.close() }
        }
    }
}
