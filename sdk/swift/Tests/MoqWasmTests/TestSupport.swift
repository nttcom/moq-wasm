import AVFAudio
import AVFoundation
import CoreMedia
import CoreVideo
import Darwin
import Foundation
import VideoToolbox
import XCTest
@testable import MoqWasm

struct TestTimeout: Error {
    let seconds: Double
}

func withTimeout<T: Sendable>(
    seconds: Double,
    _ operation: @escaping @Sendable () async throws -> T
) async throws -> T {
    try await withThrowingTaskGroup(of: T.self) { group in
        group.addTask {
            try await operation()
        }
        group.addTask {
            try await Task.sleep(nanoseconds: UInt64(seconds * 1_000_000_000))
            throw TestTimeout(seconds: seconds)
        }
        let result = try await group.next()!
        group.cancelAll()
        while (try? await group.next()) != nil {}
        return result
    }
}

func relayURL() throws -> String {
    let environment = ProcessInfo.processInfo.environment
    guard
        let url = environment["MOQ_RELAY_URL"] ?? environment["TEST_RUNNER_MOQ_RELAY_URL"],
        !url.isEmpty
    else {
        throw XCTSkip("set TEST_RUNNER_MOQ_RELAY_URL to run relay tests")
    }
    return url
}

func connect(to url: String, verification: CertificateVerification = .disabled) async throws
    -> Session
{
    try await MoqWasm.connect(
        url: url,
        options: ConnectOptions(token: nil, certificateVerification: verification),
        tokenRefresher: nil
    )
}

func makeNamespace(_ suffix: String) -> [String] {
    ["anon", suffix]
}

func makePattern(width: Int, height: Int, frame: Int) -> CVPixelBuffer {
    var pixelBuffer: CVPixelBuffer?
    let format = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
    let status = CVPixelBufferCreate(
        kCFAllocatorDefault,
        width,
        height,
        format,
        nil,
        &pixelBuffer
    )
    precondition(status == kCVReturnSuccess, "pixel buffer: \(status)")
    guard let pixelBuffer else {
        preconditionFailure("no pixel buffer")
    }
    CVPixelBufferLockBaseAddress(pixelBuffer, [])
    defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, []) }
    let luma = CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 0)!
        .assumingMemoryBound(to: UInt8.self)
    let lumaStride = CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 0)
    let chroma = CVPixelBufferGetBaseAddressOfPlane(pixelBuffer, 1)!
        .assumingMemoryBound(to: UInt8.self)
    let chromaStride = CVPixelBufferGetBytesPerRowOfPlane(pixelBuffer, 1)
    let chromaHeight = CVPixelBufferGetHeightOfPlane(pixelBuffer, 1)
    for row in 0..<height {
        memset(luma + row * lumaStride, 52, width)
    }
    for row in 0..<chromaHeight {
        memset(chroma + row * chromaStride, 128, CVPixelBufferGetWidthOfPlane(pixelBuffer, 1) * 2)
    }
    let barWidth = width / 8
    let barX = (frame * 7) % max(1, width - barWidth)
    let secondX = width - barWidth - (frame * 3) % max(1, width - barWidth)
    for row in 0..<height {
        let pixels = luma + row * lumaStride
        for column in barX..<(barX + barWidth) {
            pixels[column] = 220
        }
        let secondY = (row + frame * 5) % height
        if secondY < height / 8 {
            for column in secondX..<(secondX + barWidth) {
                pixels[column] = 180
            }
        }
    }
    return pixelBuffer
}

/// The host time `seconds` after `base`, in `mach_absolute_time` ticks.
func hostTime(after base: UInt64, seconds: Double) -> UInt64 {
    var timebase = mach_timebase_info_data_t()
    mach_timebase_info(&timebase)
    return base + UInt64(seconds * 1e9 * Double(timebase.denom) / Double(timebase.numer))
}

final class ErrorBox: @unchecked Sendable {
    private let lock = NSLock()
    private var errors: [Error] = []

    func record(_ error: Error) {
        lock.withLock { errors.append(error) }
    }

    var first: Error? {
        lock.withLock { errors.first }
    }
}

/// Pushes the moving pattern at 30 fps until cancelled.
func pushPattern(
    into publisher: VideoPublisher, width: Int = 320, height: Int = 240,
    errors: ErrorBox = ErrorBox()
) -> Task<Void, Never> {
    let base = mach_absolute_time()
    return Task.detached {
        var index = 0
        do {
            while !Task.isCancelled {
                try publisher.push(
                    makePattern(width: width, height: height, frame: index),
                    hostTime: hostTime(after: base, seconds: Double(index) / 30))
                index += 1
                try await Task.sleep(nanoseconds: 33_333_000)
            }
        } catch is CancellationError {
        } catch {
            errors.record(error)
        }
    }
}

func makeTone(
    frame: Int, framesPerChunk: Int, sampleRate: Double = 48_000, channels: Int = 1
) -> [Float] {
    let start = frame * framesPerChunk
    var samples = [Float](repeating: 0, count: framesPerChunk * channels)
    for index in 0..<framesPerChunk {
        let value = Float(
            sin(2 * Double.pi * 440 * Double(start + index) / sampleRate) * 0.3)
        for channel in 0..<channels {
            samples[index * channels + channel] = value
        }
    }
    return samples
}

func isKeyframe(_ payload: Data) -> Bool {
    let units = annexBUnits(payload)
    let hasSPS = units.contains { ($0.first ?? 0) & 0x1F == 7 }
    let hasPPS = units.contains { ($0.first ?? 0) & 0x1F == 8 }
    let hasIDR = units.contains { ($0.first ?? 0) & 0x1F == 5 }
    return hasSPS && hasPPS && hasIDR
}

struct DecodedPicture: Sendable {
    let width: Int
    let height: Int
    let hash: UInt64
    let average: Double
}

final class DecodedPictureBox: @unchecked Sendable {
    private let lock = NSLock()
    private var picture: DecodedPicture?

    func set(_ picture: DecodedPicture) {
        lock.lock()
        self.picture = picture
        lock.unlock()
    }

    var current: DecodedPicture? {
        lock.lock()
        defer { lock.unlock() }
        return picture
    }
}

final class VideoTestDecoder {
    private var formatDescription: CMFormatDescription?
    private var session: VTDecompressionSession?
    private var sps: [UInt8]?
    private var pps: [UInt8]?
    private var configured = false

    func decode(payload: Data, timestampMicros: UInt64) throws -> DecodedPicture? {
        let units = annexBUnits(payload)
        let keyframe = isKeyframe(payload)
        if !configured {
            for unit in units where !unit.isEmpty {
                let type = unit[0] & 0x1F
                if type == 7 { sps = unit }
                if type == 8 { pps = unit }
            }
            guard keyframe, let sps, let pps else {
                return nil
            }
            try configure(sps: sps, pps: pps)
            configured = true
        }
        guard let formatDescription, let session else { return nil }
        var avcc = [UInt8]()
        for unit in units where !unit.isEmpty {
            let type = unit[0] & 0x1F
            if type == 7 || type == 8 { continue }
            let length = UInt32(unit.count)
            avcc.append(UInt8(length >> 24))
            avcc.append(UInt8((length >> 16) & 0xFF))
            avcc.append(UInt8((length >> 8) & 0xFF))
            avcc.append(UInt8(length & 0xFF))
            avcc.append(contentsOf: unit)
        }
        guard !avcc.isEmpty else { return nil }

        var blockBuffer: CMBlockBuffer?
        var status = CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault,
            memoryBlock: nil,
            blockLength: avcc.count,
            blockAllocator: kCFAllocatorDefault,
            customBlockSource: nil,
            offsetToData: 0,
            dataLength: avcc.count,
            flags: 0,
            blockBufferOut: &blockBuffer
        )
        guard status == noErr, let blockBuffer else { return nil }
        status = avcc.withUnsafeBytes { bytes in
            CMBlockBufferReplaceDataBytes(
                with: bytes.baseAddress!,
                blockBuffer: blockBuffer,
                offsetIntoDestination: 0,
                dataLength: avcc.count
            )
        }
        guard status == noErr else { return nil }

        var timing = CMSampleTimingInfo(
            duration: CMTime(value: 1, timescale: 30),
            presentationTimeStamp: CMTime(value: Int64(timestampMicros), timescale: 1_000_000),
            decodeTimeStamp: .invalid
        )
        var sampleSize = avcc.count
        var sampleBuffer: CMSampleBuffer?
        status = CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault,
            dataBuffer: blockBuffer,
            formatDescription: formatDescription,
            sampleCount: 1,
            sampleTimingEntryCount: 1,
            sampleTimingArray: &timing,
            sampleSizeEntryCount: 1,
            sampleSizeArray: &sampleSize,
            sampleBufferOut: &sampleBuffer
        )
        guard status == noErr, let sampleBuffer else { return nil }

        let box = DecodedPictureBox()
        let semaphore = DispatchSemaphore(value: 0)
        status = VTDecompressionSessionDecodeFrame(
            session, sampleBuffer: sampleBuffer, flags: [], infoFlagsOut: nil
        ) { status, _, imageBuffer, _, _ in
            if status == noErr, let imageBuffer {
                box.set(Self.inspect(imageBuffer))
            }
            semaphore.signal()
        }
        guard status == noErr else { return nil }
        _ = semaphore.wait(timeout: .now() + 5)
        return box.current
    }

    private func configure(sps: [UInt8], pps: [UInt8]) throws {
        var format: CMFormatDescription?
        let status = sps.withUnsafeBufferPointer { spsBuffer in
            pps.withUnsafeBufferPointer { ppsBuffer in
                let pointers: [UnsafePointer<UInt8>] = [
                    spsBuffer.baseAddress!, ppsBuffer.baseAddress!,
                ]
                let sizes: [Int] = [spsBuffer.count, ppsBuffer.count]
                return pointers.withUnsafeBufferPointer { pointerBuffer in
                    sizes.withUnsafeBufferPointer { sizeBuffer in
                        CMVideoFormatDescriptionCreateFromH264ParameterSets(
                            allocator: kCFAllocatorDefault,
                            parameterSetCount: 2,
                            parameterSetPointers: pointerBuffer.baseAddress!,
                            parameterSetSizes: sizeBuffer.baseAddress!,
                            nalUnitHeaderLength: 4,
                            formatDescriptionOut: &format
                        )
                    }
                }
            }
        }
        guard status == noErr, let format else {
            throw MoqError.InvalidMedia(reason: "test decoder format: \(status)")
        }
        var session: VTDecompressionSession?
        let attributes: [String: Any] = [
            kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA
        ]
        let sessionStatus = VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            formatDescription: format,
            decoderSpecification: nil,
            imageBufferAttributes: attributes as CFDictionary,
            outputCallback: nil,
            decompressionSessionOut: &session
        )
        guard sessionStatus == noErr, let session else {
            throw MoqError.InvalidMedia(reason: "test decoder session: \(sessionStatus)")
        }
        self.formatDescription = format
        self.session = session
    }

    private static func inspect(_ pixelBuffer: CVPixelBuffer) -> DecodedPicture {
        let width = CVPixelBufferGetWidth(pixelBuffer)
        let height = CVPixelBufferGetHeight(pixelBuffer)
        CVPixelBufferLockBaseAddress(pixelBuffer, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, .readOnly) }
        guard let base = CVPixelBufferGetBaseAddress(pixelBuffer) else {
            return DecodedPicture(width: width, height: height, hash: 0, average: 0)
        }
        let bytes = base.assumingMemoryBound(to: UInt8.self)
        let bytesPerRow = CVPixelBufferGetBytesPerRow(pixelBuffer)
        var hash: UInt64 = 14_695_981_039_346_656_037
        var sum = 0.0
        var count = 0
        for row in stride(from: 0, to: height, by: 4) {
            let rowPointer = bytes + row * bytesPerRow
            for column in stride(from: 0, to: width, by: 4) {
                let offset = column * 4
                let luminance = (Double(rowPointer[offset]) * 0.114
                    + Double(rowPointer[offset + 1]) * 0.587
                    + Double(rowPointer[offset + 2]) * 0.299) / 255.0
                sum += luminance
                count += 1
                hash ^= UInt64(rowPointer[offset])
                hash &*= 1_099_511_628_211
            }
        }
        return DecodedPicture(
            width: width,
            height: height,
            hash: hash,
            average: count > 0 ? sum / Double(count) : 0
        )
    }
}

final class OpusTestDecoder {
    private let converter: AudioConverterRef

    init() throws {
        guard
            let format = AVAudioFormat(settings: [
                AVFormatIDKey: kAudioFormatOpus,
                AVSampleRateKey: 48_000,
                AVNumberOfChannelsKey: 1,
            ])
        else {
            throw MoqError.Other(reason: "could not create the Opus format")
        }
        var input = format.streamDescription.pointee
        input.mSampleRate = 48_000
        var output = AudioStreamBasicDescription(
            mSampleRate: 48_000,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: 4,
            mFramesPerPacket: 1,
            mBytesPerFrame: 4,
            mChannelsPerFrame: 1,
            mBitsPerChannel: 32,
            mReserved: 0
        )
        var converter: AudioConverterRef?
        let status = AudioConverterNew(&input, &output, &converter)
        guard status == noErr, let converter else {
            throw MoqError.Other(reason: "could not create the Opus decoder: \(status)")
        }
        self.converter = converter
        var prime: UInt32 = 2  // kConverterPrimeMethod_None
        AudioConverterSetProperty(
            converter, kAudioConverterPrimeMethod, UInt32(MemoryLayout<UInt32>.size), &prime)
    }

    deinit {
        AudioConverterDispose(converter)
    }

    /// Decodes a run of Opus packets with the platform decoder.
    func decode(_ packets: [Data]) throws -> [Float] {
        var bytes: [UInt8] = []
        var descriptions: [(offset: Int, size: Int)] = []
        for packet in packets {
            descriptions.append((bytes.count, packet.count))
            bytes.append(contentsOf: packet)
        }
        let context = OpusDecodeContext()
        context.packets = descriptions
        var samples: [Float] = []
        var failure: OSStatus = noErr
        bytes.withUnsafeBytes { raw in
            context.base = raw.baseAddress
            defer { context.base = nil }
            var iterations = 0
            while iterations < 10_000 {
                iterations += 1
                var frames: UInt32 = 4_096
                var chunk = [Float](repeating: 0, count: Int(frames))
                let buffers = AudioBufferList.allocate(maximumBuffers: 1)
                buffers[0].mNumberChannels = 1
                let status: OSStatus = chunk.withUnsafeMutableBufferPointer { output in
                    buffers[0].mData = UnsafeMutableRawPointer(output.baseAddress)
                    buffers[0].mDataByteSize = UInt32(output.count) * 4
                    return AudioConverterFillComplexBuffer(
                        converter,
                        opusDecodeInputProc,
                        Unmanaged.passUnretained(context).toOpaque(),
                        &frames,
                        buffers.unsafeMutablePointer,
                        nil
                    )
                }
                if status != noErr {
                    failure = status
                    break
                }
                if frames == 0 {
                    break
                }
                samples.append(contentsOf: chunk.prefix(Int(frames)))
            }
        }
        guard failure == noErr else {
            throw MoqError.Other(reason: "Opus decode failed: \(failure)")
        }
        withExtendedLifetime(context) {}
        return samples
    }
}

private final class OpusDecodeContext: @unchecked Sendable {
    var base: UnsafeRawPointer?
    var packets: [(offset: Int, size: Int)] = []
    var next = 0
    let description = UnsafeMutablePointer<AudioStreamPacketDescription>.allocate(capacity: 1)

    deinit {
        description.deallocate()
    }
}

private func opusDecodeInputProc(
    converter: AudioConverterRef,
    ioNumberDataPackets: UnsafeMutablePointer<UInt32>,
    ioData: UnsafeMutablePointer<AudioBufferList>,
    outDataPacketDescription: UnsafeMutablePointer<UnsafeMutablePointer<AudioStreamPacketDescription>?>?,
    userData: UnsafeMutableRawPointer?
) -> OSStatus {
    guard let userData else { return kAudio_ParamError }
    let context = Unmanaged<OpusDecodeContext>.fromOpaque(userData).takeUnretainedValue()
    guard let base = context.base, context.next < context.packets.count else {
        ioNumberDataPackets.pointee = 0
        return noErr
    }
    let packet = context.packets[context.next]
    context.next += 1
    ioNumberDataPackets.pointee = 1
    context.description.pointee = AudioStreamPacketDescription(
        mStartOffset: 0,
        mVariableFramesInPacket: 0,
        mDataByteSize: UInt32(packet.size)
    )
    let list = UnsafeMutableAudioBufferListPointer(ioData)
    list[0].mNumberChannels = 1
    list[0].mDataByteSize = UInt32(packet.size)
    list[0].mData = UnsafeMutableRawPointer(mutating: base + packet.offset)
    outDataPacketDescription?.pointee = context.description
    return noErr
}

func toneFrequency(_ samples: [Float], sampleRate: Double = 48_000) -> Double {
    guard samples.count > 2 else { return 0 }
    var crossings = 0
    var previous = samples[0]
    for sample in samples.dropFirst() {
        if previous <= 0 && sample > 0 {
            crossings += 1
        }
        previous = sample
    }
    return Double(crossings) * sampleRate / Double(samples.count)
}

func rms(_ samples: [Float]) -> Double {
    guard !samples.isEmpty else { return 0 }
    var sum = 0.0
    for sample in samples {
        let value = Double(sample)
        sum += value * value
    }
    return (sum / Double(samples.count)).squareRoot()
}
