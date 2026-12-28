package com.nttcom.moqwasm

import android.media.MediaCodec
import android.media.MediaFormat
import java.io.ByteArrayOutputStream
import java.nio.ByteOrder

data class DecodedVideoFrame(
    val width: Int,
    val height: Int,
    val meanLuma: Int,
    val brightPixels: Int,
    val brightX: Double,
    val brightY: Double,
)

object VideoTestDecoder {
    fun decode(width: Int, height: Int, objects: List<Object>): List<DecodedVideoFrame> {
        val codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height)
        codec.configure(format, null, null, 0)
        codec.start()
        val frames = mutableListOf<DecodedVideoFrame>()
        try {
            val info = MediaCodec.BufferInfo()
            var input = 0
            var eos = false
            var stride = width
            var sliceHeight = height
            val deadline = System.nanoTime() + 15_000_000_000L
            while (System.nanoTime() < deadline) {
                val outIndex = codec.dequeueOutputBuffer(info, 0)
                if (outIndex >= 0) {
                    if ((info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) == 0) {
                        val buffer = codec.getOutputBuffer(outIndex)
                        if (buffer != null && info.size > 0) {
                            val data = ByteArray(info.size)
                            buffer.position(info.offset)
                            buffer.get(data)
                            val frame = decodeFrame(data, width, height, stride, sliceHeight)
                            if (frame != null) {
                                frames.add(frame)
                            } else {
                                val image = codec.getOutputImage(outIndex)
                                if (image != null) {
                                    frames.add(analyzeImage(image))
                                    image.close()
                                }
                            }
                        }
                    }
                    val eosOut = (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0
                    codec.releaseOutputBuffer(outIndex, false)
                    if (eosOut) break
                    continue
                }
                if (outIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    val format = codec.outputFormat
                    stride = format.getInteger("stride", width)
                    sliceHeight = format.getInteger("slice-height", height)
                    continue
                }
                if (outIndex == MediaCodec.INFO_OUTPUT_BUFFERS_CHANGED) continue
                if (input < objects.size) {
                    val inIndex = codec.dequeueInputBuffer(5_000)
                    if (inIndex >= 0) {
                        val payload = objects[input].payload
                        val buffer = codec.getInputBuffer(inIndex)!!
                        buffer.clear()
                        buffer.put(payload)
                        codec.queueInputBuffer(
                            inIndex,
                            0,
                            payload.size,
                            objects[input].timestampMicros?.toLong() ?: 0L,
                            0,
                        )
                        input++
                    }
                } else if (!eos) {
                    val inIndex = codec.dequeueInputBuffer(5_000)
                    if (inIndex >= 0) {
                        codec.queueInputBuffer(inIndex, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                        eos = true
                    }
                }
            }
        } finally {
            runCatching { codec.stop() }
            runCatching { codec.release() }
        }
        return frames
    }

    private fun decodeFrame(data: ByteArray, width: Int, height: Int, stride: Int, sliceHeight: Int): DecodedVideoFrame? {
        if (data.size < stride * sliceHeight) return null
        var sum = 0L
        var bright = 0
        var brightX = 0.0
        var brightY = 0.0
        for (y in 0 until height) {
            val row = y * stride
            for (x in 0 until width) {
                val luma = data[row + x].toInt() and 0xFF
                sum += luma
                if (luma > 128) {
                    bright++
                    brightX += x
                    brightY += y
                }
            }
        }
        val count = (width * height).coerceAtLeast(1)
        return DecodedVideoFrame(
            width = width,
            height = height,
            meanLuma = (sum / count).toInt(),
            brightPixels = bright,
            brightX = if (bright > 0) brightX / bright else 0.0,
            brightY = if (bright > 0) brightY / bright else 0.0,
        )
    }

    private fun analyzeImage(image: android.media.Image): DecodedVideoFrame {
        val plane = image.planes[0]
        val buffer = plane.buffer
        val rowStride = plane.rowStride
        val pixelStride = plane.pixelStride
        val w = image.width
        val h = image.height
        var sum = 0L
        var bright = 0
        var brightX = 0.0
        var brightY = 0.0
        for (y in 0 until h) {
            val row = y * rowStride
            for (x in 0 until w) {
                val index = row + x * pixelStride
                if (index < buffer.limit()) {
                    val luma = buffer.get(index).toInt() and 0xFF
                    sum += luma
                    if (luma > 128) {
                        bright++
                        brightX += x
                        brightY += y
                    }
                }
            }
        }
        val count = (w * h).coerceAtLeast(1)
        return DecodedVideoFrame(
            width = w,
            height = h,
            meanLuma = (sum / count).toInt(),
            brightPixels = bright,
            brightX = if (bright > 0) brightX / bright else 0.0,
            brightY = if (bright > 0) brightY / bright else 0.0,
        )
    }
}

object AudioTestDecoder {
    /** A standard OpusHead; the platform decoder requires it as csd-0. */
    private fun opusHead(): ByteArray = ByteArray(19).also { head ->
        "OpusHead".toByteArray(Charsets.US_ASCII).copyInto(head)
        head[8] = 1 // version
        head[9] = 1 // channels
        head[10] = 0x38.toByte() // pre-skip 312, little endian
        head[11] = 0x01.toByte()
        head[12] = 0x80.toByte() // input sample rate 48000, little endian
        head[13] = 0xBB.toByte()
    }

    private fun direct(bytes: ByteArray): java.nio.ByteBuffer =
        java.nio.ByteBuffer.allocateDirect(bytes.size).also { it.put(bytes); it.position(0) }

    private fun longLe(value: Long): ByteArray =
        java.nio.ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(value).array()

    fun decodeOpus(objects: List<Object>): ShortArray {
        val codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
        val format = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, 48_000, 1)
        format.setByteBuffer("csd-0", direct(opusHead()))
        // Codec delay 6.5 ms (312 samples at 48 kHz) and 80 ms seek pre-roll, as Ogg Opus carries them.
        format.setByteBuffer("csd-1", direct(longLe(6_500_000L)))
        format.setByteBuffer("csd-2", direct(longLe(80_000_000L)))
        codec.configure(format, null, null, 0)
        codec.start()
        val bytes = ByteArrayOutputStream()
        try {
            val info = MediaCodec.BufferInfo()
            var input = 0
            var eos = false
            val deadline = System.nanoTime() + 15_000_000_000L
            while (System.nanoTime() < deadline) {
                val outIndex = codec.dequeueOutputBuffer(info, 0)
                if (outIndex >= 0) {
                    val buffer = codec.getOutputBuffer(outIndex)
                    if (buffer != null && info.size > 0 && (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) == 0) {
                        val chunk = ByteArray(info.size)
                        buffer.position(info.offset)
                        buffer.get(chunk)
                        bytes.write(chunk)
                    }
                    val eosOut = (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0
                    codec.releaseOutputBuffer(outIndex, false)
                    if (eosOut) break
                    continue
                }
                if (outIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED || outIndex == MediaCodec.INFO_OUTPUT_BUFFERS_CHANGED) {
                    continue
                }
                if (input < objects.size) {
                    val inIndex = codec.dequeueInputBuffer(5_000)
                    if (inIndex >= 0) {
                        val payload = objects[input].payload
                        val buffer = codec.getInputBuffer(inIndex)!!
                        buffer.clear()
                        buffer.put(payload)
                        codec.queueInputBuffer(
                            inIndex,
                            0,
                            payload.size,
                            objects[input].timestampMicros?.toLong() ?: 0L,
                            0,
                        )
                        input++
                    }
                } else if (!eos) {
                    val inIndex = codec.dequeueInputBuffer(5_000)
                    if (inIndex >= 0) {
                        codec.queueInputBuffer(inIndex, 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
                        eos = true
                    }
                }
            }
        } finally {
            runCatching { codec.stop() }
            runCatching { codec.release() }
        }
        val raw = bytes.toByteArray()
        val shorts = ShortArray(raw.size / 2)
        val buffer = java.nio.ByteBuffer.wrap(raw).order(ByteOrder.LITTLE_ENDIAN)
        buffer.asShortBuffer().get(shorts)
        return shorts
    }
}
