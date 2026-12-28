import MoqWasm
import SwiftUI

@MainActor
final class PublishModel: SessionModel {
    let media = LocalMedia(position: .back, mode: .media)

    override func start(_ session: Session) async throws {
        let namespace = UserDefaults.standard.string(forKey: FormKey.namespace) ?? ""
        try await media.start(
            session: session, namespace: pathElements(namespace), videoTrack: "video",
            audioTrack: "audio", report: { report($0) })
    }

    override func stop() async {
        await media.stop()
    }
}

struct PublishView: View {
    let reconnect: () -> Void
    @StateObject private var model = PublishModel()

    var body: some View {
        VStack {
            PreviewView(view: model.media.preview)
                .background(.black)
            SessionStatusView(model: model, reconnect: reconnect)
            CaptureControls(media: model.media, leave: "Stop", report: { model.report($0) })
                .disabled(model.ended)
        }
        .task { await model.run() }
        .task {
            while !Task.isCancelled {
                model.media.failures.forEach { model.report($0) }
                try? await Task.sleep(for: .seconds(1))
            }
        }
    }
}
