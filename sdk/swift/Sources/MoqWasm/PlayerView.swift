import AVFoundation
import CoreMedia
import CoreVideo
import SwiftUI
import UIKit

/// How a picture of another shape fills a `PlayerView`.
public enum ScaleMode: Equatable, Sendable {
    /// The whole picture, with bars.
    case fit
    /// The whole view, with the picture cropped.
    case fill

    fileprivate var gravity: AVLayerVideoGravity {
        self == .fit ? .resizeAspect : .resizeAspectFill
    }
}

/// A view that is a `VideoOutput`: set it as a `LivePlayer`'s `output`.
public final class PlayerView: UIView, VideoOutput {
    public override class var layerClass: AnyClass {
        AVSampleBufferDisplayLayer.self
    }

    public var scaleMode: ScaleMode = .fit {
        didSet { display?.videoGravity = scaleMode.gravity }
    }

    private nonisolated let pending = PendingPicture()

    public override init(frame: CGRect) {
        super.init(frame: frame)
        setUp()
    }

    public required init?(coder: NSCoder) {
        super.init(coder: coder)
        setUp()
    }

    private var display: AVSampleBufferDisplayLayer? {
        layer as? AVSampleBufferDisplayLayer
    }

    private func setUp() {
        display?.videoGravity = scaleMode.gravity
    }

    public nonisolated func write(_ pixelBuffer: CVPixelBuffer) {
        // While the main thread is behind, only the newest picture waits.
        guard pending.put(pixelBuffer) else { return }
        DispatchQueue.main.async { [weak self] in
            MainActor.assumeIsolated {
                if let self, let newest = self.pending.take() {
                    self.show(newest)
                }
            }
        }
    }

    private func show(_ pixelBuffer: CVPixelBuffer) {
        guard let display else { return }
        var format: CMVideoFormatDescription?
        CMVideoFormatDescriptionCreateForImageBuffer(
            allocator: kCFAllocatorDefault, imageBuffer: pixelBuffer, formatDescriptionOut: &format)
        guard let format else { return }
        var timing = CMSampleTimingInfo(
            duration: .invalid, presentationTimeStamp: .zero, decodeTimeStamp: .invalid)
        var sample: CMSampleBuffer?
        CMSampleBufferCreateReadyWithImageBuffer(
            allocator: kCFAllocatorDefault, imageBuffer: pixelBuffer, formatDescription: format,
            sampleTiming: &timing, sampleBufferOut: &sample)
        guard let sample,
            let attachments = CMSampleBufferGetSampleAttachmentsArray(
                sample, createIfNecessary: true)
        else { return }
        // The player already waited for the picture's time.
        let first = unsafeBitCast(
            CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
        CFDictionarySetValue(
            first,
            Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
            Unmanaged.passUnretained(kCFBooleanTrue).toOpaque())
        // A layer fails after the app was in the background.
        if #available(iOS 17.0, *) {
            let renderer = display.sampleBufferRenderer
            if renderer.status == .failed || renderer.requiresFlushToResumeDecoding {
                renderer.flush()
            }
            renderer.enqueue(sample)
        } else {
            if display.status == .failed || display.requiresFlushToResumeDecoding {
                display.flush()
            }
            display.enqueue(sample)
        }
    }
}

/// The one picture that waits for the main thread.
final class PendingPicture: @unchecked Sendable {
    private let lock = NSLock()
    private var buffer: CVPixelBuffer?

    /// Replaces what waits; true when nothing did, so someone has to take it.
    func put(_ newest: CVPixelBuffer) -> Bool {
        nonisolated(unsafe) let newest = newest
        return lock.withLock {
            defer { buffer = newest }
            return buffer == nil
        }
    }

    func take() -> CVPixelBuffer? {
        lock.withLock {
            defer { buffer = nil }
            return buffer
        }
    }
}

/// `PlayerView` in SwiftUI: it shows what `player` plays while it is on screen.
public struct LivePlayerView: UIViewRepresentable {
    private let player: LivePlayer
    private let scaleMode: ScaleMode

    public init(player: LivePlayer, scaleMode: ScaleMode = .fit) {
        self.player = player
        self.scaleMode = scaleMode
    }

    public func makeUIView(context: Context) -> PlayerView {
        PlayerView(frame: .zero)
    }

    public func updateUIView(_ view: PlayerView, context: Context) {
        view.scaleMode = scaleMode
        context.coordinator.show(player, in: view)
    }

    public static func dismantleUIView(_ view: PlayerView, coordinator: Coordinator) {
        coordinator.leave(view)
    }

    public func makeCoordinator() -> Coordinator {
        Coordinator()
    }

    /// Remembers which player draws to the view, without keeping it.
    @MainActor
    public final class Coordinator {
        private weak var player: LivePlayer?

        func show(_ player: LivePlayer, in view: PlayerView) {
            if self.player !== player {
                leave(view)
                self.player = player
            }
            player.output = view
        }

        func leave(_ view: PlayerView) {
            if player?.output === view {
                player?.output = nil
            }
        }
    }
}
