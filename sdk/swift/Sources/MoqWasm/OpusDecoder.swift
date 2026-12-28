import AVFAudio
import AudioToolbox
import Foundation

/// The decoder the engine's steps ask for. One that could not be made is tried
/// again at each packet, so that the failures are counted.
struct OpusStream {
    private let make: (Int) throws -> OpusDecoder
    private var channels: Int?
    private var decoder: OpusDecoder?

    init(make: @escaping (Int) throws -> OpusDecoder = OpusDecoder.init) {
        self.make = make
    }

    mutating func configure(channels: Int) throws {
        self.channels = channels
        decoder = nil
        decoder = try make(channels)
    }

    /// Nil before the first `configure`.
    mutating func decoderForPacket() throws -> OpusDecoder? {
        if decoder == nil, let channels {
            decoder = try make(channels)
        }
        return decoder
    }

    func reset() {
        decoder?.reset()
    }
}

/// The Opus decoder of one player: a packet in, interleaved float PCM at 48 kHz
/// out. Used by one task at a time.
final class OpusDecoder {
    let channels: Int
    private let inputFormat: AVAudioFormat
    private let outputFormat: AVAudioFormat
    private let converter: AVAudioConverter

    init(channels: Int) throws {
        guard
            let input = AVAudioFormat(settings: [
                AVFormatIDKey: kAudioFormatOpus,
                AVSampleRateKey: AudioSession.sampleRate,
                AVNumberOfChannelsKey: channels,
            ]),
            let output = AVAudioFormat(
                commonFormat: .pcmFormatFloat32, sampleRate: AudioSession.sampleRate,
                channels: AVAudioChannelCount(channels), interleaved: true),
            let converter = AVAudioConverter(from: input, to: output)
        else {
            throw MoqError.InvalidMedia(reason: "could not create the Opus decoder")
        }
        // Priming would hold samples back and move them off their capture times.
        converter.primeMethod = .none
        self.channels = channels
        self.inputFormat = input
        self.outputFormat = output
        self.converter = converter
    }

    /// Forgets the previous packets.
    func reset() {
        converter.reset()
    }

    func decode(_ packet: Data) throws -> [Float] {
        let input = AVAudioCompressedBuffer(
            format: inputFormat, packetCapacity: 1, maximumPacketSize: packet.count)
        packet.withUnsafeBytes { bytes in
            input.data.copyMemory(from: bytes.baseAddress!, byteCount: packet.count)
        }
        input.byteLength = UInt32(packet.count)
        input.packetCount = 1
        input.packetDescriptions?.pointee = AudioStreamPacketDescription(
            mStartOffset: 0, mVariableFramesInPacket: 0, mDataByteSize: UInt32(packet.count))
        // An Opus packet holds up to 120 ms.
        guard let output = AVAudioPCMBuffer(pcmFormat: outputFormat, frameCapacity: 5_760) else {
            throw MoqError.Other(reason: "could not allocate the PCM buffer")
        }
        // `convert` calls its input block before it returns; the iOS 26 SDK takes it as `@Sendable`.
        nonisolated(unsafe) var supplied = false
        var failure: NSError?
        let status = converter.convert(to: output, error: &failure) { _, outStatus in
            if supplied {
                // `.endOfStream` would finish the converter for good.
                outStatus.pointee = .noDataNow
                return nil
            }
            supplied = true
            outStatus.pointee = .haveData
            return input
        }
        guard status != .error, let data = output.floatChannelData else {
            throw MoqError.InvalidMedia(reason: "Opus decoding failed: \(String(describing: failure))")
        }
        return Array(
            UnsafeBufferPointer(start: data[0], count: Int(output.frameLength) * channels))
    }
}
