import Foundation
import Combine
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

struct DesktopChatShell: View {
    @Environment(\.irisPalette) private var palette
    @ObservedObject var manager: AppManager
    let onOpenNearby: () -> Void
    let onOpenNearbyPeerProfile: (String) -> Void
    @State private var keyboardOpenChatID: String?
    @State private var keyboardOpenRequest: UUID?
    @State private var chatListFocusRequest: UUID?

    var body: some View {
        HStack(spacing: 0) {
            DesktopChatSidebar(
                manager: manager,
                onOpenNearby: onOpenNearby,
                onOpenNearbyPeerProfile: onOpenNearbyPeerProfile,
                onKeyboardOpenChat: { chatID in
                    keyboardOpenChatID = chatID
                    keyboardOpenRequest = UUID()
                    manager.dispatch(.openChat(chatId: chatID))
                }
            )
                #if os(macOS)
                .environment(\.desktopChatListFocusRequest, $chatListFocusRequest)
                #endif
                .frame(width: 352)
                .irisDesktopFocusSection()

            Rectangle()
                .fill(palette.border)
                .frame(width: 1)

            VStack(spacing: 0) {
                desktopContent
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(palette.background)
            .irisDesktopFocusSection()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(palette.background)
        #if os(macOS)
        .background {
            DesktopChatSectionShortcuts(
                onChatList: { chatListFocusRequest = UUID() },
                onComposer: {
                    guard case .chat(let chatID) = manager.activeScreen else { return }
                    keyboardOpenChatID = chatID
                    keyboardOpenRequest = UUID()
                }
            ).frame(width: 0, height: 0).accessibilityHidden(true)
        }
        #endif
        .irisOnChange(of: manager.activeScreen) { screen in
            if case .chat(let chatID) = screen, chatID == keyboardOpenChatID { return }
            keyboardOpenChatID = nil
            keyboardOpenRequest = nil
        }
    }

    @ViewBuilder
    private var desktopContent: some View {
        switch manager.activeScreen {
        case .chatList, .newChat:
            DesktopPaneTopBar(title: "New Chat")
            NewChatScreen(manager: manager)
        case .newGroup:
            DesktopPaneTopBar(title: "New Group", canGoBack: manager.canNavigateBack, onBack: manager.navigateBack)
            NewGroupScreen(manager: manager)
        case .createInvite:
            DesktopPaneTopBar(title: "Invite", canGoBack: manager.canNavigateBack, onBack: manager.navigateBack)
            CreateInviteScreen(manager: manager)
        case .joinInvite:
            DesktopPaneTopBar(title: "Join Chat", canGoBack: manager.canNavigateBack, onBack: manager.navigateBack)
            JoinInviteScreen(manager: manager)
        case .settings:
            DesktopPaneTopBar(title: "Settings", canGoBack: manager.canNavigateBack, onBack: manager.navigateBack)
            SettingsScreen(manager: manager, focusedSection: .constant(nil))
        case .chat(let chatId):
            let chat = manager.state.currentChat?.chatId == chatId ? manager.state.currentChat : nil
            DesktopPaneTopBar(
                title: chat?.displayName ?? "Chat",
                personIdentity: chat?.kind == .direct ? chat?.chatId : nil,
                explicitName: explicitPersonName(nickname: chat?.nickname, profileName: chat?.profileName),
                subtitle: chat?.isMuted == true ? "Muted" : chat?.subtitle,
                subtitleSystemImage: chat?.isMuted == true ? "bell.slash.fill" : nil,
                onTitleTap: chat.map { current in
                    {
                        if let groupId = current.groupId {
                            manager.dispatch(.pushScreen(screen: .groupDetails(groupId: groupId)))
                        } else {
                            manager.dispatch(.pushScreen(screen: .directChatInfo(chatId: current.chatId)))
                        }
                    }
                },
                leading: chat.map { current in
                    AnyView(
                        IrisAvatar(
                            socialConnection: current.socialConnection,
                            ownerPubkeyHex: current.kind == .direct ? current.chatId : nil,
                            label: current.displayName,
                            size: 36,
                            pictureUrl: current.pictureUrl,
                            preferences: manager.state.preferences,
                            manager: manager
                        )
                    )
                } ?? AnyView(EmptyView()),
                trailing: AnyView(
                    IrisChatCallButtons(manager: manager, chatID: chatId)
                )
            )
            ChatScreen(manager: manager, chatId: chatId)
                .id(chatId)
                #if os(macOS)
                .environment(\.desktopComposerFocusRequest, Binding(
                    get: { keyboardOpenChatID == chatId ? keyboardOpenRequest : nil },
                    set: { if keyboardOpenChatID == chatId { keyboardOpenRequest = $0 } }
                ))
                #endif
        case .directChatInfo(let chatId):
            DesktopPaneTopBar(title: manager.state.currentChat?.displayName ?? "Details", personIdentity: chatId, explicitName: explicitPersonName(nickname: manager.state.currentChat?.nickname, profileName: manager.state.currentChat?.profileName), canGoBack: true, onBack: manager.navigateBack)
            DirectChatInfoScreen(
                manager: manager,
                chatId: chatId,
                onClose: manager.navigateBack,
                showMessageAction: true,
                onMessage: {
                    manager.dispatch(.openChat(chatId: chatId))
                }
            )
        case .groupDetails(let groupId):
            DesktopPaneTopBar(title: "Group", canGoBack: true, onBack: manager.navigateBack)
            GroupDetailsScreen(manager: manager, groupId: groupId)
        case .deviceRoster:
            DesktopPaneTopBar(title: "Manage Devices", canGoBack: manager.canNavigateBack, onBack: manager.navigateBack)
            DeviceRosterScreen(manager: manager)
        case .welcome:
            WelcomeScreen(manager: manager)
        case .createAccount:
            CreateAccountScreen(manager: manager)
        case .restoreAccount:
            RestoreAccountScreen(manager: manager)
        case .remoteSigner:
            RemoteSignerScreen(manager: manager)
        case .addDevice:
            AddDeviceScreen(manager: manager)
        case .deviceRevoked:
            DeviceRevokedScreen(manager: manager)
        }
    }
}

struct DesktopPaneTopBar: View {
    @Environment(\.irisPalette) private var palette

    let title: String
    let personIdentity: String?
    let explicitName: String?
    let subtitle: String?
    let subtitleSystemImage: String?
    let canGoBack: Bool
    let onBack: () -> Void
    let onTitleTap: (() -> Void)?
    let leading: AnyView
    let trailing: AnyView

    init(
        title: String,
        personIdentity: String? = nil,
        explicitName: String? = nil,
        subtitle: String? = nil,
        subtitleSystemImage: String? = nil,
        canGoBack: Bool = false,
        onBack: @escaping () -> Void = {},
        onTitleTap: (() -> Void)? = nil,
        leading: AnyView = AnyView(EmptyView()),
        trailing: AnyView = AnyView(EmptyView())
    ) {
        self.title = title
        self.personIdentity = personIdentity
        self.explicitName = explicitName
        self.subtitle = subtitle
        self.subtitleSystemImage = subtitleSystemImage
        self.canGoBack = canGoBack
        self.onBack = onBack
        self.onTitleTap = onTitleTap
        self.leading = leading
        self.trailing = trailing
    }

    @ViewBuilder
    private var titleStack: some View {
        HStack(spacing: 10) {
            leading

            VStack(alignment: .leading, spacing: 2) {
                personNameText(title, identity: personIdentity, explicitName: explicitName)
                    .font(.system(.headline, design: .rounded, weight: .semibold))
                    .foregroundStyle(palette.textPrimary)
                    .lineLimit(1)

                if let subtitle, !subtitle.isEmpty {
                    HStack(spacing: 4) {
                        if let subtitleSystemImage {
                            Image(systemName: subtitleSystemImage)
                                .font(.system(size: 10, weight: .semibold))
                        }

                        Text(subtitle)
                            .font(.system(.caption, design: .rounded))
                    }
                    .foregroundStyle(palette.muted)
                    .lineLimit(1)
                }
            }
        }
    }

    var body: some View {
        HStack(spacing: 12) {
            if canGoBack {
                Button(action: onBack) {
                    Image(systemName: "chevron.left")
                        .font(.system(size: 17, weight: .semibold))
                        .foregroundStyle(palette.textPrimary)
                        .frame(width: 40, height: 40)
                }
                .buttonStyle(IrisHeaderButtonStyle())
                .accessibilityLabel("Back")
                .accessibilityIdentifier("desktopPaneBackButton")
            }

            if let onTitleTap {
                Button(action: onTitleTap) {
                    HStack(spacing: 0) {
                        titleStack
                        Spacer(minLength: 12)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.irisPlain)
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityIdentifier("chatHeaderTitleButton")
            } else {
                titleStack
                Spacer(minLength: 12)
            }

            trailing
        }
        .padding(.horizontal, 24)
        .frame(height: 58)
        .background(palette.toolbar)
        .overlay(alignment: .bottom) {
            Rectangle()
                .fill(palette.border)
                .frame(height: 1)
        }
    }
}

struct DesktopChatSidebar: View {
    @Environment(\.irisPalette) private var palette
    @ObservedObject var manager: AppManager
    let onOpenNearby: () -> Void
    let onOpenNearbyPeerProfile: (String) -> Void
    let onKeyboardOpenChat: (String) -> Void
    @State private var searchText = ""
    @State private var search = GroupedSearchSession()

    private var searchRequest: GroupedSearchSession.Request? {
        search.request(
            for: searchText,
            discoveryRevision: manager.state.userDiscoveryRevision,
            visibilityRevision: manager.state.messageVisibilityRevision
        )
    }

    private var selectedChatId: String? {
        if case .chat(let chatId) = manager.activeScreen {
            return chatId
        }
        return nil
    }

    private var newChatSelected: Bool {
        switch manager.activeScreen {
        case .chatList, .newChat:
            return true
        default:
            return false
        }
    }

    var body: some View {
        let relativeNow = Date()

        VStack(spacing: 0) {
            sidebarHeader

            ChatListSearchField(text: $searchText)

            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(spacing: 2) {
                        if let request = searchRequest {
                            if let results = search.snapshot(for: request) {
                                SearchResultsList(
                                    manager: manager,
                                    results: results,
                                    relativeNow: relativeNow,
                                    expandedSections: search.expandedSections,
                                    messageLimit: search.messageLimit,
                                    onShortcutNavigate: { searchText = "" },
                                    onViewMore: { search.viewMore($0) }
                                )
                            }
                        } else {
                            let preferences = manager.state.preferences

                            DesktopSidebarActionRow(
                                title: "New chat",
                                subtitle: nil,
                                systemImage: "message.fill",
                                selected: newChatSelected
                            ) {
                                manager.dispatch(.pushScreen(screen: .newChat))
                            }
                            .accessibilityIdentifier("desktopNewChatRow")

                            #if os(macOS)
                            DesktopNearbyIrisRow(
                                manager: manager,
                                service: manager.nearbyIris,
                                onOpen: onOpenNearby,
                                onOpenPeerProfile: onOpenNearbyPeerProfile
                            )
                            .accessibilityIdentifier("desktopNearbyRow")
                            #endif

                            #if os(macOS)
                            DesktopKeyboardChatList(
                                items: manager.state.chatList,
                                id: \.chatId,
                                selectedChatID: selectedChatId,
                                proxy: proxy,
                                onOpen: onKeyboardOpenChat
                            ) { chat in
                                DesktopSidebarChatRow(
                                    manager: manager,
                                    chat: chat,
                                    timeLabel: irisRelativeTime(chat.lastMessageAtSecs, relativeTo: relativeNow),
                                    selected: selectedChatId == chat.chatId,
                                    preferences: preferences
                                )
                                .equatable()
                                .accessibilityIdentifier("chatRow-\(String(chat.chatId.prefix(12)))")
                            }
                            #else
                            ForEach(manager.state.chatList, id: \.chatId) { chat in
                                DesktopSidebarChatRow(
                                    manager: manager,
                                    chat: chat,
                                    timeLabel: irisRelativeTime(chat.lastMessageAtSecs, relativeTo: relativeNow),
                                    selected: selectedChatId == chat.chatId,
                                    preferences: preferences
                                )
                                .equatable()
                                .accessibilityIdentifier("chatRow-\(String(chat.chatId.prefix(12)))")
                            }
                            #endif
                        }
                    }
                    .padding(.horizontal, 8)
                    .padding(.bottom, 16)
                }
            }
        }
        .background(palette.panel)
        .irisOnChange(of: searchText) { _ in
            search.queryChanged(searchText)
            autoProceedIfShortcut()
        }
        .task(id: searchRequest) {
            let request = searchRequest
            guard search.needsRefresh(request) else { return }
            let result = await manager.search(request?.query ?? "", limit: request?.messageLimit ?? 0)
            guard !Task.isCancelled, request == searchRequest else { return }
            search.refresh(request) { _, _ in result }
        }
    }

    private func autoProceedIfShortcut() {
        guard let query = searchRequest?.query,
              let shortcut = classifyChatInput(input: query) else { return }
        searchText = ""
        manager.dispatch(chatInputShortcutAction(shortcut))
    }

    private var sidebarHeader: some View {
        HStack(spacing: 12) {
            if let account = manager.state.account {
                ZStack {
                    Button(action: { manager.dispatch(.pushScreen(screen: .settings)) }) {
                        IrisAvatar(
                            ownerPubkeyHex: account.publicKeyHex,
                            size: 42,
                            emphasize: false
                        )
                    }
                    .buttonStyle(.irisUnpressed)
                    .accessibilityLabel("Settings")
                    .accessibilityIdentifier("chatListProfileButton")
                    if hasHttpPicture(account.pictureUrl) || hasHashtreePicture(account.pictureUrl) {
                        Color.clear
                            .frame(width: 1, height: 1)
                            .accessibilityIdentifier("chatListProfileAvatarImage")
                            .allowsHitTesting(false)
                    }
                }
            }

            Text("Chats")
                .font(.system(.title2, design: .rounded, weight: .bold))
                .foregroundStyle(palette.textPrimary)

            Spacer()

            Button(action: { manager.dispatch(.pushScreen(screen: .settings)) }) {
                Image(systemName: "ellipsis")
                    .font(.system(size: 18, weight: .semibold))
                    .foregroundStyle(palette.textPrimary)
                    .frame(width: 40, height: 40)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.irisPlain)
            .accessibilityLabel("Settings")
            .accessibilityIdentifier("desktopSettingsButton")
        }
        .padding(.horizontal, 18)
        .padding(.top, 18)
        .padding(.bottom, 14)
        .irisDesktopFocusSection()
    }
}

struct DesktopSidebarActionRow: View {
    @Environment(\.irisPalette) private var palette

    let title: String
    let subtitle: String?
    let systemImage: String
    let selected: Bool
    var longPressAction: (() -> Void)? = nil
    let action: () -> Void

    var body: some View {
        if let longPressAction {
            Button(action: action) { rowContent }
                .buttonStyle(.irisPlain)
                .highPriorityGesture(
                    LongPressGesture(minimumDuration: 0.5)
                        .onEnded { _ in longPressAction() }
                )
        } else {
            Button(action: action) {
                rowContent
            }
            .buttonStyle(.irisPlain)
        }
    }

    private var rowContent: some View {
        HStack(spacing: 12) {
            Image(systemName: systemImage)
                .font(.system(size: 17, weight: .semibold))
                .foregroundStyle(selected ? palette.onAccent : palette.textPrimary)
                .frame(width: 42, height: 42)
                .background(
                    Circle()
                        .fill(selected ? palette.accent : palette.panelAlt)
                )

            VStack(alignment: .leading, spacing: 3) {
                Text(title)
                    .font(.system(.headline, design: .rounded, weight: .semibold))
                    .foregroundStyle(palette.textPrimary)
                    .lineLimit(1)
                if let subtitle {
                    Text(subtitle)
                        .font(.system(.caption, design: .rounded))
                        .foregroundStyle(palette.muted)
                        .lineLimit(1)
                }
            }

            Spacer(minLength: 8)
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
        .contentShape(Rectangle())
        .background(rowBackground)
    }

    private var rowBackground: some View {
        RoundedRectangle(cornerRadius: 10, style: .continuous)
            .fill(selected ? palette.panelAlt : Color.clear)
    }
}

#if os(macOS)
struct DesktopNearbyIrisRow: View {
    @ObservedObject var manager: AppManager
    @ObservedObject var service: IrisNearbyService
    let onOpen: () -> Void
    let onOpenPeerProfile: (String) -> Void
    private var rowHeight: CGFloat { 42 + 8 * 2 + 18 }

    var body: some View {
        let nearbyEnabled = manager.state.preferences.nearbyEnabled
        let active = nearbyEnabled && service.isNearbyActive
        let peers = nearbyEnabled ? service.peers : []

        if peers.isEmpty {
            DesktopSidebarActionRow(
                title: "Nearby",
                subtitle: nearbyEnabled ? service.sidebarSubtitle : "Off",
                systemImage: "dot.radiowaves.left.and.right",
                selected: false,
                longPressAction: { toggleNearbyMaster(manager: manager) }
            ) {
                onOpen()
            }
            .frame(height: rowHeight, alignment: .top)
        } else {
            NearbyPeerStripRow(
                manager: manager,
                peers: peers,
                avatarSize: 42,
                horizontalPadding: 10,
                verticalPadding: 8,
                rowHeight: rowHeight,
                active: active,
                onOpenNearby: onOpen,
                onOpenPeerProfile: onOpenPeerProfile
            )
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(Color.clear)
            )
        }
    }
}
#endif

struct DesktopSidebarChatRow: View, Equatable {
    @Environment(\.irisPalette) private var palette
    let manager: AppManager
    let chat: ChatThreadSnapshot
    let timeLabel: String?
    let selected: Bool
    let preferences: PreferencesSnapshot
    @State private var confirmingDelete = false

    static func == (lhs: DesktopSidebarChatRow, rhs: DesktopSidebarChatRow) -> Bool {
        lhs.chat == rhs.chat
            && lhs.timeLabel == rhs.timeLabel
            && lhs.selected == rhs.selected
            && lhs.preferences == rhs.preferences
    }

    private var preview: Text {
        if chat.isTyping {
            return Text("Typing")
        }
        let draft = displayMessageMentions(text: chat.draft).trimmingCharacters(in: .whitespacesAndNewlines)
        if !draft.isEmpty {
            return Text("Draft: ").italic() + Text(draft)
        }
        let message = chat.lastMessagePreview ?? chat.subtitle ?? "No messages yet"
        // Empty Text ignores reservesSpace; a blank glyph keeps the preview slot.
        return Text(message.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? "\u{a0}" : message)
    }

    var body: some View {
        Button {
            manager.dispatch(.openChat(chatId: chat.chatId))
        } label: {
            HStack(alignment: .top, spacing: 12) {
                IrisAvatar(
                    socialConnection: chat.socialConnection,
                    ownerPubkeyHex: chat.kind == .direct ? chat.chatId : nil,
                    label: chat.displayName,
                    size: 44,
                    emphasize: chat.unreadCount > 0,
                    pictureUrl: chat.pictureUrl,
                    preferences: preferences,
                    manager: manager
                )

                VStack(alignment: .leading, spacing: 4) {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        HStack(alignment: .firstTextBaseline, spacing: 5) {
                            personNameText(chat.displayName, identity: chat.kind == .direct ? chat.chatId : nil, explicitName: explicitPersonName(nickname: chat.nickname, profileName: chat.profileName))
                                .font(.system(.headline, design: .rounded, weight: chat.unreadCount > 0 ? .bold : .semibold))
                                .foregroundStyle(palette.textPrimary)
                                .lineLimit(1)

                            if chat.isMuted {
                                Image(systemName: "bell.slash.fill")
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(palette.muted)
                                    .accessibilityLabel("muted")
                            }

                            if chat.isPinned {
                                Image(systemName: "pin.fill")
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(palette.muted)
                                    .accessibilityLabel("pinned")
                            }
                        }
                        .layoutPriority(1)

                        Spacer(minLength: 8)

                        if let timeLabel, !timeLabel.isEmpty {
                            Text(timeLabel)
                                .font(.system(.caption, design: .rounded, weight: .medium))
                                .foregroundStyle(palette.muted)
                                .lineLimit(1)
                        }
                    }

                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        preview
                            .accessibilityIdentifier("desktopChatPreview-\(chat.chatId)")
                            .font(.system(.subheadline, design: .rounded))
                            .foregroundStyle(chat.unreadCount > 0 ? palette.textPrimary : palette.muted)
                            .lineLimit(2, reservesSpace: true)

                        Spacer(minLength: 6)

                        Text(chat.unreadCount > 99 ? "99+" : "\(max(chat.unreadCount, 1))")
                            .font(.system(size: 11, weight: .bold, design: .rounded))
                            .foregroundStyle(chat.unreadCount > 0 ? palette.onAccent : Color.clear)
                            .padding(.horizontal, 7)
                            .frame(minHeight: 20)
                            .background(Capsule().fill(chat.unreadCount > 0 ? palette.accent : Color.clear))
                            .accessibilityHidden(chat.unreadCount == 0)
                    }
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 9)
            .contentShape(Rectangle())
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(selected ? palette.panelAlt : Color.clear)
            )
        }
        .buttonStyle(.irisPlain)
        .contextMenu {
            chatListItemContextMenu(manager: manager, chat: chat) {
                confirmingDelete = true
            }
        }
        .confirmationDialog(
            "Delete chat?",
            isPresented: $confirmingDelete,
            titleVisibility: .visible
        ) {
            Button("Delete", role: .destructive) {
                manager.dispatch(.deleteChat(chatId: chat.chatId))
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This removes messages from this device.")
        }
    }
}

@ViewBuilder
func chatListItemContextMenu(
    manager: AppManager,
    chat: ChatThreadSnapshot,
    onDeleteRequest: @escaping () -> Void
) -> some View {
    Button {
        manager.dispatch(.setChatUnread(chatId: chat.chatId, unread: chat.unreadCount == 0))
    } label: {
        IrisContextMenuLabel(
            title: chat.unreadCount > 0 ? "Mark read" : "Mark as unread",
            systemImage: chat.unreadCount > 0 ? "envelope.open.fill" : "envelope.badge.fill"
        )
    }

    Button {
        manager.dispatch(.setChatPinned(chatId: chat.chatId, pinned: !chat.isPinned))
    } label: {
        IrisContextMenuLabel(
            title: chat.isPinned ? "Unpin chat" : "Pin chat",
            systemImage: chat.isPinned ? "pin.slash.fill" : "pin.fill"
        )
    }

    Menu {
        ChatMuteOptions(manager: manager, chatId: chat.chatId, muted: chat.isMuted)
    } label: {
        IrisContextMenuLabel(
            title: "Mute notifications",
            systemImage: chat.isMuted ? "bell.fill" : "bell.slash.fill"
        )
    }

    Button(role: .destructive, action: onDeleteRequest) {
        Label("Delete", systemImage: "trash.fill")
    }
}

struct IrisContextMenuLabel: View {
    let title: String
    let systemImage: String

    var body: some View {
        Label {
            Text(title)
        } icon: {
            Image(systemName: systemImage)
                .renderingMode(.template)
                .foregroundStyle(Color.primary)
        }
    }
}

#if os(macOS)
struct DesktopUpdateStripe: View {
    @Environment(\.irisPalette) private var palette
    // Observe only the update controller so unrelated AppManager publishes
    // (relay events, typing pings, scene phase) don't re-evaluate this view.
    @ObservedObject var updates: DesktopUpdateController

    var body: some View {
        if updates.view.showBanner {
            content
        }
    }

    private var content: some View {
        let view = updates.view
        return HStack(spacing: 10) {
            DesktopUpdateStepIcon(view: view)

            VStack(alignment: .leading, spacing: 1) {
                Text(view.status)
                    .font(.system(.subheadline, design: .rounded, weight: .semibold))
                    .foregroundStyle(palette.textPrimary)
                    .lineLimit(1)
                    .help(view.detail ?? view.diagnostic ?? "")
                    .accessibilityIdentifier("desktopUpdateStripeStatus")
                if let detail = view.detail {
                    Text(detail)
                        .font(.system(.caption, design: .rounded))
                        .foregroundStyle(palette.muted)
                        .lineLimit(1)
                        .accessibilityIdentifier("desktopUpdateStripeDetail")
                }
            }

            Spacer(minLength: 12)

            if view.busy {
                DesktopUpdateProgressBar(view: view)
                    .frame(width: 160)
            } else {
                if view.step == .available {
                    Toggle("Install automatically", isOn: $updates.autoInstall)
                        .irisHoverPointer()
                        .toggleStyle(.checkbox)
                        .irisControlTint()
                        .font(.system(.caption, design: .rounded, weight: .medium))
                        .foregroundStyle(palette.muted)
                        .accessibilityIdentifier("desktopUpdateAutoInstallToggle")
                }
                if let secondary = view.secondaryActionLabel {
                    Button(secondary) {
                        updates.performSecondaryAction()
                    }
                    .buttonStyle(IrisSecondaryButtonStyle(compact: true))
                    .accessibilityIdentifier("desktopUpdateSecondaryButton")
                }
                if let action = view.actionLabel {
                    Button(action) {
                        updates.performAction()
                    }
                    .buttonStyle(IrisSecondaryButtonStyle(compact: true))
                    .accessibilityIdentifier("desktopInstallUpdateButton")
                }
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 6)
        .background(palette.panelAlt)
        .overlay(alignment: .bottom) {
            Rectangle()
                .fill(palette.border)
                .frame(height: 1)
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("desktopUpdateStripe")
    }
}

/// Filled icon for the update's current step.
struct DesktopUpdateStepIcon: View {
    @Environment(\.irisPalette) private var palette
    let view: DesktopUpdateView

    var body: some View {
        Image(systemName: symbol)
            .font(.system(size: 13, weight: .semibold))
            .foregroundStyle(color)
    }

    private var color: Color {
        switch view.step {
        case .failed: return Color.orange
        case .updated, .downloaded: return Color.green
        default: return palette.muted
        }
    }

    private var symbol: String {
        switch view.step {
        case .updated, .downloaded: return "checkmark.circle.fill"
        case .failed: return "exclamationmark.triangle.fill"
        case .verifying: return "checkmark.shield.fill"
        case .installing, .restarting: return "arrow.triangle.2.circlepath.circle.fill"
        default: return "arrow.down.circle.fill"
        }
    }
}

/// A bar while the size is known, a spinner while it is not.
struct DesktopUpdateProgressBar: View {
    let view: DesktopUpdateView

    var body: some View {
        Group {
            if let progress = view.progress {
                ProgressView(value: progress)
            } else {
                ProgressView()
                    .controlSize(.small)
            }
        }
        .irisControlTint()
        .accessibilityIdentifier("desktopUpdateProgress")
    }
}
#endif
