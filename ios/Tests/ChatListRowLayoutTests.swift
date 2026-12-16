import SwiftUI
import XCTest
#if os(macOS)
import AppKit
@testable import IrisChatMac
#else
import UIKit
@testable import IrisChat
#endif

@MainActor
final class ChatListRowLayoutTests: XCTestCase {
    private let previews = ["", "Short preview", String(repeating: "A preview that wraps onto another line. ", count: 5), "One\nTwo\nThree", "Hello 👋 🎉", "  \n  "]

    private func height<V: View>(_ view: V, width: CGFloat, type: DynamicTypeSize, screenshot: String? = nil) throws -> CGFloat {
        let renderer = ImageRenderer(content: IrisTheme {
            view.frame(width: width).fixedSize(horizontal: false, vertical: true).dynamicTypeSize(type)
        })
        renderer.scale = 1
        let image = try XCTUnwrap(renderer.cgImage, "A chat row must render")
        if let screenshot {
#if os(macOS)
            let png = try XCTUnwrap(NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:]))
#else
            let png = try XCTUnwrap(UIImage(cgImage: image).pngData())
#endif
            let attachment = XCTAttachment(data: png, uniformTypeIdentifier: "public.png")
            attachment.name = screenshot
            attachment.lifetime = .keepAlways
            add(attachment)
        }
        return CGFloat(image.height)
    }

    func testSharedChatRowsReservePreviewSpaceAtDifferentWidthsAndTextSizes() throws {
        for width in [CGFloat(280), CGFloat(352), CGFloat(520)] {
            for type in [DynamicTypeSize.large, .accessibility2] {
                var expected: CGFloat?
                for (index, preview) in previews.enumerated() {
                    for draft in [false, true] {
                        let view = IrisChatRow(title: "Contact", preview: preview,
                            draftPreview: draft ? preview : nil, subtitle: nil,
                            timeLabel: "Now", unreadCount: draft ? 123 : 0) {}
                        let measured = try height(view, width: width, type: type,
                            screenshot: width == 352 && type == .large && !draft && index < 3 ? "chat-row-preview-\(index)" : nil)
                        expected = expected ?? measured
                        XCTAssertGreaterThan(measured, 0)
                        XCTAssertEqual(measured, try XCTUnwrap(expected), accuracy: 1,
                            "Preview/draft length moved a shared row at width \(width), text size \(type)")
                    }
                }
            }
        }
    }

    func testGroupPreviewAuthorSelectionAndPrecedence() throws {
        let state = buildLargeTestAppState(directChatCount: 1, groupChatCount: 1, messagesInCurrentChat: 0)
        var group = try XCTUnwrap(state.chatList.first { $0.kind == .group })
        group.isTyping = false
        group.draft = ""
        group.lastMessagePreview = "hi"
        group.lastMessageAuthor = "Remu"
        XCTAssertEqual(irisChatListPreviewAuthor(for: group), "Remu")

        group.lastMessageAuthor = "You"
        XCTAssertEqual(irisChatListPreviewAuthor(for: group), "You")

        group.draft = "unsent"
        XCTAssertNil(irisChatListPreviewAuthor(for: group), "Draft hides group sender prefix")

        group.draft = ""
        group.isTyping = true
        XCTAssertNil(irisChatListPreviewAuthor(for: group), "Typing hides group sender prefix")

        group.isTyping = false
        group.lastMessagePreview = "   "
        XCTAssertNil(irisChatListPreviewAuthor(for: group), "Blank preview hides group sender prefix")

        var direct = try XCTUnwrap(state.chatList.first { $0.kind == .direct })
        direct.isTyping = false
        direct.draft = ""
        direct.lastMessagePreview = "on"
        XCTAssertNil(irisChatListPreviewAuthor(for: direct), "Direct chat has no sender prefix")
    }

#if os(macOS)
    func testMacSidebarGroupAndDirectPreviewRendering() throws {
        let state = buildLargeTestAppState(directChatCount: 1, groupChatCount: 1, messagesInCurrentChat: 0)
        let client = MockRustApp(state: state)
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let manager = AppManager(rust: client, secretStore: InMemorySecretStore(),
            pendingDeviceLinkSecretStore: InMemoryPendingDeviceLinkSecretStore(),
            desktopNotifications: NoopDesktopNotificationPoster(), dataDir: directory, environment: [:])
        let groupTemplate = try XCTUnwrap(state.chatList.first { $0.kind == .group })
        let directTemplate = try XCTUnwrap(state.chatList.first { $0.kind == .direct })

        var incomingGroup = groupTemplate
        incomingGroup.displayName = "Iris testers"
        incomingGroup.isPinned = true
        incomingGroup.isTyping = false
        incomingGroup.draft = ""
        incomingGroup.unreadCount = 0
        incomingGroup.lastMessagePreview = "hi"
        incomingGroup.lastMessageAuthor = "Remu"

        var outgoingGroup = incomingGroup
        outgoingGroup.chatId = "group-outgoing"
        outgoingGroup.displayName = "Core devs"
        outgoingGroup.isPinned = false
        outgoingGroup.lastMessagePreview = "howdy"
        outgoingGroup.lastMessageAuthor = "You"

        var unreadGroup = incomingGroup
        unreadGroup.chatId = "group-unread"
        unreadGroup.displayName = "Weekend crew"
        unreadGroup.isPinned = false
        unreadGroup.unreadCount = 3
        unreadGroup.lastMessagePreview = "I'll bring the coffee"
        unreadGroup.lastMessageAuthor = "Blake"

        var systemGroup = incomingGroup
        systemGroup.chatId = "group-system"
        systemGroup.displayName = "New group"
        systemGroup.isPinned = false
        systemGroup.lastMessagePreview = "Remu was added to the group"
        systemGroup.lastMessageAuthor = nil

        var direct = directTemplate
        direct.displayName = "Remu"
        direct.isPinned = false
        direct.isTyping = false
        direct.draft = ""
        direct.unreadCount = 0
        direct.lastMessagePreview = "on"
        direct.lastMessageAuthor = nil

        let rows: [(ChatThreadSnapshot, String, Bool)] = [
            (incomingGroup, "7m", true),
            (outgoingGroup, "now", false),
            (unreadGroup, "12m", false),
            (systemGroup, "1h", false),
            (direct, "now", false),
        ]

        var expectedHeight: CGFloat?
        for (chat, timeLabel, selected) in rows {
            let row = DesktopSidebarChatRow(manager: manager, chat: chat, timeLabel: timeLabel,
                selected: selected, preferences: state.preferences)
            let measured = try height(row, width: 320, type: .large)
            expectedHeight = expectedHeight ?? measured
            XCTAssertEqual(measured, try XCTUnwrap(expectedHeight), accuracy: 1,
                "Sidebar row height must remain identical with and without group sender prefix")
        }

        if let outDir = ProcessInfo.processInfo.environment["IRIS_UI_EVIDENCE_DIR"], !outDir.isEmpty {
            for (name, scheme) in [("dark", ColorScheme.dark), ("light", ColorScheme.light)] {
                let stack = IrisTheme {
                    VStack(spacing: 4) {
                        ForEach(Array(rows.enumerated()), id: \.offset) { _, item in
                            DesktopSidebarChatRow(manager: manager, chat: item.0, timeLabel: item.1,
                                selected: item.2, preferences: state.preferences)
                        }
                    }
                    .padding(12)
                    .background(scheme == .dark ? Color(red: 0.09, green: 0.09, blue: 0.10) : Color.white)
                    .frame(width: 344)
                    .fixedSize(horizontal: false, vertical: true)
                }
                .environment(\.colorScheme, scheme)
                let renderer = ImageRenderer(content: stack)
                renderer.scale = 2
                let image = try XCTUnwrap(renderer.cgImage)
                let png = try XCTUnwrap(NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:]))
                try png.write(to: URL(fileURLWithPath: outDir).appendingPathComponent("mac-sidebar-preview-\(name).png"))
            }
        }
    }

    func testMacTypingIndicatorDoesNotOccludeLowestMessage() async throws {
        var state = buildLargeTestAppState(directChatCount: 1, groupChatCount: 0, messagesInCurrentChat: 24)
        let chatId = try XCTUnwrap(state.currentChat?.chatId)
        state.currentChat?.displayName = "Remu"
        state.currentChat?.typingIndicators = []
        if let lastIndex = state.currentChat?.messages.indices.last {
            state.currentChat?.messages[lastIndex].isOutgoing = false
            state.currentChat?.messages[lastIndex].author = "Remu"
            state.currentChat?.messages[lastIndex].body = "aika burniksessa olin tän loppuvuoden"
        }
        let lastMessageId = try XCTUnwrap(state.currentChat?.messages.last?.id)
        let rust = MockRustApp(state: state)
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let manager = AppManager(rust: rust, secretStore: InMemorySecretStore(),
            pendingDeviceLinkSecretStore: InMemoryPendingDeviceLinkSecretStore(),
            desktopNotifications: NoopDesktopNotificationPoster(), dataDir: directory, environment: [:])

        final class GeometryProbe {
            var frames: [String: CGRect] = [:]
        }
        let probe = GeometryProbe()

        let host = NSHostingView(rootView: IrisTheme {
            ChatScreen(manager: manager, chatId: chatId)
                .onPreferenceChange(ChatMessageContentFramePreferenceKey.self) { probe.frames = $0.frames }
        }.preferredColorScheme(.dark))
        host.frame = NSRect(x: 0, y: 0, width: 640, height: 520)
        let window = NSWindow(contentRect: host.frame, styleMask: [.titled], backing: .buffered, defer: false)
        window.appearance = NSAppearance(named: .darkAqua)
        window.contentView = host
        window.makeKeyAndOrderFront(nil)
        defer { window.orderOut(nil) }

        for _ in 0..<10 {
            try await Task.sleep(nanoseconds: 80_000_000)
            host.layoutSubtreeIfNeeded()
            if probe.frames[lastMessageId] != nil { break }
        }
        let lastBefore = try XCTUnwrap(probe.frames[lastMessageId], "Lowest message frame must be measured before typing")

        // Turn on the typing indicator while already at the bottom.
        state.rev += 1
        state.currentChat?.typingIndicators = [
            TypingIndicatorSnapshot(
                chatId: chatId,
                displayName: "Remu",
                expiresAtSecs: UInt64(Date().timeIntervalSince1970) + 60
            )
        ]
        rust.emit(.fullState(state))

        for _ in 0..<15 {
            try await Task.sleep(nanoseconds: 100_000_000)
            host.layoutSubtreeIfNeeded()
            if let frame = probe.frames[lastMessageId], frame.maxY < lastBefore.maxY - 25 {
                break
            }
        }

        if let outDir = ProcessInfo.processInfo.environment["IRIS_UI_EVIDENCE_DIR"], !outDir.isEmpty {
            let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
            host.cacheDisplay(in: host.bounds, to: bitmap)
            let png = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
            try png.write(to: URL(fileURLWithPath: outDir).appendingPathComponent("mac-chat-typing-indicator.png"))
        }

        let lastDuringTyping = try XCTUnwrap(probe.frames[lastMessageId], "Lowest message frame must remain measured while typing")
        XCTAssertLessThan(
            lastDuringTyping.maxY,
            lastBefore.maxY - 25,
            "Lowest message bubble must lift above the typing indicator inset (before=\(lastBefore), during=\(lastDuringTyping))"
        )

        // Clearing the typing indicator restores the bottom inset.
        state.rev += 1
        state.currentChat?.typingIndicators = []
        rust.emit(.fullState(state))

        for _ in 0..<15 {
            try await Task.sleep(nanoseconds: 100_000_000)
            host.layoutSubtreeIfNeeded()
            if let frame = probe.frames[lastMessageId], abs(frame.maxY - lastBefore.maxY) < 2 {
                break
            }
        }
        let lastAfterTyping = try XCTUnwrap(probe.frames[lastMessageId])
        XCTAssertEqual(lastAfterTyping.maxY, lastBefore.maxY, accuracy: 2,
            "Lowest message bubble should return to its normal bottom position after typing stops")
    }

    func testMacSidebarRowsReserveSpaceAcrossMessageTypingAndDraftUpdates() throws {
        let state = buildLargeTestAppState(directChatCount: 1, groupChatCount: 0, messagesInCurrentChat: 0)
        let client = MockRustApp(state: state)
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let manager = AppManager(rust: client, secretStore: InMemorySecretStore(),
            pendingDeviceLinkSecretStore: InMemoryPendingDeviceLinkSecretStore(),
            desktopNotifications: NoopDesktopNotificationPoster(), dataDir: directory, environment: [:])
        let original = try XCTUnwrap(state.chatList.first)
        for width in [CGFloat(280), CGFloat(352), CGFloat(520)] {
            for type in [DynamicTypeSize.large, .accessibility2] {
                var expected: CGFloat?
                for (index, preview) in previews.enumerated() {
                    for author in [String?.none, Optional("Remu")] {
                        for draft in [false, true] {
                            for typing in [false, true] {
                                var chat = original
                                chat.lastMessagePreview = preview
                                chat.lastMessageAuthor = author
                                chat.draft = draft ? preview : ""
                                chat.isTyping = typing
                                chat.unreadCount = draft ? 123 : 0
                                let view = DesktopSidebarChatRow(manager: manager, chat: chat, timeLabel: "Now",
                                    selected: false, preferences: state.preferences)
                                let measured = try height(view, width: width, type: type,
                                    screenshot: width == 352 && type == .large && !draft && !typing && author == nil && index < 3 ? "mac-sidebar-preview-\(index)" : nil)
                                expected = expected ?? measured
                                XCTAssertGreaterThan(measured, 0)
                                XCTAssertEqual(measured, try XCTUnwrap(expected), accuracy: 1,
                                    "Preview/author/typing/draft changed the sidebar row height at width \(width), text size \(type)")
                            }
                        }
                    }
                }
            }
        }
    }
#endif
}
