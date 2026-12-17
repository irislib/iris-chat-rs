import AppKit
import Darwin
import Foundation
import UserNotifications

@MainActor
final class IrisChatAppDelegate: NSObject, NSApplicationDelegate {
    private let singleInstance = SingleInstanceCoordinator()
    private weak var manager: AppManager?
    private weak var primaryWindow: NSWindow?
    private var pendingUrls: [URL] = []
    private var startsHidden = false
    private var openMainWindow: (() -> Void)?
    private lazy var notificationDelegate = MacUserNotificationDelegate { [weak self] in
        self?.startsHidden = false
        self?.showMainWindow()
    }

    func applicationWillFinishLaunching(_ notification: Notification) {
        singleInstance.onOpen = { [weak self] urls in
            self?.route(urls: urls, activate: true)
        }
        if !singleInstance.claimOrNotifyCurrentLaunch() {
            NSApp.terminate(nil)
        }
        let center = NotificationCenter.default
        center.addObserver(
            self,
            selector: #selector(windowDidBecomeKey(_:)),
            name: NSWindow.didBecomeKeyNotification,
            object: nil
        )
        center.addObserver(
            self,
            selector: #selector(windowWillClose(_:)),
            name: NSWindow.willCloseNotification,
            object: nil
        )
        center.addObserver(
            self,
            selector: #selector(windowDidMiniaturize(_:)),
            name: NSWindow.didMiniaturizeNotification,
            object: nil
        )
        center.addObserver(
            self,
            selector: #selector(windowDidDeminiaturize(_:)),
            name: NSWindow.didDeminiaturizeNotification,
            object: nil
        )
        // Owning the delegate ensures banners display while the app is the
        // frontmost process. Without it macOS silently drops foreground
        // notifications and the user only sees them in Notification Center.
        UNUserNotificationCenter.current().delegate = notificationDelegate
    }

    func applicationDidBecomeActive(_ notification: Notification) {
        startsHidden = false
        if Self.hasVisibleMainWindow(in: NSApp.windows) {
            manager?.appForegrounded()
        } else {
            manager?.appBackgrounded()
        }
    }

    func applicationDidResignActive(_ notification: Notification) {
        manager?.appBackgrounded()
    }

    func applicationDidHide(_ notification: Notification) {
        manager?.appBackgrounded()
        manager?.trimMemoryForHide()
    }

    func handleSceneActiveChange(_ isActive: Bool, windows: [NSWindow]? = nil) {
        let activeWindows = windows ?? NSApp.windows
        if isActive {
            guard !startsHidden, Self.hasVisibleMainWindow(in: activeWindows) else {
                manager?.appBackgrounded()
                return
            }
            if manager?.appSceneIsActive == false {
                manager?.appForegrounded()
            }
        } else {
            manager?.appBackgrounded()
        }
    }

    static func isEligibleMainWindow(_ window: NSWindow) -> Bool {
        !(window is NSPanel)
            && window.sheetParent == nil
            && window.parent == nil
            && window.level == .normal
            && window.styleMask.contains(.titled)
            && window.styleMask.contains(.closable)
            && (window.title == "Iris Chat"
                || window.identifier?.rawValue.hasPrefix("main") == true
                || (window.canBecomeKey && window.styleMask.contains(.resizable)))
    }

    static func hasVisibleMainWindow(
        in windows: [NSWindow],
        excluding excludedWindow: NSWindow? = nil
    ) -> Bool {
        windows.contains { window in
            window !== excludedWindow
                && isEligibleMainWindow(window)
                && window.isVisible
                && !window.isMiniaturized
        }
    }

    // Redirect the yellow minimize and red close buttons to NSApp.hide only on
    // the primary app window so it folds into the existing dock icon instead of
    // spawning a second thumbnail or destroying the WindowGroup window outright.
    // Auxiliary windows, secondary WindowGroup windows, panels, and sheets keep
    // their standard close/minimize actions.
    func repurposeMiniaturizeButtonIfPrimary(_ window: NSWindow, windows: [NSWindow]? = nil) {
        guard Self.isEligibleMainWindow(window) else { return }
        let activeWindows = windows ?? NSApp.windows
        if let existing = primaryWindow, existing !== window, activeWindows.contains(existing) {
            return
        }
        primaryWindow = window
        for kind in [NSWindow.ButtonType.miniaturizeButton, .closeButton] {
            guard let button = window.standardWindowButton(kind) else { continue }
            button.target = NSApp
            button.action = #selector(NSApplication.hide(_:))
        }
    }

    @objc private func windowDidBecomeKey(_ notification: Notification) {
        guard let window = notification.object as? NSWindow else { return }
        repurposeMiniaturizeButtonIfPrimary(window)
        if Self.isEligibleMainWindow(window), !startsHidden, NSApp.isActive,
           Self.hasVisibleMainWindow(in: NSApp.windows),
           manager?.appSceneIsActive == false {
            manager?.appForegrounded()
        }
    }

    @objc private func windowWillClose(_ notification: Notification) {
        guard let window = notification.object as? NSWindow else { return }
        handleWindowWillClose(window, windows: NSApp.windows)
    }

    @objc private func windowDidMiniaturize(_ notification: Notification) {
        guard let window = notification.object as? NSWindow else { return }
        handleWindowDidMiniaturize(window, windows: NSApp.windows)
    }

    @objc private func windowDidDeminiaturize(_ notification: Notification) {
        guard let window = notification.object as? NSWindow else { return }
        handleWindowDidDeminiaturize(window, windows: NSApp.windows, appIsActive: NSApp.isActive)
    }

    func handleWindowWillClose(_ window: NSWindow, windows: [NSWindow]) {
        if primaryWindow === window {
            primaryWindow = nil
        }
        guard Self.isEligibleMainWindow(window) else { return }
        if !Self.hasVisibleMainWindow(in: windows, excluding: window) {
            manager?.appBackgrounded()
        }
    }

    func handleWindowDidMiniaturize(_ window: NSWindow, windows: [NSWindow]) {
        guard Self.isEligibleMainWindow(window) else { return }
        if !Self.hasVisibleMainWindow(in: windows, excluding: window) {
            manager?.appBackgrounded()
        }
    }

    func handleWindowDidDeminiaturize(_ window: NSWindow, windows: [NSWindow], appIsActive: Bool) {
        guard Self.isEligibleMainWindow(window) else { return }
        if appIsActive && !startsHidden && Self.hasVisibleMainWindow(in: windows) {
            manager?.appForegrounded()
        }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        startsHidden = false
        if mainWindow() == nil {
            // The window has actually been destroyed (Cmd+W, or some path
            // we haven't redirected to hide). Letting AppKit run its default
            // reopen behavior nudges SwiftUI's WindowGroup into recreating a
            // fresh window from the group; trying to show NSApp.windows.first
            // here would be a no-op.
            return true
        }
        showMainWindow()
        return false
    }

    func applicationWillTerminate(_ notification: Notification) {
        NotificationCenter.default.removeObserver(self)
        singleInstance.release()
    }

    func configure(manager: AppManager, startInBackground: Bool, openMainWindow: @escaping () -> Void) {
        if self.manager == nil {
            startsHidden = startInBackground
                && !Self.launchArgumentsContainDeepLink
                && !notificationDelegate.hasPendingTap
                && pendingUrls.isEmpty
        }
        self.manager = manager
        self.openMainWindow = openMainWindow
        route(urls: pendingUrls, activate: !startsHidden)
        pendingUrls.removeAll()
        notificationDelegate.configure { [weak manager] chatID, accountID in
            manager?.handleNotificationTap(chatID: chatID, accountID: accountID)
        }
        if startsHidden {
            manager.appBackgrounded()
            hideMainWindowSoon()
        }
    }

    func handleExternalOpen() {
        startsHidden = false
        showMainWindow()
    }

    private func route(urls: [URL], activate: Bool) {
        if activate {
            startsHidden = false
        }
        guard !urls.isEmpty else {
            if activate {
                showMainWindow()
            }
            return
        }
        guard let manager else {
            pendingUrls.append(contentsOf: urls)
            return
        }
        for url in urls {
            if !manager.handleShareURL(url) {
                manager.handleChatLink(url)
            }
        }
        if activate {
            showMainWindow()
        }
    }

    private func showMainWindow() {
        startsHidden = false
        NSApp.unhide(nil)
        NSApp.activate(ignoringOtherApps: true)
        if let window = mainWindow() {
            if window.isMiniaturized {
                window.deminiaturize(nil)
            }
            window.makeKeyAndOrderFront(nil)
            if manager?.appSceneIsActive == false {
                manager?.appForegrounded()
            }
        } else {
            openMainWindow?()
        }
    }

    private func hideMainWindowSoon() {
        DispatchQueue.main.async { [weak self] in
            guard let self, self.startsHidden, let window = self.mainWindow() else { return }
            window.orderOut(nil)
        }
    }

    private func mainWindow() -> NSWindow? {
        if let primaryWindow, NSApp.windows.contains(primaryWindow), Self.isEligibleMainWindow(primaryWindow) {
            return primaryWindow
        }
        let candidates = NSApp.windows.filter(Self.isEligibleMainWindow)
        return candidates.first(where: { $0.title == "Iris Chat" })
            ?? candidates.first(where: { $0.canBecomeKey && $0.styleMask.contains(.resizable) })
            ?? candidates.first(where: { $0.canBecomeKey })
    }

    private static var launchArgumentsContainDeepLink: Bool {
        CommandLine.arguments.contains { $0.starts(with: "irischat://") }
    }
}

final class SingleInstanceCoordinator: NSObject {
    private let isolatedRunID = ProcessInfo.processInfo.environment["IRIS_UI_TEST_RUN_ID"]?
        .trimmingCharacters(in: .whitespacesAndNewlines)
    private lazy var notificationName = Notification.Name(
        isolatedRunID.flatMap { $0.isEmpty ? nil : "fi.siriusbusiness.irischat.macos.open.\(Self.lockSuffix($0))" }
            ?? "fi.siriusbusiness.irischat.macos.open"
    )
    private var lockFds: [Int32] = []
    var onOpen: (([URL]) -> Void)?

    func claimOrNotifyCurrentLaunch() -> Bool {
        var acquiredFds: [Int32] = []
        for lockPath in Self.lockFilePaths(isolatedRunID: isolatedRunID) {
            let fd = open(lockPath, O_CREAT | O_RDWR | O_NOFOLLOW, S_IRUSR | S_IWUSR)
            guard fd >= 0 else {
                continue
            }
            var st = stat()
            guard fstat(fd, &st) == 0,
                  (st.st_mode & S_IFMT) == S_IFREG,
                  st.st_uid == getuid() else {
                close(fd)
                continue
            }
            if flock(fd, LOCK_EX | LOCK_NB) == 0 {
                acquiredFds.append(fd)
                continue
            }

            close(fd)
            Self.release(fds: acquiredFds)
            notifyCurrentLaunch()
            return false
        }

        if acquiredFds.isEmpty && isolatedRunID?.isEmpty != false {
            if Self.activateRunningCopy() {
                notifyCurrentLaunch()
                return false
            }
        }

        lockFds = acquiredFds
        DistributedNotificationCenter.default().addObserver(
            self,
            selector: #selector(receiveOpenNotification(_:)),
            name: notificationName,
            object: nil
        )
        return true
    }

    func release() {
        DistributedNotificationCenter.default().removeObserver(self)
        Self.release(fds: lockFds)
        lockFds = []
    }

    @objc private func receiveOpenNotification(_ notification: Notification) {
        let urls = (notification.userInfo?["urls"] as? [String] ?? [])
            .compactMap(URL.init(string:))
        onOpen?(urls)
    }

    private func notifyCurrentLaunch() {
        DistributedNotificationCenter.default().postNotificationName(
            notificationName,
            object: nil,
            userInfo: ["urls": Self.startupUrls().map(\.absoluteString)],
            deliverImmediately: true
        )
    }

    private static func lockFilePaths(isolatedRunID: String?) -> [String] {
        if let isolatedRunID, !isolatedRunID.isEmpty {
            let suffix = lockSuffix(isolatedRunID)
            let dir = FileManager.default.temporaryDirectory
            return [dir.appendingPathComponent("fi.siriusbusiness.irischat.gui.\(suffix).lock").path]
        }
        var paths: [String] = []
        if let appSupport = FileManager.default
            .urls(for: .applicationSupportDirectory, in: .userDomainMask)
            .first {
            // Keep the single-instance lock outside `iris-chat/` so logout's
            // data directory wipe cannot unlink the live flock inode.
            try? FileManager.default.createDirectory(
                at: appSupport,
                withIntermediateDirectories: true
            )
            paths.append(appSupport.appendingPathComponent("fi.siriusbusiness.irischat.lock").path)
        }
        if paths.isEmpty {
            paths.append(
                FileManager.default.temporaryDirectory
                    .appendingPathComponent("fi.siriusbusiness.irischat.gui.lock").path
            )
        }
        return paths
    }

    private static func lockSuffix(_ value: String) -> String {
        String(value.unicodeScalars.map { scalar in
            CharacterSet.alphanumerics.contains(scalar) ? Character(String(scalar)) : "-"
        }.prefix(80))
    }

    private static func release(fds: [Int32]) {
        for fd in fds {
            flock(fd, LOCK_UN)
            close(fd)
        }
    }

    private static func activateRunningCopy() -> Bool {
        let currentPid = getpid()
        guard let app = NSWorkspace.shared.runningApplications.first(where: { app in
            app.processIdentifier != currentPid
                && app.activationPolicy == .regular
                && app.bundleIdentifier == "fi.siriusbusiness.irischat"
        }) else {
            return false
        }
        app.activate(options: [.activateAllWindows])
        return true
    }

    private static func startupUrls() -> [URL] {
        CommandLine.arguments.compactMap { argument in
            guard argument.starts(with: "irischat://") else {
                return nil
            }
            return URL(string: argument)
        }
    }
}
