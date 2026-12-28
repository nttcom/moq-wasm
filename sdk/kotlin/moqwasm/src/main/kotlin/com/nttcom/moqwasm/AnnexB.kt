package com.nttcom.moqwasm

import java.util.Locale

/** The H.264 parameter sets an encoder produced, in Annex B, and its WebCodecs codec string. */
internal class AvcParameterSets(val bytes: ByteArray, val codec: String)

/** Splits Annex B NAL units (start codes 00 00 01 or 00 00 00 01) into NAL units including the header byte. */
internal fun annexBNals(data: ByteArray): List<ByteArray> {
    val nals = mutableListOf<ByteArray>()
    var nalStart = -1
    var index = 0
    while (index + 2 < data.size) {
        val threeByte = data[index] == 0.toByte() &&
            data[index + 1] == 0.toByte() &&
            data[index + 2] == 1.toByte()
        val fourByte = index + 3 < data.size &&
            data[index] == 0.toByte() &&
            data[index + 1] == 0.toByte() &&
            data[index + 2] == 0.toByte() &&
            data[index + 3] == 1.toByte()
        if (fourByte || threeByte) {
            if (nalStart >= 0) {
                nals.add(data.copyOfRange(nalStart, index))
            }
            index += if (fourByte) 4 else 3
            nalStart = index
            continue
        }
        index += 1
    }
    if (nalStart >= 0 && nalStart < data.size) {
        nals.add(data.copyOfRange(nalStart, data.size))
    }
    return nals
}

internal fun nalType(nal: ByteArray): Int = if (nal.isEmpty()) -1 else nal[0].toInt() and 0x1F

/**
 * Converts encoder output (Annex B, or length-prefixed NALs when the output
 * has no start code) to Annex B with 4-byte start codes. LOC draft 04
 * §2.1.3–2.1.4 requires the 4-byte form for tracks that carry Video Config.
 */
internal fun toAnnexB(data: ByteArray): ByteArray {
    val nals = if (hasStartCode(data)) annexBNals(data) else lengthPrefixedNals(data)
    return withStartCodes(nals)
}

private fun hasStartCode(data: ByteArray): Boolean {
    if (data.size >= 3 && data[0] == 0.toByte() && data[1] == 0.toByte() && data[2] == 1.toByte()) {
        return true
    }
    return data.size >= 4 && data[0] == 0.toByte() && data[1] == 0.toByte() &&
        data[2] == 0.toByte() && data[3] == 1.toByte()
}

private fun lengthPrefixedNals(data: ByteArray): List<ByteArray> {
    val nals = mutableListOf<ByteArray>()
    var index = 0
    while (index + 4 <= data.size) {
        val length = ((data[index].toInt() and 0xFF) shl 24) or
            ((data[index + 1].toInt() and 0xFF) shl 16) or
            ((data[index + 2].toInt() and 0xFF) shl 8) or
            (data[index + 3].toInt() and 0xFF)
        index += 4
        if (length <= 0 || index + length > data.size) {
            return emptyList()
        }
        nals.add(data.copyOfRange(index, index + length))
        index += length
    }
    return nals
}

private fun withStartCodes(nals: List<ByteArray>): ByteArray {
    val size = nals.sumOf { 4 + it.size }
    val out = ByteArray(size)
    var offset = 0
    for (nal in nals) {
        out[offset] = 0
        out[offset + 1] = 0
        out[offset + 2] = 0
        out[offset + 3] = 1
        nal.copyInto(out, offset + 4)
        offset += 4 + nal.size
    }
    return out
}

/** The WebCodecs codec string `avc1.PPCCLL` from an H.264 SPS NAL (header byte included). */
internal fun codecStringFromSps(sps: ByteArray): String {
    require(sps.size >= 4) { "the SPS is too short" }
    return String.format(
        Locale.ROOT,
        "avc1.%02X%02X%02X",
        sps[1].toInt() and 0xFF,
        sps[2].toInt() and 0xFF,
        sps[3].toInt() and 0xFF,
    )
}

/**
 * Finds SPS/PPS in an Annex B or length-prefixed buffer and returns them
 * together as Annex B with 4-byte start codes, plus the codec string from SPS.
 */
internal fun extractParameterSets(data: ByteArray): AvcParameterSets? {
    val nals = if (hasStartCode(data)) annexBNals(data) else lengthPrefixedNals(data)
    val sps = nals.firstOrNull { nalType(it) == 7 } ?: return null
    val sets = nals.filter { val type = nalType(it); type == 7 || type == 8 }
        .sortedBy { if (nalType(it) == 7) 0 else 1 }
    return AvcParameterSets(withStartCodes(sets), codecStringFromSps(sps))
}
