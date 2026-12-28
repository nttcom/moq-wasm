import CoreVideo
import Foundation
import XCTest
@testable import MoqWasm

/// Seven 64x64 pictures of x264 with two B-frames (`bframes=2:b-adapt=0`):
/// I P B B P B B in decoding order, each picture brighter than the one
/// presented before it.
private let bFrameStream = Data(
    base64Encoded: "AAAAAWdkAAqs2UQmwEQAAAMABAAAAwDwPEiWWAAAAAFo6+PLIsAAAAFliIQAM//+9uy+BTWl4lCXESzFpn795EDZFSCHBzHEQQAAAAFBmiNj4H4BJEL//ozTYAAAAAFBnkF4hX8MOQAAAAEBnmJqQn8OSAAAAAFBmmZLqEIQWiHwPwCUQPwCSAIT//3xrYEAAAABQZ6ERREsK/8MOQAAAAEBnqVqQn8OSQ==")!

/// The presentation index of each access unit, in decoding order.
private let presentation: [Int64] = [0, 3, 1, 2, 6, 4, 5]

/// One Annex B access unit per slice, with the parameter sets before it.
private func accessUnits(_ stream: Data) -> [Data] {
    var units: [Data] = []
    var unit = Data()
    for nal in annexBUnits(stream) {
        unit.append(contentsOf: [0, 0, 0, 1])
        unit.append(contentsOf: nal)
        if [1, 5].contains(nal[0] & 0x1F) {
            units.append(unit)
            unit = Data()
        }
    }
    return units
}

private func brightness(_ buffer: CVPixelBuffer) -> Int {
    CVPixelBufferLockBaseAddress(buffer, .readOnly)
    defer { CVPixelBufferUnlockBaseAddress(buffer, .readOnly) }
    let luma = CVPixelBufferGetBaseAddressOfPlane(buffer, 0)!.assumingMemoryBound(to: UInt8.self)
    return Int(luma[32 * CVPixelBufferGetBytesPerRowOfPlane(buffer, 0) + 32])
}

/// The brightness of every picture shown.
private final class ShownLevels: VideoOutput, @unchecked Sendable {
    private let lock = NSLock()
    private var values: [Int] = []
    private let onPicture: @Sendable () -> Void

    var all: [Int] {
        lock.withLock { values }
    }

    init(onPicture: @escaping @Sendable () -> Void) {
        self.onPicture = onPicture
    }

    func write(_ pixelBuffer: CVPixelBuffer) {
        lock.withLock { values.append(brightness(pixelBuffer)) }
        onPicture()
    }
}

final class VideoDecoderTests: XCTestCase {
    func testPicturesOfAStreamWithBFramesAreShownInOrder() async throws {
        // Arrange: 100 ms between pictures, so a slow machine skips none.
        let units = accessUnits(bFrameStream)
        XCTAssertEqual(units.count, presentation.count)
        let presenter = VideoPresenter { .at(localMicros: $0) }
        let everyPicture = expectation(description: "every picture shown")
        everyPicture.expectedFulfillmentCount = units.count
        let shown = ShownLevels { everyPicture.fulfill() }
        presenter.output = shown
        nonisolated(unsafe) let decoder = VideoDecoder()
        let first = CaptureClock.localMicros() + 300_000

        // Act
        for (index, unit) in units.enumerated() {
            await presenter.add(captureMicros: first + presentation[index] * 100_000) {
                try? decoder.decode(unit, keyframe: index == 0)
            }
        }
        await fulfillment(of: [everyPicture], timeout: 5)

        // Assert: each picture is brighter than the one shown before it.
        let levels = shown.all
        XCTAssertEqual(levels, levels.sorted())
        XCTAssertEqual(Set(levels).count, units.count)
    }
}
