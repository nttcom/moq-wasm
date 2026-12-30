package com.nttcom.moqwasm

import com.nttcom.moqwasm.ffi.PlayerEngine
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking

/**
 * Plays the broadcast [namespace] of [session]: H.264 to [output] and Opus to
 * the audio device, which all players share. It follows the publisher across
 * restarts until [close].
 *
 * While the app has no started Activity, video is not received; audio goes on.
 * Throws a `MoqException` for options the session cannot serve.
 */
class LivePlayer(
    session: Session,
    namespace: List<String>,
    options: PlayerOptions = PlayerOptions(),
) : AutoCloseable {
    private val engine = PlayerEngine.`open`(session, namespace, options, System.nanoTime() / 1_000)
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    private val _states = MutableStateFlow(PlayerState(PlayerStatus.WAITING, null, null, null, null, null))

    /** The latest state; a slow collector skips intermediate ones. */
    val states: StateFlow<PlayerState> = _states

    private var engineState = _states.value
    private var videoError: String? = null
    private var audioError: String? = null
    private var focusError: String? = null

    /** Where pictures go; may change or be null while playing. */
    @Volatile
    var output: VideoOutput? = null

    internal val audio = PlayerAudio(engine)
    internal val audioDecoder = PlayerAudioDecoder(engine) { publish(audio = it) }
    private val videoDecoder =
        PlayerVideoDecoder(engine, { output }, ::resubscribeVideo) { publish(video = it) }

    @Volatile
    private var foreground = true
    private val onForeground: (Boolean) -> Unit = {
        foreground = it
        whileOpen { engine.setVideoEnabled(it) }
    }
    private var closed = false

    /** From 0 (silent) to 1. */
    var volume: Float
        get() = audio.volume
        set(value) {
            audio.volume = value.coerceIn(0f, 1f)
        }

    var isMuted: Boolean
        get() = audio.isMuted
        set(value) {
            audio.isMuted = value
        }

    init {
        scope.launch {
            while (true) {
                val state = engine.nextState() ?: break
                publish(state = state)
            }
        }
        videoDecoder.start(scope) { engine.nextVideo() }
        audioDecoder.start(scope) { engine.nextAudio() }
        audio.onFocusLost = { publish(focus = if (it) FOCUS_LOST else null) }
        PlayerAudioOutput.add(audio)
        AppForeground.observe(onForeground)
    }

    /** Freezes the picture and silences the audio; [resume] goes on live. */
    fun pause() = whileOpen { engine.setPaused(true) }

    /**
     * Goes on live. When [states] reports that another app took the audio focus,
     * this also asks for it again, for every player.
     */
    fun resume() = whileOpen {
        engine.setPaused(false)
        PlayerAudioOutput.regainFocus()
    }

    /** Renditions taller than [height] are not chosen; null lifts the cap. */
    fun setMaxVideoHeight(height: UInt?) = whileOpen { engine.setMaxVideoHeight(height) }

    /** Timing, losses and bitrates now. */
    @Synchronized
    fun stats(): PlayerStats {
        check(!closed) { "the player is closed" }
        return engine.stats()
    }

    /** Frees the decoders, leaves the audio device and unsubscribes. */
    override fun close() {
        synchronized(this) {
            if (closed) return
            closed = true
        }
        AppForeground.stopObserving(onForeground)
        scope.cancel()
        PlayerAudioOutput.remove(audio)
        videoDecoder.stop()
        audioDecoder.stop()
        runBlocking { engine.close() }
        engine.destroy()
        synchronized(this) {
            _states.value = _states.value.copy(status = PlayerStatus.ENDED, videoTrack = null, audioTrack = null)
        }
    }

    private fun resubscribeVideo() = whileOpen {
        engine.setVideoEnabled(false)
        engine.setVideoEnabled(foreground)
    }

    @Synchronized
    private fun whileOpen(action: () -> Unit) {
        if (!closed) action()
    }

    @Synchronized
    private fun publish(
        state: PlayerState = engineState,
        video: String? = videoError,
        audio: String? = audioError,
        focus: String? = focusError,
    ) {
        // The state coroutine or a decoder may still report while close runs.
        if (closed) return
        engineState = state
        videoError = video
        audioError = audio
        focusError = focus
        _states.value = state.copy(error = state.error ?: video ?: audio ?: focus)
    }

    private companion object {
        const val FOCUS_LOST = "another app took the audio focus; call resume() to get the sound back"
    }
}
