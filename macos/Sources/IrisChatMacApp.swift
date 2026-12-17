import AppKit
import SwiftUI

@main
struct IrisChatMacApp: App {
    @StateObject private var manager = AppManager()
    @AppStorage("desktopZoomLevel") private var desktopZoomLevel = 0
    @NSApplicationDelegateAdaptor(IrisChatAppDelegate.self) private var appDelegate
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.openWindow) private var openWindow
    private let startInBackground = CommandLine.arguments.contains(PlatformStartupAtLogin.backgroundLaunchArgument)

    var body: some Scene {
        WindowGroup(id: "main") {
            RootView(manager: manager)
                .modifier(IrisDesktopZoom(level: desktopZoomLevel))
                .frame(minWidth: 980, minHeight: 640)
                .modifier(MacUserActivityMonitor(manager: manager))
                .onAppear {
                    appDelegate.configure(manager: manager, startInBackground: startInBackground) {
                        openWindow(id: "main")
                    }
                    manager.updates.runStartupCheckIfNeeded()
                }
                .onOpenURL { url in
                    appDelegate.handleExternalOpen()
                    if !manager.handleShareURL(url) {
                        manager.handleChatLink(url)
                    }
                }
                .onContinueUserActivity(NSUserActivityTypeBrowsingWeb) { activity in
                    guard let url = activity.webpageURL else {
                        return
                    }
                    appDelegate.handleExternalOpen()
                    manager.handleChatLink(url)
                }
                .irisOnChange(of: scenePhase) { phase in
                    if phase == .active {
                        manager.appForegrounded()
                    }
                }
        }
        .commands { IrisDesktopZoomCommands(level: $desktopZoomLevel) }
        .defaultSize(width: 1280, height: 820)
        .windowResizability(.automatic)
    }
}

private struct MacUserActivityMonitor: ViewModifier {
    @ObservedObject var manager: AppManager
    @State private var monitor: Any?

    func body(content: Content) -> some View {
        content
            .onAppear {
                guard monitor == nil else { return }
                monitor = NSEvent.addLocalMonitorForEvents(matching: [
                    .leftMouseDown,
                    .leftMouseUp,
                    .rightMouseDown,
                    .rightMouseUp,
                    .otherMouseDown,
                    .otherMouseUp,
                    .mouseMoved,
                    .leftMouseDragged,
                    .rightMouseDragged,
                    .otherMouseDragged,
                    .scrollWheel,
                    .keyDown,
                    .keyUp,
                    .flagsChanged
                ]) { event in
                    manager.recordUserActivity()
                    return event
                }
            }
            .onDisappear {
                if let monitor {
                    NSEvent.removeMonitor(monitor)
                    self.monitor = nil
                }
            }
    }
}
