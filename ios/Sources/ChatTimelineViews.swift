import Foundation
import ImageIO
import SwiftUI
#if os(iOS)
import UIKit
#elseif os(macOS)
import AppKit
#endif

struct MessageReactorsSelection: Identifiable {
    let messageId: String
    var id: String { messageId }
}

struct MessageInfoSelection: Identifiable {
    let chatId: String
    let messageId: String
    let snapshot: ChatMessageSnapshot

    var id: String {
        "\(chatId):\(messageId)"
    }
}

enum SignalConversationLayout {
    static let bubbleWideCornerRadius: CGFloat = 18
    static let bubbleSharpCornerRadius: CGFloat = 4
    static let messageStackSpacing: CGFloat = 8
    static let defaultMessageSpacing: CGFloat = 12
    static let compactMessageSpacing: CGFloat = 2
    static let systemMessageSpacing: CGFloat = 20
    static let groupMessageAvatarSize: CGFloat = 28
    static let messageDirectionSpacing: CGFloat = 12
    static let textInsetHorizontal: CGFloat = 12
    static let textInsetVertical: CGFloat = 7
    static let contentGutter: CGFloat = 16
    static let contentTopMargin: CGFloat = 24
    static let contentBottomMargin: CGFloat = 8
    static let daySeparatorTopPadding: CGFloat = 12
    static let daySeparatorBottomPadding: CGFloat = 8
    static let daySeparatorMinimumHeight: CGFloat = 22
    static let stickyDateHeaderTopSpacing: CGFloat = 12
    static let stickyDateHeaderMinimumSpacing: CGFloat = 5
    static let reactionPillHeight: CGFloat = 24
    static let reactionPillOverlap: CGFloat = 7
    static let reactionPillHorizontalInset: CGFloat = 6
    static let reactionPillProtrusion: CGFloat = reactionPillHeight - reactionPillOverlap
    static let messageActionDockSpacing: CGFloat = 8
}

func irisGroupSenderNameColorHex(for senderKey: String, isDarkMode: Bool) -> UInt32 {
    let values = isDarkMode
        ? irisGroupSenderNameDarkColorHexes
        : irisGroupSenderNameLightColorHexes
    let normalized = senderKey
        .trimmingCharacters(in: .whitespacesAndNewlines)
        .lowercased()
    guard !normalized.isEmpty else {
        return values[0]
    }

    var hash: UInt64 = 0xcbf29ce484222325
    for byte in normalized.utf8 {
        hash ^= UInt64(byte)
        hash = hash &* 0x100000001b3
    }
    return values[Int(hash % UInt64(values.count))]
}

func irisGroupSenderNameColor(for senderKey: String, isDarkMode: Bool) -> Color {
    irisColor(hex: irisGroupSenderNameColorHex(for: senderKey, isDarkMode: isDarkMode))
}

func irisColor(hex: UInt32) -> Color {
    Color(
        red: Double((hex >> 16) & 0xff) / 255.0,
        green: Double((hex >> 8) & 0xff) / 255.0,
        blue: Double(hex & 0xff) / 255.0
    )
}

// Signal-iOS GroupNameColors, trimmed to avoid reusing the Iris brand
// purple for sender labels. We still keep Signal's high-contrast spread
// across blues, greens, teals, reds, oranges, yellows, and slate.
let irisGroupSenderNameLightColorHexes: [UInt32] = [
    0x006DA3, 0x067906, 0xC13215, 0x5B6976, 0x2E51FF,
    0x007575, 0x9C5711, 0x3D7406, 0xD00B0B, 0x007A3D,
    0x866118, 0x067953, 0x4B7000, 0xB34209, 0x06792D,
    0x6B6B24, 0xD00B2C, 0x2D7906, 0x32763E, 0x2662D9,
    0x76681E, 0x067462, 0x5E6E0C, 0x077288, 0x2D761E,
]

let irisGroupSenderNameDarkColorHexes: [UInt32] = [
    0x00A7FA, 0x0AB80A, 0xFF6F52, 0x8BA1B6, 0x8599FF,
    0x00B2B2, 0xD5920B, 0x5EB309, 0xFF7070, 0x00B85C,
    0xD68F00, 0x00B87A, 0x74AD00, 0xF57A3D, 0x0AB844,
    0xA4A437, 0xF77389, 0x42B309, 0x4BAF5C, 0x7DA1E8,
    0xB89B0A, 0x09B397, 0x8FAA09, 0x00AED1, 0x43B42D,
]

enum ChatTimelineCoordinateSpace {
    static let name = "chatTimelineCoordinateSpace"
    static let contentName = "chatTimelineContentCoordinateSpace"
}

enum ChatTimelineAnchor {
    static let top = "chatTimelineTop"
    static let bottom = "chatTimelineBottom"
}

struct ChatJumpToBottomButton: View {
    @Environment(\.irisPalette) private var palette
    let action: () -> Void

    var body: some View {
#if os(iOS)
        label
            .accessibilityHidden(true)
            .overlay {
                TouchDownControl(
                    accessibilityIdentifier: "chatJumpToBottom",
                    accessibilityLabel: "Jump to latest",
                    action: action
                )
            }
#else
        Button(action: action) {
            label
        }
        .buttonStyle(.irisPlain)
        .accessibilityIdentifier("chatJumpToBottom")
#endif
    }

    private var label: some View {
        Image(systemName: "chevron.down")
            .font(.system(size: 17, weight: .bold))
            .foregroundStyle(palette.textPrimary)
            .frame(width: 44, height: 44)
            .irisGlassSurface(in: Circle())
            .overlay(
                Circle()
                    .strokeBorder(
                        palette.border.opacity(0.42),
                        lineWidth: 0.5
                    )
            )
            .frame(width: 60, height: 60)
            .contentShape(Rectangle())
    }
}

struct ActiveMessageBubbleSwipe {
    let messageId: String
    var offset: CGFloat
    var hasFedHaptic: Bool
}

enum ChatMessageBubbleSwipeMetrics {
    static let threshold: CGFloat = 60
    static let maxOffset: CGFloat = 90
    static let activationDistance: CGFloat = 12
}

final class ChatTimelineInteractionCoordinator: ObservableObject {
#if os(iOS)
    weak var scrollView: UIScrollView?
    var pendingViewportResize: (height: CGFloat, offset: CGFloat)?
    var viewportHeight: CGFloat = 0
    var keyboardViewportAnchor: ChatKeyboardViewportAnchor?
    var appliedViewportLayout: ChatTimelineViewportLayout?
    var historyViewportAnchor: ChatTimelineHistoryAnchor?
    var historyLayoutScheduled = false
    var historyPanState = ChatTimelineHistoryPanState()
    var historyDiagnostics = ChatTimelineHistoryDiagnostics.configured(
        environment: ProcessInfo.processInfo.environment)
    var latestPage = ChatTimelinePageFrames()
#endif
    var messageContentFrames: [String: CGRect] = [:]
    var audioControlFrames: [CGRect] = []
    var bubblePanRejected = false

    func stopScrolling() {
#if os(iOS)
        historyViewportAnchor = nil
        guard let scrollView else { return }
        scrollView.layer.removeAllAnimations()
        scrollView.setContentOffset(scrollView.contentOffset, animated: false)
#endif
    }

    func messageContentId(at location: CGPoint) -> String? {
        messageContentFrames
            .filter { _, frame in frame.insetBy(dx: -10, dy: -8).contains(location) }
            .min { lhs, rhs in lhs.value.midY < rhs.value.midY }
            .map(\.key)
    }
}

struct ChatTimelineViewportMinYPreferenceKey: PreferenceKey {
    static var defaultValue: CGFloat = 0

    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) {
        value = nextValue()
    }
}

struct ChatTimelineViewportMaxYPreferenceKey: PreferenceKey {
    static var defaultValue: CGFloat = 0

    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) {
        value = nextValue()
    }
}

struct ChatTimelineTopMinYPreferenceKey: PreferenceKey {
    static var defaultValue: CGFloat = -.greatestFiniteMagnitude

    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) {
        value = max(value, nextValue())
    }
}

struct ChatTimelineBottomMaxYPreferenceKey: PreferenceKey {
    static var defaultValue: CGFloat = .greatestFiniteMagnitude

    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) {
        value = nextValue()
    }
}

// Reports intrinsic content height, including estimates for unrealized rows.
// Growth follows the latest message only while user scrolling permits it.
struct ChatTimelineContentHeightPreferenceKey: PreferenceKey {
    static var defaultValue: CGFloat = 0

    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) {
        value = nextValue()
    }
}

struct ChatAudioControlFramePreferenceKey: PreferenceKey {
    static var defaultValue: [CGRect] = []

    static func reduce(value: inout [CGRect], nextValue: () -> [CGRect]) {
        value.append(contentsOf: nextValue())
    }
}

struct ChatTimelinePageFrames: Equatable {
    var chatID = ""
    var firstMessageID: String?
    var lastMessageID: String?
    var layoutGeneration = 0
    var frames: [String: CGRect] = [:]
    // Intrinsic content coordinates remain valid if UIKit moves between
    // SwiftUI measuring a preference and delivering it to the coordinator.
    var contentFrames: [String: CGRect] = [:]
    var heights: [String: CGFloat] = [:]
    var contentHeight: CGFloat = 0
}

struct ChatMessageContentFramePreferenceKey: PreferenceKey {
    static var defaultValue = ChatTimelinePageFrames()
    static func reduce(value: inout ChatTimelinePageFrames, nextValue: () -> ChatTimelinePageFrames) {
        let next = nextValue()
        value.frames.merge(next.frames, uniquingKeysWith: { _, new in new })
        value.contentFrames.merge(next.contentFrames, uniquingKeysWith: { _, new in new })
        value.heights.merge(next.heights, uniquingKeysWith: { _, new in new })
        value.contentHeight = max(value.contentHeight, next.contentHeight)
        if !next.chatID.isEmpty {
            value.chatID = next.chatID
            value.firstMessageID = next.firstMessageID
            value.lastMessageID = next.lastMessageID
            value.layoutGeneration = next.layoutGeneration
        }
    }
}

struct ChatTimelineDaySeparatorFrame: Equatable {
    let messageId: String
    let text: String
    let frame: CGRect
}

struct ChatFloatingDaySeparator: Equatable {
    let messageId: String
    let text: String
    let offsetY: CGFloat
}

func irisFloatingDaySeparator(
    frames: [ChatTimelineDaySeparatorFrame],
    viewportMinY: CGFloat,
    stickyTopY: CGFloat
) -> ChatFloatingDaySeparator? {
    let sortedFrames = frames.sorted { lhs, rhs in
        lhs.frame.minY < rhs.frame.minY
    }
    guard !sortedFrames.isEmpty else {
        return nil
    }

    let currentIndex: Int
    let next: ChatTimelineDaySeparatorFrame?
    if let firstInOrBelowViewport = sortedFrames.firstIndex(where: { $0.frame.minY >= stickyTopY }) {
        guard firstInOrBelowViewport > sortedFrames.startIndex else {
            return nil
        }
        currentIndex = sortedFrames.index(before: firstInOrBelowViewport)
        next = sortedFrames[firstInOrBelowViewport]
    } else {
        currentIndex = sortedFrames.index(before: sortedFrames.endIndex)
        next = nil
    }

    let current = sortedFrames[currentIndex]
    let currentHeight = max(current.frame.height, SignalConversationLayout.daySeparatorMinimumHeight)
    let stickyOffsetY = stickyTopY - viewportMinY
    var offsetY = stickyOffsetY
    if let next {
        let nextOffset = next.frame.minY - viewportMinY
        let maxOffsetY = nextOffset - currentHeight - SignalConversationLayout.stickyDateHeaderMinimumSpacing
        offsetY = min(offsetY, maxOffsetY)
    }
    return ChatFloatingDaySeparator(
        messageId: current.messageId,
        text: current.text,
        offsetY: offsetY
    )
}

struct ChatTimelineDaySeparatorFramePreferenceKey: PreferenceKey {
    static var defaultValue: [String: ChatTimelineDaySeparatorFrame] = [:]

    static func reduce(
        value: inout [String: ChatTimelineDaySeparatorFrame],
        nextValue: () -> [String: ChatTimelineDaySeparatorFrame]
    ) {
        value.merge(nextValue(), uniquingKeysWith: { _, new in new })
    }
}

func chatTimelineIsNearBottom(viewportMaxY: CGFloat, bottomMaxY: CGFloat) -> Bool {
    guard viewportMaxY > 0, bottomMaxY.isFinite else {
        return true
    }
    return bottomMaxY <= viewportMaxY + 24
}

func chatTimelineGeometryMatches(_ lhs: CGFloat, _ rhs: CGFloat) -> Bool {
    if lhs == rhs {
        return true
    }
    guard lhs.isFinite, rhs.isFinite else {
        return false
    }
    return abs(lhs - rhs) < 0.5
}

func irisNextActiveMessageActionDockId(
    current: String?,
    messageId: String,
    isActive: Bool
) -> String? {
    if isActive {
        return messageId
    }
    return current == messageId ? nil : current
}

struct ChatMessageRow: View, Equatable {
    // Only compare the data SwiftUI actually renders from. Closures captured
    // by the parent are recreated on every parent body call (relay events,
    // typing pings, scene phase, …) and would otherwise force this row's
    // body to re-evaluate every time. With Equatable + .equatable() in the
    // ForEach, SwiftUI skips body when nothing visible changed, so a single
    // message update only re-renders that one row instead of all 50.
    static func == (lhs: ChatMessageRow, rhs: ChatMessageRow) -> Bool {
        lhs.message == rhs.message
            && lhs.mentionNames == rhs.mentionNames
            && lhs.socialConnection == rhs.socialConnection
            && lhs.senderPictureUrl == rhs.senderPictureUrl
            && lhs.avatarPreferences == rhs.avatarPreferences
            && lhs.reactions == rhs.reactions
            && lhs.chatKind == rhs.chatKind
            && lhs.canReplyAndReact == rhs.canReplyAndReact
            && lhs.showDayChip == rhs.showDayChip
            && lhs.hidesInlineDayChip == rhs.hidesInlineDayChip
            && lhs.isFirstInCluster == rhs.isFirstInCluster
            && lhs.isLastInCluster == rhs.isLastInCluster
            && lhs.showsFooter == rhs.showsFooter
            && lhs.showsGroupSenderName == rhs.showsGroupSenderName
            && lhs.showsGroupSenderAvatar == rhs.showsGroupSenderAvatar
            && lhs.swipeOffset == rhs.swipeOffset
            && lhs.isActionDockActive == rhs.isActionDockActive
    }

    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.irisPalette) private var palette
    var socialConnection: SocialConnectionSnapshot? = nil
    var senderPictureUrl: String? = nil
    var avatarPreferences: PreferencesSnapshot? = nil
    var manager: AppManager? = nil
    var mentionNames: [String: String] = [:]
    let message: ChatMessageSnapshot
    let chatKind: ChatKind
    let showDayChip: Bool
    let hidesInlineDayChip: Bool
    let isFirstInCluster: Bool
    let isLastInCluster: Bool
    let showsFooter: Bool
    let showsGroupSenderName: Bool
    let showsGroupSenderAvatar: Bool
    let reactions: [MessageReactionSnapshot]
    var canReplyAndReact = true
    let swipeOffset: CGFloat
    let isActionDockActive: Bool
    let onActionDockActiveChange: (Bool) -> Void
    let onReply: () -> Void
    let onForward: () -> Void
    let onForwardAttachment: (MessageAttachmentSnapshot) -> Void
    let onReact: (String) -> Void
    let onInfo: () -> Void
    var onEdit: () -> Void = {}
    var onEditHistory: () -> Void = {}
    var onDeleteForEveryone: () -> Void = {}
    let onDelete: () -> Void
    let onScrollToQuote: (ReplyPreview) -> Void
    let onShowReactors: () -> Void
    let downloadAttachment: (MessageAttachmentSnapshot) async -> Data?
    var previewAudioAttachment: (MessageAttachmentSnapshot) async -> Data? = { _ in nil }
    let openAttachment: (MessageAttachmentSnapshot) async -> Void
    var directTransferChatId = ""
    var onDirectTransferAction: (AppAction) -> Void = { _ in }
    var onDirectTransferAccept: (String, String, DirectFileDestination) -> Void = { _, _, _ in }
    let onOpenImage: (Data, MessageAttachmentSnapshot) -> Void

    @State private var isPointerInside = false
    @State private var showReactionPicker = false
    @State private var showActionsSheet = false
    @State private var actionAfterDismiss: (() -> Void)?
    @State private var showOverflowActions = false

    private var showActionDock: Bool {
        IrisLayout.usesDesktopChrome && isActionDockActive
    }

    private var postReactionSuggestions: [String] {
        irisPostReactionSuggestionEmojis(reactions)
    }

    @ViewBuilder
    private func actionDock() -> some View {
        ChatMessageActionDock(
            isOverflowPresented: actionDockOverflowBinding,
            canReplyAndReact: canReplyAndReact,
            canCopyAndForward: !message.deletedForEveryone,
            cashuTokens: message.deletedForEveryone ? [] : copyableCashuTokens(message.body),
            onEdit: irisCanEditMessage(message) && canReplyAndReact ? onEdit : nil,
            onEditHistory: irisCanViewMessageEditHistory(message) ? onEditHistory : nil,
            onDeleteForEveryone: message.isOutgoing && !message.deletedForEveryone && canReplyAndReact ? onDeleteForEveryone : nil,
            onShowReactionPicker: { showReactionPicker = true },
            onReply: onReply,
            onForward: onForward,
            onCopy: {
                PlatformClipboard.setString(copyableMessageText(message))
            },
            onInfo: onInfo,
            onDelete: onDelete
        )
    }

    private var contentFrame: some View {
        GeometryReader { geometry in
#if os(iOS)
            let contentFrames = [message.id: geometry.frame(in: .named(ChatTimelineCoordinateSpace.contentName))]
#else
            let contentFrames: [String: CGRect] = [:]
#endif
            Color.clear.preference(
                key: ChatMessageContentFramePreferenceKey.self,
                value: ChatTimelinePageFrames(
                    frames: [message.id: geometry.frame(in: .named(ChatTimelineCoordinateSpace.name))],
                    contentFrames: contentFrames)
            )
        }
    }

    var body: some View {
        // Hoist a couple of computed values that are read 3-4 times in this
        // body so we don't pay for parsing/struct construction on every
        // access. SwiftUI re-evaluates body whenever the parent ChatScreen
        // re-runs, which happens on any AppManager publish.
        let parsed = parseReplyEncodedMessage(message.body)
        let dayText = irisTimelineDay(message.createdAtSecs)
        let bubble = ChatMessageBubbleShape(
            isOutgoing: message.isOutgoing,
            isFirstInCluster: isFirstInCluster,
            isLastInCluster: isLastInCluster
        )
        return VStack(spacing: 0) {
            if showDayChip {
                HStack {
                    Spacer()
                    IrisInlineDaySeparator(text: dayText)
                        .background(
                            GeometryReader { geometry in
                                Color.clear.preference(
                                    key: ChatTimelineDaySeparatorFramePreferenceKey.self,
                                    value: [
                                        message.id: ChatTimelineDaySeparatorFrame(
                                            messageId: message.id,
                                            text: dayText,
                                            frame: geometry.frame(in: .named(ChatTimelineCoordinateSpace.name))
                                        )
                                    ]
                                )
                            }
                        )
                        .accessibilityIdentifier("chatInlineDaySeparator-\(message.id)")
                    Spacer()
                }
                .padding(.top, SignalConversationLayout.daySeparatorTopPadding)
                .padding(.bottom, SignalConversationLayout.daySeparatorBottomPadding)
                .opacity(hidesInlineDayChip ? 0 : 1)
                .accessibilityHidden(hidesInlineDayChip)
            }

            if let call = message.call {
                ChatCallHistoryRow(call: call)
                    .background(contentFrame)
                    .padding(.top, showDayChip ? 0 : SignalConversationLayout.systemMessageSpacing)
            } else if message.kind == .system {
                HStack {
                    Spacer(minLength: 24)
                    if let owner = message.systemNoticeOwnerPubkeyHex, let manager {
                        Button {
                            manager.dispatch(.pushScreen(screen: .directChatInfo(chatId: owner)))
                        } label: {
                            systemNoticeLabel
                        }
                        .buttonStyle(.plain)
                        .irisHoverPointer()
                        .accessibilityHint("Open profile")
                    } else {
                        systemNoticeLabel.irisDesktopTextSelection()
                    }
                    Spacer(minLength: 24)
                }
                .background(contentFrame)
                .padding(.vertical, 8)
                .padding(.top, showDayChip ? 0 : SignalConversationLayout.systemMessageSpacing)
                .accessibilityIdentifier("chatSystemMessage-\(message.id)")
            } else {
                VStack(
                    alignment: message.isOutgoing ? .trailing : .leading,
                    spacing: 0
                ) {
                    HStack(alignment: .bottom, spacing: SignalConversationLayout.messageStackSpacing) {
                        if message.isOutgoing {
                            Spacer(minLength: SignalConversationLayout.messageDirectionSpacing)
                        } else if chatKind == .group {
                            groupSenderAvatar
                        }

                        if message.isOutgoing {
                            desktopActionDockSlot()
                        }

                        messageContentLayout(hasReply: parsed.reply != nil).callAsFunction {
                            if showsGroupSenderName {
                                personNameText(message.author, identity: message.authorOwnerPubkeyHex, explicitName: explicitPersonName(for: message.authorOwnerPubkeyHex, state: manager?.state))
                                    .font(.system(.footnote, design: .rounded, weight: .semibold))
                                    .foregroundStyle(irisGroupSenderNameColor(
                                        for: message.author,
                                        isDarkMode: colorScheme == .dark
                                    ))
                                    .lineLimit(1)
                            }

                            if let reply = parsed.reply {
                                ReplyPreviewView(
                                    reply: reply,
                                    isOutgoing: message.isOutgoing,
                                    onTap: { onScrollToQuote(reply) }
                                )
                            }
                            if message.deletedForEveryone {
                                Text("Message deleted").italic().foregroundStyle(.secondary)
                            } else if !parsed.body.isEmpty {
                                TruncatableMessageBody(
                                    attributed: linkedMessageAttributedString(
                                        parsed.body,
                                        foreground: message.isOutgoing
                                            ? palette.onBubbleMine
                                            : palette.onBubbleTheirs,
                                        names: mentionNames
                                    ),
                                    isOutgoing: message.isOutgoing,
                                    bodyFont: irisMessageBodyFont(for: parsed.body),
                                    messageID: message.id
                                )
                                .environment(\.openURL, OpenURLAction { url in
                                    let prefix = "irischat-mention:"
                                    guard url.absoluteString.hasPrefix(prefix), let manager else { return .systemAction }
                                    let owner = String(url.absoluteString.dropFirst(prefix.count))
                                    guard isValidPeerInput(input: owner) else { return .discarded }
                                    manager.dispatch(.pushScreen(screen: .directChatInfo(chatId: owner)))
                                    return .handled
                                })
                            }
                            if let transfer = message.directTransfer {
                                ChatDirectFileTransferView(transfer: transfer, chatId: directTransferChatId, dispatch: onDirectTransferAction, accept: onDirectTransferAccept)
                                    .tint(message.isOutgoing ? palette.onBubbleMine : palette.onBubbleTheirs)
                            }
                            let imageAttachments = message.attachments.filter { $0.isImage }
                            let nonImageAttachments = message.attachments.filter { !$0.isImage }
                            if !imageAttachments.isEmpty {
                                ChatImageAlbumView(
                                    attachments: imageAttachments,
                                    isOutgoing: message.isOutgoing,
                                    downloadAttachment: downloadAttachment,
                                    onOpenImage: onOpenImage,
                                    onForward: { attachment in
                                        onForwardAttachment(attachment)
                                    }
                                )
                            }
                            ForEach(Array(nonImageAttachments.enumerated()), id: \.offset) { _, attachment in
                                ChatAttachmentView(
                                    attachment: attachment,
                                    isOutgoing: message.isOutgoing,
                                    downloadAttachment: downloadAttachment,
                                    previewAudioAttachment: previewAudioAttachment,
                                    openAttachment: openAttachment,
                                    onOpenImage: onOpenImage,
                                    onForward: {
                                        onForwardAttachment(attachment)
                                    }
                                )
                            }
                            if showsFooter || !message.editHistory.isEmpty {
                                // Footer inherits the bubble VStack's
                                // alignment (.trailing for outgoing,
                                // .leading for incoming). No frame /
                                // Spacer here on purpose — both pull the
                                // bubble wider than its content. Footer
                                // alignment for incoming bubbles is
                                // Signal-ish-but-leading on iOS.
                                HStack(spacing: 6) {
                                    if irisCanViewMessageEditHistory(message) {
                                        Button("Edited", action: onEditHistory)
                                            .buttonStyle(.plain)
                                            .irisHoverPointer()
                                            .font(.caption2)
                                            .accessibilityIdentifier("chatMessageEdited-\(message.id)")
                                    }
                                    if message.expiresAtSecs != nil {
                                        Image(systemName: "timer")
                                            .font(.system(.caption2, design: .rounded, weight: .semibold))
                                            .accessibilityLabel("Disappearing message")
                                            .accessibilityIdentifier("chatMessageDisappearing-\(message.id)")
                                    }
                                    Text(irisMessageClock(message.createdAtSecs))
                                        .font(.system(.caption2, design: .rounded, weight: .medium))
                                    if message.isOutgoing {
                                        IrisDeliveryGlyph(delivery: message.delivery)
                                    }
                                }
                                .foregroundStyle(
                                    (message.isOutgoing ? palette.onBubbleMine : palette.onBubbleTheirs)
                                        .opacity(0.72)
                                )
                                .layoutValue(key: ReplyBubbleTrailingRow.self, value: true)
                            }
                        }
                        .foregroundStyle(message.isOutgoing ? palette.onBubbleMine : palette.onBubbleTheirs)
                        .padding(.horizontal, SignalConversationLayout.textInsetHorizontal)
                        .padding(.vertical, SignalConversationLayout.textInsetVertical)
                        .background(
                            bubble
                                .fill(message.isOutgoing ? palette.bubbleMine : palette.bubbleTheirs)
                        )
                        .clipShape(bubble)
                        .contentShape(bubble)
                        // Long-press -> actions sheet is an iOS-only
                        // gesture (desktop has the hover-revealed action
                        // dock instead). Attaching it on macOS, even
                        // with a no-op closure, captures the mouse
                        // press, which swallows AttributedString link
                        // clicks and prevents SwiftUI from drawing the
                        // pointing-hand cursor over URL spans. Gating it
                        // here is the actual fix for "link clicks dead +
                        // no link cursor" on the macOS chat view.
#if os(iOS)
                        .onLongPressGesture(minimumDuration: 0.4) {
                            if !IrisLayout.usesDesktopChrome {
                                PlatformHaptics.messageMenuOpened()
                                showActionsSheet = true
                            }
                        }
#endif
                        .sheet(isPresented: $showActionsSheet, onDismiss: {
                            let action = actionAfterDismiss
                            actionAfterDismiss = nil
                            action?()
                        }) {
                            ChatMessageActionsSheet(
                                message: message,
                                bodyText: message.deletedForEveryone ? "Message deleted" : parsed.body,
                                explicitAuthorName: explicitPersonName(for: message.authorOwnerPubkeyHex, state: manager?.state),
                                canReplyAndReact: canReplyAndReact,
                                onEdit: irisCanEditMessage(message) && canReplyAndReact ? {
                                    actionAfterDismiss = onEdit
                                    showActionsSheet = false
                                } : nil,
                                onEditHistory: irisCanViewMessageEditHistory(message) ? {
                                    actionAfterDismiss = onEditHistory
                                    showActionsSheet = false
                                } : nil,
                                onDeleteForEveryone: message.isOutgoing && !message.deletedForEveryone && canReplyAndReact ? {
                                    actionAfterDismiss = onDeleteForEveryone
                                    showActionsSheet = false
                                } : nil,
                                onReact: { emoji in
                                    showActionsSheet = false
                                    onReact(emoji)
                                },
                                onShowFullReactionPicker: {
                                    actionAfterDismiss = { showReactionPicker = true }
                                    showActionsSheet = false
                                },
                                onReply: {
                                    actionAfterDismiss = onReply
                                    showActionsSheet = false
                                },
                                onForward: {
                                    actionAfterDismiss = onForward
                                    showActionsSheet = false
                                },
                                onCopy: {
                                    showActionsSheet = false
                                    PlatformClipboard.setString(copyableMessageText(message))
                                },
                                onInfo: {
                                    actionAfterDismiss = onInfo
                                    showActionsSheet = false
                                },
                                onDelete: {
                                    showActionsSheet = false
                                    onDelete()
                                }
                            )
                            .irisModalSurface()
                            .presentationDetents([.medium, .large])
                            .presentationDragIndicator(.visible)
                        }
                        .sheet(isPresented: $showReactionPicker) {
                            IrisEmojiPicker(
                                suggestedEmojis: postReactionSuggestions,
                                onClose: { showReactionPicker = false }
                            ) { emoji in
                                showReactionPicker = false
                                if canReplyAndReact { onReact(emoji) }
                            }
                            .irisModalSurface()
                            .presentationDetents([.medium, .large])
                            .presentationDragIndicator(.visible)
                            .irisDismissOnMacOutsideClick { showReactionPicker = false }
                        }
                        .accessibilityIdentifier("chatMessage-\(message.id)")
                        .accessibilityValue(message.isOutgoing ? irisDeliveryLabel(message.delivery) : "")
                        .background(contentFrame)
                        .padding(.bottom, reactions.isEmpty ? 0 : SignalConversationLayout.reactionPillProtrusion)
                        .overlay(alignment: message.isOutgoing ? .bottomLeading : .bottomTrailing) {
                            if !reactions.isEmpty && !message.deletedForEveryone {
                                ReactionRow(
                                    reactions: reactions,
                                    onTap: onShowReactors
                                )
                                .fixedSize()
                                .offset(
                                    x: message.isOutgoing
                                        ? SignalConversationLayout.reactionPillHorizontalInset
                                        : -SignalConversationLayout.reactionPillHorizontalInset
                                )
                            }
                        }
#if canImport(AppKit)
                        // Cap bubble width on macOS; iOS has no hover and
                        // phone widths self-limit.
                        .modifier(ChatMessageBubbleWidthLimit(maxWidth: IrisLayout.chatBubbleMaxWidth))
#endif
                        // The actual pan is owned by the timeline scroll view.
                        // This modifier only renders the offset/reveal state,
                        // keeping vertical flicks on bubbles in the scroll path.
                        .applyMessageBubbleSwipe(offset: swipeOffset)
                        .modifier(ChatMessageBubbleBottomAlignment(
                            reactionProtrusion: reactions.isEmpty ? 0 : SignalConversationLayout.reactionPillProtrusion
                        ))

                        if !message.isOutgoing {
                            desktopActionDockSlot()
                            Spacer(minLength: SignalConversationLayout.messageDirectionSpacing)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: message.isOutgoing ? .trailing : .leading)
                .contentShape(Rectangle())
                .onHover(perform: updateActionDockHover)
                .padding(.top, rowTopSpacing)
            }
        }
    }

    private var rowTopSpacing: CGFloat {
        if showDayChip { return 0 }
        if message.kind == .system { return SignalConversationLayout.systemMessageSpacing }
        return isFirstInCluster
            ? SignalConversationLayout.defaultMessageSpacing
            : SignalConversationLayout.compactMessageSpacing
    }

    private func messageContentLayout(hasReply: Bool) -> AnyLayout {
        if hasReply {
            return AnyLayout(ReplyBubbleLayout(isOutgoing: message.isOutgoing))
        }
        return AnyLayout(VStackLayout(alignment: message.isOutgoing ? .trailing : .leading, spacing: 4))
    }

#if canImport(AppKit)
    private func desktopActionDockSlot() -> some View {
        ChatMessageActionDockSlot(
            isVisible: showActionDock,
            width: ChatMessageActionDock.dockWidth
        ) {
            actionDock()
        }
    }
#else
    private func desktopActionDockSlot() -> EmptyView { EmptyView() }
#endif

    private func updateActionDockHover(_ hovering: Bool) {
        isPointerInside = hovering
        if hovering {
            onActionDockActiveChange(true)
            return
        }
        if !showOverflowActions {
            onActionDockActiveChange(false)
        }
    }

    private var actionDockOverflowBinding: Binding<Bool> {
        Binding(
            get: { showOverflowActions },
            set: { isPresented in
                showOverflowActions = isPresented
                onActionDockActiveChange(isPresented || isPointerInside)
            }
        )
    }

    private var systemNoticeLabel: some View {
        Text(message.body)
            .font(.system(.caption, design: .rounded, weight: .semibold))
            .foregroundStyle(palette.muted)
            .multilineTextAlignment(.center)
            .padding(.horizontal, 12)
            .padding(.vertical, 7)
            .background(Capsule(style: .continuous).fill(palette.panel.opacity(0.74)))
    }

    @ViewBuilder
    private var groupSenderAvatar: some View {
        if showsGroupSenderAvatar {
            let avatar = IrisAvatar(
                ownerPubkeyHex: message.authorOwnerPubkeyHex,
                size: SignalConversationLayout.groupMessageAvatarSize,
                manager: manager,
                groupSenderColorKey: message.author
            )
            if let owner = message.authorOwnerPubkeyHex, !owner.isEmpty, let manager {
                Button {
                    manager.dispatch(.pushScreen(screen: .directChatInfo(chatId: owner)))
                } label: {
                    avatar
                }
                .buttonStyle(.plain)
                .irisHoverPointer()
                .accessibilityLabel(message.author)
                .accessibilityHint("Open profile")
                .accessibilityIdentifier("chatSenderAvatar-\(message.id)")
            } else {
                avatar.accessibilityHidden(true)
            }
        } else {
            Color.clear
                .frame(
                    width: SignalConversationLayout.groupMessageAvatarSize,
                    height: SignalConversationLayout.groupMessageAvatarSize
                )
                .accessibilityHidden(true)
        }
    }
}



struct ChatTimelineMessageLayout<Content: View>: View {
    let content: Content
    let chatID: String
    let messageIDs: [String]
#if os(macOS)
    @StateObject private var selection = IrisDesktopMessageSelection()
#endif
    init(chatID: String = "", messageIDs: [String] = [], @ViewBuilder content: () -> Content) {
        self.chatID = chatID
        self.messageIDs = messageIDs
        self.content = content()
    }
    var body: some View {
#if os(iOS)
        VStack(spacing: 0) { content }
#else
        LazyVStack(spacing: 0) { content }
            .environment(\.irisMessageSelection, selection)
            .background(IrisDesktopSelectionScope(selection: selection, chatID: chatID, ids: messageIDs))
#endif
    }
}

extension View {
    @ViewBuilder
    func irisTimelineRowMeasurement(id: String) -> some View {
#if os(iOS)
        background(GeometryReader { geometry in
            Color.clear.preference(key: ChatMessageContentFramePreferenceKey.self,
                value: ChatTimelinePageFrames(heights: [id: geometry.size.height]))
        })
#else
        self
#endif
    }
}

struct ChatTimelineScrollRequest {
    let targetID: String
    let anchor: UnitPoint
    let animated: Bool
    let chatGeneration: Int
    var hasIssued = false
}

/// Measure the complete iOS scroll content, including its minimum height and
/// trailing marker. A shrinking native extent must commit before correction.
struct ChatTimelineContentLayout<Content: View>: View {
    let content: Content
    init(@ViewBuilder content: () -> Content) { self.content = content() }
    var body: some View {
#if os(iOS)
        VStack(spacing: 8) { content }
            .coordinateSpace(name: ChatTimelineCoordinateSpace.contentName)
            .background(GeometryReader { geometry in
                Color.clear.preference(key: ChatMessageContentFramePreferenceKey.self,
                    value: ChatTimelinePageFrames(contentHeight: geometry.size.height))
            })
#else
        content
#endif
    }
}
