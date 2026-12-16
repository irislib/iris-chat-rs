import Foundation
import ImageIO
import SwiftUI
import UniformTypeIdentifiers
#if canImport(AppKit)
import AppKit
#endif
#if canImport(UIKit)
import UIKit
#endif
#if canImport(PhotosUI)
import PhotosUI
#endif

enum IrisChatListRowMetrics {
    static let avatarSize: CGFloat = 56
    static let horizontalPadding: CGFloat = 16
    static let verticalPadding: CGFloat = 12
    static let avatarTextSpacing: CGFloat = 12
    static let textRowSpacing: CGFloat = 6
    static let titleAccessorySpacing: CGFloat = 5
    static let textStackSpacing: CGFloat = 1
    static let muteIconSize: CGFloat = 16
}

func irisChatListPreviewAuthor(for chat: ChatThreadSnapshot) -> String? {
    guard !chat.isTyping else { return nil }
    let draft = displayMessageMentions(text: chat.draft).trimmingCharacters(in: .whitespacesAndNewlines)
    guard draft.isEmpty else { return nil }
    guard let preview = chat.lastMessagePreview,
          !preview.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
          let author = chat.lastMessageAuthor?.trimmingCharacters(in: .whitespacesAndNewlines),
          !author.isEmpty else {
        return nil
    }
    return author
}

func irisChatListPreviewText(
    preview: String,
    previewAuthor: String? = nil,
    draftPreview: String? = nil
) -> Text {
    if let draftPreview {
        return Text("Draft: ").italic() + Text(draftPreview)
    }
    // Empty Text ignores reservesSpace, including at larger text sizes.
    if preview.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
        return Text("\u{a0}")
    }
    if let previewAuthor, !previewAuthor.isEmpty {
        return Text(previewAuthor).fontWeight(.medium) + Text(": \(preview)")
    }
    return Text(preview)
}

struct IrisChatRow: View {
    @Environment(\.irisPalette) private var palette

    let socialConnection: SocialConnectionSnapshot?
    let ownerPubkeyHex: String?
    let title: String
    let explicitName: String?
    let isMuted: Bool
    let isPinned: Bool
    let preview: String
    let previewAuthor: String?
    let draftPreview: String?
    let subtitle: String?
    let timeLabel: String?
    let unreadCount: UInt64
    let pictureUrl: String?
    let preferences: PreferencesSnapshot?
    let manager: AppManager?
    let leading: AnyView?
    let previewLeading: AnyView?
    let onTap: () -> Void

    init(
        socialConnection: SocialConnectionSnapshot? = nil,
        ownerPubkeyHex: String? = nil,
        title: String,
        explicitName: String? = nil,
        isMuted: Bool = false,
        isPinned: Bool = false,
        preview: String,
        previewAuthor: String? = nil,
        draftPreview: String? = nil,
        subtitle: String?,
        timeLabel: String?,
        unreadCount: UInt64,
        pictureUrl: String? = nil,
        preferences: PreferencesSnapshot? = nil,
        manager: AppManager? = nil,
        leading: AnyView? = nil,
        previewLeading: AnyView? = nil,
        onTap: @escaping () -> Void
    ) {
        self.socialConnection = socialConnection
        self.ownerPubkeyHex = ownerPubkeyHex
        self.title = title
        self.explicitName = explicitName
        self.isMuted = isMuted
        self.isPinned = isPinned
        self.preview = preview
        self.previewAuthor = previewAuthor
        self.draftPreview = draftPreview
        self.subtitle = subtitle
        self.timeLabel = timeLabel
        self.unreadCount = unreadCount
        self.pictureUrl = pictureUrl
        self.preferences = preferences
        self.manager = manager
        self.leading = leading
        self.previewLeading = previewLeading
        self.onTap = onTap
    }

    var body: some View {
        Button(action: onTap) {
            HStack(alignment: .center, spacing: IrisChatListRowMetrics.avatarTextSpacing) {
                if let leading {
                    leading
                } else {
                    IrisAvatar(
                        socialConnection: socialConnection,
                        ownerPubkeyHex: ownerPubkeyHex,
                        label: title,
                        size: IrisChatListRowMetrics.avatarSize,
                        emphasize: unreadCount > 0,
                        pictureUrl: pictureUrl,
                        preferences: preferences,
                        manager: manager
                    )
                }

                VStack(alignment: .leading, spacing: IrisChatListRowMetrics.textStackSpacing) {
                    HStack(alignment: .firstTextBaseline, spacing: IrisChatListRowMetrics.textRowSpacing) {
                        HStack(alignment: .firstTextBaseline, spacing: IrisChatListRowMetrics.titleAccessorySpacing) {
                            personNameText(title, identity: ownerPubkeyHex, explicitName: explicitName ?? explicitPersonName(for: ownerPubkeyHex, state: manager?.state))
                                .font(.headline)
                                .foregroundStyle(palette.textPrimary)
                                .lineLimit(1)

                            if isMuted {
                                Image(systemName: "bell.slash.fill")
                                    .font(.system(size: IrisChatListRowMetrics.muteIconSize, weight: .semibold))
                                    .foregroundStyle(palette.muted)
                                    .accessibilityLabel("muted")
                            }

                        }
                        .layoutPriority(1)

                        Spacer(minLength: 8)

                        if let timeLabel, !timeLabel.isEmpty {
                            Text(timeLabel)
                                .font(.subheadline)
                                .foregroundStyle(palette.muted)
                                .lineLimit(1)
                        }
                    }

                    HStack(alignment: .center, spacing: IrisChatListRowMetrics.textRowSpacing) {
                        if let previewLeading {
                            previewLeading
                        }
                        previewText
                            .font(.subheadline)
                            .foregroundStyle(palette.muted)
                            .lineLimit(2, reservesSpace: true)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .layoutPriority(1)

                        unreadBadge
                    }

                    if let subtitle, !subtitle.isEmpty {
                        Text(subtitle)
                            .font(.caption.weight(.medium))
                            .foregroundStyle(palette.muted)
                            .lineLimit(1)
                    }
                }
            }
            .padding(.horizontal, IrisChatListRowMetrics.horizontalPadding)
            .padding(.vertical, IrisChatListRowMetrics.verticalPadding)
            .contentShape(Rectangle())
        }
        .buttonStyle(.irisPlain)
    }

    @ViewBuilder
    private var unreadBadge: some View {
        IrisUnreadBadge(count: unreadCount)
    }

    private var previewText: Text {
        irisChatListPreviewText(
            preview: preview,
            previewAuthor: previewAuthor,
            draftPreview: draftPreview
        )
    }
}

// Signal-style send button label: a solid accent fill plus a bright
// halo ring so it can't be confused with an outgoing bubble.
struct IrisSendButtonLabel: View {
    @Environment(\.irisPalette) private var palette
    let isSending: Bool

    var body: some View {
        let icon = Image(systemName: isSending ? "ellipsis.circle.fill" : "arrow.up")
            .font(.system(size: 17, weight: .bold))
            .foregroundStyle(palette.onAccent)
            .frame(width: 40, height: 40)
        #if os(iOS)
        return AnyView(
            icon
                .background(Circle().fill(palette.accent))
                .overlay(
                    Circle()
                        .strokeBorder(Color.white.opacity(0.55), lineWidth: 1)
                )
                .overlay(
                    Circle()
                        .strokeBorder(palette.accent.opacity(0.6), lineWidth: 1)
                        .padding(-2)
                )
        )
        #else
        return AnyView(
            icon
                .background(Circle().fill(palette.accent))
                .overlay(
                    Circle()
                        .strokeBorder(Color.white.opacity(0.55), lineWidth: 1)
                )
        )
        #endif
    }
}

struct IrisDayChip: View {
    @Environment(\.irisPalette) private var palette
    let text: String

    var body: some View {
        Text(text)
            .font(.system(.footnote, weight: .medium))
            .foregroundStyle(palette.textPrimary)
            .padding(.horizontal, 12)
            .padding(.vertical, 3)
            // Signal-style glass day separator using the same material
            // path as the composer and FAB.
            .irisGlassSurface(in: Capsule(style: .continuous))
    }
}

struct IrisInlineDaySeparator: View {
    @Environment(\.irisPalette) private var palette
    let text: String

    var body: some View {
        Text(text)
            .font(.system(.footnote, weight: .medium))
            .foregroundStyle(palette.muted.opacity(0.78))
            .padding(.horizontal, 12)
            .padding(.vertical, 3)
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(text)
    }
}
