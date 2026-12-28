import SwiftUI

@main
struct ExampleApp: App {
    init() {
        adoptLaunchArguments()
    }

    var body: some Scene {
        WindowGroup {
            StartView()
        }
    }

    /// `-relay moqt://... -screen watch` fills the form as if typed: the values
    /// are kept and can still be edited.
    private func adoptLaunchArguments() {
        let defaults = UserDefaults.standard
        let arguments = defaults.volatileDomain(forName: UserDefaults.argumentDomain)
        defaults.removeVolatileDomain(forName: UserDefaults.argumentDomain)
        for key in FormKey.all {
            if let value = arguments[key] as? String {
                if key == FormKey.allowSelfSigned {
                    defaults.set((value as NSString).boolValue, forKey: key)
                } else {
                    defaults.set(value, forKey: key)
                }
            }
        }
    }
}
