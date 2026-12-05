import SwiftUI

@main
struct FeniceApp: App {
    @State private var installer = PhoenixInstaller()

    var body: some Scene {
        Window("Fenice", id: "main") {
            ContentView(installer: installer)
                .task { installer.checkForUpdates() }
        }
        .windowResizability(.contentSize)
        .commands {
            CommandGroup(after: .appInfo) {
                Button("Check for Updates…") { installer.checkForUpdates() }
                    .keyboardShortcut("r")
                    .disabled(installer.isBusy)
            }
        }
    }
}
