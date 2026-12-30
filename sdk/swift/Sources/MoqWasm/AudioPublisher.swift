import AVFAudio
import AudioToolbox
import Foundation

/// Options of `AudioPublisher`.
public struct AudioPublisherOptions: Equatable, Sendable {
    public var channels: Int
    public var bitrate: Int

    public init(channels: Int = 1, bitrate: Int = 32_000) {
        self.channels = channels
        self.bitrate = bitrate
    }

    func validate() throws {
        guard channels == 1 || channels == 2, bitrate > 0 else {
            throw MoqError.InvalidArgument(reason: "invalid audio publisher options")
        }
    }
}

/// An Opus encoder (48 kHz, 20 ms frames) that feeds a `MediaSource` Opus
/// packets. Input PCM may have any sample rate and one or two channels.
public final class AudioPublisher: @unchecked Sendable {
    private let source: MediaSource
    private let options: AudioPublisherOptions
    private let lock = NSLock()
    private let opusInputFormat: AVAudioFormat
    private let opusOutputFormat: AVAudioFormat
    private let pcmOutputFormat: AVAudioFormat
    private let opusConverter: AVAudioConverter
    private let opusMaximumPacketSize: Int
    private var stateValue: MediaState = .running
    private var pcmConverter: AVAudioConverter?
    private var anchorMicros: Double?
    private var samplesSinceAnchor: UInt64 = 0
    private var pending: [Float] = []
    private var lastTimestampMicros: UInt64 = 0

    public var state: MediaState {
        lock.withLock { stateValue }
    }

    public init(
        source: MediaSource,
        options: AudioPublisherOptions = AudioPublisherOptions()
    ) throws {
        try options.validate()
        self.source = source
        self.options = options

        guard
            let inputFormat = AVAudioFormat(
                commonFormat: .pcmFormatFloat32,
                sampleRate: 48_000,
                channels: AVAudioChannelCount(options.channels),
                interleaved: false
            ),
            let outputFormat = AVAudioFormat(settings: [
                AVFormatIDKey: kAudioFormatOpus,
                AVSampleRateKey: 48_000,
                AVNumberOfChannelsKey: options.channels,
                AVEncoderBitRateKey: options.bitrate,
            ]),
            let converter = AVAudioConverter(from: inputFormat, to: outputFormat)
        else {
            throw MoqError.Other(reason: "could not create the Opus encoder")
        }
        converter.primeMethod = .none
        self.opusInputFormat = inputFormat
        self.opusOutputFormat = outputFormat
        self.opusConverter = converter
        self.opusMaximumPacketSize = max(converter.maximumOutputPacketSize, 1024)

        guard
            let pcmOutput = AVAudioFormat(
                commonFormat: .pcmFormatFloat32,
                sampleRate: 48_000,
                channels: AVAudioChannelCount(options.channels),
                interleaved: true
            )
        else {
            throw MoqError.Other(reason: "could not create the PCM format")
        }
        self.pcmOutputFormat = pcmOutput
        // `deinit` runs even when the step below throws.
        CaptureClock.publisherStarted()

        try source.configureAudio(
            codec: "opus",
            sampleRate: 48_000,
            channels: UInt8(options.channels),
            description: nil
        )
    }

    deinit {
        CaptureClock.publisherStopped()
    }

    /// Encodes interleaved float PCM in -1...1 captured at `hostTime`
    /// (host-time ticks). Throws when the encoder or the media source fails.
    public func push(
        _ samples: [Float],
        sampleRate: Double,
        channels: Int,
        hostTime: UInt64
    ) throws {
        guard sampleRate > 0, channels == 1 || channels == 2 else {
            throw MoqError.InvalidArgument(reason: "unsupported PCM format")
        }
        guard samples.count % channels == 0 else {
            throw MoqError.InvalidArgument(
                reason: "the PCM sample count is not a whole number of frames")
        }
        if samples.isEmpty {
            return
        }

        lock.lock()
        defer { lock.unlock() }
        if case .failed(let reason) = stateValue {
            throw MoqError.MediaStopped(reason: reason)
        }
        do {
            let converted = try convertToTarget(
                samples, sampleRate: sampleRate, channels: channels)
            try encodeFrames(converted, hostTime: hostTime)
        } catch {
            stateValue = .failed(reason: describeError(error))
            throw error
        }
    }

    private func convertToTarget(
        _ samples: [Float], sampleRate: Double, channels: Int
    ) throws -> [Float] {
        if sampleRate == 48_000 && channels == options.channels {
            return samples
        }
        if pcmConverter?.inputFormat.sampleRate != sampleRate
            || pcmConverter?.inputFormat.channelCount != AVAudioChannelCount(channels)
        {
            guard
                let inputFormat = AVAudioFormat(
                    commonFormat: .pcmFormatFloat32,
                    sampleRate: sampleRate,
                    channels: AVAudioChannelCount(channels),
                    interleaved: true
                ),
                let converter = AVAudioConverter(from: inputFormat, to: pcmOutputFormat)
            else {
                throw MoqError.Other(reason: "could not convert the PCM format")
            }
            converter.primeMethod = .none
            pcmConverter = converter
        }
        guard let converter = pcmConverter else {
            throw MoqError.Other(reason: "could not convert the PCM format")
        }
        let inputFormat = converter.inputFormat

        let inputFrames = samples.count / channels
        let targetChannels = options.channels
        // `convert` calls its input block before it returns; the iOS 26 SDK takes it as `@Sendable`.
        nonisolated(unsafe) var offset = 0
        var converted: [Float] = []
        while true {
            let capacity = AVAudioFrameCount(
                min(max(inputFrames * 2 + 64, 1024), 8_192))
            guard
                let output = AVAudioPCMBuffer(
                    pcmFormat: pcmOutputFormat, frameCapacity: capacity)
            else {
                throw MoqError.Other(reason: "could not allocate the PCM output buffer")
            }
            var conversionError: NSError?
            let status = converter.convert(to: output, error: &conversionError) {
                requested, outStatus in
                guard offset < inputFrames else {
                    // Keep the converter alive for later pushes; endOfStream
                    // would latch it finished after the first push.
                    outStatus.pointee = .noDataNow
                    return nil
                }
                let take = min(Int(requested), inputFrames - offset)
                guard
                    let slice = AVAudioPCMBuffer(
                        pcmFormat: inputFormat, frameCapacity: AVAudioFrameCount(take))
                else {
                    outStatus.pointee = .endOfStream
                    return nil
                }
                slice.frameLength = AVAudioFrameCount(take)
                samples.withUnsafeBufferPointer { source in
                    slice.floatChannelData![0].update(
                        from: source.baseAddress! + offset * channels,
                        count: take * channels
                    )
                }
                offset += take
                outStatus.pointee = .haveData
                return slice
            }
            if let conversionError {
                throw MoqError.Other(reason: "PCM conversion failed: \(conversionError)")
            }
            if status == .error {
                throw MoqError.Other(reason: "PCM conversion failed")
            }
            let count = Int(output.frameLength) * targetChannels
            if count > 0, let data = output.floatChannelData?[0] {
                converted.append(
                    contentsOf: UnsafeBufferPointer(start: data, count: count))
            }
            if status == .endOfStream || status == .inputRanDry || count == 0 {
                break
            }
        }
        return converted
    }

    private func encodeFrames(_ samples: [Float], hostTime: UInt64) throws {
        let channels = options.channels
        let frames = samples.count / channels
        let sampleRate = 48_000.0
        let captureMicros = Double(CaptureClock.unixMicros(hostTime: hostTime))
        let pushDuration = Double(frames) * 1_000_000 / sampleRate

        if let anchor = anchorMicros {
            let expected = anchor + Double(samplesSinceAnchor) * 1_000_000 / sampleRate
            let tolerance = max(pushDuration, 20_000)
            if captureMicros > expected + tolerance {
                pending.removeAll(keepingCapacity: true)
                samplesSinceAnchor = 0
                anchorMicros = captureMicros
            } else if expected > captureMicros + tolerance {
                let lead = expected - captureMicros
                let step = min(lead - tolerance, min(pushDuration, 20_000) / 100)
                anchorMicros = max(0, anchor - step)
            }
        } else {
            anchorMicros = captureMicros
            samplesSinceAnchor = 0
        }

        pending.append(contentsOf: samples)
        samplesSinceAnchor += UInt64(frames)
        let frameSamples = 960
        let frameLength = frameSamples * channels
        while pending.count >= frameLength {
            let frame = Array(pending.prefix(frameLength))
            pending.removeFirst(frameLength)
            let pendingFrames = UInt64(pending.count / channels)
            let frameOffset = samplesSinceAnchor - pendingFrames - UInt64(frameSamples)
            let anchor = anchorMicros ?? captureMicros
            let micros = anchor + Double(frameOffset) * 1_000_000 / sampleRate
            let timestamp = max(
                UInt64(max(0, micros.rounded())), lastTimestampMicros)
            lastTimestampMicros = timestamp
            try encode(frame: frame, timestampMicros: timestamp)
        }
    }

    private func encode(frame: [Float], timestampMicros: UInt64) throws {
        let channels = options.channels
        let frameSamples = 960
        guard
            let pcm = AVAudioPCMBuffer(
                pcmFormat: opusInputFormat, frameCapacity: AVAudioFrameCount(frameSamples))
        else {
            throw MoqError.Other(reason: "could not allocate the Opus input buffer")
        }
        pcm.frameLength = AVAudioFrameCount(frameSamples)
        let data = pcm.floatChannelData!
        for channel in 0..<channels {
            let destination = data[channel]
            for index in 0..<frameSamples {
                destination[index] = frame[index * channels + channel]
            }
        }

        let compressed = AVAudioCompressedBuffer(
            format: opusOutputFormat,
            packetCapacity: 1,
            maximumPacketSize: opusMaximumPacketSize
        )
        // `convert` calls its input block before it returns; the iOS 26 SDK takes it as `@Sendable`.
        nonisolated(unsafe) var supplied = false
        var conversionError: NSError?
        let status = opusConverter.convert(to: compressed, error: &conversionError) {
            _, outStatus in
            if supplied {
                // `.endOfStream` would finish the converter for good.
                outStatus.pointee = .noDataNow
                return nil
            }
            supplied = true
            outStatus.pointee = .haveData
            return pcm
        }
        if let conversionError {
            throw MoqError.Other(reason: "Opus encoding failed: \(conversionError)")
        }
        if status == .error {
            throw MoqError.Other(reason: "Opus encoding failed")
        }
        guard compressed.packetCount > 0, compressed.byteLength > 0 else {
            return
        }
        // As `AudioFramer` of the Rust SDK rates it.
        let level = audioLevel(frame)
        try source.pushAudio(
            data: Data(bytes: compressed.data, count: Int(compressed.byteLength)),
            timestampMicros: timestampMicros,
            level: level,
            voiceActivity: level <= 50
        )
    }

    private func audioLevel(_ samples: [Float]) -> UInt8 {
        var sum = 0.0
        for sample in samples {
            let value = Double(sample)
            sum += value * value
        }
        let rms = (sum / Double(samples.count)).squareRoot()
        guard rms > 0 else { return 127 }
        let level = (-20.0 * log10(rms)).rounded()
        guard level.isFinite else { return 127 }
        return UInt8(min(127, max(0, level)))
    }
}
