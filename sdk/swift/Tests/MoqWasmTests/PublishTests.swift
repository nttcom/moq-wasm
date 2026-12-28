import AVFoundation
import CoreMedia
import CoreVideo
import Foundation
import XCTest
@testable import MoqWasm

final class PublishTests: XCTestCase, @unchecked Sendable {
    private struct VideoCollection: Sendable {
        var timestamps: [UInt64] = []
        var groups: [UInt64] = []
        var pictures: [DecodedPicture] = []
        var keyframes = 0
        var firstWall = Date()
        var lastWall = Date()
        var width = 0
        var height = 0
        var codec = ""
    }

    private struct AudioCollection: Sendable {
        var timestamps: [UInt64] = []
        var groups: [UInt64] = []
        var packets: [Data] = []
        var samples: [Float] = []
        var firstWall = Date()
        var lastWall = Date()
        var codec = ""
        var sampleRate: UInt32?
    }

    private enum Collected: Sendable {
        case video(VideoCollection)
        case audio(AudioCollection)
    }

    private func mediaSourceOptions(
        video: String = "video",
        audio: String? = "audio",
        label: String = "camera",
        videoBitrate: UInt64? = nil,
        videoFramerate: UInt32? = nil,
        onDemand: Bool = true
    ) -> MediaSourceOptions {
        MediaSourceOptions(
            video: video,
            audio: audio,
            label: label,
            videoBitrate: videoBitrate,
            videoFramerate: videoFramerate,
            onDemand: onDemand,
            audioDelivery: .subgroup
        )
    }

    private func waitForBroadcast(
        watch: BroadcastWatch, namespace: [String]
    ) async throws -> RemoteBroadcast {
        for try await event in watch.events {
            if case .arrived(let broadcast) = event, broadcast.namespace() == namespace {
                return broadcast
            }
        }
        throw MoqError.Other(reason: "broadcast watch ended")
    }

    private func waitForCatalog(
        _ remote: RemoteBroadcast, needVideo: Bool, needAudio: Bool
    ) async throws -> (catalog: Catalog, video: CatalogTrack?, audio: CatalogTrack?) {
        let stream = try await remote.catalogs()
        for await catalog in stream.catalogs {
            let video = catalog.select(
                query: TrackQuery(role: "video", packaging: "loc", codec: nil, prefer: nil))
            let audio = catalog.select(
                query: TrackQuery(role: "audio", packaging: "loc", codec: nil, prefer: nil))
            if (!needVideo || video?.codec?.hasPrefix("avc1") == true)
                && (!needAudio || audio?.codec == "opus")
            {
                return (catalog, video, audio)
            }
        }
        throw MoqError.Other(reason: "catalog stream ended")
    }

    func testPublishAudioAndVideoAndDecodeOnAPlatformDecoder() async throws {
        let url = try relayURL()
        let namespace = makeNamespace("swift-publish")
        let videoOptions = VideoPublisherOptions(
            width: 320,
            height: 240,
            frameRate: 30,
            bitrate: 500_000,
            keyframeIntervalSeconds: 2
        )
        let audioOptions = AudioPublisherOptions(channels: 1, bitrate: 32_000)

        let publisher = try await connect(to: url)
        let builder = try publisher.createBroadcast(namespace: namespace)
        let broadcast = try await builder.announce()
        let source = try broadcast.addMediaSource(
            options: mediaSourceOptions(
                videoBitrate: UInt64(videoOptions.bitrate),
                videoFramerate: UInt32(videoOptions.frameRate)
            ))
        let videoPublisher = try VideoPublisher(source: source, options: videoOptions)
        let audioPublisher = try AudioPublisher(source: source, options: audioOptions)

        let errors = ErrorBox()
        let base = mach_absolute_time()
        let videoTask = pushPattern(into: videoPublisher, errors: errors)
        let audioTask = Task.detached {
            var index = 0
            do {
                while !Task.isCancelled {
                    let captured = hostTime(after: base, seconds: Double(index) * 0.02)
                    let samples = makeTone(
                        frame: index, framesPerChunk: 882, sampleRate: 44_100, channels: 2)
                    try audioPublisher.push(
                        samples, sampleRate: 44_100, channels: 2, hostTime: captured)
                    index += 1
                    try await Task.sleep(nanoseconds: 20_000_000)
                }
            } catch is CancellationError {
            } catch {
                errors.record(error)
            }
        }

        defer {
            videoTask.cancel()
            audioTask.cancel()
        }

        let viewer = try await connect(to: url)
        let watch = viewer.watchBroadcasts(prefix: ["anon"])
        let remote = try await withTimeout(seconds: 10) {
            try await self.waitForBroadcast(watch: watch, namespace: namespace)
        }
        let catalogInfo = try await withTimeout(seconds: 10) {
            try await self.waitForCatalog(remote, needVideo: true, needAudio: true)
        }
        XCTAssertTrue(catalogInfo.video?.codec?.hasPrefix("avc1.") == true)
        XCTAssertEqual(catalogInfo.audio?.codec, "opus")
        XCTAssertEqual(catalogInfo.audio?.sampleRate, 48_000)
        let videoCodec = catalogInfo.video?.codec ?? ""
        let audioCodec = catalogInfo.audio?.codec ?? ""

        let videoTrack = try remote.follow(
            name: "video",
            options: FollowOptions(priority: 128, deliveryTimeoutMs: 2_000)
        )
        let audioTrack = try remote.follow(
            name: "audio",
            options: FollowOptions(priority: 128, deliveryTimeoutMs: 2_000)
        )

        let (videoResult, audioResult) = try await withTimeout(seconds: 25) {
            try await withThrowingTaskGroup(of: Collected.self) { group in
                group.addTask {
                    var collection = VideoCollection()
                    collection.codec = videoCodec
                    let decoder = VideoTestDecoder()
                    var firstTimestamp: UInt64?
                    for await object in videoTrack.objects {
                        if Task.isCancelled { throw CancellationError() }
                        guard let timestamp = object.timestampMicros else {
                            throw MoqError.Other(reason: "video object has no timestamp")
                        }
                        if firstTimestamp == nil {
                            firstTimestamp = timestamp
                            collection.firstWall = Date()
                        }
                        collection.lastWall = Date()
                        collection.timestamps.append(timestamp)
                        collection.groups.append(object.groupId)
                        if isKeyframe(object.payload) {
                            collection.keyframes += 1
                        }
                        if let picture = try decoder.decode(
                            payload: object.payload, timestampMicros: timestamp)
                        {
                            collection.pictures.append(picture)
                            collection.width = picture.width
                            collection.height = picture.height
                        }
                        if timestamp - firstTimestamp! >= 4_500_000 {
                            break
                        }
                    }
                    return .video(collection)
                }
                group.addTask {
                    var collection = AudioCollection()
                    collection.codec = audioCodec
                    collection.sampleRate = catalogInfo.audio?.sampleRate
                    let decoder = try OpusTestDecoder()
                    var firstTimestamp: UInt64?
                    for await object in audioTrack.objects {
                        if Task.isCancelled { throw CancellationError() }
                        guard let timestamp = object.timestampMicros else {
                            throw MoqError.Other(reason: "audio object has no timestamp")
                        }
                        if firstTimestamp == nil {
                            firstTimestamp = timestamp
                            collection.firstWall = Date()
                        }
                        collection.lastWall = Date()
                        collection.timestamps.append(timestamp)
                        collection.groups.append(object.groupId)
                        collection.packets.append(object.payload)
                        if timestamp - firstTimestamp! >= 4_500_000 {
                            break
                        }
                    }
                    collection.samples = try decoder.decode(collection.packets)
                    return .audio(collection)
                }
                var video: VideoCollection?
                var audio: AudioCollection?
                for try await result in group {
                    switch result {
                    case .video(let value): video = value
                    case .audio(let value): audio = value
                    }
                }
                return (video!, audio!)
            }
        }

        videoTask.cancel()
        audioTask.cancel()
        _ = await videoTask.result
        _ = await audioTask.result

        try await broadcast.close()
        await publisher.close()
        await viewer.close()
        XCTAssertTrue(errors.first == nil, "publisher error: \(String(describing: errors.first))")

        // Assert video: platform decoder, size, moving pictures, real-time timestamps.
        XCTAssertEqual(videoResult.width, 320)
        XCTAssertEqual(videoResult.height, 240)
        XCTAssertGreaterThan(videoResult.pictures.count, 20)
        XCTAssertGreaterThan(videoResult.keyframes, 1)
        let hashes = Set(videoResult.pictures.map(\.hash))
        XCTAssertGreaterThan(hashes.count, 2, "the decoded pictures must change")
        XCTAssertTrue(videoResult.pictures.allSatisfy { $0.average > 0.01 })
        assertTimestamps(
            videoResult.timestamps, groups: videoResult.groups,
            firstWall: videoResult.firstWall, lastWall: videoResult.lastWall)
        assertUnixNow(videoResult.timestamps.first)

        // Assert audio: platform Opus decoder, 440 Hz tone, real-time timestamps.
        XCTAssertEqual(audioResult.codec, "opus")
        XCTAssertEqual(audioResult.sampleRate, 48_000)
        XCTAssertGreaterThan(audioResult.timestamps.count, 100)
        XCTAssertGreaterThan(audioResult.samples.count, 48_000 * 4)
        let middle = Array(audioResult.samples.dropFirst(4_800).dropLast(2_400))
        let frequency = toneFrequency(middle)
        XCTAssertEqual(frequency, 440, accuracy: 25, "the decoded tone frequency")
        XCTAssertGreaterThan(rms(middle), 0.05)
        assertTimestamps(
            audioResult.timestamps, groups: audioResult.groups,
            firstWall: audioResult.firstWall, lastWall: audioResult.lastWall)
        assertUnixNow(audioResult.timestamps.first)
    }

    private func assertTimestamps(
        _ timestamps: [UInt64], groups: [UInt64], firstWall: Date, lastWall: Date,
        file: StaticString = #filePath, line: UInt = #line
    ) {
        XCTAssertGreaterThan(timestamps.count, 2, file: file, line: line)
        XCTAssertEqual(timestamps.count, groups.count, file: file, line: line)

        // Within a group the timestamps must never run backwards; across
        // groups their streams may interleave a little.
        var lastByGroup: [UInt64: UInt64] = [:]
        var regressions = 0
        for (timestamp, group) in zip(timestamps, groups) {
            if let previous = lastByGroup[group] {
                XCTAssertGreaterThanOrEqual(
                    timestamp, previous, "group \(group) timestamps ran backwards",
                    file: file, line: line)
            }
            lastByGroup[group] = timestamp
        }
        for (previous, next) in zip(timestamps, timestamps.dropFirst()) {
            if next < previous {
                regressions += 1
            }
        }
        XCTAssertLessThanOrEqual(
            regressions, 8, "timestamps ran backwards \(regressions) times",
            file: file, line: line)

        guard let first = timestamps.first, let last = timestamps.last else { return }
        let spanSeconds = Double(last - first) / 1_000_000
        XCTAssertGreaterThan(spanSeconds, 4.4, file: file, line: line)
        let wall = lastWall.timeIntervalSince(firstWall)
        let rate = wall > 0 ? spanSeconds / wall : 0
        XCTAssertGreaterThan(rate, 0.8, "timestamps ran at \(rate)x real time", file: file, line: line)
        XCTAssertLessThan(rate, 1.2, "timestamps ran at \(rate)x real time", file: file, line: line)
    }

    private func assertUnixNow(
        _ timestamp: UInt64?, file: StaticString = #filePath, line: UInt = #line
    ) {
        guard let timestamp else {
            XCTFail("no timestamp", file: file, line: line)
            return
        }
        let now = Date().timeIntervalSince1970 * 1_000_000
        XCTAssertLessThan(
            abs(Double(timestamp) - now), 30_000_000,
            "timestamps must be Unix microseconds", file: file, line: line)
    }

    func testKeyframeRequestGivesAKeyframeWithin500Milliseconds() async throws {
        try await assertKeyframeOnRequest("swift-keyframe", replacingAPublisher: false)
    }

    func testKeyframeRequestReachesThePublisherThatReplacedAnother() async throws {
        try await assertKeyframeOnRequest("swift-keyframe-replaced", replacingAPublisher: true)
    }

    private func assertKeyframeOnRequest(
        _ suffix: String, replacingAPublisher: Bool
    ) async throws {
        let url = try relayURL()
        let namespace = makeNamespace(suffix)
        let publisher = try await connect(to: url)
        let builder = try publisher.createBroadcast(namespace: namespace)
        let broadcast = try await builder.announce()
        let source = try broadcast.addMediaSource(
            options: mediaSourceOptions(audio: nil))
        let options = VideoPublisherOptions(
            width: 320,
            height: 240,
            frameRate: 30,
            bitrate: 500_000,
            keyframeIntervalSeconds: 30
        )
        if replacingAPublisher {
            _ = try VideoPublisher(source: source, options: options)
        }
        let videoPublisher = try VideoPublisher(source: source, options: options)
        let errors = ErrorBox()
        let videoTask = pushPattern(into: videoPublisher, errors: errors)
        defer { videoTask.cancel() }

        let viewer = try await connect(to: url)
        let watch = viewer.watchBroadcasts(prefix: ["anon"])
        let remote = try await withTimeout(seconds: 10) {
            try await self.waitForBroadcast(watch: watch, namespace: namespace)
        }
        _ = try await withTimeout(seconds: 10) {
            try await self.waitForCatalog(remote, needVideo: true, needAudio: false)
        }
        // Let the publisher push a few frames before the new subscriber asks.
        try await Task.sleep(nanoseconds: 200_000_000)

        let clock = ContinuousClock()
        let start = clock.now
        let track = try remote.follow(
            name: "video",
            options: FollowOptions(priority: 128, deliveryTimeoutMs: 2_000)
        )
        var firstObject: Object?
        for await object in track.objects {
            firstObject = object
            break
        }
        let elapsed = clock.now - start
        let object = firstObject
        videoTask.cancel()
        _ = await videoTask.result
        try await broadcast.close()
        await publisher.close()
        await viewer.close()

        guard let object else {
            XCTFail("no video object arrived")
            return
        }
        XCTAssertTrue(isKeyframe(object.payload), "the first object must be a keyframe")
        XCTAssertLessThan(
            elapsed, .milliseconds(500),
            "a keyframe took \(elapsed) to arrive after the new subscriber asked")
        XCTAssertTrue(errors.first == nil, "publisher error: \(String(describing: errors.first))")
    }

    func testPicturesHeldUprightArePublishedUpright() async throws {
        let url = try relayURL()
        let namespace = makeNamespace("swift-upright")
        let publisher = try await connect(to: url)
        let broadcast = try await publisher.createBroadcast(namespace: namespace).announce()
        let source = try broadcast.addMediaSource(options: mediaSourceOptions(audio: nil))
        // Landscape options, portrait pictures: the encoder must turn with them.
        let videoPublisher = try VideoPublisher(
            source: source, options: VideoPublisherOptions(width: 320, height: 240))
        let videoTask = pushPattern(into: videoPublisher, width: 240, height: 320)
        defer { videoTask.cancel() }

        let viewer = try await connect(to: url)
        let watch = viewer.watchBroadcasts(prefix: ["anon"])
        let remote = try await withTimeout(seconds: 10) {
            try await self.waitForBroadcast(watch: watch, namespace: namespace)
        }
        _ = try await withTimeout(seconds: 10) {
            try await self.waitForCatalog(remote, needVideo: true, needAudio: false)
        }
        let track = try remote.follow(
            name: "video",
            options: FollowOptions(priority: 128, deliveryTimeoutMs: 2_000)
        )
        let picture = try await withTimeout(seconds: 10) {
            let decoder = VideoTestDecoder()
            for await object in track.objects {
                if let picture = try decoder.decode(
                    payload: object.payload, timestampMicros: object.timestampMicros ?? 0)
                {
                    return picture
                }
            }
            throw MoqError.Other(reason: "video ended")
        }
        XCTAssertEqual(picture.width, 240)
        XCTAssertEqual(picture.height, 320)

        videoTask.cancel()
        _ = await videoTask.result
        try await broadcast.close()
        await publisher.close()
        await viewer.close()
    }

    func testPushGoesOnAfterTheEncoderSessionBecomesInvalid() async throws {
        // Arrange
        let session = try await connect(to: try relayURL())
        let broadcast = try await session.createBroadcast(
            namespace: makeNamespace("swift-encoder-restart")
        ).announce()
        let source = try broadcast.addMediaSource(options: mediaSourceOptions(audio: nil))
        let publisher = try VideoPublisher(
            source: source, options: VideoPublisherOptions(width: 320, height: 240))
        let base = mach_absolute_time()
        let push = { (index: Int) in
            try publisher.push(
                makePattern(width: 320, height: 240, frame: index),
                hostTime: hostTime(after: base, seconds: Double(index) / 30))
        }
        try push(0)

        // Act
        publisher.invalidateEncoder()

        // Assert: a new session takes the pictures and encodes them.
        try push(1)
        try push(2)
        XCTAssertEqual(publisher.state, .running)
        let invalidatedAt = CaptureClock.unixMicros(hostTime: mach_absolute_time())
        let videoTask = pushPattern(into: publisher)
        defer { videoTask.cancel() }
        let viewer = try await connect(to: try relayURL())
        let watch = viewer.watchBroadcasts(prefix: ["anon"])
        let namespace = makeNamespace("swift-encoder-restart")
        let remote = try await withTimeout(seconds: 10) {
            try await self.waitForBroadcast(watch: watch, namespace: namespace)
        }
        _ = try await withTimeout(seconds: 10) {
            try await self.waitForCatalog(remote, needVideo: true, needAudio: false)
        }
        let track = try remote.follow(
            name: "video",
            options: FollowOptions())
        try await withTimeout(seconds: 10) {
            let decoder = VideoTestDecoder()
            for await object in track.objects {
                let timestamp = object.timestampMicros ?? 0
                if try decoder.decode(payload: object.payload, timestampMicros: timestamp) != nil,
                    timestamp >= invalidatedAt
                {
                    return
                }
            }
            throw MoqError.Other(reason: "video ended")
        }
        videoTask.cancel()
        _ = await videoTask.result
        try await broadcast.close()
        await session.close()
        await viewer.close()
    }

    func testCameraSourceReportsMissingCameraOnSimulator() async throws {
        let url = try relayURL()
        guard AVCaptureDevice.default(.builtInWideAngleCamera, for: .video, position: .back) == nil
        else {
            throw XCTSkip("a camera is available on this device")
        }
        let namespace = makeNamespace("swift-camera")
        let session = try await connect(to: url)
        let builder = try session.createBroadcast(namespace: namespace)
        let broadcast = try await builder.announce()
        let source = try broadcast.addMediaSource(options: mediaSourceOptions(audio: nil))
        let publisher = try VideoPublisher(
            source: source,
            options: VideoPublisherOptions(width: 320, height: 240)
        )
        let camera = CameraSource(options: CameraSourceOptions())
        do {
            try await camera.start(publisher: publisher)
            XCTFail("starting a camera without a camera must fail")
        } catch let error as MoqError {
            XCTAssertTrue(error.reason.lowercased().contains("camera"), "reason: \(error.reason)")
        }
        if case .failed = camera.state {
            // A failed state is also acceptable after the error from start.
        } else {
            XCTAssertEqual(camera.state, .idle)
        }
        try await broadcast.close()
        await session.close()
    }
}
