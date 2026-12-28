package com.nttcom.moqwasm

import com.nttcom.moqwasm.ffi.MoqException as FfiMoqException

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager
import android.hardware.display.DisplayManager
import android.os.Handler
import android.os.Looper
import android.util.Range
import android.util.Size
import android.view.Display
import android.view.Surface
import androidx.camera.core.Camera
import androidx.camera.core.CameraInfo
import androidx.camera.core.CameraSelector
import androidx.camera.core.CameraState
import androidx.camera.core.Preview
import androidx.camera.core.SurfaceRequest
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.LifecycleRegistry
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

/**
 * Where pictures go: an object holding the Surface to draw into, such as a view
 * or a texture. [surface] is asked for every picture, on the SDK's video thread.
 */
fun interface VideoOutput {
    /** The Surface to draw pictures into, or null while none is ready. */
    fun surface(): Surface?

    /** The size of the pictures a [LivePlayer] draws, for an output that keeps their aspect. */
    fun videoSizeChanged(width: Int, height: Int) {}
}

/** Which camera faces the user or the scene. */
enum class CameraPosition {
    Back,
    Front,
}

/** Options of [CameraSource]. */
data class CameraSourceOptions(
    val position: CameraPosition = CameraPosition.Back,
    val width: Int = 1280,
    val height: Int = 720,
    val frameRate: Int = 30,
)

/**
 * The camera, feeding a [VideoPublisher] and an optional local preview
 * [VideoOutput]. Pictures are upright as the device is held, letterboxed into
 * the publisher's size; a front camera's preview is mirrored, the published
 * pictures are not. Needs the `CAMERA` permission.
 *
 * Android closes the camera of an app that stays in the background: the source
 * is then `Failed`, and starts again by itself once the app is in the
 * foreground, unless [stop] was called.
 *
 * It follows its publisher: it draws into it again after a restart, and is
 * `Failed` when the publisher failed.
 */
class CameraSource(
    private val options: CameraSourceOptions = CameraSourceOptions(),
) {
    private val _state = MutableStateFlow(SourceState(SourcePhase.Stopped))
    val state: StateFlow<SourceState> = _state

    // Used on the main thread only, as CameraX requires.
    private var position = options.position
    private var capture: Capture? = null

    /** A run the camera service ended, to start again in the foreground. */
    private var disabled: Capture? = null
    private var leftForeground = false
    private val onForeground: (Boolean) -> Unit = { foreground ->
        if (foreground) restartDisabled() else leftForeground = true
    }
    private val scope = MainScope()
    private val closedWatch = ClosedCameraWatch(scope)

    /** One [start], until [stop] or a failure. */
    private class Capture(val video: VideoPublisher, val output: VideoOutput?) {
        val owner = CameraLifecycleOwner()
        var provider: ProcessCameraProvider? = null
        var preview: Preview? = null
        var camera: Camera? = null
        var displayListener: DisplayManager.DisplayListener? = null

        /** The publisher's renderer the camera draws into, and the job that follows it. */
        var renderer: VideoRenderer? = null
        var follow: Job? = null
    }

    /** Starts the camera, publishing into [video] and, when given, [output]. Does nothing while it runs. */
    suspend fun start(video: VideoPublisher, output: VideoOutput? = null): Unit = withContext(Dispatchers.Main) {
        if (capture != null) return@withContext
        val context = MoqContext.require()
        if (context.checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            val reason = "the CAMERA permission is required"
            _state.value = failedState(reason)
            throw FfiMoqException.Other(reason)
        }
        if (video.inputSurface == null) throw FfiMoqException.InvalidArgument("start the VideoPublisher first")
        val starting = Capture(video, output)
        capture = starting
        disabled = null
        leftForeground = false
        AppForeground.observe(onForeground)
        try {
            val provider = awaitCameraProvider(context)
            // stop() ran while the provider was loading.
            if (capture !== starting) return@withContext
            starting.provider = provider
            starting.owner.registry.currentState = Lifecycle.State.RESUMED
            starting.renderer = video.renderer
            bind(starting, position)
            if (capture !== starting) return@withContext
            followDisplayRotation(context, starting)
            _state.value = SourceState(SourcePhase.Running)
            followPublisher(starting)
        } catch (cancelled: CancellationException) {
            if (capture === starting) {
                AppForeground.stopObserving(onForeground)
                release()
            }
            throw cancelled
        } catch (error: Throwable) {
            val reason = "the camera could not start: ${describe(error)}"
            if (capture === starting) fail(reason)
            throw FfiMoqException.Other(reason)
        }
    }

    /** Switches to the opposite camera while running. */
    suspend fun switchCamera(): Unit = withContext(Dispatchers.Main) {
        val current = capture
        val provider = current?.provider ?: throw FfiMoqException.InvalidArgument("start the camera first")
        val next = if (position == CameraPosition.Back) CameraPosition.Front else CameraPosition.Back
        if (!provider.hasCamera(selectorFor(next))) {
            throw FfiMoqException.Other("there is no ${next.name.lowercase()} camera")
        }
        unbind(current)
        try {
            bind(current, next)
            if (capture === current) position = next
        } catch (error: Throwable) {
            val reason = "the camera could not switch: ${describe(error)}"
            fail(reason)
            throw FfiMoqException.Other(reason)
        }
    }

    /** Stops the camera and detaches the preview. */
    fun stop() {
        onMainSync {
            AppForeground.stopObserving(onForeground)
            if (capture == null && disabled == null) return@onMainSync
            disabled = null
            release()
            _state.value = SourceState(SourcePhase.Stopped)
        }
    }

    private fun unbind(current: Capture) {
        closedWatch.cancel()
        current.camera?.cameraInfo?.cameraState?.removeObservers(current.owner)
        current.preview?.let { current.provider?.unbind(it) }
        current.preview = null
    }

    private fun followPublisher(current: Capture) {
        current.follow = scope.launch {
            // The state too: a start() that throws after a stop() leaves the renderer null.
            current.video.activeRenderer.combine(current.video.state, ::Pair).collect { (renderer, state) ->
                if (capture !== current) return@collect
                if (renderer == null && state.phase == SourcePhase.Failed) {
                    fail("the video publisher failed: ${state.error}")
                } else if (renderer !== current.renderer) {
                    // The camera must not keep drawing into the Surface of an ended run.
                    current.renderer = renderer
                    unbind(current)
                    if (renderer != null) {
                        try {
                            bind(current, position)
                        } catch (error: Exception) {
                            fail("the camera could not start again: ${describe(error)}")
                        }
                    }
                }
            }
        }
    }

    private fun release() {
        val current = capture ?: return
        capture = null
        current.follow?.cancel()
        current.displayListener?.let {
            MoqContext.require().getSystemService(DisplayManager::class.java).unregisterDisplayListener(it)
        }
        unbind(current)
        if (current.owner.registry.currentState != Lifecycle.State.INITIALIZED) {
            current.owner.registry.currentState = Lifecycle.State.DESTROYED
        }
        current.video.renderer?.stopCamera()
    }

    private fun fail(reason: String) {
        AppForeground.stopObserving(onForeground)
        release()
        _state.value = failedState(reason)
    }

    private fun restartDisabled() {
        val ended = disabled ?: return
        leftForeground = false
        // Posted: a stop() that comes first clears `disabled`, and the camera stays stopped.
        scope.launch {
            if (disabled !== ended) return@launch
            disabled = null
            // start() throws this without a state of its own, to its caller.
            if (ended.video.inputSurface == null) {
                _state.value = failedState("the camera could not start again: the VideoPublisher is stopped")
                return@launch
            }
            // Any other failure to start is in `state`.
            runCatching { start(ended.video, ended.output) }
        }
    }

    @SuppressLint("MissingPermission")
    private fun bind(current: Capture, facing: CameraPosition) {
        val provider = checkNotNull(current.provider)
        val preview = Preview.Builder()
            .setResolutionSelector(
                ResolutionSelector.Builder()
                    .setResolutionStrategy(
                        ResolutionStrategy(
                            Size(options.width, options.height),
                            ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER,
                        ),
                    )
                    .build(),
            )
            .setTargetFrameRate(Range(options.frameRate, options.frameRate))
            .build()
        preview.setSurfaceProvider(MoqContext.require().mainExecutor) { provideSurface(current, it) }
        val camera = provider.bindToLifecycle(current.owner, selectorFor(facing), preview)
        current.preview = preview
        current.camera = camera
        val states = camera.cameraInfo.cameraState
        // LiveData hands a new observer its last value: the error that ended an earlier run.
        val stale = states.value
        states.observe(current.owner) { state ->
            val error = state.error
            if (state === stale || capture !== current) return@observe
            if (state.type == CameraState.Type.CLOSED && error == null) {
                closedWatch.closed(isStillClosed = { states.value?.type == CameraState.Type.CLOSED }) {
                    end(current, "the camera closed without an error", disable = !AppForeground.isForeground)
                }
                return@observe
            }
            closedWatch.cancel()
            // CameraX retries the recoverable ones by itself. For the others it says
            // OPENING while it still retries, and CLOSING or CLOSED once it gave up.
            if (state.type == CameraState.Type.OPENING) return@observe
            if (error == null || error.type != CameraState.ErrorType.CRITICAL) return@observe
            end(
                current,
                "the camera stopped with CameraX error ${error.code}",
                disable = error.code == CameraState.ERROR_CAMERA_DISABLED,
            )
        }
    }

    /** The camera of [current] ended by itself; [disable]d, it starts again in the foreground. */
    private fun end(current: Capture, reason: String, disable: Boolean) {
        if (capture !== current) return
        if (!disable) {
            fail(reason)
            return
        }
        release()
        _state.value = failedState(reason)
        disabled = current
        // The app may be back already, when the error arrives late.
        if (leftForeground && AppForeground.isForeground) restartDisabled()
    }

    private fun provideSurface(current: Capture, request: SurfaceRequest) {
        val renderer = current.video.renderer
        // Set by the time the request arrives: it is posted to this thread after bind returns.
        val camera = current.camera
        val posted = capture === current && camera != null && renderer != null && renderer.startCamera(
            request.resolution.width,
            request.resolution.height,
            rotationSinceNatural(MoqContext.require(), camera.cameraInfo),
            current.output,
        ) { surface ->
            // The publisher owns the Surface and releases it.
            request.provideSurface(surface, Runnable::run) {}
        }
        if (!posted) request.willNotProvideSurface()
    }

    private fun followDisplayRotation(context: Context, current: Capture) {
        val listener = object : DisplayManager.DisplayListener {
            override fun onDisplayAdded(displayId: Int) = Unit
            override fun onDisplayRemoved(displayId: Int) = Unit
            override fun onDisplayChanged(displayId: Int) {
                val camera = current.camera ?: return
                current.video.renderer?.setRotation(rotationSinceNatural(context, camera.cameraInfo))
            }
        }
        context.getSystemService(DisplayManager::class.java)
            .registerDisplayListener(listener, Handler(Looper.getMainLooper()))
        current.displayListener = listener
    }

    /**
     * The camera's transform of a SurfaceTexture already turns pictures upright
     * for the device's natural orientation; this is what the display adds.
     */
    private fun rotationSinceNatural(context: Context, info: CameraInfo): Int {
        val display = context.getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY)
        val now = info.getSensorRotationDegrees(display?.rotation ?: Surface.ROTATION_0)
        return (now - info.getSensorRotationDegrees(Surface.ROTATION_0) + 360) % 360
    }

    private fun selectorFor(position: CameraPosition): CameraSelector = when (position) {
        CameraPosition.Back -> CameraSelector.DEFAULT_BACK_CAMERA
        CameraPosition.Front -> CameraSelector.DEFAULT_FRONT_CAMERA
    }

    private suspend fun awaitCameraProvider(context: Context): ProcessCameraProvider =
        suspendCancellableCoroutine { continuation ->
            val future = ProcessCameraProvider.getInstance(context)
            future.addListener(
                {
                    try {
                        continuation.resume(future.get())
                    } catch (error: Throwable) {
                        continuation.resumeWithException(error)
                    }
                },
                context.mainExecutor,
            )
        }

    /** Runs [block] on the main thread and returns after it ran. */
    private fun onMainSync(block: () -> Unit) {
        if (Looper.myLooper() == Looper.getMainLooper()) {
            block()
            return
        }
        val done = CountDownLatch(1)
        Handler(Looper.getMainLooper()).post {
            try {
                block()
            } finally {
                done.countDown()
            }
        }
        done.await(1, TimeUnit.SECONDS)
    }

    private class CameraLifecycleOwner : LifecycleOwner {
        val registry = LifecycleRegistry(this)
        override val lifecycle: Lifecycle get() = registry
    }
}
