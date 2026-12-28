import MoqWasm
import SwiftUI

/// The phone's camera and microphone, published as one broadcast.
@MainActor
final class LocalMedia {
    let preview: PlayerView
    let camera: CameraSource
    let microphone: MicrophoneSource
    private var broadcast: LocalBroadcast?
    /// A publisher encodes until it is released.
    private var publishers: (VideoPublisher, AudioPublisher)?

    init(position: CameraPosition, mode: AudioMode) {
        preview = PlayerView(frame: .zero)
        camera = CameraSource(options: CameraSourceOptions(position: position))
        microphone = MicrophoneSource(options: MicrophoneSourceOptions(mode: mode))
    }

    /// Throws when publishing is not possible at all. A camera or microphone
    /// that does not start is reported and the other one goes on.
    func start(
        session: Session, namespace: [String], videoTrack: String, audioTrack: String,
        report: (Error) -> Void
    ) async throws {
        let broadcast = try await session.createBroadcast(namespace: namespace, keys: nil).announce()
        self.broadcast = broadcast
        try Task.checkCancellation()
        let source = try broadcast.addMediaSource(
            options: MediaSourceOptions(
                video: videoTrack, audio: audioTrack, label: "camera",
                videoBitrate: 1_500_000, videoFramerate: 30, onDemand: true,
                audioDelivery: .subgroup))
        let publishers = (try VideoPublisher(source: source), try AudioPublisher(source: source))
        self.publishers = publishers
        do {
            try await camera.start(publisher: publishers.0, output: preview)
        } catch {
            report(error)
        }
        try Task.checkCancellation()
        do {
            try await microphone.start(publisher: publishers.1)
        } catch {
            report(error)
        }
    }

    /// Failures of the capture or the encoders after they started.
    var failures: [String] {
        [camera.state, microphone.state, publishers?.0.state, publishers?.1.state]
            .compactMap { state in
                if case .failed(let reason) = state { reason } else { nil }
            }
    }

    func stop() async {
        await camera.stop()
        await microphone.stop()
        publishers = nil
        let broadcast = broadcast
        self.broadcast = nil
        try? await broadcast?.close()
    }
}

struct PreviewView: UIViewRepresentable {
    let view: PlayerView

    func makeUIView(context: Context) -> PlayerView { view }

    func updateUIView(_ view: PlayerView, context: Context) {}
}

/// Mute, camera switch and the button that leaves the screen.
struct CaptureControls: View {
    let media: LocalMedia
    let leave: String
    let report: (Error) -> Void
    @State private var muted = false
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        HStack {
            Button(muted ? "Unmute mic" : "Mute mic") {
                muted.toggle()
                media.microphone.isMuted = muted
            }
            Button("Switch camera") {
                Task {
                    do {
                        try await media.camera.switchCamera()
                    } catch {
                        report(error)
                    }
                }
            }
            Button(leave, role: .destructive) { dismiss() }
        }
        .buttonStyle(.bordered)
    }
}
