import Foundation
import ImageIO
import SwiftUI
import UniformTypeIdentifiers
import XCTest
#if os(macOS)
import AppKit
@testable import IrisChatMac
#else
@testable import IrisChat
#endif

final class AppleUiAndShareFixesTests: XCTestCase {
#if canImport(PhotosUI)
    func testPickedMediaExtensionAndDiskPreparationAvoidVideoMislabeling() throws {
        XCTAssertEqual(
            irisPickedMediaExtension(
                transferredURL: URL(fileURLWithPath: "/tmp/clip.MOV"),
                supportedContentTypes: [.movie, .item]
            ),
            "mov"
        )
        XCTAssertEqual(
            irisPickedMediaExtension(
                transferredURL: URL(fileURLWithPath: "/tmp/no-extension"),
                supportedContentTypes: [.movie, .mpeg4Movie]
            ),
            "mp4"
        )
        XCTAssertEqual(
            irisPickedMediaExtension(
                transferredURL: nil,
                supportedContentTypes: [.movie]
            ),
            "mov"
        )

        let fm = FileManager.default
        let sourceDir = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try fm.createDirectory(at: sourceDir, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: sourceDir) }

        let videoSource = sourceDir.appendingPathComponent("sample.mov")
        let videoBytes = Data("ftypqt  video payload".utf8)
        try videoBytes.write(to: videoSource)

        let prepared = try XCTUnwrap(
            irisPreparePickedMediaFile(
                at: videoSource,
                supportedContentTypes: [.movie, .item],
                directoryName: "iris-photo-picks",
                fileManager: fm
            )
        )
        defer { try? fm.removeItem(at: prepared) }

        XCTAssertEqual(prepared.pathExtension, "mov")
        XCTAssertEqual(try Data(contentsOf: prepared), videoBytes)
        XCTAssertFalse(fm.fileExists(atPath: videoSource.path))
    }
#endif

    @MainActor
    func testTempImageWritesUnderViewerDirectoryAndCleansUp() async throws {
        let url = try XCTUnwrap(writeTempImage(data: Data([0xFF, 0xD8, 0xFF, 0xD9]), filename: "photo.jpg"))
        XCTAssertTrue(url.path.contains("/\(irisImageViewerTempDirectoryName)/"))
        XCTAssertTrue(FileManager.default.fileExists(atPath: url.path))

        let parentDir = url.deletingLastPathComponent()
        cleanupTempImage(at: url)
        let removed = await waitUntil { !FileManager.default.fileExists(atPath: parentDir.path) }
        XCTAssertTrue(removed)
    }

    func testWriteSharedPhotoDownscalesWhenCappedForShareExtension() throws {
        let context = try XCTUnwrap(CGContext(
            data: nil, width: 128, height: 64, bitsPerComponent: 8, bytesPerRow: 512,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
        ))
        context.setFillColor(CGColor(red: 0.2, green: 0.6, blue: 0.9, alpha: 1))
        context.fill(CGRect(x: 0, y: 0, width: 128, height: 64))
        let cgImage = try XCTUnwrap(context.makeImage())
        let heicData = NSMutableData()
        let heicDest = try XCTUnwrap(CGImageDestinationCreateWithData(heicData, UTType.heic.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(heicDest, cgImage, [
            kCGImagePropertyOrientation: 6,
            kCGImagePropertyGPSDictionary: [kCGImagePropertyGPSLatitude: 60.1699],
        ] as CFDictionary)
        XCTAssertTrue(CGImageDestinationFinalize(heicDest))

        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }

        let sourceURL = dir.appendingPathComponent("48mp.heic")
        try (heicData as Data).write(to: sourceURL)
        let source = try XCTUnwrap(irisSharedPhotoForConversion(at: sourceURL, filename: "48mp.heic"))

        let destURL = dir.appendingPathComponent("48mp.jpg")
        try irisWriteSharedPhoto(source, to: destURL, maxPixelDimension: 32)

        let outSource = try XCTUnwrap(CGImageSourceCreateWithURL(destURL as CFURL, nil))
        let props = try XCTUnwrap(CGImageSourceCopyPropertiesAtIndex(outSource, 0, nil) as? [CFString: Any])
        XCTAssertEqual(props[kCGImagePropertyPixelWidth] as? Int, 32)
        XCTAssertEqual(props[kCGImagePropertyPixelHeight] as? Int, 16)
        XCTAssertEqual(props[kCGImagePropertyOrientation] as? Int, 6)
        XCTAssertNil(props[kCGImagePropertyGPSDictionary])
    }

    func testGroupDetailsDraftSyncSeedsPreservesEditsAndAllowsClearingAbout() {
        var draft = GroupDetailsDraftState()
        draft.sync(groupId: "g1", name: "Crew", about: "Hiking trip")
        XCTAssertEqual(draft.name, "Crew")
        XCTAssertEqual(draft.about, "Hiking trip")

        // Clearing description must stay empty instead of snapping back.
        draft.about = ""
        draft.sync(groupId: "g1", name: "Crew", about: "Hiking trip")
        XCTAssertEqual(draft.about, "")

        // Unrelated revision or remote name edit must not clobber local about edit.
        draft.sync(groupId: "g1", name: "Alpine Crew", about: "Hiking trip")
        XCTAssertEqual(draft.name, "Alpine Crew")
        XCTAssertEqual(draft.about, "")

        // Switching to a different group resets both fields.
        draft.sync(groupId: "g2", name: "Family", about: nil)
        XCTAssertEqual(draft.name, "Family")
        XCTAssertEqual(draft.about, "")
    }

    func testQrScanGateResumesAfterRejectedCodeWithPerCodeCooldown() {
        var gate = IrisQrScanGate(rejectionCooldown: 1.5)
        let t0 = Date(timeIntervalSince1970: 1000)
        var attempts: [String] = []

        XCTAssertFalse(gate.receive("https://invalid.example", now: t0) { code in
            attempts.append(code)
            return false
        })
        XCTAssertFalse(gate.hasAcceptedCode)

        // Same invalid code within cooldown is suppressed.
        XCTAssertFalse(gate.receive("https://invalid.example", now: t0.addingTimeInterval(0.5)) { code in
            attempts.append(code)
            return false
        })
        XCTAssertEqual(attempts, ["https://invalid.example"])

        // Different valid code is accepted immediately without waiting for cooldown.
        XCTAssertTrue(gate.receive("npub1valid", now: t0.addingTimeInterval(0.6)) { code in
            attempts.append(code)
            return true
        })
        XCTAssertTrue(gate.hasAcceptedCode)
        XCTAssertEqual(attempts, ["https://invalid.example", "npub1valid"])

        // Further codes after acceptance are ignored until reset.
        XCTAssertFalse(gate.receive("npub1another", now: t0.addingTimeInterval(5.0)) { code in
            attempts.append(code)
            return true
        })
        XCTAssertEqual(attempts, ["https://invalid.example", "npub1valid"])
    }

#if os(iOS)
    func testChatListPaletteFingerprintChangesBetweenLightAndDark() {
        let light = chatListPaletteFingerprint(colorScheme: .light, palette: .light)
        let dark = chatListPaletteFingerprint(colorScheme: .dark, palette: .dark)
        let lightPresented = chatListPaletteFingerprint(colorScheme: .light, palette: .lightPresented)
        XCTAssertNotEqual(light, dark)
        XCTAssertNotEqual(light, lightPresented)
        XCTAssertEqual(light, chatListPaletteFingerprint(colorScheme: .light, palette: .light))
    }
#endif

#if os(macOS)
    @MainActor
    func testMacAppLifecycleTracksWindowVisibilityAndOnlyRepurposesPrimaryWindow() {
        _ = NSApplication.shared
        let dataDir = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        defer { try? FileManager.default.removeItem(at: dataDir) }
        let rust = MockRustApp(state: makeAppState(rev: 1))
        let manager = AppManager(
            rust: rust,
            secretStore: InMemorySecretStore(),
            pendingDeviceLinkSecretStore: InMemoryPendingDeviceLinkSecretStore(),
            desktopNotifications: NoopDesktopNotificationPoster(),
            dataDir: dataDir,
            environment: [:]
        )
        let delegate = IrisChatAppDelegate()
        delegate.configure(manager: manager, startInBackground: false, openMainWindow: {})

        let primary = NSWindow(
            contentRect: NSRect(x: -2000, y: -2000, width: 640, height: 480),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        primary.title = "Iris Chat"
        primary.isReleasedWhenClosed = false
        let secondary = NSWindow(
            contentRect: NSRect(x: -2000, y: -2000, width: 640, height: 480),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        secondary.title = "Iris Chat"
        secondary.isReleasedWhenClosed = false
        let panel = NSPanel(
            contentRect: NSRect(x: -2000, y: -2000, width: 300, height: 200),
            styleMask: [.titled, .closable, .miniaturizable],
            backing: .buffered,
            defer: false
        )
        panel.isReleasedWhenClosed = false
        defer {
            primary.close()
            secondary.close()
            panel.close()
        }

        let secondaryOriginalCloseAction = secondary.standardWindowButton(.closeButton)?.action
        let panelOriginalCloseAction = panel.standardWindowButton(.closeButton)?.action

        delegate.repurposeMiniaturizeButtonIfPrimary(primary, windows: [primary, secondary, panel])
        delegate.repurposeMiniaturizeButtonIfPrimary(secondary, windows: [primary, secondary, panel])
        delegate.repurposeMiniaturizeButtonIfPrimary(panel, windows: [primary, secondary, panel])

        XCTAssertEqual(primary.standardWindowButton(.closeButton)?.action, #selector(NSApplication.hide(_:)))
        XCTAssertEqual(primary.standardWindowButton(.miniaturizeButton)?.action, #selector(NSApplication.hide(_:)))
        XCTAssertEqual(secondary.standardWindowButton(.closeButton)?.action, secondaryOriginalCloseAction)
        XCTAssertEqual(panel.standardWindowButton(.closeButton)?.action, panelOriginalCloseAction)

        // Closing or miniaturizing the only visible main window backgrounds the manager.
        primary.orderBack(nil)
        XCTAssertTrue(manager.appSceneIsActive)
        delegate.handleWindowDidMiniaturize(primary, windows: [primary])
        XCTAssertFalse(manager.appSceneIsActive)

        delegate.handleWindowDidDeminiaturize(primary, windows: [primary], appIsActive: true)
        XCTAssertTrue(manager.appSceneIsActive)

        delegate.handleWindowWillClose(primary, windows: [primary])
        XCTAssertFalse(manager.appSceneIsActive)

        delegate.handleSceneActiveChange(true, windows: [primary])
        XCTAssertTrue(manager.appSceneIsActive)
        delegate.handleSceneActiveChange(false, windows: [primary])
        XCTAssertFalse(manager.appSceneIsActive)
    }
#endif
}
