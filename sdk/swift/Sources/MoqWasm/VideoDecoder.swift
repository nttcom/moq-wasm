import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

/// The H.264 decoder of one player. The session is made from the SPS and PPS of
/// a keyframe; until then pictures are skipped. Used by one task at a time.
final class VideoDecoder {
    private static let countLock = NSLock()
    nonisolated(unsafe) private static var sessions = 0

    /// For tests: decoder sessions alive in the process.
    static var liveSessions: Int {
        countLock.withLock { sessions }
    }

    private var session: VTDecompressionSession?
    private var format: CMVideoFormatDescription?
    private var parameterSets: [[UInt8]] = []

    deinit {
        invalidate()
    }

    /// Frees the session; decoding starts again at the next keyframe.
    func invalidate() {
        if let session {
            VTDecompressionSessionInvalidate(session)
            Self.countLock.withLock { Self.sessions -= 1 }
        }
        session = nil
        format = nil
        parameterSets = []
    }

    /// Decodes one Annex B access unit; nil when it gives no picture.
    func decode(_ data: Data, keyframe: Bool) throws -> CVPixelBuffer? {
        let units = annexBUnits(data)
        if keyframe {
            let sets = [7, 8].compactMap { type in units.last { ($0.first ?? 0) & 0x1F == type } }
            if sets.count == 2, sets != parameterSets {
                invalidate()
                try makeSession(sets)
            }
        }
        guard let session, let format else { return nil }

        var avcc: [UInt8] = []
        for unit in units where !unit.isEmpty {
            let type = unit[0] & 0x1F
            // Parameter sets are in the format; delimiters are not for AVCC.
            if type == 7 || type == 8 || type == 9 { continue }
            withUnsafeBytes(of: UInt32(unit.count).bigEndian) { avcc.append(contentsOf: $0) }
            avcc.append(contentsOf: unit)
        }
        guard !avcc.isEmpty else { return nil }

        var block: CMBlockBuffer?
        try check(
            CMBlockBufferCreateWithMemoryBlock(
                allocator: kCFAllocatorDefault, memoryBlock: nil, blockLength: avcc.count,
                blockAllocator: kCFAllocatorDefault, customBlockSource: nil, offsetToData: 0,
                dataLength: avcc.count, flags: 0, blockBufferOut: &block))
        guard let block else { return nil }
        try avcc.withUnsafeBytes { bytes in
            try check(
                CMBlockBufferReplaceDataBytes(
                    with: bytes.baseAddress!, blockBuffer: block, offsetIntoDestination: 0,
                    dataLength: avcc.count))
        }
        var size = avcc.count
        var sample: CMSampleBuffer?
        try check(
            CMSampleBufferCreateReady(
                allocator: kCFAllocatorDefault, dataBuffer: block, formatDescription: format,
                sampleCount: 1, sampleTimingEntryCount: 0, sampleTimingArray: nil,
                sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sample))
        guard let sample else { return nil }

        // Without the asynchronous flag the callback runs before the call returns.
        let output = Output()
        try check(
            VTDecompressionSessionDecodeFrame(
                session, sampleBuffer: sample, flags: [], infoFlagsOut: nil
            ) { status, _, image, _, _ in
                output.status = status
                output.picture = image
            })
        try check(output.status)
        return output.picture
    }

    /// What the decoder's callback hands back.
    private final class Output: @unchecked Sendable {
        var status = noErr
        var picture: CVPixelBuffer?
    }

    private func makeSession(_ sets: [[UInt8]]) throws {
        var format: CMFormatDescription?
        let status = sets[0].withUnsafeBufferPointer { sps in
            sets[1].withUnsafeBufferPointer { pps in
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    allocator: kCFAllocatorDefault, parameterSetCount: 2,
                    parameterSetPointers: [sps.baseAddress!, pps.baseAddress!],
                    parameterSetSizes: [sps.count, pps.count],
                    nalUnitHeaderLength: 4, formatDescriptionOut: &format)
            }
        }
        try check(status)
        guard let format else { return }
        let attributes: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String:
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            kCVPixelBufferIOSurfacePropertiesKey as String: [String: Any](),
        ]
        var session: VTDecompressionSession?
        try check(
            VTDecompressionSessionCreate(
                allocator: kCFAllocatorDefault, formatDescription: format,
                decoderSpecification: nil, imageBufferAttributes: attributes as CFDictionary,
                outputCallback: nil, decompressionSessionOut: &session))
        guard let session else { return }
        VTSessionSetProperty(
            session, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        Self.countLock.withLock { Self.sessions += 1 }
        self.session = session
        self.format = format
        parameterSets = sets
    }

    private func check(_ status: OSStatus) throws {
        guard status == noErr else {
            throw MoqError.InvalidMedia(reason: "H.264 decoding failed: \(status)")
        }
    }
}
