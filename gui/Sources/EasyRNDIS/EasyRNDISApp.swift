import AppKit
import SwiftUI

@main
struct EasyRNDISApp: App {
    @StateObject private var viewModel = RndisViewModel()

    init() {
        NSApplication.shared.setActivationPolicy(.regular)
        NSApplication.shared.activate(ignoringOtherApps: true)
    }

    var body: some Scene {
        WindowGroup("EasyRNDIS") {
            ContentView(viewModel: viewModel)
        }
        .windowToolbarStyle(.unified)
        .windowResizability(.contentMinSize)
        .defaultSize(width: 680, height: 480)
    }
}
