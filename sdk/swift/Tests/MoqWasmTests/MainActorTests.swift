@testable import MoqWasm

/// Compile check: main actor code hands a view and a stored output to a source.
@MainActor
private final class MainActorCaller {
    let view = PlayerView(frame: .zero)
    var output: (any VideoOutput)?

    func start(_ camera: CameraSource, publisher: VideoPublisher) async throws {
        try await camera.start(publisher: publisher, output: view)
        try await camera.start(publisher: publisher, output: output)
    }
}
