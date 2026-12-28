package com.nttcom.moqwasm

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.media.MediaRecorder
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.AudioEffect
import android.media.audiofx.AutomaticGainControl
import android.media.audiofx.NoiseSuppressor

/** Whether microphone capture is for media or a call. */
enum class MicrophoneMode {
    Media,
    Call,
}

/**
 * The SDK's audio-mode policy in one place: which capture source, platform
 * effects and playback attributes apply. The process is in a call while a
 * [MicrophoneMode.Call] microphone runs; players then play as voice
 * communication, which the platform's echo cancellation listens to. Android
 * chooses the speaker, earpiece or headset.
 */
internal object AudioMode {
    private var calls = 0

    @Volatile
    var isCall = false
        private set

    @Synchronized
    fun beginCall() {
        if (calls++ > 0) return
        audioManager().mode = AudioManager.MODE_IN_COMMUNICATION
        isCall = true
    }

    @Synchronized
    fun endCall() {
        if (--calls > 0) return
        // `mode` reads what is in effect for the device, maybe another app's call:
        // MODE_NORMAL gives up this app's request.
        audioManager().mode = AudioManager.MODE_NORMAL
        isCall = false
    }

    fun audioManager(): AudioManager =
        MoqContext.require().getSystemService(Context.AUDIO_SERVICE) as AudioManager

    fun playbackAttributes(call: Boolean): AudioAttributes = AudioAttributes.Builder()
        .setUsage(if (call) AudioAttributes.USAGE_VOICE_COMMUNICATION else AudioAttributes.USAGE_MEDIA)
        .setContentType(if (call) AudioAttributes.CONTENT_TYPE_SPEECH else AudioAttributes.CONTENT_TYPE_MOVIE)
        .build()

    /** The audio focus playback holds; [onChange] gets the `AudioManager.AUDIOFOCUS_*` changes. */
    fun focusRequest(call: Boolean, onChange: (Int) -> Unit): AudioFocusRequest =
        AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(playbackAttributes(call))
            .setOnAudioFocusChangeListener { onChange(it) }
            .build()

    fun captureSource(mode: MicrophoneMode): Int = when (mode) {
        MicrophoneMode.Media -> MediaRecorder.AudioSource.CAMCORDER
        MicrophoneMode.Call -> MediaRecorder.AudioSource.VOICE_COMMUNICATION
    }

    /** Enables the platform echo cancellation, noise suppression and gain control in call mode. */
    fun enableCaptureEffects(sessionId: Int, mode: MicrophoneMode): List<AudioEffect> {
        if (mode != MicrophoneMode.Call) return emptyList()
        val effects = mutableListOf<AudioEffect>()
        if (AcousticEchoCanceler.isAvailable()) {
            enable(AcousticEchoCanceler.create(sessionId))?.let { effects.add(it) }
        }
        if (NoiseSuppressor.isAvailable()) {
            enable(NoiseSuppressor.create(sessionId))?.let { effects.add(it) }
        }
        if (AutomaticGainControl.isAvailable()) {
            enable(AutomaticGainControl.create(sessionId))?.let { effects.add(it) }
        }
        return effects
    }

    private fun enable(effect: AudioEffect?): AudioEffect? {
        if (effect == null) return null
        val enabled = runCatching {
            effect.enabled = true
            effect.enabled
        }.getOrDefault(false)
        if (!enabled) {
            runCatching { effect.release() }
            return null
        }
        return effect
    }

    fun releaseCaptureEffects(effects: List<AudioEffect>) {
        for (effect in effects) {
            runCatching { effect.enabled = false }
            runCatching { effect.release() }
        }
    }
}
