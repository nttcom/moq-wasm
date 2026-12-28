import AVFAudio
import Foundation
import UIKit

/// Plays a broadcast of a session: H.264 to `output` and Opus to the audio
/// device, which all players share. It follows the publisher across restarts
/// until `close` or release.
///
/// In the background video is not received; audio goes on when the app declares
/// the audio background mode. When headphones or another output go away while no
/// microphone runs, it mutes itself (`isMuted`) instead of moving to the
/// loudspeaker.
public final class LivePlayer: @unchecked Sendable {
    private let engine: PlayerEngine
    private let presenter: VideoPresenter
    private let audio: PlayerAudio
    private let status: PlayerStatusHub
    private let lock = NSLock()
    private var tasks: [Task<Void, Never>] = []
    private var observers: [NSObjectProtocol] = []

    /// Where pictures go; may change or be nil while playing. The player keeps
    /// it until it is replaced, set to nil or the player is closed.
    public var output: VideoOutput? {
        get { presenter.output }
        set { presenter.output = newValue }
    }

    /// From 0 (silent) to 1.
    public var volume: Float {
        get { audio.volume }
        set { audio.volume = min(1, max(0, newValue)) }
    }

    public var isMuted: Bool {
        get { audio.isMuted }
        set { audio.isMuted = newValue }
    }

    /// `isMuted` now, then each change, also the player's own when an output
    /// goes away. It ends when the player closes.
    public var mutedStates: AsyncStream<Bool> {
        audio.muted.values()
    }

    /// The current state, then each change; a slow reader skips intermediate
    /// states. It ends after `.ended`.
    public var states: AsyncStream<PlayerState> {
        status.states()
    }

    /// Throws for options the session cannot serve.
    public init(
        session: Session, namespace: [String], options: PlayerOptions = PlayerOptions()
    ) throws {
        let engine = try PlayerEngine.open(
            session: session, namespace: namespace, options: options,
            localNowMicros: CaptureClock.localMicros())
        self.engine = engine
        let status = PlayerStatusHub()
        self.status = status
        let presenter = VideoPresenter { engine.videoDue(captureMicros: $0) }
        self.presenter = presenter
        let audio = PlayerAudio(engine: engine, status: status)
        self.audio = audio
        let videoSwitch = VideoSwitch { engine.setVideoEnabled(enabled: $0) }
        let video = PlayerVideo(
            engine: engine, presenter: presenter, status: status, videoSwitch: videoSwitch)

        tasks = [
            Task {
                while let state = await engine.nextState() {
                    status.publish(engine: state)
                }
                status.finish()
            },
            Task {
                await video.run()
            },
            Task {
                await audio.run()
            },
        ]
        let enterBackground: @Sendable () -> Void = {
            videoSwitch.setForeground(false)
            presenter.flush()
        }
        observe(UIApplication.didEnterBackgroundNotification) { _ in enterBackground() }
        observe(UIApplication.willEnterForegroundNotification) { _ in
            videoSwitch.setForeground(true)
        }
        // The state is still `.background` during `willEnterForeground`: a
        // player that reads it then is turned on by this one.
        observe(UIApplication.didBecomeActiveNotification) { _ in
            videoSwitch.setForeground(true)
        }
        // A player made in the background. The notifications are posted on the
        // main thread, so none passes between the read and its effect.
        Task { @MainActor in
            if UIApplication.shared.applicationState == .background {
                enterBackground()
            }
        }
        observe(AVAudioSession.routeChangeNotification) { notification in
            let reason = (notification.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt)
                .flatMap(AVAudioSession.RouteChangeReason.init)
            // In a call the sound has to go on.
            if reason == .oldDeviceUnavailable && AudioSession.shared.users.captures == 0 {
                audio.isMuted = true
            }
        }
    }

    deinit {
        let engine = engine
        release(inDeinit: true)
        Task { await engine.close() }
    }

    /// Freezes the picture and silences the audio; `resume` goes on live.
    public func pause() {
        engine.setPaused(paused: true)
        presenter.clear()
    }

    public func resume() {
        engine.setPaused(paused: false)
    }

    /// Renditions taller than `height` are not chosen; nil lifts the cap.
    public func setMaxVideoHeight(_ height: UInt32?) {
        engine.setMaxVideoHeight(height: height)
    }

    /// Timing, losses and bitrates now.
    public func stats() -> PlayerStats {
        engine.stats()
    }

    /// Frees the decoders, leaves the audio device and unsubscribes.
    public func close() async {
        let tasks = release()
        await engine.close()
        for task in tasks {
            await task.value
        }
    }

    /// Stops what does not end with the engine; safe to repeat.
    @discardableResult
    private func release(inDeinit: Bool = false) -> [Task<Void, Never>] {
        let (tasks, observers) = lock.withLock {
            defer {
                self.tasks = []
                self.observers = []
            }
            return (self.tasks, self.observers)
        }
        for observer in observers {
            NotificationCenter.default.removeObserver(observer)
        }
        presenter.output = nil
        presenter.flush()
        audio.close(inDeinit: inDeinit)
        return tasks
    }

    private func observe(
        _ name: Notification.Name, _ handle: @escaping @Sendable (Notification) -> Void
    ) {
        observers.append(
            NotificationCenter.default.addObserver(
                forName: name, object: nil, queue: nil, using: handle))
    }
}

/// One player's pictures: it hands the engine's steps to the presenter, which
/// decodes each frame when its time comes.
final class PlayerVideo: @unchecked Sendable {
    private let engine: PlayerEngine
    private let presenter: VideoPresenter
    private let status: PlayerStatusHub
    private let videoSwitch: VideoSwitch
    /// Both are used only on the presenter's queue.
    private let decoder = VideoDecoder()
    private var failures = 0

    init(
        engine: PlayerEngine, presenter: VideoPresenter, status: PlayerStatusHub,
        videoSwitch: VideoSwitch
    ) {
        self.videoSwitch = videoSwitch
        self.engine = engine
        self.presenter = presenter
        self.status = status
    }

    func run() async {
        while let step = await engine.nextVideo() {
            switch step {
            case .configure:
                presenter.perform { self.decoder.invalidate() }
            case .flush:
                presenter.flush()
            case .decode(let data, let captureMicros, let keyframe):
                await presenter.add(captureMicros: captureMicros) {
                    self.decode(data, keyframe: keyframe)
                }
            }
        }
        presenter.flush()
        presenter.perform { self.decoder.invalidate() }
    }

    private func decode(_ data: Data, keyframe: Bool) -> CVPixelBuffer? {
        do {
            guard let picture = try decoder.decode(data, keyframe: keyframe) else {
                return nil
            }
            if failures > 0 {
                failures = 0
                status.publish(videoError: nil)
            }
            return picture
        } catch {
            decoder.invalidate()
            failures += 1
            if failures == 1 {
                videoSwitch.restart()
            } else if failures == 3 {
                status.publish(videoError: describeError(error))
            }
            return nil
        }
    }
}

/// Whether video is received: not in the background, and subscribed again
/// after a decoding error.
final class VideoSwitch: @unchecked Sendable {
    private let setEnabled: @Sendable (Bool) -> Void
    private let lock = NSLock()
    private var foreground = true

    init(setEnabled: @escaping @Sendable (Bool) -> Void) {
        self.setEnabled = setEnabled
    }

    func setForeground(_ visible: Bool) {
        lock.withLock {
            foreground = visible
            setEnabled(visible)
        }
    }

    /// Subscribing again starts at a keyframe at once; a publisher may send its
    /// next one much later. Nothing happens in the background.
    func restart() {
        lock.withLock {
            guard foreground else { return }
            setEnabled(false)
            setEnabled(true)
        }
    }
}

/// One player's sound: it decodes the engine's packets into the engine's buffer
/// and renders its share of the device.
final class PlayerAudio: @unchecked Sendable {
    /// The samples an Opus encoder holds back (6.5 ms at 48 kHz): a packet
    /// stamped with its frame's capture time decodes to sound captured earlier.
    static let encoderDelayMicros: Int64 = 6_500

    private let engine: PlayerEngine
    private let status: PlayerStatusHub
    private let lock = NSLock()
    private var volumeValue: Float = 1
    private var playback: Int?
    private var closed = false

    var volume: Float {
        get { lock.withLock { volumeValue } }
        set { lock.withLock { volumeValue = newValue } }
    }

    let muted = ValueStream(false)

    var isMuted: Bool {
        get { muted.current }
        set { muted.send(newValue) }
    }

    init(engine: PlayerEngine, status: PlayerStatusHub) {
        self.engine = engine
        self.status = status
    }

    func run() async {
        var stream = OpusStream()
        var failures = 0
        while let step = await engine.nextAudio() {
            do {
                switch step {
                case .configure(_, _, let channels):
                    try stream.configure(channels: Int(channels))
                    join()
                case .flush:
                    stream.reset()
                case .decode(let data, let captureMicros):
                    guard let decoder = try stream.decoderForPacket() else { continue }
                    join()
                    // A DTX packet: the engine knows it by its capture time.
                    if data.count <= 2 {
                        push([Float](repeating: 0, count: 960 * decoder.channels),
                            captureMicros, decoder.channels)
                        continue
                    }
                    let samples = try decoder.decode(data)
                    push(samples, captureMicros - Self.encoderDelayMicros, decoder.channels)
                }
                if failures > 0, case .decode = step {
                    failures = 0
                    status.publish(audioError: nil)
                }
            } catch {
                stream.reset()
                failures += 1
                if failures == 3 {
                    status.publish(audioError: describeError(error))
                }
            }
        }
    }

    /// Leaves the audio device for good.
    func close(inDeinit: Bool) {
        let playback = lock.withLock {
            closed = true
            defer { self.playback = nil }
            return self.playback
        }
        muted.finish()
        if let playback {
            if inDeinit {
                AudioSession.shared.removeLater(playback)
            } else {
                AudioSession.shared.remove(playback)
            }
        }
    }

    private func push(_ samples: [Float], _ captureMicros: Int64, _ channels: Int) {
        guard !samples.isEmpty else { return }
        engine.pushAudio(
            captureMicros: captureMicros, pcm: samples,
            sampleRate: UInt32(AudioSession.sampleRate), channels: UInt16(channels))
    }

    /// Takes a place in the mix, once there is audio to play.
    private func join() {
        guard lock.withLock({ playback == nil && !closed }) else { return }
        let engine = engine
        let id = AudioSession.shared.addPlayback(
            render: { [weak self] frames, heardAt in
                guard let self else { return nil }
                engine.setOutputLatency(
                    latencyMs: UInt32(clamping: (heardAt - CaptureClock.localMicros()) / 1_000))
                var samples = engine.renderAudio(frames: UInt32(frames), heardAtMicros: heardAt)
                guard !samples.isEmpty else { return nil }
                let gain = self.isMuted ? 0 : self.volume
                if gain != 1 {
                    for index in samples.indices {
                        samples[index] *= gain
                    }
                }
                return (samples, samples.count / frames)
            },
            onStatus: { [status] error in status.publish(audioError: error) })
        let stale = lock.withLock {
            if closed { return true }
            playback = id
            return false
        }
        if stale {
            AudioSession.shared.remove(id)
        }
    }
}

/// The engine's state with the platform's errors, for any number of readers.
final class PlayerStatusHub: @unchecked Sendable {
    private static let initial = PlayerState(
        status: .waiting, videoTrack: nil, width: nil, height: nil, audioTrack: nil, error: nil)
    private let stream = ValueStream(PlayerStatusHub.initial)
    private let lock = NSLock()
    private var engine = PlayerStatusHub.initial
    private var videoError: String?
    private var audioError: String?

    func states() -> AsyncStream<PlayerState> {
        stream.values()
    }

    func publish(engine state: PlayerState) {
        update { $0.engine = state }
    }

    func publish(videoError: String?) {
        update { $0.videoError = videoError }
    }

    func publish(audioError: String?) {
        update { $0.audioError = audioError }
    }

    func finish() {
        stream.finish()
    }

    private func update(_ change: (PlayerStatusHub) -> Void) {
        lock.withLock {
            change(self)
            var state = engine
            state.error = state.error ?? videoError ?? audioError
            stream.send(state)
        }
    }
}
