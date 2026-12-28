import MoqWasm
import SwiftUI

/// One broadcast being played, with its player's state.
@MainActor
final class Participant: ObservableObject, Identifiable {
    let id: String
    let player: LivePlayer
    @Published private(set) var state: PlayerState?
    private var states: Task<Void, Never>?

    init(session: Session, namespace: [String]) throws {
        id = namespace.joined(separator: "/")
        player = try LivePlayer(session: session, namespace: namespace)
        let stream = player.states
        states = Task { [weak self] in
            for await state in stream {
                self?.state = state
            }
        }
    }

    var statusText: String {
        switch state?.status {
        case .playing: "Playing"
        case .ended: "Ended"
        case .waiting, nil: "Waiting"
        }
    }

    func close() async {
        states?.cancel()
        await player.close()
    }
}

struct ParticipantTile: View {
    @ObservedObject var participant: Participant
    let name: String

    var body: some View {
        LivePlayerView(player: participant.player)
            .aspectRatio(3 / 4, contentMode: .fit)
            .background(.black)
            .overlay(alignment: .bottomLeading) {
                VStack(alignment: .leading) {
                    Text("\(name) · \(participant.statusText)")
                    if let error = participant.state?.error {
                        Text(error).foregroundStyle(.red)
                    }
                }
                .font(.caption2)
                .padding(4)
                .background(.thinMaterial)
            }
    }
}
