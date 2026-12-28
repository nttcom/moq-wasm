import SwiftUI

enum FormKey {
    static let relay = "relay"
    static let namespace = "namespace"
    static let room = "room"
    static let token = "token"
    static let allowSelfSigned = "allowSelfSigned"
    static let screen = "screen"
    static let all = [relay, namespace, room, token, allowSelfSigned, screen]
}

enum Screen: String {
    case watch, publish, call
}

struct StartView: View {
    @AppStorage(FormKey.relay) private var relay = ""
    @AppStorage(FormKey.namespace) private var namespace = "anon/live"
    @AppStorage(FormKey.room) private var room = "lobby"
    @AppStorage(FormKey.token) private var token = ""
    @AppStorage(FormKey.allowSelfSigned) private var allowSelfSigned = false
    @State private var path: [Screen] = []

    var body: some View {
        NavigationStack(path: $path) {
            Form {
                Section("Relay URL") {
                    field("moqt://host:4433", text: $relay)
                        .keyboardType(.URL)
                    SecureField("Token (optional)", text: $token)
                    Toggle("Allow self-signed certificate", isOn: $allowSelfSigned)
                }
                Section("Namespace") {
                    field("anon/live", text: $namespace)
                    NavigationLink("Watch", value: Screen.watch)
                    NavigationLink("Publish", value: Screen.publish)
                }
                Section("Room") {
                    field("lobby", text: $room)
                    NavigationLink("Call", value: Screen.call)
                }
            }
            .navigationTitle("MoQ")
            .navigationDestination(for: Screen.self) { screen in
                Reconnectable { reconnect in
                    switch screen {
                    case .watch: WatchView(reconnect: reconnect)
                    case .publish: PublishView(reconnect: reconnect)
                    case .call: CallView(reconnect: reconnect)
                    }
                }
                .navigationTitle(screen.rawValue.capitalized)
                .navigationBarTitleDisplayMode(.inline)
            }
        }
        .onAppear {
            // A launch argument opens its screen once.
            let defaults = UserDefaults.standard
            if let screen = defaults.string(forKey: FormKey.screen).flatMap(Screen.init) {
                defaults.removeObject(forKey: FormKey.screen)
                path = [screen]
            }
        }
    }

    private func field(_ prompt: String, text: Binding<String>) -> some View {
        TextField(prompt, text: text)
            .textInputAutocapitalization(.never)
            .autocorrectionDisabled()
    }
}

/// Reconnecting rebuilds the screen, so nothing of the ended session is left.
private struct Reconnectable<Content: View>: View {
    @ViewBuilder let content: (@escaping () -> Void) -> Content
    @State private var attempt = 0

    var body: some View {
        content { attempt += 1 }
            .id(attempt)
    }
}
