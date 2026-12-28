import AVFAudio
import Foundation
import UIKit

/// The audio mode a source runs in. `.call` enables the platform's echo
/// cancellation, noise suppression and gain control, for capture and for every
/// player that plays while it runs.
public enum AudioMode: Equatable, Sendable {
    case media
    case call
}

/// The one owner of `AVAudioSession` and of the `AVAudioEngine` that capture and
/// playback share: voice processing I/O cancels only what its own engine plays.
/// It follows who is active and deactivates the session with the last user.
final class AudioSession: @unchecked Sendable {
    static let shared = AudioSession()

    static let sampleRate = 48_000.0
    private static let chunkFrames = 480
    /// How often a failed restart is tried again before the users hear of it.
    private static let maximumRetries = 2

    /// One player's next `frames` frames at `sampleRate`, interleaved in
    /// `channels` channels, heard at `heardAtMicros` on the capture clock.
    typealias Render = @Sendable (_ frames: Int, _ heardAtMicros: Int64) -> (samples: [Float], channels: Int)?

    private struct Capture {
        let mode: AudioMode
        let onBuffer: @Sendable (AVAudioPCMBuffer, AVAudioTime) -> Void
        let onFailure: @Sendable (Error) -> Void
    }

    private struct Playback {
        let render: Render
        /// The reason the device cannot play, or nil once it does.
        let onStatus: @Sendable (String?) -> Void
    }

    /// An activation the system refused, as during a phone call. It is not a
    /// failure of the users: the next event activates again.
    private struct ActivationRefused: Error, CustomStringConvertible {
        let underlying: Error
        var description: String { describeError(underlying) }
    }

    private struct Setup: Equatable {
        let recording: Bool
        let call: Bool
    }

    /// Orders every change of users and engine; only it touches the fields below.
    private let queue = DispatchQueue(label: "moq.audio")
    /// Guards the users against the tap and feeder threads.
    private let lock = NSLock()
    private var captures: [Int: Capture] = [:]
    private var playbacks: [Int: Playback] = [:]
    private var nextID = 0
    private var engine: AVAudioEngine?
    private var player: AVAudioPlayerNode?
    private var feeder: AudioFeeder?
    private var setup: Setup?
    /// The ports in use after the last start, so that a route change that our own
    /// configuration caused does not restart again.
    private var route: [String] = []
    private var interrupted = false
    private var starts = 0
    private var renderTap: (@Sendable ([Float], Int64) -> Void)?
    private var refusal: Error?
    private var brokenStart: Error?
    /// Retries of a failed restart since the last success.
    private var retries = 0
    /// Names the pending retry; a new value cancels it.
    private var retryToken = 0

    /// For tests: makes every activation fail with this error.
    var activationRefusal: Error? {
        get { lock.withLock { refusal } }
        set { lock.withLock { refusal = newValue } }
    }

    /// For tests: makes every engine start fail with this error.
    var startFailure: Error? {
        get { lock.withLock { brokenStart } }
        set { lock.withLock { brokenStart = newValue } }
    }

    /// For tests: each mixed chunk's left channel and when it is heard.
    var onRender: (@Sendable ([Float], Int64) -> Void)? {
        get { lock.withLock { renderTap } }
        set { lock.withLock { renderTap = newValue } }
    }

    /// For tests: how often the engine started, and whether the running one
    /// processes voice.
    var engineState: (starts: Int, voiceProcessing: Bool) {
        queue.sync {
            let processing =
                setup?.recording == true && engine?.inputNode.isVoiceProcessingEnabled == true
            return (starts, processing)
        }
    }

    /// For tests: who uses the device now.
    var users: (captures: Int, playbacks: Int) {
        lock.withLock { (captures.count, playbacks.count) }
    }

    private init() {
        observe(AVAudioSession.interruptionNotification) { session, event in
            guard let type = event.interruption else { return }
            session.interrupted = type == .began
            if type == .began {
                session.retryToken += 1
                session.stopEngine()
            } else {
                session.restart()
            }
        }
        observe(AVAudioSession.routeChangeNotification) { session, _ in
            if session.route != Self.currentRoute() {
                session.restart()
            }
        }
        observe(.AVAudioEngineConfigurationChange) { session, _ in
            if session.engine?.isRunning != true {
                // A new engine would turn voice processing on again, which can
                // change the configuration again, without end.
                session.restart(keepingEngine: true)
            }
        }
        observe(AVAudioSession.mediaServicesWereResetNotification) { session, _ in
            session.interrupted = false
            session.restart()
        }
        // The end of an interruption is not always reported.
        observe(UIApplication.didBecomeActiveNotification) { session, _ in
            if session.engine?.isRunning != true {
                session.interrupted = false
                session.restart()
            }
        }
    }

    /// Starts capturing for one more user. Throws when the device cannot start.
    func addCapture(
        mode: AudioMode,
        onBuffer: @escaping @Sendable (AVAudioPCMBuffer, AVAudioTime) -> Void,
        onFailure: @escaping @Sendable (Error) -> Void
    ) throws -> Int {
        try queue.sync {
            let id = lock.withLock {
                nextID += 1
                captures[nextID] = Capture(mode: mode, onBuffer: onBuffer, onFailure: onFailure)
                return nextID
            }
            do {
                try apply(addingUser: true)
                succeeded()
            } catch {
                lock.withLock { captures[id] = nil }
                restart()
                throw (error as? ActivationRefused)?.underlying ?? error
            }
            return id
        }
    }

    func addPlayback(
        render: @escaping Render, onStatus: @escaping @Sendable (String?) -> Void
    ) -> Int {
        queue.sync {
            let id = lock.withLock {
                nextID += 1
                playbacks[nextID] = Playback(render: render, onStatus: onStatus)
                return nextID
            }
            do {
                try apply(addingUser: true)
                succeeded()
            } catch {
                onStatus(describeError(error))
                if !(error is ActivationRefused) {
                    retryLater(error)
                }
            }
            return id
        }
    }

    /// Ends one user, capture or playback.
    func remove(_ id: Int) {
        queue.sync { drop(id) }
    }

    /// `remove` for a `deinit`: when a callback held the last reference it runs
    /// on the audio queue or a thread the queue waits for.
    func removeLater(_ id: Int) {
        queue.async { self.drop(id) }
    }

    /// For tests: runs `work` on the audio queue.
    func performOnAudioQueue(_ work: @escaping @Sendable () -> Void) {
        queue.async(execute: work)
    }

    private func drop(_ id: Int) {
        lock.withLock {
            captures[id] = nil
            playbacks[id] = nil
        }
        applyOrReport()
    }

    /// Starts again after the system stopped or changed the device. An engine
    /// that only stopped itself can be kept.
    private func restart(keepingEngine: Bool = false) {
        if keepingEngine, !interrupted, let engine, let setup {
            feeder?.stop()
            feeder = nil
            // Drops what was queued and restarts the node's timeline.
            player?.stop()
            if (try? start(engine, recording: setup.recording)) == nil {
                stopEngine()
            }
        } else {
            stopEngine()
        }
        guard !interrupted else { return }
        applyOrReport()
    }

    /// Clears what was reported to the players once the engine runs.
    private func succeeded() {
        guard engine != nil else { return }
        retries = 0
        retryToken += 1
        for playback in lock.withLock({ Array(playbacks.values) }) {
            playback.onStatus(nil)
        }
    }

    /// `apply` after a change that no caller can be told about.
    private func applyOrReport() {
        retryToken += 1
        do {
            try apply()
            succeeded()
        } catch let refused as ActivationRefused {
            retries = 0
            for playback in lock.withLock({ Array(playbacks.values) }) {
                playback.onStatus(refused.description)
            }
        } catch {
            retryLater(error)
        }
    }

    /// Restarts again after a moment; a few failures in a row are reported.
    private func retryLater(_ error: Error) {
        guard retries < Self.maximumRetries else {
            retries = 0
            report(error)
            return
        }
        retryToken += 1
        let token = retryToken
        queue.asyncAfter(deadline: .now() + 1) { [self] in
            guard token == retryToken else { return }
            retries += 1
            restart()
        }
    }

    private func report(_ error: Error) {
        let (captures, playbacks) = lock.withLock {
            (Array(self.captures.values), Array(self.playbacks.values))
        }
        for capture in captures {
            capture.onFailure(error)
        }
        for playback in playbacks {
            playback.onStatus(describeError(error))
        }
    }

    /// Brings the session and the engine to what the users need. A new user
    /// tries to activate even during an interruption, whose end may be late.
    private func apply(addingUser: Bool = false) throws {
        let (modes, playing) = lock.withLock { (captures.values.map(\.mode), !playbacks.isEmpty) }
        guard !modes.isEmpty || playing else {
            // Without an active session the end may never be reported.
            interrupted = false
            retries = 0
            if setup != nil {
                stopEngine()
                setup = nil
                try? AVAudioSession.sharedInstance().setActive(
                    false, options: [.notifyOthersOnDeactivation])
            }
            return
        }
        // Activating now would fail.
        guard !interrupted || addingUser else { return }
        let wanted = Setup(recording: !modes.isEmpty, call: modes.contains(.call))
        if wanted != setup || engine?.isRunning != true {
            stopEngine()
            try startEngine(wanted)
        }
        if !playing {
            feeder?.stop()
            feeder = nil
        } else if feeder == nil, let player {
            player.play()
            feeder = AudioFeeder(player: player) { [weak self] in self?.mix(heardAt: $0) }
        }
    }

    private func startEngine(_ wanted: Setup) throws {
        let session = AVAudioSession.sharedInstance()
        if wanted.recording {
            // `.videoChat` is the call mode that plays from the loudspeaker
            // unless a headset is connected.
            try session.setCategory(
                .playAndRecord,
                mode: wanted.call ? .videoChat : .default,
                options: [.allowBluetoothHFP, .defaultToSpeaker])
        } else {
            try session.setCategory(.playback, mode: .default)
        }
        // Without this, iOS 17 interrupts a Now Playing session whose output
        // goes away, which the players handle by muting.
        if #available(iOS 17.0, *) {
            try? session.setPrefersInterruptionOnRouteDisconnect(false)
        }
        do {
            if let refusal = activationRefusal {
                throw refusal
            }
            try session.setActive(true)
        } catch {
            throw ActivationRefused(underlying: error)
        }
        interrupted = false
        // Kept even when the start fails, so that the last user deactivates.
        setup = wanted

        let engine = AVAudioEngine()
        if wanted.recording && wanted.call {
            try engine.inputNode.setVoiceProcessingEnabled(true)
        }
        let player = AVAudioPlayerNode()
        engine.attach(player)
        engine.connect(player, to: engine.mainMixerNode, format: AudioFeeder.format)
        try start(engine, recording: wanted.recording)
        self.engine = engine
        self.player = player
        route = Self.currentRoute()
    }

    /// Taps the input in its present format and starts `engine`.
    private func start(_ engine: AVAudioEngine, recording: Bool) throws {
        if recording {
            let input = engine.inputNode
            let format = input.outputFormat(forBus: 0)
            guard format.sampleRate > 0, format.channelCount > 0 else {
                throw MoqError.Other(reason: "the microphone is unavailable")
            }
            input.removeTap(onBus: 0)
            input.installTap(onBus: 0, bufferSize: 480, format: format) {
                [weak self] buffer, when in
                guard let self else { return }
                for capture in self.lock.withLock({ Array(self.captures.values) }) {
                    capture.onBuffer(buffer, when)
                }
            }
        }
        if let startFailure {
            throw startFailure
        }
        engine.prepare()
        try engine.start()
        starts += 1
    }

    private func stopEngine() {
        feeder?.stop()
        feeder = nil
        // Reading `inputNode` creates it, which a playback-only engine must not.
        if setup?.recording == true {
            engine?.inputNode.removeTap(onBus: 0)
        }
        engine?.stop()
        engine = nil
        player = nil
    }

    /// The mix of every player, stereo and non-interleaved.
    private func mix(heardAt: Int64) -> AVAudioPCMBuffer? {
        let frames = Self.chunkFrames
        guard
            let buffer = AVAudioPCMBuffer(
                pcmFormat: AudioFeeder.format, frameCapacity: AVAudioFrameCount(frames)),
            let output = buffer.floatChannelData
        else { return nil }
        buffer.frameLength = AVAudioFrameCount(frames)
        output[0].update(repeating: 0, count: frames)
        output[1].update(repeating: 0, count: frames)
        let (playbacks, tap) = lock.withLock { (Array(self.playbacks.values), renderTap) }
        for playback in playbacks {
            guard let (samples, channels) = playback.render(frames, heardAt),
                channels > 0, samples.count == frames * channels
            else { continue }
            let right = min(1, channels - 1)
            for frame in 0..<frames {
                output[0][frame] += samples[frame * channels]
                output[1][frame] += samples[frame * channels + right]
            }
        }
        for channel in 0..<2 {
            for frame in 0..<frames {
                output[channel][frame] = min(1, max(-1, output[channel][frame]))
            }
        }
        tap?(Array(UnsafeBufferPointer(start: output[0], count: frames)), heardAt)
        return buffer
    }

    private static func currentRoute() -> [String] {
        let route = AVAudioSession.sharedInstance().currentRoute
        return (route.inputs + route.outputs).map { "\($0.portType.rawValue) \($0.uid)" }
    }

    /// What `observe` keeps of a notification.
    private struct Event: Sendable {
        let interruption: AVAudioSession.InterruptionType?

        init(_ notification: Notification) {
            interruption = (notification.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt)
                .flatMap(AVAudioSession.InterruptionType.init)
        }
    }

    /// Runs `handle` on `queue` while the device has users, also one whose
    /// activation failed.
    private func observe(
        _ name: Notification.Name, _ handle: @escaping @Sendable (AudioSession, Event) -> Void
    ) {
        _ = NotificationCenter.default.addObserver(forName: name, object: nil, queue: nil) {
            [weak self] notification in
            let event = Event(notification)
            self?.queue.async { [weak self] in
                if let self, self.lock.withLock({ !self.captures.isEmpty || !self.playbacks.isEmpty }) {
                    handle(self, event)
                }
            }
        }
    }
}

/// A thread of our own that keeps the player node supplied with the mix, queueing
/// no more than plays without underruns.
private final class AudioFeeder: @unchecked Sendable {
    static let format = AVAudioFormat(standardFormatWithSampleRate: AudioSession.sampleRate, channels: 2)!

    private let player: AVAudioPlayerNode
    private let mix: @Sendable (Int64) -> AVAudioPCMBuffer?
    private let done = DispatchSemaphore(value: 0)
    private let lock = NSLock()
    private var stopped = false

    init(player: AVAudioPlayerNode, mix: @escaping @Sendable (Int64) -> AVAudioPCMBuffer?) {
        self.player = player
        self.mix = mix
        let thread = Thread { [self] in run() }
        thread.name = "moq.audio.feeder"
        thread.qualityOfService = .userInteractive
        thread.start()
    }

    /// Returns once the thread no longer touches the player.
    func stop() {
        lock.withLock { stopped = true }
        done.wait()
    }

    private func run() {
        defer { done.signal() }
        let rate = AudioSession.sampleRate
        let session = AVAudioSession.sharedInstance()
        // The device takes one IO buffer at a time, and this thread may wake late.
        var target = Int((session.ioBufferDuration * 2 + 0.01) * rate)
        let limit = Int(0.2 * rate)
        var scheduled = 0
        while !lock.withLock({ stopped }) {
            autoreleasepool {
                let rendered = player.lastRenderTime
                let played = rendered.flatMap { player.playerTime(forNodeTime: $0) }
                if let played, Int(played.sampleTime) > scheduled {
                    if scheduled > 0 {
                        target = min(limit, target + Int(0.01 * rate))
                    }
                    scheduled = Int(played.sampleTime)
                }
                while scheduled - Int(played?.sampleTime ?? 0) < target {
                    let queued = Double(scheduled - Int(played?.sampleTime ?? 0)) / rate
                    let base =
                        if let rendered, played != nil, rendered.isHostTimeValid {
                            CaptureClock.localMicros(hostTime: rendered.hostTime)
                        } else {
                            CaptureClock.localMicros()
                        }
                    let heardAt = base + Int64((queued + session.outputLatency) * 1_000_000)
                    guard let buffer = mix(heardAt) else { return }
                    player.scheduleBuffer(buffer)
                    scheduled += Int(buffer.frameLength)
                }
            }
            Thread.sleep(forTimeInterval: 0.005)
        }
    }
}
