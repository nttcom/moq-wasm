import AVFAudio
import UIKit
import XCTest
@testable import MoqWasm

/// The shared audio device under the events the system posts.
final class AudioSessionTests: XCTestCase {
    private let audio = AudioSession.shared

    private func addPlayback() -> Int {
        let audio = audio
        let id = audio.addPlayback(render: { _, _ in nil }, onStatus: { _ in })
        addTeardownBlock { audio.remove(id) }
        return id
    }

    private func postInterruption(_ type: AVAudioSession.InterruptionType) {
        NotificationCenter.default.post(
            name: AVAudioSession.interruptionNotification, object: nil,
            userInfo: [AVAudioSessionInterruptionTypeKey: type.rawValue])
    }

    override func tearDown() {
        audio.activationRefusal = nil
        audio.startFailure = nil
    }

    func testARemovedUserDoesNotStartTheDeviceDuringAnInterruption() {
        // Arrange
        _ = addPlayback()
        let second = addPlayback()
        let starts = audio.engineState.starts
        postInterruption(.began)

        // Act
        audio.remove(second)

        // Assert: it starts when the interruption ends, not before.
        XCTAssertEqual(audio.engineState.starts, starts)
        postInterruption(.ended)
        XCTAssertGreaterThanOrEqual(audio.engineState.starts, starts + 1)
    }

    func testARefusedActivationDoesNotFailTheCaptures() throws {
        // Arrange
        let errors = ErrorBox()
        let capture = try audio.addCapture(
            mode: .media, onBuffer: { _, _ in }, onFailure: { errors.record($0) })
        addTeardownBlock { AudioSession.shared.remove(capture) }
        let starts = audio.engineState.starts
        postInterruption(.began)
        audio.activationRefusal = MoqError.Other(reason: "a phone call")

        // Act: the app comes forward while the call goes on.
        NotificationCenter.default.post(
            name: UIApplication.didBecomeActiveNotification, object: nil)

        // Assert: the capture waits and starts with the next event.
        XCTAssertEqual(audio.engineState.starts, starts)
        XCTAssertNil(errors.first)
        audio.activationRefusal = nil
        postInterruption(.ended)
        XCTAssertGreaterThanOrEqual(audio.engineState.starts, starts + 1)
        XCTAssertNil(errors.first)
    }

    func testARestartThatFailsOnceIsTriedAgain() async {
        // Arrange
        let playing = expectation(description: "the player plays again")
        playing.assertForOverFulfill = false
        let failed = Flag()
        let audio = audio
        let id = audio.addPlayback(
            render: { _, _ in nil },
            onStatus: { error in
                if error == nil, failed.value {
                    playing.fulfill()
                }
            })
        addTeardownBlock { audio.remove(id) }
        postInterruption(.began)
        audio.startFailure = MoqError.Other(reason: "not yet")

        // Act: the restart fails, then the device is fine again.
        postInterruption(.ended)
        audio.performOnAudioQueue {
            failed.set()
            audio.startFailure = nil
        }

        // Assert
        await fulfillment(of: [playing], timeout: 10)
    }

    func testARestartThatKeepsFailingFailsTheCapture() async throws {
        // Arrange
        let failed = expectation(description: "the capture failed")
        failed.assertForOverFulfill = false
        let capture = try audio.addCapture(
            mode: .media, onBuffer: { _, _ in }, onFailure: { _ in failed.fulfill() })
        addTeardownBlock { AudioSession.shared.remove(capture) }
        postInterruption(.began)
        audio.startFailure = MoqError.Other(reason: "broken")

        // Act
        postInterruption(.ended)

        // Assert
        await fulfillment(of: [failed], timeout: 10)
    }

    func testAUserAddedDuringAnInterruptionStartsTheDeviceOrFails() throws {
        // Arrange
        _ = addPlayback()
        postInterruption(.began)
        audio.activationRefusal = MoqError.Other(reason: "a phone call")

        // Act / Assert: a refusal reaches the caller.
        XCTAssertThrowsError(
            try audio.addCapture(mode: .media, onBuffer: { _, _ in }, onFailure: { _ in }))

        // Act: the system accepts, although the end was not reported.
        audio.activationRefusal = nil
        let starts = audio.engineState.starts
        let capture = try audio.addCapture(mode: .media, onBuffer: { _, _ in }, onFailure: { _ in })
        addTeardownBlock { AudioSession.shared.remove(capture) }

        // Assert
        XCTAssertGreaterThanOrEqual(audio.engineState.starts, starts + 1)
    }

    func testAPlayerOpenedDuringAPhoneCallPlaysAfterIt() {
        // Arrange: the first activation is refused.
        let starts = audio.engineState.starts
        audio.activationRefusal = MoqError.Other(reason: "a phone call")
        _ = addPlayback()
        audio.activationRefusal = nil

        // Act
        NotificationCenter.default.post(
            name: UIApplication.didBecomeActiveNotification, object: nil)

        // Assert
        XCTAssertGreaterThanOrEqual(audio.engineState.starts, starts + 1)
    }
}

private final class Flag: @unchecked Sendable {
    private let lock = NSLock()
    private var flag = false

    var value: Bool {
        lock.withLock { flag }
    }

    func set() {
        lock.withLock { flag = true }
    }
}
