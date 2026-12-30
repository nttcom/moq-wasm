import MoqWasm
import SwiftUI

@MainActor
final class WatchModel: SessionModel {
    @Published private(set) var participant: Participant?
    @Published private(set) var stats = ""
    @Published var paused = false {
        didSet { paused ? participant?.player.pause() : participant?.player.resume() }
    }
    /// The player's own, which headphones going away also change.
    @Published private(set) var muted = false
    /// 0 is no limit.
    @Published var maxHeight = 0 {
        didSet { participant?.player.setMaxVideoHeight(maxHeight == 0 ? nil : UInt32(maxHeight)) }
    }

    override func start(_ session: Session) async throws {
        let namespace = UserDefaults.standard.string(forKey: FormKey.namespace) ?? ""
        participant = try Participant(session: session, namespace: pathElements(namespace))
    }

    func toggleMuted() {
        participant?.player.isMuted.toggle()
    }

    func followMuted() async {
        guard let player = participant?.player else { return }
        for await value in player.mutedStates {
            muted = value
        }
    }

    override func stop() async {
        await participant?.close()
    }

    func updateStats() {
        guard let value = participant?.player.stats() else { return }
        let buffer = value.bufferMs.map { "\($0) ms" } ?? "-"
        stats = String(
            format: "buffer %@ · video %.0f kbps · audio %.0f kbps", buffer,
            value.receivedVideoKbps, value.receivedAudioKbps)
    }
}

struct WatchView: View {
    let reconnect: () -> Void
    @StateObject private var model = WatchModel()

    var body: some View {
        VStack {
            if let participant = model.participant {
                PlayerStage(participant: participant)
            } else {
                Color.black
            }
            Text(model.stats).font(.footnote.monospacedDigit())
            SessionStatusView(model: model, reconnect: reconnect)
            HStack {
                Button(model.paused ? "Play" : "Pause") { model.paused.toggle() }
                Button(model.muted ? "Unmute" : "Mute") { model.toggleMuted() }
                Picker("Quality limit", selection: $model.maxHeight) {
                    Text("Auto").tag(0)
                    ForEach([1080, 720, 480, 360], id: \.self) { height in
                        Text("\(height)p").tag(height)
                    }
                }
            }
            .buttonStyle(.bordered)
            .disabled(model.participant == nil || model.ended)
        }
        .task { await model.run() }
        // The participant appears once the session is connected.
        .task(id: model.participant?.id) { await model.followMuted() }
        .task {
            while !Task.isCancelled {
                model.updateStats()
                try? await Task.sleep(for: .seconds(1))
            }
        }
    }
}

private struct PlayerStage: View {
    @ObservedObject var participant: Participant

    var body: some View {
        LivePlayerView(player: participant.player)
            .background(.black)
        Text(participant.statusText).font(.footnote)
        if let error = participant.state?.error {
            Text(error).font(.footnote).foregroundStyle(.red)
        }
    }
}
