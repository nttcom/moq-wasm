import AVFoundation
import CoreMedia
import CoreVideo
import Foundation
import UIKit

/// Where upright pictures go: a camera's preview or a player's pictures. A
/// `PlayerView`, a Flutter texture or any other receiver implements this without
/// a UI framework in the protocol.
public protocol VideoOutput: AnyObject, Sendable {
    /// Receives an upright picture, on a queue of the source or player.
    func write(_ pixelBuffer: CVPixelBuffer)
}

/// Which camera to capture.
public enum CameraPosition: Equatable, Sendable {
    case front
    case back
}

/// Options of `CameraSource`.
public struct CameraSourceOptions: Equatable, Sendable {
    public var position: CameraPosition
    public var width: Int
    public var height: Int
    public var frameRate: Int

    public init(
        position: CameraPosition = .back,
        width: Int = 1280,
        height: Int = 720,
        frameRate: Int = 30
    ) {
        self.position = position
        self.width = width
        self.height = height
        self.frameRate = frameRate
    }
}

/// Captures the camera with `AVCaptureSession` and feeds a `VideoPublisher`
/// and an optional local preview `VideoOutput`. Pictures are upright as the
/// device is held. Capture restarts after interruptions, runtime errors and
/// media-services resets.
public final class CameraSource: @unchecked Sendable {
    private let options: CameraSourceOptions
    /// Orders `start`, `stop`, restarts and failures. Only it writes the
    /// fields below, under `lock` where another thread reads them.
    private let queue = DispatchQueue(label: "moq.camera")
    private let captureQueue = DispatchQueue(label: "moq.camera.output")
    private let receiver = SampleReceiver()
    private let lock = NSLock()
    private var stateValue: MediaState = .idle
    /// Raised by `stop`, so a `start` still waiting for permission gives up.
    private var stops = 0
    /// Names one run of capture, so a late failure cannot end the next one.
    private var run = 0
    /// Restarts since the last picture.
    private var restarts = 0
    private static let maximumRestarts = 3
    private var position: CameraPosition
    private var publisher: VideoPublisher?
    private var preview: VideoOutput?
    private var session: AVCaptureSession?
    private var device: AVCaptureDevice?
    private var input: AVCaptureDeviceInput?
    private var observers: [NSObjectProtocol] = []
    private var rotationCoordinator: AnyObject?
    private var rotationObservation: NSKeyValueObservation?
    private var orientationObserver: NSObjectProtocol?
    private var rotationAngle: CGFloat = 0
    /// Used only on `captureQueue`.
    private let mirror = PictureMirror()

    public var state: MediaState {
        lock.withLock { stateValue }
    }

    public init(options: CameraSourceOptions = CameraSourceOptions()) {
        self.options = options
        self.position = options.position
        receiver.camera = self
    }

    deinit {
        // No one else holds `self`, and `deinit` may run on `queue`.
        teardown()
    }

    /// Starts capturing to `publisher` and `output`; does nothing while
    /// running. Throws when the camera is missing, the permission is denied,
    /// capture cannot start or `stop` was called meanwhile.
    public func start(publisher: VideoPublisher, output: VideoOutput? = nil) async throws {
        guard options.width > 0, options.height > 0, options.frameRate > 0 else {
            throw MoqError.InvalidArgument(reason: "invalid camera source options")
        }
        let (stopsBefore, position) = lock.withLock { (stops, self.position) }
        // Before asking: without a camera there is nothing to permit.
        guard camera(at: position) != nil else {
            throw MoqError.Other(reason: "no camera is available")
        }
        guard await AVCaptureDevice.requestAccess(for: .video) else {
            throw MoqError.Other(reason: "camera permission denied")
        }
        // The prompt can stay up for long.
        try Task.checkCancellation()
        try await queue.perform { [self] in
            guard lock.withLock({ stops }) == stopsBefore else {
                throw MoqError.MediaStopped(reason: "the camera was stopped while starting")
            }
            if case .running = state {
                return
            }
            teardown()
            lock.withLock {
                self.publisher = publisher
                self.preview = output
                restarts = 0
            }
            // Before the capture runs, which reports a failure by notification.
            // The handlers wait on `queue`, so they see the state set below.
            registerObservers()
            do {
                try startCapture()
            } catch {
                teardown()
                lock.withLock { stateValue = .failed(reason: describeError(error)) }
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

    /// Switches between the front and the back camera.
    public func switchCamera() async throws {
        try await queue.perform { [self] in
            guard case .running = state, let session, let oldInput = input else {
                throw MoqError.MediaStopped(reason: "the camera is not running")
            }
            let next: CameraPosition = position == .front ? .back : .front
            guard let device = camera(at: next) else {
                throw MoqError.Other(reason: "the other camera is not available")
            }
            let newInput = try AVCaptureDeviceInput(device: device)
            session.beginConfiguration()
            defer {
                // A new connection starts at its default angle, also the old
                // input's when it is added again after a failure.
                session.outputs.first?.connection(with: .video).map(applyRotation)
                session.commitConfiguration()
            }
            session.removeInput(oldInput)
            guard session.canAddInput(newInput) else {
                session.addInput(oldInput)
                throw MoqError.Other(reason: "the camera could not be switched")
            }
            session.addInput(newInput)
            do {
                try selectFormat(device: device)
            } catch {
                // `input` must stay the one the session has.
                session.removeInput(newInput)
                session.addInput(oldInput)
                throw error
            }
            lock.withLock {
                self.position = next
                self.input = newInput
                self.device = device
            }
            startRotationTracking(device: device)
        }
    }

    private func camera(at position: CameraPosition) -> AVCaptureDevice? {
        AVCaptureDevice.default(
            .builtInWideAngleCamera, for: .video, position: position == .front ? .front : .back)
    }

    private func startCapture() throws {
        guard let device = camera(at: position) else {
            throw MoqError.Other(reason: "no camera is available")
        }
        let session = AVCaptureSession()
        session.beginConfiguration()
        do {
            let input = try AVCaptureDeviceInput(device: device)
            guard session.canAddInput(input) else {
                throw MoqError.Other(reason: "the camera input could not be added")
            }
            session.addInput(input)
            // After the input, so that adding it does not reset the format.
            try selectFormat(device: device)
            let output = AVCaptureVideoDataOutput()
            output.alwaysDiscardsLateVideoFrames = true
            // The format may be 10-bit, which the H.264 encoder refuses.
            output.videoSettings = [
                kCVPixelBufferPixelFormatTypeKey as String:
                    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            ]
            guard session.canAddOutput(output) else {
                throw MoqError.Other(reason: "the camera output could not be added")
            }
            session.addOutput(output)
            output.setSampleBufferDelegate(receiver, queue: captureQueue)
            output.connection(with: .video).map(applyRotation)
            lock.withLock {
                self.session = session
                self.device = device
                self.input = input
            }
        } catch {
            session.commitConfiguration()
            throw error
        }
        session.commitConfiguration()
        // Before the first picture, so that few are turned the wrong way.
        startRotationTracking(device: device)
        session.startRunning()
    }

    private func stopCapture() {
        let session = lock.withLock {
            run += 1
            let session = self.session
            self.session = nil
            device = nil
            input = nil
            return session
        }
        stopRotationTracking()
        for case let output as AVCaptureVideoDataOutput in session?.outputs ?? [] {
            output.setSampleBufferDelegate(nil, queue: nil)
        }
        session?.stopRunning()
    }

    /// Ends the run: capture, observers and the publisher it fed.
    private func teardown() {
        for observer in observers {
            NotificationCenter.default.removeObserver(observer)
        }
        observers = []
        stopCapture()
        lock.withLock {
            publisher = nil
            preview = nil
        }
    }

    /// Smaller is better: a format of the wanted aspect before a closer size, so
    /// that the encoder need not crop. Either orientation matches.
    static func formatScore(
        width: Int, height: Int, wantedWidth: Int, wantedHeight: Int
    ) -> (aspect: Int, distance: Int) {
        let aspect = Double(max(width, height)) / Double(max(1, min(width, height)))
        let wanted =
            Double(max(wantedWidth, wantedHeight)) / Double(max(1, min(wantedWidth, wantedHeight)))
        let distance = min(
            abs(width - wantedWidth) + abs(height - wantedHeight),
            abs(width - wantedHeight) + abs(height - wantedWidth))
        return (abs(aspect - wanted) < 0.01 ? 0 : 1, distance)
    }

    private func selectFormat(device: AVCaptureDevice) throws {
        let targetRate = Double(options.frameRate)
        var best: AVCaptureDevice.Format?
        var bestScore = (aspect: Int.max, distance: Int.max)
        for format in device.formats {
            let dimensions = CMVideoFormatDescriptionGetDimensions(format.formatDescription)
            let score = Self.formatScore(
                width: Int(dimensions.width), height: Int(dimensions.height),
                wantedWidth: options.width, wantedHeight: options.height)
            let supportsRate = format.videoSupportedFrameRateRanges.contains {
                $0.minFrameRate <= targetRate && targetRate <= $0.maxFrameRate
            }
            if supportsRate && score < bestScore {
                bestScore = score
                best = format
            }
        }
        // An unsupported frame duration raises an exception, so no fallback.
        guard let format = best else {
            throw MoqError.InvalidArgument(
                reason: "the camera has no format at \(options.frameRate) frames per second")
        }
        try device.lockForConfiguration()
        defer { device.unlockForConfiguration() }
        device.activeFormat = format
        let duration = CMTime(value: 1, timescale: CMTimeScale(options.frameRate))
        device.activeVideoMinFrameDuration = duration
        device.activeVideoMaxFrameDuration = duration
    }

    private func registerObservers() {
        observe(AVCaptureSession.interruptionEndedNotification) { camera, sender in
            if let session = camera.session, ObjectIdentifier(session) == sender,
                !session.isRunning
            {
                session.startRunning()
            }
        }
        observe(AVCaptureSession.runtimeErrorNotification) { camera, sender in
            if let session = camera.session, ObjectIdentifier(session) == sender {
                camera.restartCapture()
            }
        }
        observe(AVAudioSession.mediaServicesWereResetNotification) { camera, _ in
            camera.restartCapture()
        }
    }

    /// Runs `handle` on `queue` with the identity of the notification's sender.
    private func observe(
        _ name: Notification.Name,
        _ handle: @escaping @Sendable (CameraSource, ObjectIdentifier?) -> Void
    ) {
        observers.append(
            NotificationCenter.default.addObserver(forName: name, object: nil, queue: nil) {
                [weak self] notification in
                let sender = (notification.object as AnyObject?).map(ObjectIdentifier.init)
                self?.queue.async { [weak self] in
                    if let self, case .running = self.state {
                        handle(self, sender)
                    }
                }
            })
    }

    private func restartCapture() {
        let allowed = lock.withLock {
            restarts += 1
            return restarts <= Self.maximumRestarts
        }
        guard allowed else {
            fail(MoqError.Other(reason: "the camera keeps failing"))
            return
        }
        stopCapture()
        do {
            try startCapture()
        } catch {
            fail(error)
        }
    }

    private func fail(_ error: Error) {
        teardown()
        lock.withLock { stateValue = .failed(reason: describeError(error)) }
    }

    private func applyRotation(_ connection: AVCaptureConnection) {
        // Published pictures are never mirrored; only the preview is.
        if connection.isVideoMirroringSupported {
            connection.automaticallyAdjustsVideoMirroring = false
            connection.isVideoMirrored = false
        }
        let angle = lock.withLock { rotationAngle }
        if #available(iOS 17.0, *) {
            if connection.isVideoRotationAngleSupported(angle) {
                connection.videoRotationAngle = angle
            }
        } else if connection.isVideoOrientationSupported {
            // Before iOS 17 `angle` is 0 for portrait, then 90 per step of
            // `UIDeviceOrientation`.
            switch Int(angle) {
            case 90: connection.videoOrientation = .landscapeRight
            case 180: connection.videoOrientation = .portraitUpsideDown
            case 270: connection.videoOrientation = .landscapeLeft
            default: connection.videoOrientation = .portrait
            }
        }
    }

    private struct UncheckedSendable<Value>: @unchecked Sendable {
        let value: Value
    }

    private func startRotationTracking(device: AVCaptureDevice) {
        stopRotationTracking()
        let box = UncheckedSendable(value: device)
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated {
                // The capture may have ended or switched since this was queued.
                guard let self, self.lock.withLock({ self.device === box.value }) else { return }
                if #available(iOS 17.0, *) {
                    let coordinator = AVCaptureDevice.RotationCoordinator(
                        device: box.value, previewLayer: nil)
                    let observation = coordinator.observe(
                        \.videoRotationAngleForHorizonLevelCapture, options: [.initial, .new]
                    ) { [weak self] coordinator, _ in
                        self?.setRotationAngle(coordinator.videoRotationAngleForHorizonLevelCapture)
                    }
                    self.lock.withLock {
                        if self.device === box.value {
                            self.rotationCoordinator = coordinator
                            self.rotationObservation = observation
                        }
                    }
                } else {
                    UIDevice.current.beginGeneratingDeviceOrientationNotifications()
                    let observer = NotificationCenter.default.addObserver(
                        forName: UIDevice.orientationDidChangeNotification,
                        object: nil,
                        queue: .main
                    ) { [weak self] _ in
                        MainActor.assumeIsolated {
                            self?.updateRotationFromDeviceOrientation()
                        }
                    }
                    let kept = self.lock.withLock {
                        guard self.device === box.value else { return false }
                        self.orientationObserver = observer
                        return true
                    }
                    if kept {
                        self.updateRotationFromDeviceOrientation()
                    } else {
                        NotificationCenter.default.removeObserver(observer)
                        UIDevice.current.endGeneratingDeviceOrientationNotifications()
                    }
                }
            }
        }
    }

    private func stopRotationTracking() {
        let (observation, orientation) = lock.withLock {
            let taken = (rotationObservation, orientationObserver)
            rotationObservation = nil
            rotationCoordinator = nil
            orientationObserver = nil
            return taken
        }
        observation?.invalidate()
        if let orientation {
            NotificationCenter.default.removeObserver(orientation)
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    UIDevice.current.endGeneratingDeviceOrientationNotifications()
                }
            }
        }
    }

    @MainActor
    private func updateRotationFromDeviceOrientation() {
        switch UIDevice.current.orientation {
        case .portrait: setRotationAngle(0)
        case .landscapeLeft: setRotationAngle(90)
        case .portraitUpsideDown: setRotationAngle(180)
        case .landscapeRight: setRotationAngle(270)
        default: return
        }
    }

    private func setRotationAngle(_ angle: CGFloat) {
        lock.withLock { rotationAngle = angle }
        queue.async { [weak self] in
            guard let self else { return }
            self.session?.outputs.first?.connection(with: .video).map(self.applyRotation)
        }
    }

    fileprivate func capture(_ sampleBuffer: CMSampleBuffer) {
        let (publisher, preview, session, run, position) = lock.withLock {
            restarts = 0
            return (self.publisher, self.preview, self.session, self.run, self.position)
        }
        guard let publisher, let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else {
            return
        }
        var time = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        if let clock = session?.synchronizationClock {
            time = CMSyncConvertTime(time, from: clock, to: CMClockGetHostTimeClock())
        }
        do {
            try publisher.push(pixelBuffer, hostTime: CMClockConvertHostTimeToSystemUnits(time))
        } catch {
            queue.async { [weak self] in
                if let self, self.run == run {
                    self.fail(error)
                }
            }
        }
        if let preview {
            // The user sees themselves as in a mirror.
            let shown = position == .front ? mirror.mirrored(pixelBuffer) : nil
            preview.write(shown ?? pixelBuffer)
        }
    }
}

/// The capture output's delegate, kept out of `CameraSource`'s public API.
private final class SampleReceiver: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate,
    @unchecked Sendable
{
    /// Set once, before capture starts.
    weak var camera: CameraSource?

    func captureOutput(
        _ output: AVCaptureOutput,
        didOutput sampleBuffer: CMSampleBuffer,
        from connection: AVCaptureConnection
    ) {
        camera?.capture(sampleBuffer)
    }
}
