import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

/// Options of `VideoPublisher`. `width` and `height` are swapped when the
/// pictures' orientation differs, so a device held upright publishes upright
/// pictures without stretching them.
public struct VideoPublisherOptions: Equatable, Sendable {
    public var width: Int
    public var height: Int
    public var frameRate: Int
    public var bitrate: Int
    public var keyframeIntervalSeconds: Double

    public init(
        width: Int = 1280,
        height: Int = 720,
        frameRate: Int = 30,
        bitrate: Int = 1_500_000,
        keyframeIntervalSeconds: Double = 2
    ) {
        self.width = width
        self.height = height
        self.frameRate = frameRate
        self.bitrate = bitrate
        self.keyframeIntervalSeconds = keyframeIntervalSeconds
    }

    func validate() throws {
        guard width > 0, height > 0, frameRate > 0, bitrate > 0, keyframeIntervalSeconds > 0 else {
            throw MoqError.InvalidArgument(reason: "invalid video publisher options")
        }
    }
}

/// A hardware H.264 encoder that feeds a `MediaSource` an Annex B access unit
/// per picture, with SPS/PPS on every keyframe. A `keyframe_request` from the
/// source forces the next picture to be a keyframe. When the encoder is
/// behind, input frames are dropped. It encodes until it is released.
public final class VideoPublisher: @unchecked Sendable {
    private let source: MediaSource
    private let options: VideoPublisherOptions
    private let lock = NSLock()
    private let publishLock = NSLock()
    /// Serializes `push` and guards `session` and its size.
    private let encodeLock = NSLock()
    private var session: VTCompressionSession?
    private var size: (width: Int, height: Int)
    private var stateValue: MediaState = .running
    private var pendingFrames = 0
    private var keyframeRequested = false
    private var configured = false
    private var lastTimestampMicros: UInt64 = 0
    /// Input frames in the encoder's pipeline at once; a push beyond this is
    /// dropped instead of queued without a bound.
    /// The simulator's software encoder holds 13 before its first output, so
    /// a smaller bound would stall it.
    private let maximumPendingFrames = 24
    /// Names the session, so a callback of a replaced one is not counted.
    private var generation = 0
    /// The session is of no more use; the next push makes another.
    private var sessionLost = false
    /// Set from the loss of a session until a picture is encoded again.
    private var lostSince: ContinuousClock.Instant?
    private var lastLoss = ContinuousClock.now
    /// Guarded by `encodeLock`.
    private var sessionMadeAt: ContinuousClock.Instant?
    /// An encoder stays away for a while, as in the background.
    private static let remakeInterval = Duration.milliseconds(500)
    /// Keeps a broken encoder from being made again for ever.
    private static let recoveryLimit = Duration.seconds(5)

    public var state: MediaState {
        lock.withLock { stateValue }
    }

    public init(
        source: MediaSource,
        options: VideoPublisherOptions = VideoPublisherOptions()
    ) throws {
        try options.validate()
        self.source = source
        self.options = options
        self.size = (options.width, options.height)
        // `deinit` runs even when a step below throws.
        CaptureClock.publisherStarted()
        self.session = try Self.makeSession(options, width: options.width, height: options.height)

        KeyframeRequests.forward(from: source, to: self)
    }

    deinit {
        CaptureClock.publisherStopped()
        // The last reference may go away inside the encoder's own callback, so
        // tear the session down elsewhere.
        if let session {
            nonisolated(unsafe) let session = session
            DispatchQueue.global().async {
                VTCompressionSessionInvalidate(session)
            }
        }
    }

    /// `configure` is replaced by tests.
    static func makeSession(
        _ options: VideoPublisherOptions, width: Int, height: Int,
        configure: (VTCompressionSession, VideoPublisherOptions) throws -> Void =
            VideoPublisher.configure
    ) throws -> VTCompressionSession {
        // Low-latency rate control where the encoder offers it and takes every
        // property, else the default encoder. Hardware acceleration is the
        // default; the simulator encodes in software.
        let lowLatency =
            [kVTVideoEncoderSpecification_EnableLowLatencyRateControl as String: true]
            as CFDictionary
        var failure: Error = MoqError.Other(reason: "could not create the H.264 encoder")
        for specification in [lowLatency, nil] {
            var created: VTCompressionSession?
            let status = VTCompressionSessionCreate(
                allocator: kCFAllocatorDefault,
                width: Int32(width),
                height: Int32(height),
                codecType: kCMVideoCodecType_H264,
                encoderSpecification: specification,
                imageBufferAttributes: nil,
                compressedDataAllocator: nil,
                outputCallback: nil,
                refcon: nil,
                compressionSessionOut: &created
            )
            guard status == noErr, let created else {
                failure = MoqError.Other(reason: "could not create the H.264 encoder: \(status)")
                continue
            }
            do {
                try configure(created, options)
                return created
            } catch {
                VTCompressionSessionInvalidate(created)
                failure = error
            }
        }
        throw failure
    }

    private static func configure(
        _ session: VTCompressionSession, _ options: VideoPublisherOptions
    ) throws {
        func set(_ key: CFString, _ value: CFTypeRef) throws {
            let status = VTSessionSetProperty(session, key: key, value: value)
            guard status == noErr else {
                throw MoqError.Other(reason: "the H.264 encoder refused \(key): \(status)")
            }
        }
        try set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue)
        try set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse)
        do {
            try set(
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel)
        } catch {
            try set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_Main_AutoLevel)
        }
        try set(kVTCompressionPropertyKey_AverageBitRate, NSNumber(value: options.bitrate))
        try set(
            kVTCompressionPropertyKey_MaxKeyFrameInterval,
            NSNumber(value: max(1, Int(Double(options.frameRate) * options.keyframeIntervalSeconds))))
        try set(
            kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
            NSNumber(value: options.keyframeIntervalSeconds))
        try set(kVTCompressionPropertyKey_ExpectedFrameRate, NSNumber(value: options.frameRate))
        // Pictures of another aspect are cropped, not stretched: bars would be
        // encoded into every picture. An encoder without the property still works.
        VTSessionSetProperty(
            session,
            key: kVTCompressionPropertyKey_PixelTransferProperties,
            value: [kVTPixelTransferPropertyKey_ScalingMode as String: kVTScalingMode_Trim]
                as CFDictionary)
        // Not every encoder has this one.
        VTSessionSetProperty(
            session,
            key: kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
            value: kCFBooleanTrue)
        let status = VTCompressionSessionPrepareToEncodeFrames(session)
        guard status == noErr else {
            throw MoqError.Other(reason: "the H.264 encoder could not start: \(status)")
        }
    }

    /// The encoder for pictures of this orientation, replaced when it changes.
    /// Nil while it is too soon to make a lost one again. Call under
    /// `encodeLock`.
    private func session(for pixelBuffer: CVPixelBuffer) throws -> VTCompressionSession? {
        let inputIsTall = CVPixelBufferGetHeight(pixelBuffer) > CVPixelBufferGetWidth(pixelBuffer)
        let optionsAreTall = options.height > options.width
        let wanted =
            inputIsTall == optionsAreTall
            ? (width: options.width, height: options.height)
            : (width: options.height, height: options.width)
        if let session, wanted == size {
            return session
        }
        if let session {
            VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
            discardSession()
        }
        if lock.withLock({ lostSince != nil }), let sessionMadeAt,
            sessionMadeAt.duration(to: .now) < Self.remakeInterval
        {
            return nil
        }
        sessionMadeAt = .now
        let created = try Self.makeSession(options, width: wanted.width, height: wanted.height)
        session = created
        size = wanted
        return created
    }

    /// Encodes a picture captured at `hostTime` (host-time ticks, the clock
    /// of the capture session). Throws when the encoder or the media source
    /// has failed; it drops the picture instead when the encoder is behind.
    public func push(_ pixelBuffer: CVPixelBuffer, hostTime: UInt64) throws {
        encodeLock.lock()
        defer { encodeLock.unlock() }
        if case .failed(let reason) = state {
            throw MoqError.MediaStopped(reason: reason)
        }
        if lock.withLock({ sessionLost }) {
            discardSession()
        }
        let session: VTCompressionSession
        do {
            guard let current = try self.session(for: pixelBuffer) else { return }
            session = current
        } catch {
            // Making a lost session again may take more than one try.
            if lock.withLock({ lostSince != nil && keepRecovering() }) {
                return
            }
            fail(describeError(error))
            throw error
        }
        lock.lock()
        if pendingFrames >= maximumPendingFrames {
            lock.unlock()
            return
        }
        let forceKeyframe = keyframeRequested || !configured
        keyframeRequested = false
        pendingFrames += 1
        let generation = generation
        lock.unlock()

        let timestampMicros = CaptureClock.unixMicros(hostTime: hostTime)
        let status = VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: pixelBuffer,
            presentationTimeStamp: CMTime(
                value: CMTimeValue(timestampMicros), timescale: 1_000_000),
            duration: CMTime(value: 1, timescale: CMTimeScale(options.frameRate)),
            frameProperties: forceKeyframe
                ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary : nil,
            infoFlagsOut: nil
        ) { [weak self] status, infoFlags, sampleBuffer in
            self?.didEncode(
                generation: generation,
                status: status,
                dropped: infoFlags.contains(.frameDropped),
                forcedKeyframe: forceKeyframe,
                sampleBuffer: sampleBuffer)
        }
        if status != noErr {
            lock.withLock { pendingFrames -= 1 }
            if restartSession(after: status) {
                return
            }
            fail("the H.264 encoder failed: \(status)")
            throw MoqError.Other(reason: "the H.264 encoder failed: \(status)")
        }
    }

    /// Whether `status` leaves only the session broken, as after a stay in the
    /// background, and another one may take its place.
    private func restartSession(after status: OSStatus) -> Bool {
        let recoverable = [
            kVTInvalidSessionErr, kVTVideoEncoderMalfunctionErr,
            kVTVideoEncoderNotAvailableNowErr, kVTSessionMalfunctionErr,
        ]
        guard recoverable.contains(status) else { return false }
        return lock.withLock {
            if sessionLost {
                return true
            }
            guard keepRecovering() else { return false }
            sessionLost = true
            return true
        }
    }

    /// Whether another session may be tried. Call under `lock`.
    private func keepRecovering() -> Bool {
        let now = ContinuousClock.now
        // A pause in the pushes is not time spent trying.
        if lostSince == nil || lastLoss.duration(to: now) > .seconds(2) {
            lostSince = now
        }
        lastLoss = now
        return lostSince.map { $0.duration(to: now) < Self.recoveryLimit } ?? true
    }

    /// Call under `encodeLock`.
    private func discardSession() {
        if let session {
            VTCompressionSessionInvalidate(session)
        }
        session = nil
        lock.withLock {
            sessionLost = false
            generation += 1
            pendingFrames = 0
            keyframeRequested = true
        }
    }

    /// For tests: what a stay in the background does to the session.
    func invalidateEncoder() {
        encodeLock.withLock {
            if let session {
                VTCompressionSessionInvalidate(session)
            }
        }
    }

    func forceKeyframe() {
        lock.withLock { keyframeRequested = true }
    }

    private func didEncode(
        generation: Int,
        status: OSStatus,
        dropped: Bool,
        forcedKeyframe: Bool,
        sampleBuffer: CMSampleBuffer?
    ) {
        let current = lock.withLock {
            guard generation == self.generation else { return false }
            pendingFrames -= 1
            if dropped && forcedKeyframe {
                keyframeRequested = true
            }
            if status == noErr && !dropped {
                lostSince = nil
            }
            return true
        }
        guard current else { return }
        if status != noErr {
            if restartSession(after: status) {
                return
            }
            fail("the H.264 encoder failed: \(status)")
            return
        }
        guard !dropped, let sampleBuffer else {
            return
        }

        publishLock.lock()
        defer { publishLock.unlock() }
        do {
            let (data, timestampMicros) = try makeAccessUnit(sampleBuffer)
            try source.pushVideo(data: data, timestampMicros: timestampMicros)
        } catch {
            fail(describeError(error))
        }
    }

    private func fail(_ reason: String) {
        lock.withLock {
            if case .running = stateValue {
                stateValue = .failed(reason: reason)
            }
        }
    }

    private func makeAccessUnit(_ sampleBuffer: CMSampleBuffer) throws -> (Data, UInt64) {
        let keyframe = isKeyframe(sampleBuffer)
        guard let formatDescription = CMSampleBufferGetFormatDescription(sampleBuffer) else {
            throw MoqError.InvalidMedia(reason: "the encoded sample has no format description")
        }
        var sps: [UInt8] = []
        var pps: [UInt8] = []
        var nalUnitHeaderLength = 4
        if keyframe {
            let sets = try h264ParameterSets(formatDescription)
            guard sets.parameterSets.count >= 2 else {
                throw MoqError.InvalidMedia(
                    reason: "the encoder did not give H.264 SPS and PPS")
            }
            sps = sets.parameterSets[0]
            pps = sets.parameterSets[1]
            nalUnitHeaderLength = sets.nalUnitHeaderLength
            guard sps.count >= 4, sps[0] & 0x1F == 7 else {
                throw MoqError.InvalidMedia(reason: "the encoder gave a malformed SPS")
            }
            if !lock.withLock({ configured }) {
                try source.configureVideo(
                    codec: String(format: "avc1.%02X%02X%02X", sps[1], sps[2], sps[3]))
                lock.withLock { configured = true }
            }
        }

        let sampleData = try blockBufferData(sampleBuffer)
        let units = try nalUnits(sampleData, lengthSize: nalUnitHeaderLength)
        var annexB = [UInt8]()
        annexB.reserveCapacity(sampleData.count + 32)
        if keyframe {
            appendStartCode(&annexB)
            annexB.append(contentsOf: sps)
            appendStartCode(&annexB)
            annexB.append(contentsOf: pps)
            for unit in units {
                guard let first = unit.first else { continue }
                let type = first & 0x1F
                if type == 7 || type == 8 { continue }
                appendStartCode(&annexB)
                annexB.append(contentsOf: unit)
            }
        } else {
            for unit in units {
                appendStartCode(&annexB)
                annexB.append(contentsOf: unit)
            }
        }

        // `publishLock` guards `lastTimestampMicros`.
        let presentationTime = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        lastTimestampMicros = max(
            lastTimestampMicros,
            UInt64(max(0, (presentationTime.seconds * 1_000_000).rounded())))
        return (Data(annexB), lastTimestampMicros)
    }

    private func isKeyframe(_ sampleBuffer: CMSampleBuffer) -> Bool {
        guard
            let attachments = CMSampleBufferGetSampleAttachmentsArray(
                sampleBuffer, createIfNecessary: false) as? [[String: Any]],
            let first = attachments.first,
            let notSync = first[kCMSampleAttachmentKey_NotSync as String] as? Bool
        else {
            return true
        }
        return !notSync
    }

    private func h264ParameterSets(_ formatDescription: CMFormatDescription) throws -> (
        parameterSets: [[UInt8]], nalUnitHeaderLength: Int
    ) {
        var count = 0
        var nalUnitHeaderLength: Int32 = 0
        var status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            formatDescription,
            parameterSetIndex: 0,
            parameterSetPointerOut: nil,
            parameterSetSizeOut: nil,
            parameterSetCountOut: &count,
            nalUnitHeaderLengthOut: &nalUnitHeaderLength
        )
        guard status == noErr, count > 0 else {
            throw MoqError.InvalidMedia(
                reason: "the encoder did not give H.264 parameter sets: \(status)")
        }
        var sets: [[UInt8]] = []
        for index in 0..<count {
            var pointer: UnsafePointer<UInt8>?
            var size = 0
            status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                formatDescription,
                parameterSetIndex: index,
                parameterSetPointerOut: &pointer,
                parameterSetSizeOut: &size,
                parameterSetCountOut: nil,
                nalUnitHeaderLengthOut: nil
            )
            guard status == noErr, let pointer, size > 0 else {
                throw MoqError.InvalidMedia(
                    reason: "could not read H.264 parameter set \(index): \(status)")
            }
            sets.append(Array(UnsafeBufferPointer(start: pointer, count: size)))
        }
        return (sets, Int(nalUnitHeaderLength))
    }

    private func blockBufferData(_ sampleBuffer: CMSampleBuffer) throws -> [UInt8] {
        guard let blockBuffer = CMSampleBufferGetDataBuffer(sampleBuffer) else {
            throw MoqError.InvalidMedia(reason: "the encoded sample has no data buffer")
        }
        let length = CMBlockBufferGetDataLength(blockBuffer)
        var data = [UInt8](repeating: 0, count: length)
        let status = CMBlockBufferCopyDataBytes(
            blockBuffer,
            atOffset: 0,
            dataLength: length,
            destination: &data
        )
        guard status == noErr else {
            throw MoqError.InvalidMedia(reason: "could not read the encoded sample: \(status)")
        }
        return data
    }

    private func nalUnits(_ data: [UInt8], lengthSize: Int) throws -> [[UInt8]] {
        guard lengthSize == 4 else {
            throw MoqError.InvalidMedia(reason: "unsupported H.264 NAL length size: \(lengthSize)")
        }
        var units: [[UInt8]] = []
        var offset = 0
        while offset + 4 <= data.count {
            let length = Int(data[offset]) << 24 | Int(data[offset + 1]) << 16
                | Int(data[offset + 2]) << 8 | Int(data[offset + 3])
            offset += 4
            guard length > 0, offset + length <= data.count else {
                throw MoqError.InvalidMedia(reason: "the encoded sample has a bad NAL length")
            }
            units.append(Array(data[offset..<(offset + length)]))
            offset += length
        }
        return units
    }
}

private func appendStartCode(_ output: inout [UInt8]) {
    output.append(contentsOf: [0, 0, 0, 1])
}
