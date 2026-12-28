package com.nttcom.moqwasm

import android.graphics.SurfaceTexture
import android.opengl.EGL14
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLDisplay
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES11Ext
import android.opengl.GLES20
import android.opengl.Matrix
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ExecutionException
import java.util.concurrent.FutureTask
import kotlin.math.abs
import kotlin.math.min

/**
 * The EGL/GL step of a [VideoPublisher]: pictures drawn into [input] are redrawn
 * upright into the encoder's Surface and, for a camera, into the preview.
 *
 * Every mutable field is used on the renderer's own thread only; the public
 * functions post to it.
 *
 * @param width and [height] are the encoder's picture size.
 * @param onEncoderDraw runs before a picture is handed to the encoder.
 * @param onError runs when drawing for the encoder failed.
 */
internal class VideoRenderer(
    private val encoderInput: Surface,
    private val width: Int,
    private val height: Int,
    private val onEncoderDraw: () -> Unit,
    private val onError: (Throwable) -> Unit,
) {
    private val thread = HandlerThread("moq-video-gl").apply { start() }
    private val handler = Handler(thread.looper)

    private var display: EGLDisplay = EGL14.EGL_NO_DISPLAY
    private var context: EGLContext = EGL14.EGL_NO_CONTEXT
    private var config: EGLConfig? = null
    private var idleSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var encoderSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var previewSurface: EGLSurface = EGL14.EGL_NO_SURFACE
    private var previewTarget: Surface? = null
    private var previewOutput: VideoOutput? = null
    private var texture: SurfaceTexture? = null
    private var textureId = 0
    private var program = 0
    private val textureMatrix = FloatArray(16)

    private var sourceWidth = width
    private var sourceHeight = height

    /** Degrees clockwise the picture is turned after the texture transform. */
    private var rotationDegrees = 0

    /** The Surface pictures are drawn into. */
    val input: Surface

    init {
        val setup = FutureTask { setUp() }
        handler.post(setup)
        input = try {
            setup.get()
        } catch (error: ExecutionException) {
            release()
            throw error.cause ?: error
        }
    }

    /**
     * Prepares [input] for camera frames of [frameWidth] x [frameHeight] and
     * then calls [ready] on the renderer's thread. Returns false when the
     * renderer was released, and [ready] never runs.
     */
    fun startCamera(
        frameWidth: Int,
        frameHeight: Int,
        rotation: Int,
        output: VideoOutput?,
        ready: (Surface) -> Unit,
    ): Boolean = handler.post {
        sourceWidth = frameWidth
        sourceHeight = frameHeight
        rotationDegrees = rotation
        previewOutput = output
        texture?.setDefaultBufferSize(frameWidth, frameHeight)
        ready(input)
    }

    fun setRotation(rotation: Int) {
        handler.post { rotationDegrees = rotation }
    }

    /** Back to pictures of the encoder's size, with no preview. */
    fun stopCamera() {
        handler.post {
            sourceWidth = width
            sourceHeight = height
            rotationDegrees = 0
            previewOutput = null
            releasePreview()
            texture?.setDefaultBufferSize(width, height)
        }
    }

    /** Releases the Surface, the GL objects and the thread. */
    fun release() {
        handler.post { tearDown() }
        thread.quitSafely()
        if (Thread.currentThread() != thread) thread.join(JOIN_TIMEOUT_MILLIS)
    }

    private fun setUp(): Surface {
        display = EGL14.eglGetDisplay(EGL14.EGL_DEFAULT_DISPLAY)
        check(display != EGL14.EGL_NO_DISPLAY) { "no EGL display" }
        val version = IntArray(2)
        check(EGL14.eglInitialize(display, version, 0, version, 1)) { "eglInitialize failed" }
        val attributes = intArrayOf(
            EGL14.EGL_RED_SIZE, 8,
            EGL14.EGL_GREEN_SIZE, 8,
            EGL14.EGL_BLUE_SIZE, 8,
            EGL14.EGL_ALPHA_SIZE, 8,
            EGL14.EGL_RENDERABLE_TYPE, EGL14.EGL_OPENGL_ES2_BIT,
            EGL14.EGL_SURFACE_TYPE, EGL14.EGL_WINDOW_BIT or EGL14.EGL_PBUFFER_BIT,
            EGL_RECORDABLE_ANDROID, 1,
            EGL14.EGL_NONE,
        )
        val configs = arrayOfNulls<EGLConfig>(1)
        val count = IntArray(1)
        check(EGL14.eglChooseConfig(display, attributes, 0, configs, 0, 1, count, 0) && count[0] > 0) { "no EGL config" }
        config = configs[0]
        context = EGL14.eglCreateContext(
            display,
            config,
            EGL14.EGL_NO_CONTEXT,
            intArrayOf(EGL14.EGL_CONTEXT_CLIENT_VERSION, 2, EGL14.EGL_NONE),
            0,
        )
        check(context != EGL14.EGL_NO_CONTEXT) { "eglCreateContext failed" }
        idleSurface = EGL14.eglCreatePbufferSurface(
            display,
            config,
            intArrayOf(EGL14.EGL_WIDTH, 1, EGL14.EGL_HEIGHT, 1, EGL14.EGL_NONE),
            0,
        )
        makeCurrent(idleSurface)
        encoderSurface = createWindowSurface(encoderInput)

        val textures = IntArray(1)
        GLES20.glGenTextures(1, textures, 0)
        textureId = textures[0]
        GLES20.glBindTexture(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, textureId)
        for ((name, value) in listOf(
            GLES20.GL_TEXTURE_MIN_FILTER to GLES20.GL_LINEAR,
            GLES20.GL_TEXTURE_MAG_FILTER to GLES20.GL_LINEAR,
            GLES20.GL_TEXTURE_WRAP_S to GLES20.GL_CLAMP_TO_EDGE,
            GLES20.GL_TEXTURE_WRAP_T to GLES20.GL_CLAMP_TO_EDGE,
        )) {
            GLES20.glTexParameteri(GLES11Ext.GL_TEXTURE_EXTERNAL_OES, name, value)
        }
        useQuadProgram()

        val created = SurfaceTexture(textureId)
        created.setDefaultBufferSize(width, height)
        created.setOnFrameAvailableListener({ drawFrame() }, handler)
        texture = created
        return Surface(created)
    }

    /** Links the program and binds its quad; the context never uses another. */
    private fun useQuadProgram() {
        program = GLES20.glCreateProgram()
        GLES20.glAttachShader(program, compileShader(GLES20.GL_VERTEX_SHADER, VERTEX_SHADER))
        GLES20.glAttachShader(program, compileShader(GLES20.GL_FRAGMENT_SHADER, FRAGMENT_SHADER))
        GLES20.glLinkProgram(program)
        val status = IntArray(1)
        GLES20.glGetProgramiv(program, GLES20.GL_LINK_STATUS, status, 0)
        check(status[0] != 0) { "shader link failed: ${GLES20.glGetProgramInfoLog(program)}" }
        GLES20.glUseProgram(program)
        bindAttribute("aPosition", floatArrayOf(-1f, -1f, 1f, -1f, -1f, 1f, 1f, 1f))
        bindAttribute("aTexCoord", floatArrayOf(0f, 0f, 1f, 0f, 0f, 1f, 1f, 1f))
    }

    private fun bindAttribute(name: String, values: FloatArray) {
        val data = ByteBuffer.allocateDirect(values.size * Float.SIZE_BYTES).order(ByteOrder.nativeOrder()).asFloatBuffer()
        data.put(values).position(0)
        val buffer = IntArray(1)
        GLES20.glGenBuffers(1, buffer, 0)
        GLES20.glBindBuffer(GLES20.GL_ARRAY_BUFFER, buffer[0])
        GLES20.glBufferData(GLES20.GL_ARRAY_BUFFER, values.size * Float.SIZE_BYTES, data, GLES20.GL_STATIC_DRAW)
        val location = GLES20.glGetAttribLocation(program, name)
        GLES20.glEnableVertexAttribArray(location)
        GLES20.glVertexAttribPointer(location, 2, GLES20.GL_FLOAT, false, 0, 0)
    }

    private fun compileShader(type: Int, source: String): Int {
        val shader = GLES20.glCreateShader(type)
        GLES20.glShaderSource(shader, source)
        GLES20.glCompileShader(shader)
        val status = IntArray(1)
        GLES20.glGetShaderiv(shader, GLES20.GL_COMPILE_STATUS, status, 0)
        check(status[0] != 0) { "shader compile failed: ${GLES20.glGetShaderInfoLog(shader)}" }
        return shader
    }

    private fun drawFrame() {
        val source = texture ?: return
        try {
            makeCurrent(idleSurface)
            source.updateTexImage()
            source.getTransformMatrix(textureMatrix)
            val captureNanos = CaptureClock.toMonotonicNanos(source.timestamp)
            onEncoderDraw()
            makeCurrent(encoderSurface)
            // Viewers get the picture unmirrored.
            draw(width, height, rotationDegrees, unmirror = mirrored())
            if (captureNanos > 0) EGLExt.eglPresentationTimeANDROID(display, encoderSurface, captureNanos)
            swap(encoderSurface)
        } catch (error: Throwable) {
            onError(error)
            return
        }
        try {
            drawPreview()
        } catch (error: Throwable) {
            // The preview is the app's Surface and may go away at any time: publishing goes on.
            Log.w(TAG, "the preview could not be drawn", error)
            releasePreview()
        }
    }

    private fun drawPreview() {
        val target = previewOutput?.surface()?.takeIf { it.isValid }
        if (target !== previewTarget) {
            releasePreview()
            if (target == null) return
            previewSurface = createWindowSurface(target)
            previewTarget = target
            makeCurrent(previewSurface)
            // Never wait for the preview's consumer: that would stall the encoder too.
            EGL14.eglSwapInterval(display, 0)
        }
        if (previewSurface == EGL14.EGL_NO_SURFACE) return
        makeCurrent(previewSurface)
        val size = IntArray(2)
        EGL14.eglQuerySurface(display, previewSurface, EGL14.EGL_WIDTH, size, 0)
        EGL14.eglQuerySurface(display, previewSurface, EGL14.EGL_HEIGHT, size, 1)
        // A front camera's preview stays mirrored, which turns the other way.
        val rotation = if (mirrored()) 360 - rotationDegrees else rotationDegrees
        draw(size[0], size[1], rotation, unmirror = false)
        swap(previewSurface)
    }

    private fun releasePreview() {
        if (previewSurface != EGL14.EGL_NO_SURFACE) {
            EGL14.eglMakeCurrent(display, idleSurface, idleSurface, context)
            EGL14.eglDestroySurface(display, previewSurface)
        }
        previewSurface = EGL14.EGL_NO_SURFACE
        previewTarget = null
    }

    /**
     * The texture transform mirrors the picture, as a front camera's does. An
     * upright picture's transform only flips it vertically.
     */
    private fun mirrored(): Boolean =
        textureMatrix[0] * textureMatrix[5] - textureMatrix[4] * textureMatrix[1] > 0

    /** Draws the whole picture, upright, into the middle of the current surface. */
    private fun draw(targetWidth: Int, targetHeight: Int, rotation: Int, unmirror: Boolean) {
        // The texture transform of a camera may already turn the picture by a quarter.
        val textureTurns = abs(textureMatrix[1]) > abs(textureMatrix[0])
        val sideways = textureTurns != (rotation % 180 != 0)
        val pictureWidth = if (sideways) sourceHeight else sourceWidth
        val pictureHeight = if (sideways) sourceWidth else sourceHeight
        val scale = min(targetWidth.toFloat() / pictureWidth, targetHeight.toFloat() / pictureHeight)
        val transform = FloatArray(16)
        Matrix.setIdentityM(transform, 0)
        Matrix.scaleM(transform, 0, pictureWidth * scale / targetWidth, pictureHeight * scale / targetHeight, 1f)
        Matrix.rotateM(transform, 0, -rotation.toFloat(), 0f, 0f, 1f)
        if (unmirror) Matrix.scaleM(transform, 0, -1f, 1f, 1f)

        GLES20.glViewport(0, 0, targetWidth, targetHeight)
        GLES20.glClearColor(0f, 0f, 0f, 1f)
        GLES20.glClear(GLES20.GL_COLOR_BUFFER_BIT)
        GLES20.glUniformMatrix4fv(GLES20.glGetUniformLocation(program, "uTexMatrix"), 1, false, textureMatrix, 0)
        GLES20.glUniformMatrix4fv(GLES20.glGetUniformLocation(program, "uTransform"), 1, false, transform, 0)
        GLES20.glDrawArrays(GLES20.GL_TRIANGLE_STRIP, 0, 4)
    }

    private fun createWindowSurface(surface: Surface): EGLSurface {
        val created = EGL14.eglCreateWindowSurface(display, config, surface, intArrayOf(EGL14.EGL_NONE), 0)
        check(created != EGL14.EGL_NO_SURFACE) { "eglCreateWindowSurface failed: ${eglError()}" }
        return created
    }

    private fun makeCurrent(surface: EGLSurface) {
        check(EGL14.eglMakeCurrent(display, surface, surface, context)) { "eglMakeCurrent failed: ${eglError()}" }
    }

    private fun swap(surface: EGLSurface) {
        check(EGL14.eglSwapBuffers(display, surface)) { "eglSwapBuffers failed: ${eglError()}" }
    }

    private fun eglError(): String = "0x${Integer.toHexString(EGL14.eglGetError())}"

    private fun tearDown() {
        texture?.let {
            input.release()
            it.release()
        }
        texture = null
        if (display == EGL14.EGL_NO_DISPLAY) return
        releasePreview()
        // Destroying the context frees its texture, program and buffers.
        EGL14.eglMakeCurrent(display, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_SURFACE, EGL14.EGL_NO_CONTEXT)
        if (encoderSurface != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(display, encoderSurface)
        if (idleSurface != EGL14.EGL_NO_SURFACE) EGL14.eglDestroySurface(display, idleSurface)
        if (context != EGL14.EGL_NO_CONTEXT) EGL14.eglDestroyContext(display, context)
        EGL14.eglReleaseThread()
        EGL14.eglTerminate(display)
        display = EGL14.EGL_NO_DISPLAY
    }

    private companion object {
        const val TAG = "VideoRenderer"
        const val EGL_RECORDABLE_ANDROID = 0x3142
        const val JOIN_TIMEOUT_MILLIS = 1_000L
        const val VERTEX_SHADER = """
            attribute vec2 aPosition;
            attribute vec2 aTexCoord;
            uniform mat4 uTexMatrix;
            uniform mat4 uTransform;
            varying vec2 vTexCoord;
            void main() {
                gl_Position = uTransform * vec4(aPosition, 0.0, 1.0);
                vTexCoord = (uTexMatrix * vec4(aTexCoord, 0.0, 1.0)).xy;
            }
        """
        const val FRAGMENT_SHADER = """
            #extension GL_OES_EGL_image_external : require
            precision mediump float;
            uniform samplerExternalOES uTexture;
            varying vec2 vTexCoord;
            void main() {
                gl_FragColor = texture2D(uTexture, vTexCoord);
            }
        """
    }
}
