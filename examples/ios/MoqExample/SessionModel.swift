import MoqWasm
import SwiftUI

/// A screen's session: `run` connects, calls `start` and stays until the
/// session ends or the screen is left, which cancels it.
@MainActor
class SessionModel: ObservableObject {
    @Published private(set) var status = "Connecting"
    @Published private(set) var ended = false
    @Published private(set) var errors: [String] = []

    /// Uses the new session. Returns once everything is started.
    func start(_ session: Session) async throws {}

    /// Releases what `start` made; safe to repeat.
    func stop() async {}

    func report(_ error: Error) {
        report((error as? MoqError)?.reason ?? error.localizedDescription)
    }

    func report(_ message: String) {
        if !errors.contains(message) {
            errors.append(message)
        }
    }

    final func run() async {
        let session: Session
        do {
            session = try await connectFromForm()
        } catch {
            if !Task.isCancelled {
                report(error)
                end("Ended")
            }
            return
        }
        await withTaskCancellationHandler {
            do {
                try Task.checkCancellation()
                try await start(session)
                status = "Connected"
                switch await session.closed() {
                case .closed: end("Ended")
                case .connectionLost(_, let reason): end("Ended: \(reason)")
                case .tokenExpired: end("Ended: the token expired")
                }
            } catch {
                if !Task.isCancelled {
                    report(error)
                    end("Ended")
                }
            }
            // Again for what `start` made after the screen was left.
            await stop()
            await session.close()
        } onCancel: {
            Task {
                await self.stop()
                await session.close()
            }
        }
    }

    private func end(_ status: String) {
        self.status = status
        ended = true
    }

    private func connectFromForm() async throws -> Session {
        let defaults = UserDefaults.standard
        let token = defaults.string(forKey: FormKey.token) ?? ""
        return try await MoqWasm.connect(
            url: defaults.string(forKey: FormKey.relay) ?? "",
            options: ConnectOptions(
                token: token.isEmpty ? nil : token,
                certificateVerification: defaults.bool(forKey: FormKey.allowSelfSigned)
                    ? .disabled : .system
            ),
            tokenRefresher: nil
        )
    }
}

func pathElements(_ path: String) -> [String] {
    path.split(separator: "/").map(String.init)
}

/// The connection state, every error and, once ended, the Reconnect button.
struct SessionStatusView: View {
    @ObservedObject var model: SessionModel
    let reconnect: () -> Void

    var body: some View {
        VStack(spacing: 4) {
            Text(model.status)
            ForEach(model.errors, id: \.self) { error in
                Text(error).foregroundStyle(.red)
            }
            if model.ended {
                Button("Reconnect", action: reconnect)
                    .buttonStyle(.borderedProminent)
            }
        }
        .font(.footnote)
        .multilineTextAlignment(.center)
        .padding(.horizontal)
    }
}
