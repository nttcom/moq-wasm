import AVFAudio
import Foundation

/// Options of `MicrophoneSource`.
public struct MicrophoneSourceOptions: Equatable, Sendable {
    public var mode: AudioMode

    public init(mode: AudioMode = .media) {
        self.mode = mode
    }
}

/// Captures the microphone with `AVAudioEngine` and feeds an `AudioPublisher`
/// PCM from the capture clock. `.call` enables voice processing I/O (echo
/// cancellation, noise suppression, gain control). Capture shares one engine with
/// playback and restarts after interruptions, route changes and media-services
/// resets.
public final class MicrophoneSource: @unchecked Sendable {
    private let options: MicrophoneSourceOptions
    /// Orders `start`, `stop`, restarts and publishing. Only it writes the
    /// fields below, under `lock` where another thread reads them.
    private let queue = DispatchQueue(label: "moq.microphone")
    private let lock = NSLock()
    private let maximumQueuedBuffers = 8
    private var stateValue: MediaState = .idle
    private var muted = false
    private var queuedBuffers = 0
    /// Raised by `stop`, so a `start` still waiting for permission gives up.
    private var stops = 0
    /// Names one run of capture, so audio of an ended run is not published.
    private var run = 0
    private var publisher: AudioPublisher?
    /// Its use of the shared audio device.
    private var capture: Int?

    public var state: MediaState {
        lock.withLock { stateValue }
    }

    /// While muted no PCM is sent.
    public var isMuted: Bool {
        get { lock.withLock { muted } }
        set { lock.withLock { muted = newValue } }
    }

    public init(options: MicrophoneSourceOptions = MicrophoneSourceOptions()) {
        self.options = options
    }

    deinit {
        // No one else holds `self`.
        if let capture {
            AudioSession.shared.removeLater(capture)
        }
    }

    /// Starts capturing and publishing; does nothing while running. Throws
    /// when the microphone permission is missing, capture cannot start or
    /// `stop` was called meanwhile.
    public func start(publisher: AudioPublisher) async throws {
        let stopsBefore = lock.withLock { stops }
        guard await requestMicrophonePermission() else {
            throw MoqError.Other(reason: "microphone permission denied")
        }
        // The prompt can stay up for long.
        try Task.checkCancellation()
        try await queue.perform { [self] in
            guard lock.withLock({ stops }) == stopsBefore else {
                throw MoqError.MediaStopped(reason: "the microphone was stopped while starting")
            }
            if case .running = state {
                return
            }
            lock.withLock { self.publisher = publisher }
            do {
                try startCapture()
            } catch {
                fail(error)
                throw error
            }
            lock.withLock { stateValue = .running }
        }
    }

    /// Stops capturing.
    public func stop() async {
        lock.withLock { stops += 1 }
        // The work throws nothing.
        try? await queue.perform { [self] in
            teardown()
            lock.withLock { stateValue = .stopped }
        }
    }

    private func requestMicrophonePermission() async -> Bool {
        if #available(iOS 17.0, *) {
            return await AVAudioApplication.requestRecordPermission()
        }
        return await withCheckedContinuation { continuation in
            AVAudioSession.sharedInstance().requestRecordPermission { granted in
                continuation.resume(returning: granted)
            }
        }
    }

    private func startCapture() throws {
        let run = lock.withLock { self.run }
        capture = try AudioSession.shared.addCapture(
            mode: options.mode,
            onBuffer: { [weak self] buffer, when in
                self?.capture(buffer: buffer, when: when, run: run)
            },
            onFailure: { [weak self] error in
                self?.queue.async { [weak self] in
                    if let self, self.lock.withLock({ self.run }) == run {
                        self.fail(error)
                    }
                }
            })
    }

    /// Ends the run: capture and the use of the audio device.
    private func teardown() {
        lock.withLock { run += 1 }
        if let capture {
            AudioSession.shared.remove(capture)
        }
        capture = nil
        lock.withLock { publisher = nil }
    }

    private func fail(_ error: Error) {
        teardown()
        lock.withLock { stateValue = .failed(reason: describeError(error)) }
    }

    private func capture(buffer: AVAudioPCMBuffer, when: AVAudioTime, run: Int) {
        let frames = Int(buffer.frameLength)
        // Voice processing can give more channels than Opus takes here.
        let available = Int(buffer.format.channelCount)
        let channels = available > 2 ? 1 : available
        guard frames > 0, channels > 0, let data = buffer.floatChannelData else { return }
        let accepted = lock.withLock {
            // Drop input when the encoder is behind.
            guard !muted, queuedBuffers < maximumQueuedBuffers else { return false }
            queuedBuffers += 1
            return true
        }
        guard accepted else { return }
        var samples = [Float](repeating: 0, count: frames * channels)
        let stride = buffer.stride
        for channel in 0..<channels {
            let source = buffer.format.isInterleaved ? data[0] + channel : data[channel]
            for frame in 0..<frames {
                samples[frame * channels + channel] = source[frame * stride]
            }
        }
        let sampleRate = buffer.format.sampleRate
        let hostTime = when.isHostTimeValid ? when.hostTime : mach_absolute_time()
        queue.async { [weak self, samples] in
            guard let self else { return }
            self.lock.withLock { self.queuedBuffers -= 1 }
            guard self.lock.withLock({ self.run == run && !self.muted }), let publisher = self.publisher
            else { return }
            do {
                try publisher.push(
                    samples, sampleRate: sampleRate, channels: channels, hostTime: hostTime)
            } catch {
                self.fail(error)
            }
        }
    }
}
