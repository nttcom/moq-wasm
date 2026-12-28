import AVFAudio
import CoreVideo
import Darwin
import Foundation
import UIKit
import XCTest
@testable import MoqWasm

private let width = 320
private let height = 240
private let bits = 16
private let blockSize = width / bits

/// A picture whose top row of black and white blocks spells `counter`.
private func makeCounterPicture(_ counter: Int) -> CVPixelBuffer {
    let buffer = makePattern(width: width, height: height, frame: counter)
    CVPixelBufferLockBaseAddress(buffer, [])
    defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
    let luma = CVPixelBufferGetBaseAddressOfPlane(buffer, 0)!.assumingMemoryBound(to: UInt8.self)
    let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0)
    for row in 0..<blockSize {
        for bit in 0..<bits {
            memset(
                luma + row * stride + bit * blockSize, counter & (1 << bit) != 0 ? 235 : 16,
                blockSize)
        }
    }
    return buffer
}

private func readCounter(_ buffer: CVPixelBuffer) -> Int {
    CVPixelBufferLockBaseAddress(buffer, .readOnly)
    defer { CVPixelBufferUnlockBaseAddress(buffer, .readOnly) }
    let luma = CVPixelBufferGetBaseAddressOfPlane(buffer, 0)!.assumingMemoryBound(to: UInt8.self)
    let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0)
    var counter = 0
    for bit in 0..<bits where luma[blockSize / 2 * stride + bit * blockSize + blockSize / 2] > 128 {
        counter |= 1 << bit
    }
    return counter
}

private let samplesPerSecond = 48_000
private let clickFrames = 96

/// 10 ms of mono PCM starting `index` chunks after the publisher's start: silent
/// but for a 2 ms click at each whole second.
private func makeClickChunk(_ index: Int) -> [Float] {
    (index * 480..<(index + 1) * 480).map { position in
        let inSecond = position % samplesPerSecond
        guard position >= samplesPerSecond, inSecond < clickFrames else { return 0 }
        return inSecond % 24 < 12 ? 0.8 : -0.8
    }
}

/// Publishes counter pictures at 30 fps and the clicks, both on one capture
/// clock: picture `30 k` and the `k`th click were captured at the same time.
private final class SyntheticPublisher: Sendable {
    private let base: UInt64
    private let session: Session
    private let broadcast: LocalBroadcast
    private let tasks: [Task<Void, Never>]
    private let errors = ErrorBox()

    init(url: String, namespace: [String]) async throws {
        session = try await connect(to: url)
        broadcast = try await session.createBroadcast(namespace: namespace).announce()
        let source = try broadcast.addMediaSource(
            options: MediaSourceOptions(
                video: "video", audio: "audio", label: "camera", videoBitrate: 500_000,
                videoFramerate: 30, onDemand: true, audioDelivery: .subgroup))
        let video = try VideoPublisher(
            source: source,
            options: VideoPublisherOptions(width: width, height: height, bitrate: 500_000))
        let audio = try AudioPublisher(source: source)
        let base = mach_absolute_time()
        self.base = base
        let errors = errors
        @Sendable func pace(
            _ interval: Double, _ publish: @escaping @Sendable (Int, UInt64) throws -> Void
        ) -> Task<Void, Never> {
            Task.detached {
                var index = 0
                do {
                    while !Task.isCancelled {
                        let captured = hostTime(after: base, seconds: Double(index) * interval)
                        // Like a device: the sample is handed over once captured.
                        let wait =
                            CaptureClock.localMicros(hostTime: captured)
                            - CaptureClock.localMicros()
                        if wait > 0 {
                            try await Task.sleep(nanoseconds: UInt64(wait) * 1_000)
                        }
                        try publish(index, captured)
                        index += 1
                    }
                } catch is CancellationError {
                } catch {
                    errors.record(error)
                }
            }
        }
        tasks = [
            pace(1.0 / 30) { index, captured in
                try video.push(makeCounterPicture(index), hostTime: captured)
            },
            pace(0.01) { index, captured in
                try audio.push(
                    makeClickChunk(index), sampleRate: 48_000, channels: 1, hostTime: captured)
            },
        ]
    }

    /// The counter of a picture captured now.
    var liveCounter: Int {
        Int(
            (CaptureClock.localMicros() - CaptureClock.localMicros(hostTime: base)) * 30
                / 1_000_000)
    }

    func stop() async throws {
        for task in tasks {
            task.cancel()
            await task.value
        }
        try await broadcast.close()
        await session.close()
        XCTAssertNil(errors.first, "publisher error")
    }
}

private final class FrameRecorder: VideoOutput, @unchecked Sendable {
    struct Frame {
        let counter: Int
        let atMicros: Int64
    }

    private let lock = NSLock()
    private var values: [Frame] = []

    var frames: [Frame] {
        lock.withLock { values }
    }

    func write(_ pixelBuffer: CVPixelBuffer) {
        let frame = Frame(counter: readCounter(pixelBuffer), atMicros: CaptureClock.localMicros())
        lock.withLock { values.append(frame) }
    }
}

/// When each click the players render is heard.
private final class ClickRecorder: @unchecked Sendable {
    private let lock = NSLock()
    private var values: [Int64] = []
    private var chunks = 0

    var clicks: [Int64] {
        lock.withLock { values }
    }

    var renderedChunks: Int {
        lock.withLock { chunks }
    }

    init() {
        AudioSession.shared.onRender = { [weak self] samples, heardAt in
            guard let self else { return }
            self.lock.withLock {
                self.chunks += 1
                for (index, sample) in samples.enumerated() where abs(sample) > 0.3 {
                    let at = heardAt + Int64(index) * 1_000_000 / Int64(samplesPerSecond)
                    if at - (self.values.last ?? 0) > 500_000 {
                        self.values.append(at)
                    }
                }
            }
        }
    }

    deinit {
        AudioSession.shared.onRender = nil
    }
}

/// Waits until `condition` holds; the recorders have no events of their own.
private func eventually(
    seconds: Double, _ what: String, _ condition: @Sendable () -> Bool,
    file: StaticString = #filePath, line: UInt = #line
) async throws {
    let deadline = ContinuousClock.now + .seconds(seconds)
    while !condition() {
        if ContinuousClock.now > deadline {
            XCTFail("timed out after \(seconds) s waiting for \(what)", file: file, line: line)
            throw TestTimeout(seconds: seconds)
        }
        try await Task.sleep(nanoseconds: 10_000_000)
    }
}

/// The counters only rise, at the publisher's frame rate.
private func assertLiveFrames(
    _ frames: [FrameRecorder.Frame], file: StaticString = #filePath, line: UInt = #line
) {
    guard let first = frames.first, let last = frames.last, frames.count > 1 else {
        XCTFail("too few pictures: \(frames.count)", file: file, line: line)
        return
    }
    for (previous, next) in zip(frames, frames.dropFirst()) {
        XCTAssertGreaterThan(
            next.counter, previous.counter, "out of order", file: file, line: line)
    }
    let seconds = Double(last.atMicros - first.atMicros) / 1_000_000
    let rate = Double(last.counter - first.counter) / seconds
    XCTAssertEqual(rate, 30, accuracy: 3, "frames per second", file: file, line: line)
}

private func threadCount() -> Int {
    var threads: thread_act_array_t?
    var count: mach_msg_type_number_t = 0
    guard task_threads(mach_task_self_, &threads, &count) == KERN_SUCCESS, let threads else {
        return -1
    }
    for index in 0..<Int(count) {
        mach_port_deallocate(mach_task_self_, threads[index])
    }
    vm_deallocate(
        mach_task_self_, vm_address_t(UInt(bitPattern: threads)),
        vm_size_t(Int(count) * MemoryLayout<thread_act_t>.stride))
    return Int(count)
}

private func memoryFootprint() -> Int {
    var info = task_vm_info_data_t()
    var count = mach_msg_type_number_t(
        MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<natural_t>.size)
    let result = withUnsafeMutablePointer(to: &info) { pointer in
        pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
            task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count)
        }
    }
    return result == KERN_SUCCESS ? Int(info.phys_footprint) : -1
}

private final class PlayerHolder: @unchecked Sendable {
    var player: LivePlayer?
}

final class PlayerTests: XCTestCase, @unchecked Sendable {
    private struct Watching {
        let publisher: SyntheticPublisher
        let session: Session
        let player: LivePlayer
        let frames: FrameRecorder
    }

    /// Publishes and plays `suffix`; the test's teardown closes both.
    private func watch(_ suffix: String) async throws -> Watching {
        let url = try relayURL()
        let namespace = makeNamespace(suffix)
        let publisher = try await publish(url: url, namespace: namespace)
        let session = try await connect(to: url)
        let player = try LivePlayer(session: session, namespace: namespace)
        addTeardownBlock {
            await player.close()
            await session.close()
        }
        let frames = FrameRecorder()
        player.output = frames
        return Watching(publisher: publisher, session: session, player: player, frames: frames)
    }

    /// The broadcast `namespace`, once a viewer of `url` sees it.
    private func remoteBroadcast(
        of viewer: Session, namespace: [String]
    ) async throws -> RemoteBroadcast {
        let watch = viewer.watchBroadcasts(prefix: ["anon"])
        return try await withTimeout(seconds: 10) {
            for try await event in watch.events {
                if case .arrived(let broadcast) = event, broadcast.namespace() == namespace {
                    return broadcast
                }
            }
            throw MoqError.Other(reason: "the watch ended")
        }
    }

    private func publish(url: String, namespace: [String]) async throws -> SyntheticPublisher {
        let publisher = try await SyntheticPublisher(url: url, namespace: namespace)
        addTeardownBlock { try await publisher.stop() }
        return publisher
    }

    func testDecodedAudioKeepsItsCaptureTime() async throws {
        let url = try relayURL()
        let namespace = makeNamespace("swift-player-click")
        let publisher = try await SyntheticPublisher(url: url, namespace: namespace)
        let viewer = try await connect(to: url)
        let remote = try await remoteBroadcast(of: viewer, namespace: namespace)
        let track = try remote.follow(
            name: "audio", options: FollowOptions(priority: 32, deliveryTimeoutMs: 2_000))

        // Act: decode the packets as the player does.
        let packets = try await withTimeout(seconds: 10) {
            var packets: [(timestamp: Int64, data: Data)] = []
            for await object in track.objects {
                packets.append((Int64(object.timestampMicros ?? 0), object.payload))
                if packets.count == 150 { break }
            }
            return packets
        }
        let decoder = try OpusDecoder(channels: 1)
        // The silent second before a click encodes to tiny packets, so the first
        // large packet after it is the one whose frame the click starts.
        var clicked: [Int64] = []
        var decoded: [Int64] = []
        for (index, packet) in packets.enumerated() {
            if index > 0 && packets[index - 1].data.count <= 3 && packet.data.count > 100 {
                clicked.append(packet.timestamp)
            }
            let samples = try decoder.decode(packet.data)
            for (offset, sample) in samples.enumerated() where abs(sample) > 0.3 {
                let at =
                    packet.timestamp - PlayerAudio.encoderDelayMicros
                    + Int64(offset) * 1_000_000 / Int64(samplesPerSecond)
                if at - (decoded.last ?? 0) > 500_000 {
                    decoded.append(at)
                }
            }
        }
        try await publisher.stop()
        await viewer.close()

        // Assert: each click comes out at the time it was captured.
        XCTAssertGreaterThanOrEqual(clicked.count, 2)
        let offsets = clicked.map { click in
            decoded.map { $0 - click }.min { abs($0) < abs($1) } ?? .max
        }
        print("decoded click minus its capture time in microseconds: \(offsets)")
        XCTAssertTrue(offsets.allSatisfy { abs($0) < 5_000 }, "\(offsets)")
    }

    func testFirstPictureComesSoonAndCountersRiseAtRealTime() async throws {
        let started = CaptureClock.localMicros()
        let watching = try await watch("swift-player-video")
        let frames = watching.frames

        try await eventually(seconds: 10, "pictures") { frames.frames.count >= 150 }

        let first = try XCTUnwrap(frames.frames.first)
        print("first picture after \((first.atMicros - started) / 1_000) ms")
        XCTAssertLessThan(first.atMicros - started, 2_000_000)
        assertLiveFrames(frames.frames)
    }

    func testPicturesAndTheirClicksAreLessThan40MillisecondsApart() async throws {
        let clicks = ClickRecorder()
        let watching = try await watch("swift-player-sync")
        let frames = watching.frames
        let player = watching.player

        // The clock opens on the sound and grows the buffer for the pictures only
        // once its 10 s jitter window has settled; the simulator's software
        // encoder lags that much.
        try await eventually(seconds: 30, "the buffer to reach its target") {
            let stats = player.stats()
            guard frames.frames.count >= 30, let buffer = stats.bufferMs else { return false }
            return buffer + 50 >= stats.targetBufferMs
        }
        let settled = CaptureClock.localMicros()
        try await eventually(seconds: 15, "five clicks after it") {
            clicks.clicks.filter { $0 > settled }.count >= 5
        }

        // Assert: picture 30 k was captured with a click.
        let heard = clicks.clicks
        let marked: [(atMicros: Int64, offset: Int64)] = frames.frames
            .filter { $0.counter % 30 == 0 }
            .compactMap { frame in
                guard
                    let click = heard.min(by: {
                        abs($0 - frame.atMicros) < abs($1 - frame.atMicros)
                    }), abs(click - frame.atMicros) < 500_000
                else { return nil }
                return (frame.atMicros, frame.atMicros - click)
            }
        let first = try XCTUnwrap(frames.frames.first).atMicros
        let lastApart = marked.last { abs($0.offset) >= 40_000 }?.atMicros
        print(
            "picture minus click in the first 10 s: "
                + "\(marked.filter { $0.atMicros - first < 10_000_000 }.map(\.offset)) us; "
                + "within 40 ms after \(((lastApart ?? first) - first) / 1_000) ms; "
                + "buffer at target after \((settled - first) / 1_000) ms")
        let offsets = marked.filter { $0.atMicros > settled }.map(\.offset)
        print("picture minus click in microseconds: \(offsets)")
        XCTAssertGreaterThanOrEqual(offsets.count, 3)
        XCTAssertTrue(offsets.allSatisfy { abs($0) < 40_000 }, "\(offsets)")
    }

    func testSteadyPlaybackHasNoAudioBreaks() async throws {
        let watching = try await watch("swift-player-steady")
        let frames = watching.frames

        try await eventually(seconds: 30, "20 s of pictures") { frames.frames.count >= 600 }

        let stats = watching.player.stats()
        print("stats after 20 s: \(stats)")
        XCTAssertEqual(stats.audioBreaks, 0)
        assertLiveFrames(frames.frames)
    }

    func testPlaybackGoesOnWhenThePublisherComesBack() async throws {
        let url = try relayURL()
        let clicks = ClickRecorder()
        let watching = try await watch("swift-player-restart")
        let frames = watching.frames
        try await eventually(seconds: 5, "pictures") { frames.frames.count >= 60 }

        // Act
        try await watching.publisher.stop()
        let before = frames.frames.count
        let clicksBefore = clicks.clicks.count
        _ = try await publish(url: url, namespace: makeNamespace("swift-player-restart"))

        // Assert: pictures of the new publisher, whose counter starts again, and
        // its clicks.
        try await eventually(seconds: 10, "new pictures") {
            frames.frames.dropFirst(before).filter { $0.counter < 90 }.count >= 30
        }
        try await eventually(seconds: 10, "new clicks") { clicks.clicks.count >= clicksBefore + 2 }
    }

    func testResumeGoesOnLive() async throws {
        let watching = try await watch("swift-player-pause")
        let frames = watching.frames
        let publisher = watching.publisher
        try await eventually(seconds: 5, "pictures") { frames.frames.count >= 60 }

        watching.player.pause()
        try await Task.sleep(nanoseconds: 3_000_000_000)
        let paused = frames.frames.count
        watching.player.resume()

        try await eventually(seconds: 5, "pictures after resume") {
            frames.frames.count >= paused + 60
        }
        let shown = try XCTUnwrap(frames.frames.last)
        let lag = publisher.liveCounter - shown.counter
        print("frames behind live after resume: \(lag)")
        XCTAssertLessThan(lag, 30)
        XCTAssertEqual(
            frames.frames.dropFirst(paused).filter { $0.counter < frames.frames[paused - 1].counter }
                .count, 0)
    }

    func testTwoSessionsInACallPlayEachOther() async throws {
        // A call-mode capture puts both players on one engine with voice
        // processing. The test runner cannot be granted the microphone, so the
        // capture is taken from `AudioSession` and what it gives is not asserted.
        let startsBefore = AudioSession.shared.engineState.starts
        let capture = try AudioSession.shared.addCapture(
            mode: .call, onBuffer: { _, _ in }, onFailure: { XCTFail("capture failed: \($0)") })
        addTeardownBlock { AudioSession.shared.remove(capture) }

        let first = try await watch("swift-call-a")
        let second = try await watch("swift-call-b")
        try await eventually(seconds: 10, "both pictures") {
            first.frames.frames.count >= 30 && second.frames.frames.count >= 30
        }

        let engine = AudioSession.shared.engineState
        XCTAssertTrue(engine.voiceProcessing)
        // One start, and at most a few restarts for the configuration that voice
        // processing changes.
        XCTAssertLessThanOrEqual(engine.starts - startsBefore, 4)

        // Act: both play for 10 s.
        try await eventually(seconds: 20, "10 s of both") {
            first.frames.frames.count >= 330 && second.frames.frames.count >= 330
        }

        // Its own configuration must not make the device restart again and again.
        XCTAssertEqual(AudioSession.shared.engineState.starts, engine.starts)
        let session = AVAudioSession.sharedInstance()
        XCTAssertEqual(session.category, .playAndRecord)
        XCTAssertEqual(session.mode, .videoChat)
        XCTAssertEqual(AudioSession.shared.users.captures, 1)
        XCTAssertEqual(AudioSession.shared.users.playbacks, 2)
        print("outputs in a call: \(session.currentRoute.outputs.map(\.portType.rawValue))")
        for watching in [first, second] {
            let stats = watching.player.stats()
            print("call stats: \(stats)")
            XCTAssertGreaterThan(stats.receivedAudioKbps, 0)
            assertLiveFrames(Array(watching.frames.frames.dropFirst(30)))
        }

        // Stopping the microphone must not silence a player.
        let clicks = ClickRecorder()
        AudioSession.shared.remove(capture)
        XCTAssertEqual(session.category, .playback)
        try await eventually(seconds: 10, "clicks without the microphone") {
            clicks.clicks.count >= 3
        }
        await first.player.close()
        await second.player.close()
        XCTAssertEqual(AudioSession.shared.users.playbacks, 0)
    }

    func testClosingPlayersFreesWhatTheyHeld() async throws {
        let url = try relayURL()
        let namespace = makeNamespace("swift-player-close")
        _ = try await publish(url: url, namespace: namespace)
        let session = try await connect(to: url)
        var threads: [Int] = []
        var memory: [Int] = []

        for index in 0..<60 {
            let player = try LivePlayer(session: session, namespace: namespace)
            let frames = FrameRecorder()
            player.output = frames
            try await eventually(seconds: 10, "player \(index) to play") {
                frames.frames.count >= 10 && AudioSession.shared.users.playbacks == 1
            }
            XCTAssertEqual(VideoDecoder.liveSessions, 1)
            // Half are closed, half only released.
            if index % 2 == 0 {
                await player.close()
            }
            try await eventually(seconds: 5, "player \(index) to be freed") {
                index % 2 != 0
                    || (VideoDecoder.liveSessions == 0 && AudioSession.shared.users.playbacks == 0)
            }
            _ = consume player
            try await eventually(seconds: 5, "player \(index) to be freed") {
                VideoDecoder.liveSessions == 0 && AudioSession.shared.users.playbacks == 0
            }
            threads.append(threadCount())
            memory.append(memoryFootprint())
        }

        print("threads: \(threads)")
        print("memory in KiB: \(memory.map { $0 / 1024 })")
        // The first players warm the system's pools, which grow in steps, on iOS 18.5
        // up to the 33rd player; after that nothing may keep rising.
        XCTAssertLessThan(threads[50...].max()!, threads[34..<40].max()! + 8)
        XCTAssertLessThan(memory[50...].min()!, memory[34..<40].max()! + 8 * 1024 * 1024)
        await session.close()
    }

    func testOutputMayGoAwayAndChangeWhilePlaying() async throws {
        let watching = try await watch("swift-player-output")
        let frames = watching.frames
        let player = watching.player
        try await eventually(seconds: 5, "pictures") { frames.frames.count >= 30 }

        player.output = nil
        let without = frames.frames.count
        try await Task.sleep(nanoseconds: 1_000_000_000)
        XCTAssertLessThanOrEqual(frames.frames.count, without + 1)
        player.output = frames
        try await eventually(seconds: 5, "pictures again") {
            frames.frames.count >= without + 30
        }

        let other = FrameRecorder()
        player.output = other
        let replaced = frames.frames.count
        try await eventually(seconds: 5, "pictures on the other output") { other.frames.count >= 30 }
        XCTAssertLessThanOrEqual(frames.frames.count, replaced + 1)
        assertLiveFrames(other.frames)

        await MainActor.run {
            player.output = PlayerView(frame: CGRect(x: 0, y: 0, width: width, height: height))
        }
        try await Task.sleep(nanoseconds: 500_000_000)
    }

    func testTheLastReferenceToAPlayerMayGoOnTheAudioQueue() async throws {
        let url = try relayURL()
        let namespace = makeNamespace("swift-player-deinit")
        _ = try await publish(url: url, namespace: namespace)
        let session = try await connect(to: url)
        addTeardownBlock { await session.close() }
        let holder = PlayerHolder()
        holder.player = try LivePlayer(session: session, namespace: namespace)
        try await eventually(seconds: 10, "the player to join the mix") {
            AudioSession.shared.users.playbacks == 1
        }

        // Act: as when a device callback held the last reference.
        AudioSession.shared.performOnAudioQueue { holder.player = nil }

        // Assert
        try await eventually(seconds: 5, "the player to leave") {
            AudioSession.shared.users.playbacks == 0
        }
    }

    func testPlayerViewLeavesThePlayerItShowedBefore() async throws {
        let url = try relayURL()
        let session = try await connect(to: url)
        let first = try LivePlayer(session: session, namespace: makeNamespace("swift-view-a"))
        let second = try LivePlayer(session: session, namespace: makeNamespace("swift-view-b"))
        addTeardownBlock {
            await first.close()
            await second.close()
            await session.close()
        }

        await MainActor.run {
            let view = PlayerView(frame: .zero)
            let coordinator = LivePlayerView.Coordinator()
            coordinator.show(first, in: view)

            // Act
            coordinator.show(second, in: view)

            // Assert
            XCTAssertNil(first.output)
            XCTAssertTrue(second.output === view)
            coordinator.leave(view)
            XCTAssertNil(second.output)
        }
    }

    func testUnpluggingHeadphonesMutesAPlayer() async throws {
        let watching = try await watch("swift-player-unplug")
        XCTAssertFalse(watching.player.isMuted)

        // Act: what the system posts when headphones are pulled out.
        NotificationCenter.default.post(
            name: AVAudioSession.routeChangeNotification, object: nil,
            userInfo: [
                AVAudioSessionRouteChangeReasonKey:
                    AVAudioSession.RouteChangeReason.oldDeviceUnavailable.rawValue
            ])

        // Assert
        XCTAssertTrue(watching.player.isMuted)
    }

    func testBackgroundStopsVideoButNotAudio() async throws {
        let clicks = ClickRecorder()
        let watching = try await watch("swift-player-background")
        let frames = watching.frames
        try await eventually(seconds: 5, "pictures") { frames.frames.count >= 30 }

        // Act: what the system posts when the app leaves the foreground.
        NotificationCenter.default.post(
            name: UIApplication.didEnterBackgroundNotification, object: nil)
        try await eventually(seconds: 5, "video to stop") {
            CaptureClock.localMicros() - (frames.frames.last?.atMicros ?? 0) > 500_000
        }
        let hidden = frames.frames.count
        let heard = clicks.clicks.count
        let rendered = clicks.renderedChunks
        do {
            try await eventually(seconds: 5, "audio in the background") {
                clicks.clicks.count >= heard + 3
            }
        } catch {
            // 500 chunks in 5 s: fewer means the device stalled.
            XCTFail(
                "rendered \(clicks.renderedChunks - rendered) chunks, \(watching.player.stats())")
            throw error
        }
        XCTAssertEqual(frames.frames.count, hidden)
        NotificationCenter.default.post(
            name: UIApplication.willEnterForegroundNotification, object: nil)

        try await eventually(seconds: 5, "pictures again") { frames.frames.count >= hidden + 30 }
    }
}
