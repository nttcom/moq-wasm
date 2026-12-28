import CoreVideo
import XCTest
@testable import MoqWasm

/// Player pieces that need no relay.
final class PlayerUnitTests: XCTestCase, @unchecked Sendable {
    func testStatesReadAfterTheEndGiveTheLastStateAndFinish() async throws {
        // Arrange
        let hub = PlayerStatusHub()
        hub.finish()

        // Act: on a thread of its own, so a deadlock fails the test.
        let finished = expectation(description: "the stream ended")
        Thread {
            let states = hub.states()
            Task {
                var count = 0
                for await _ in states {
                    count += 1
                }
                XCTAssertEqual(count, 1)
                finished.fulfill()
            }
        }.start()

        // Assert
        await fulfillment(of: [finished], timeout: 5)
    }

    func testAValueStreamGivesTheCurrentValueThenChangesAndEnds() async {
        // Arrange
        let stream = ValueStream(false)
        var values = stream.values().makeAsyncIterator()

        // Act / Assert
        let first = await values.next()
        XCTAssertEqual(first, false)
        stream.send(true)
        let second = await values.next()
        XCTAssertEqual(second, true)
        stream.finish()
        let end = await values.next()
        XCTAssertNil(end)
    }

    func testADecodingErrorInTheBackgroundLeavesVideoOff() {
        // Arrange
        let calls = Calls()
        let videoSwitch = VideoSwitch { calls.add($0) }
        videoSwitch.setForeground(false)

        // Act
        videoSwitch.restart()

        // Assert: only an error in the foreground subscribes again.
        XCTAssertEqual(calls.all, [false])
        videoSwitch.setForeground(true)
        videoSwitch.restart()
        XCTAssertEqual(calls.all, [false, true, false, true])
    }

    func testEveryPacketCountsWhileTheOpusDecoderCannotBeMade() {
        // Arrange
        var stream = OpusStream { _ in throw MoqError.Other(reason: "no decoder") }

        // Act / Assert
        XCTAssertThrowsError(try stream.configure(channels: 2))
        XCTAssertThrowsError(try stream.decoderForPacket())
        XCTAssertThrowsError(try stream.decoderForPacket())
    }

    func testOnlyTheNewestPictureWaitsForTheMainThread() {
        // Arrange
        let pending = PendingPicture()
        let older = makePattern(width: 64, height: 64, frame: 0)
        let newer = makePattern(width: 64, height: 64, frame: 1)

        // Act
        let first = pending.put(older)
        let second = pending.put(newer)

        // Assert: one hand-over to the main thread, of the newest picture.
        XCTAssertTrue(first)
        XCTAssertFalse(second)
        XCTAssertTrue(pending.take() === newer)
        XCTAssertNil(pending.take())
    }

    func testFramesOfALongBufferAreDecodedInOrderShortlyBeforeTheirTimes() async throws {
        // Arrange: 120 frames, more than the 90 pictures once held, due in 1 s.
        let presenter = VideoPresenter { .at(localMicros: $0) }
        let output = LastPicture()
        presenter.output = output
        let decoded = DecodeLog()
        let first = CaptureClock.localMicros() + 1_000_000
        let done = expectation(description: "every frame decoded")

        // Act
        for index in 0..<120 {
            let at = first + Int64(index) * 1_000
            await presenter.add(captureMicros: at) {
                decoded.add(index, early: at - CaptureClock.localMicros())
                return makePattern(width: 64, height: 64, frame: index)
            }
        }
        presenter.perform { done.fulfill() }
        await fulfillment(of: [done], timeout: 10)

        // Assert
        XCTAssertEqual(decoded.indices, Array(0..<120))
        XCTAssertLessThanOrEqual(decoded.earliestMicros, VideoPresenter.decodeAheadMicros + 5_000)
    }

    func testPicturesAreNotShownAfterLaterOnesWhenTheClockMovesAhead() async throws {
        // Arrange: the clock moves 650 ms ahead from the sixth frame on.
        let first = CaptureClock.localMicros() + 300_000
        let presenter = VideoPresenter { capture in
            .at(localMicros: capture < first + 500_000 ? capture + 650_000 : capture)
        }
        // The last is due after every old time of the first five.
        let captures = (0..<10).map { first + Int64($0) * 100_000 } + [first + 1_100_000]
        let buffers = captures.indices.map { makePattern(width: 64, height: 64, frame: $0) }
        let done = expectation(description: "the last picture shown")
        let output = ShownPictures(buffers) { if $0 == 10 { done.fulfill() } }
        presenter.output = output

        // Act
        for (capture, buffer) in zip(captures, buffers) {
            let unchecked = UncheckedBuffer(value: buffer)
            await presenter.add(captureMicros: capture) { unchecked.value }
        }
        await fulfillment(of: [done], timeout: 5)

        // Assert: the older pictures are dropped and the newest is on time.
        XCTAssertEqual(output.indices, [5, 6, 7, 8, 9, 10])
        XCTAssertLessThan(output.lastMicros, captures[10] + 200_000)
    }

    func testALateBFrameIsNotShownAfterThePictureItFollows() async throws {
        // Arrange: every frame is due at once.
        let presenter = VideoPresenter { _ in .at(localMicros: CaptureClock.localMicros()) }
        let buffers = (0..<3).map { makePattern(width: 64, height: 64, frame: $0) }
        let output = ShownPictures(buffers)
        presenter.output = output
        let done = expectation(description: "every frame taken")

        // Act: a B-frame after its reference, then a capture clock that started again.
        for (index, captureMicros) in [10_000_000, 9_900_000, 1_000_000].enumerated() {
            let unchecked = UncheckedBuffer(value: buffers[index])
            await presenter.add(captureMicros: Int64(captureMicros)) { unchecked.value }
        }
        presenter.perform { done.fulfill() }
        await fulfillment(of: [done], timeout: 5)

        // Assert
        XCTAssertEqual(output.indices, [0, 2])
    }

    func testClearedFramesAreDecodedAndNotShown() async throws {
        // Arrange
        let presenter = VideoPresenter { .at(localMicros: $0) }
        let output = LastPicture()
        presenter.output = output
        let decoded = DecodeLog()
        let at = CaptureClock.localMicros() + 300_000
        let done = expectation(description: "the frame decoded")

        // Act
        await presenter.add(captureMicros: at) {
            decoded.add(0, early: 0)
            return makePattern(width: 64, height: 64, frame: 0)
        }
        presenter.clear()
        presenter.perform { done.fulfill() }
        await fulfillment(of: [done], timeout: 5)

        // Assert
        XCTAssertEqual(decoded.indices, [0])
        XCTAssertEqual(output.count, 0)
    }
}

private final class Calls: @unchecked Sendable {
    private let lock = NSLock()
    private var values: [Bool] = []

    var all: [Bool] {
        lock.withLock { values }
    }

    func add(_ value: Bool) {
        lock.withLock { values.append(value) }
    }
}

private final class DecodeLog: @unchecked Sendable {
    private let lock = NSLock()
    private var values: [(index: Int, early: Int64)] = []

    var indices: [Int] {
        lock.withLock { values.map(\.index) }
    }

    var earliestMicros: Int64 {
        lock.withLock { values.map(\.early).max() ?? 0 }
    }

    func add(_ index: Int, early: Int64) {
        lock.withLock { values.append((index, early)) }
    }
}

private struct UncheckedBuffer: @unchecked Sendable {
    let value: CVPixelBuffer
}

/// Which of the given pictures were shown, and when the last one was.
private final class ShownPictures: VideoOutput, @unchecked Sendable {
    private let buffers: [CVPixelBuffer]
    private let lock = NSLock()
    private var values: [Int] = []
    private var last: Int64 = 0

    private let onPicture: @Sendable (Int) -> Void

    init(_ buffers: [CVPixelBuffer], onPicture: @escaping @Sendable (Int) -> Void = { _ in }) {
        self.buffers = buffers
        self.onPicture = onPicture
    }

    var indices: [Int] {
        lock.withLock { values }
    }

    var lastMicros: Int64 {
        lock.withLock { last }
    }

    func write(_ pixelBuffer: CVPixelBuffer) {
        let index = buffers.firstIndex { $0 === pixelBuffer } ?? -1
        lock.withLock {
            values.append(index)
            last = CaptureClock.localMicros()
        }
        onPicture(index)
    }
}

private final class LastPicture: VideoOutput, @unchecked Sendable {
    private let lock = NSLock()
    private var writes = 0

    var count: Int {
        lock.withLock { writes }
    }

    func write(_ pixelBuffer: CVPixelBuffer) {
        lock.withLock { writes += 1 }
    }
}
