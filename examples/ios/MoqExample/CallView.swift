import MoqWasm
import SwiftUI

/// A call in the browser meeting example's layout: each member publishes
/// `anon/<room>/<id>` and plays the others. A room with a `/` is the whole
/// prefix, for a token whose root is not `anon`.
@MainActor
final class CallModel: SessionModel {
    let media = LocalMedia(position: .front, mode: .call)
    let ownID = "ios-\(UUID().uuidString.prefix(6).lowercased())"
    @Published private(set) var participants: [Participant] = []
    private var watch: BroadcastWatch?

    override func start(_ session: Session) async throws {
        let room = pathElements(UserDefaults.standard.string(forKey: FormKey.room) ?? "")
        let prefix = room.count == 1 ? ["anon"] + room : room
        try await media.start(
            session: session, namespace: prefix + [ownID], videoTrack: "camera",
            audioTrack: "camera_audio", report: { report($0) })
        try Task.checkCancellation()
        let watch = session.watchBroadcasts(prefix: prefix)
        self.watch = watch
        Task {
            do {
                for try await event in watch.events {
                    switch event {
                    case .arrived(let broadcast):
                        join(session, broadcast.namespace(), members: prefix.count + 1)
                    case .departed(let namespace):
                        await leave(namespace.joined(separator: "/"))
                    }
                }
            } catch {
                report(error)
            }
        }
    }

    override func stop() async {
        watch?.close()
        watch = nil
        await media.stop()
        let leaving = participants
        participants = []
        for participant in leaving {
            await participant.close()
        }
    }

    /// Longer namespaces are not members (the meeting's bots).
    private func join(_ session: Session, _ namespace: [String], members: Int) {
        guard watch != nil, namespace.count == members, namespace.last != ownID,
            !participants.contains(where: { $0.id == namespace.joined(separator: "/") })
        else { return }
        do {
            participants.append(try Participant(session: session, namespace: namespace))
        } catch {
            report(error)
        }
    }

    private func leave(_ id: String) async {
        guard let index = participants.firstIndex(where: { $0.id == id }) else { return }
        await participants.remove(at: index).close()
    }
}

struct CallView: View {
    let reconnect: () -> Void
    @StateObject private var model = CallModel()

    var body: some View {
        VStack {
            ScrollView {
                LazyVGrid(columns: [GridItem(.adaptive(minimum: 150))]) {
                    PreviewView(view: model.media.preview)
                        .aspectRatio(3 / 4, contentMode: .fit)
                        .background(.black)
                        .overlay(alignment: .bottomLeading) {
                            Text("\(model.ownID) (you)")
                                .font(.caption2)
                                .padding(4)
                                .background(.thinMaterial)
                        }
                    ForEach(model.participants) { participant in
                        ParticipantTile(
                            participant: participant,
                            name: String(participant.id.split(separator: "/").last ?? ""))
                    }
                }
            }
            SessionStatusView(model: model, reconnect: reconnect)
            CaptureControls(media: model.media, leave: "Leave", report: { model.report($0) })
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
