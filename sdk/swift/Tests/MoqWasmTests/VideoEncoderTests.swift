import CoreVideo
import Darwin
import VideoToolbox
import XCTest
@testable import MoqWasm

/// The camera format and encoder choices, which need no relay.
final class VideoEncoderTests: XCTestCase {
    func testTheCaptureClockNeverGoesBack() {
        // Arrange
        let host = mach_absolute_time()
        let before = CaptureClock.unixMicros(hostTime: host)

        // Act: the wall clock was set back an hour.
        CaptureClock.publisherStarted(now: Date(timeIntervalSinceNow: -3_600))
        defer { CaptureClock.publisherStopped() }

        // Assert
        XCTAssertGreaterThanOrEqual(CaptureClock.unixMicros(hostTime: host), before)
    }

    func testAFormatOfTheWantedAspectComesBeforeACloserSize() {
        // Act
        let wide = CameraSource.formatScore(
            width: 1280, height: 720, wantedWidth: 640, wantedHeight: 360)
        let tall = CameraSource.formatScore(
            width: 640, height: 480, wantedWidth: 640, wantedHeight: 360)

        // Assert
        XCTAssertTrue(wide < tall)
    }

    func testTheEncoderCropsPicturesOfAnotherAspect() throws {
        // Arrange
        let session = try VideoPublisher.makeSession(
            VideoPublisherOptions(), width: 640, height: 360)
        defer { VTCompressionSessionInvalidate(session) }

        // Act
        var value: CFDictionary?
        let status = withUnsafeMutablePointer(to: &value) {
            VTSessionCopyProperty(
                session, key: kVTCompressionPropertyKey_PixelTransferProperties,
                allocator: kCFAllocatorDefault, valueOut: $0)
        }

        // Assert
        XCTAssertEqual(status, noErr)
        let mode = (value as? [String: Any])?[kVTPixelTransferPropertyKey_ScalingMode as String]
        XCTAssertEqual(mode as? String, kVTScalingMode_Trim as String)
    }

    func testTheMirrorFlipsAPictureLeftToRight() throws {
        // Arrange: a bright left edge.
        let source = makePattern(width: 64, height: 64, frame: 0)
        CVPixelBufferLockBaseAddress(source, [])
        let luma = CVPixelBufferGetBaseAddressOfPlane(source, 0)!
        for row in 0..<64 {
            let pixels = luma + row * CVPixelBufferGetBytesPerRowOfPlane(source, 0)
            memset(pixels, 16, 64)
            memset(pixels, 235, 8)
        }
        CVPixelBufferUnlockBaseAddress(source, [])

        // Act
        let mirrored = try XCTUnwrap(PictureMirror().mirrored(source))

        // Assert: the bright edge is on the right.
        CVPixelBufferLockBaseAddress(mirrored, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(mirrored, .readOnly) }
        let flipped = CVPixelBufferGetBaseAddressOfPlane(mirrored, 0)!
            .assumingMemoryBound(to: UInt8.self)
        XCTAssertLessThan(flipped[2], 100)
        XCTAssertGreaterThan(flipped[61], 150)
    }

    func testARefusedPropertyFallsBackToTheDefaultEncoder() throws {
        // Arrange: the first encoder refuses its configuration.
        var attempts = 0

        // Act
        let session: VTCompressionSession
        do {
            session = try VideoPublisher.makeSession(
                VideoPublisherOptions(), width: 320, height: 240
            ) { _, _ in
                attempts += 1
                if attempts == 1 {
                    throw MoqError.Other(reason: "refused")
                }
            }
        } catch where attempts == 1 {
            throw XCTSkip("no low-latency encoder here, so there is nothing to fall back from")
        }
        defer { VTCompressionSessionInvalidate(session) }

        // Assert
        XCTAssertEqual(attempts, 2)
    }
}
