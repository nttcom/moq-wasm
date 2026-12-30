import CoreVideo
import Foundation

/// Decodes pictures shortly before the times the engine gives and hands them to
/// the output at those times, on a queue of its own.
///
/// Frames wait compressed, so a long buffer holds no pile of decoded pictures.
/// They are decoded in the order they were added, also those that are not shown.
final class VideoPresenter: @unchecked Sendable {
    private struct Pending {
        let captureMicros: Int64
        /// When to show it, or when to ask again while there is no clock.
        var at: Int64
        var warming: Bool
        var hidden: Bool
        /// False for work that only keeps its place among the frames.
        let isFrame: Bool
        let decode: @Sendable () -> CVPixelBuffer?
    }

    private struct Picture {
        let buffer: CVPixelBuffer
        let captureMicros: Int64
        let at: Int64
    }

    /// How long before its time a frame is decoded.
    static let decodeAheadMicros: Int64 = 100_000
    /// Frames that wait at once; beyond it the oldest is decoded and not shown.
    private static let limit = 1_200
    /// A picture captured this much before the one shown, or less, is a frame
    /// that came out of order; further back, the capture clock started again.
    private static let reorderMicros: Int64 = 1_000_000

    private let queue = DispatchQueue(label: "moq.player.video", qos: .userInteractive)
    private let videoDue: @Sendable (Int64) -> VideoDue
    private let timer: DispatchSourceTimer
    private let lock = NSLock()
    private var outputValue: VideoOutput?
    /// In decoding order; touched on `queue`.
    private var pending: [Pending] = []
    /// Decoded and waiting, by time: B-frames are decoded after a picture that
    /// is shown later. Touched on `queue`.
    private var pictures: [Picture] = []
    /// When the last shown picture was captured. Touched on `queue`.
    private var shownCaptureMicros: Int64?

    var output: VideoOutput? {
        get { lock.withLock { outputValue } }
        set { lock.withLock { outputValue = newValue } }
    }

    init(videoDue: @escaping @Sendable (Int64) -> VideoDue) {
        self.videoDue = videoDue
        timer = DispatchSource.makeTimerSource(flags: .strict, queue: queue)
        timer.setEventHandler { [weak self] in self?.present() }
        timer.activate()
    }

    deinit {
        timer.cancel()
    }

    /// Takes a frame as it arrives; `decode` runs on the presenter's queue.
    /// Returns once the queue has taken it, so that a decoder that is behind
    /// holds the caller back.
    func add(captureMicros: Int64, decode: @escaping @Sendable () -> CVPixelBuffer?) async {
        await withCheckedContinuation { (done: CheckedContinuation<Void, Never>) in
            queue.async {
                var frame = Pending(
                    captureMicros: captureMicros, at: 0, warming: false, hidden: false,
                    isFrame: true, decode: decode)
                self.ask(&frame)
                self.pending.append(frame)
                self.present()
                done.resume()
            }
        }
    }

    /// Runs `work` on the presenter's queue once the frames before it are decoded.
    func perform(_ work: @escaping @Sendable () -> Void) {
        queue.async {
            self.pending.append(
                Pending(
                    captureMicros: 0, at: .max, warming: false, hidden: true, isFrame: false,
                    decode: {
                        work()
                        return nil
                    }))
            self.present()
        }
    }

    /// Shows none of the waiting pictures; the frames are still decoded.
    func clear() {
        queue.async {
            self.pictures.removeAll()
            for index in self.pending.indices {
                self.pending[index].hidden = true
            }
        }
    }

    /// Drops the waiting frames and pictures: the next frame is a keyframe.
    func flush() {
        queue.async {
            self.pictures.removeAll()
            self.shownCaptureMicros = nil
            self.pending.removeAll { $0.isFrame }
            self.present()
        }
    }

    /// Sets the time of `frame`; a late one is decoded at once and not shown.
    private func ask(_ frame: inout Pending) {
        frame.warming = false
        switch videoDue(frame.captureMicros) {
        case .at(let localMicros):
            frame.at = localMicros
        case .warmingUp(let warmAtMicros):
            frame.at = warmAtMicros
            frame.warming = true
        case .late:
            frame.at = CaptureClock.localMicros()
            frame.hidden = true
        }
    }

    private func present() {
        repeat {
            draw()
        } while decodeNext()
        schedule()
    }

    private func draw() {
        let now = CaptureClock.localMicros()
        var due: Picture?
        // Of pictures due together only the newest is worth drawing.
        while let head = pictures.first, head.at <= now {
            pictures.removeFirst()
            // A B-frame may come after the picture it follows was shown.
            if let shown = shownCaptureMicros, head.captureMicros < shown,
                shown - head.captureMicros < Self.reorderMicros
            {
                continue
            }
            due = head
        }
        if let due {
            shownCaptureMicros = due.captureMicros
            output?.write(due.buffer)
        }
    }

    /// Decodes the oldest frame if it, or one behind it, is due soon.
    private func decodeNext() -> Bool {
        let now = CaptureClock.localMicros()
        for index in pending.indices where pending[index].warming && pending[index].at <= now {
            ask(&pending[index])
            // Still warming: the engine's time may round to now.
            if pending[index].warming && pending[index].at <= now {
                pending[index].at = now + 1_000
            }
        }
        guard let head = pending.first else { return false }
        let overflow = pending.count > Self.limit
        let isDue =
            !head.isFrame || overflow
            || pending.contains { $0.isFrame && !$0.warming && $0.at - Self.decodeAheadMicros <= now }
        guard isDue else { return false }
        pending.removeFirst()
        if let buffer = head.decode(), !head.hidden, !head.warming, !overflow {
            // The clock may have moved ahead since older pictures got their
            // times: showing them after this one would go back in time.
            pictures.removeAll { $0.captureMicros < head.captureMicros && $0.at > head.at }
            let index = pictures.firstIndex { $0.at > head.at } ?? pictures.endIndex
            pictures.insert(
                Picture(buffer: buffer, captureMicros: head.captureMicros, at: head.at), at: index)
        }
        return true
    }

    private func schedule() {
        let frames = pending.lazy.filter(\.isFrame).map {
            $0.warming ? $0.at : $0.at - Self.decodeAheadMicros
        }
        guard let next = [pictures.first?.at, frames.min()].compactMap({ $0 }).min() else { return }
        let wait = max(0, next - CaptureClock.localMicros())
        timer.schedule(deadline: .now() + .microseconds(Int(wait)), leeway: .nanoseconds(0))
    }
}
