#if os(iOS) || os(macOS)
import Foundation
import ImageIO

/// Curated state used to paint App Store screenshots. Activated by the
/// `IRIS_UI_TEST_SCREENSHOT_FIXTURE=1` launch environment variable.
///
/// The fixture replaces account display name / picture, the chat list,
/// and per-chat message timelines with deterministic demo content. Tapping
/// a fixture chat row is intercepted in AppManager so it never reaches the
/// Rust core (the chat IDs intentionally don't correspond to anything in
/// the real database — they're just keys into this dictionary).
struct ScreenshotFixture {
    /// Fixture chat IDs are short to stay unique within the 12-character
    /// prefix the chat-row accessibility identifier truncates to.
    static let chatIdPrefix = "fx-chat-"

    /// Owner profile shown in chat list header and settings.
    let ownerDisplayName: String
    /// Ordered chat list. First entry is rendered as the "active" chat on
    /// iPad layouts and used by the welcome-into-chat UI test path.
    let threads: [Thread]
    /// Per-chat message timelines, keyed by `Thread.chatId`.
    let timelines: [String: [Message]]
    /// Synthetic peers shown in the Nearby modal.
    let nearbyPeers: [NearbyPeer]
    var messageRequestChatId: String? = nil

    struct NearbyPeer {
        let id: String
        let name: String
        let transport: Transport
        enum Transport { case bluetooth, lan }
    }

    struct Thread {
        let chatId: String
        let kind: ChatKind
        let displayName: String
        let subtitle: String?
        let lastMessagePreview: String
        var lastMessageAuthor: String? = nil
        let lastMessageAgeSecs: TimeInterval
        let lastMessageIsOutgoing: Bool
        let unreadCount: UInt64
        let memberCount: UInt64
        let isPinned: Bool
        let isMuted: Bool
        var socialConnection: SocialConnectionSnapshot? = nil
        var isFavorite: Bool = false
        var profileName: String? = nil
    }

    private static let following = SocialConnectionSnapshot(
        badge: .following, followDistance: 1, followedByFriends: 0, description: "Followed by you")
    private static let friend = SocialConnectionSnapshot(
        badge: .friend, followDistance: 2, followedByFriends: 3, description: "Followed by 3 friends")
    private static let trusted = SocialConnectionSnapshot(
        badge: .trusted, followDistance: 2, followedByFriends: 12, description: "Followed by 12 friends")

    struct Message {
        let body: String
        let isOutgoing: Bool
        let ageSecs: TimeInterval
        let delivery: DeliveryState
        let reactions: [MessageReactionSnapshot]
        let attachments: [MessageAttachmentSnapshot]
        /// Group sender name. The chat bubble renders `message.author`
        /// verbatim as the sender name above the bubble — production
        /// chats resolve a hex pubkey to a display name elsewhere; the
        /// fixture short-circuits that by writing the name straight
        /// into the author slot. Ignored for direct chats / outgoing
        /// bubbles.
        let groupAuthorName: String?
        let systemNoticeOwnerPubkeyHex: String?

        init(
            body: String,
            isOutgoing: Bool,
            ageSecs: TimeInterval,
            delivery: DeliveryState,
            reactions: [MessageReactionSnapshot] = [],
            groupAuthorName: String? = nil,
            attachments: [MessageAttachmentSnapshot] = [],
            systemNoticeOwnerPubkeyHex: String? = nil
        ) {
            self.body = body
            self.isOutgoing = isOutgoing
            self.ageSecs = ageSecs
            self.delivery = delivery
            self.reactions = reactions
            self.attachments = attachments
            self.groupAuthorName = groupAuthorName
            self.systemNoticeOwnerPubkeyHex = systemNoticeOwnerPubkeyHex
        }
    }

    /// Fictional website demo content, separate from the regression-test fixture.
    static let marketing = ScreenshotFixture(
        ownerDisplayName: "Chad Bennett",
        threads: [
            Thread(chatId: "fx-chat-1", kind: .direct, displayName: "Brooke Taylor", subtitle: nil,
                   lastMessagePreview: "See you by the lake ☀️", lastMessageAgeSecs: 60 * 2,
                   lastMessageIsOutgoing: false, unreadCount: 2, memberCount: 2, isPinned: true, isMuted: false,
                   socialConnection: following, isFavorite: true),
            Thread(chatId: "fx-chat-2", kind: .group, displayName: "Weekend crew 🌲", subtitle: "5 members",
                   lastMessagePreview: "I'll bring the coffee", lastMessageAuthor: "Blake", lastMessageAgeSecs: 60 * 12,
                   lastMessageIsOutgoing: false, unreadCount: 3, memberCount: 5, isPinned: true, isMuted: false),
            Thread(chatId: "fx-chat-3", kind: .direct, displayName: "Blake Archer", subtitle: nil,
                   lastMessagePreview: "Found a great trail for Saturday", lastMessageAgeSecs: 60 * 28,
                   lastMessageIsOutgoing: false, unreadCount: 0, memberCount: 2, isPinned: false, isMuted: false,
                   socialConnection: friend),
            Thread(chatId: "fx-chat-4", kind: .direct, displayName: "Heather Wells", subtitle: nil,
                   lastMessagePreview: "That sunset was unreal", lastMessageAgeSecs: 60 * 54,
                   lastMessageIsOutgoing: false, unreadCount: 0, memberCount: 2, isPinned: false, isMuted: false,
                   socialConnection: trusted),
            Thread(chatId: "fx-chat-5", kind: .group, displayName: "Sunday run", subtitle: "8 members",
                   lastMessagePreview: "Same time next week?", lastMessageAuthor: "Owen", lastMessageAgeSecs: 60 * 60 * 3,
                   lastMessageIsOutgoing: false, unreadCount: 0, memberCount: 8, isPinned: false, isMuted: false),
            Thread(chatId: "fx-chat-6", kind: .direct, displayName: "Owen Reed", subtitle: nil,
                   lastMessagePreview: "Saved you a seat 🍿", lastMessageAgeSecs: 60 * 60 * 7,
                   lastMessageIsOutgoing: false, unreadCount: 0, memberCount: 2, isPinned: false, isMuted: false),
            Thread(chatId: "fx-chat-7", kind: .direct, displayName: "Mum", subtitle: nil,
                   lastMessagePreview: "Sunday lunch at ours? ❤️", lastMessageAgeSecs: 60 * 60 * 24,
                   lastMessageIsOutgoing: false, unreadCount: 0, memberCount: 2, isPinned: false, isMuted: false,
                   socialConnection: following),
        ],
        timelines: [
            "fx-chat-1": [
                Message(body: "Fancy a walk by the lake?", isOutgoing: false, ageSecs: 60 * 18, delivery: .seen),
                Message(body: "Absolutely. Taking the scenic route 🌲", isOutgoing: true, ageSecs: 60 * 17, delivery: .seen),
                Message(body: "My signal's gone. Did this get through?", isOutgoing: false, ageSecs: 60 * 9, delivery: .seen),
                Message(body: "Loud and clear — you're nearby!", isOutgoing: true, ageSecs: 60 * 8, delivery: .seen),
                Message(body: "Off the grid, still in touch. Love it.", isOutgoing: false, ageSecs: 60 * 6, delivery: .seen,
                        reactions: [MessageReactionSnapshot(emoji: "❤️", count: 1, reactedByMe: true)]),
                Message(body: "I've got the picnic. You bring the good company.", isOutgoing: true, ageSecs: 60 * 4, delivery: .seen),
                Message(body: "See you by the lake ☀️", isOutgoing: false, ageSecs: 60 * 2, delivery: .seen),
            ],
            "fx-chat-2": [
                Message(body: "Cabin booked. Friday can't come soon enough.", isOutgoing: false, ageSecs: 60 * 40, delivery: .seen, groupAuthorName: "Heather"),
                Message(body: "Hiking boots and absolutely no plans.", isOutgoing: true, ageSecs: 60 * 25, delivery: .seen),
                Message(body: "I'll bring the coffee", isOutgoing: false, ageSecs: 60 * 12, delivery: .seen,
                        reactions: [MessageReactionSnapshot(emoji: "☕️", count: 3, reactedByMe: true)], groupAuthorName: "Blake"),
            ],
        ],
        nearbyPeers: [
            NearbyPeer(id: "fx-near-1", name: "Brooke Taylor", transport: .bluetooth),
            NearbyPeer(id: "fx-near-2", name: "Blake Archer", transport: .bluetooth),
        ]
    )

    private static let avatarNames = ["Chad Bennett", "Brooke Taylor", "Blake Archer", "Heather Wells"]

    private static func avatarURL(for name: String) -> String? {
        guard let index = avatarNames.firstIndex(of: name) else { return nil }
        return "htree://screenshot-avatar-\(index)"
    }

    /// Populate only the in-memory image cache; demo portraits never need a network request.
    private func prepareAvatars(environment: [String: String]) {
        guard ownerDisplayName == Self.marketing.ownerDisplayName,
              let encoded = environment["IRIS_UI_TEST_SCREENSHOT_AVATARS"],
              let data = Data(base64Encoded: encoded),
              let source = CGImageSourceCreateWithData(data as CFData, nil),
              let sheet = CGImageSourceCreateImageAtIndex(source, 0, nil) else { return }
        let width = sheet.width / 2
        let height = sheet.height / 2
        for index in Self.avatarNames.indices {
            let rect = CGRect(x: (index % 2) * width, y: (index / 2) * height, width: width, height: height)
            guard let cropped = sheet.cropping(to: rect) else { continue }
            #if os(iOS)
            let image = PlatformImage(cgImage: cropped)
            #else
            let image = PlatformImage(cgImage: cropped, size: CGSize(width: width, height: height))
            #endif
            IrisAvatarImageCache.store(image, for: "htree:screenshot-avatar-\(index)")
        }
    }

    static let `default` = ScreenshotFixture(
        ownerDisplayName: "Alex Rivera",
        threads: [
            Thread(
                chatId: "\(chatIdPrefix)1",
                kind: .direct,
                displayName: "Maya Chen",
                subtitle: nil,
                lastMessagePreview: "perfect, see you at 7",
                lastMessageAgeSecs: 60 * 4,
                lastMessageIsOutgoing: false,
                unreadCount: 2,
                memberCount: 2,
                isPinned: true,
                isMuted: false,
                socialConnection: following,
                isFavorite: true
            ),
            Thread(
                chatId: "\(chatIdPrefix)2",
                kind: .group,
                displayName: "Trip crew ✈️",
                subtitle: "5 members",
                lastMessagePreview: "booked the cabin",
                lastMessageAuthor: "Lena",
                lastMessageAgeSecs: 60 * 22,
                lastMessageIsOutgoing: false,
                unreadCount: 4,
                memberCount: 5,
                isPinned: true,
                isMuted: false
            ),
            Thread(
                chatId: "\(chatIdPrefix)3",
                kind: .direct,
                displayName: "Sam Park",
                subtitle: nil,
                lastMessagePreview: "i think i fixed it",
                lastMessageAgeSecs: 60 * 58,
                lastMessageIsOutgoing: true,
                unreadCount: 0,
                memberCount: 2,
                isPinned: false,
                isMuted: false,
                socialConnection: friend
            ),
            Thread(
                chatId: "\(chatIdPrefix)4",
                kind: .direct,
                displayName: "Priya Anand",
                subtitle: nil,
                lastMessagePreview: "ha, good one 😂",
                lastMessageAgeSecs: 60 * 60 * 3,
                lastMessageIsOutgoing: false,
                unreadCount: 0,
                memberCount: 2,
                isPinned: false,
                isMuted: false,
                socialConnection: trusted
            ),
            Thread(
                chatId: "\(chatIdPrefix)5",
                kind: .group,
                displayName: "Book club",
                subtitle: "8 members",
                lastMessagePreview: "chapter 4 was wild",
                lastMessageAuthor: "Theo",
                lastMessageAgeSecs: 60 * 60 * 7,
                lastMessageIsOutgoing: false,
                unreadCount: 0,
                memberCount: 8,
                isPinned: false,
                isMuted: true
            ),
            Thread(
                chatId: "\(chatIdPrefix)6",
                kind: .direct,
                displayName: "Jamie Olufemi",
                subtitle: nil,
                lastMessagePreview: "thanks again ❤️",
                lastMessageAgeSecs: 60 * 60 * 28,
                lastMessageIsOutgoing: true,
                unreadCount: 0,
                memberCount: 2,
                isPinned: false,
                isMuted: false
            ),
            Thread(
                chatId: "\(chatIdPrefix)7",
                kind: .direct,
                displayName: "Mom",
                subtitle: nil,
                lastMessagePreview: "love you, sweetie",
                lastMessageAgeSecs: 60 * 60 * 32,
                lastMessageIsOutgoing: false,
                unreadCount: 0,
                memberCount: 2,
                isPinned: false,
                isMuted: false,
                socialConnection: following
            ),
        ],
        timelines: [
            "\(chatIdPrefix)1": [
                Message(body: "hey, dinner still on tonight?", isOutgoing: true, ageSecs: 60 * 60 * 5, delivery: .seen, reactions: []),
                Message(body: "yes! the new ramen place in town", isOutgoing: false, ageSecs: 60 * 60 * 5 - 90, delivery: .seen, reactions: []),
                Message(body: "i hear the spicy miso is incredible", isOutgoing: false, ageSecs: 60 * 60 * 5 - 150, delivery: .seen, reactions: []),
                Message(body: "perfect. 7?", isOutgoing: true, ageSecs: 60 * 13, delivery: .seen, reactions: [
                    MessageReactionSnapshot(emoji: "❤️", count: 1, reactedByMe: false),
                ]),
                Message(body: "perfect, see you at 7", isOutgoing: false, ageSecs: 60 * 4, delivery: .seen, reactions: []),
            ],
            "\(chatIdPrefix)2": [
                Message(body: "ok the booking links are in", isOutgoing: false, ageSecs: 60 * 60 * 4, delivery: .seen, groupAuthorName: "Theo"),
                Message(body: "huge", isOutgoing: true, ageSecs: 60 * 60 * 4 - 30, delivery: .seen),
                Message(
                    body: "booked the cabin",
                    isOutgoing: false,
                    ageSecs: 60 * 22,
                    delivery: .seen,
                    reactions: [
                        MessageReactionSnapshot(emoji: "🔥", count: 3, reactedByMe: true),
                    ],
                    groupAuthorName: "Lena"
                ),
            ],
        ],
        nearbyPeers: [
            NearbyPeer(id: "fx-near-1", name: "Lena Park", transport: .bluetooth),
            NearbyPeer(id: "fx-near-2", name: "Theo Asante", transport: .bluetooth),
            NearbyPeer(id: "fx-near-3", name: "Noa Klein", transport: .bluetooth),
            NearbyPeer(id: "fx-near-4", name: "Iris Cafe TV", transport: .lan),
            NearbyPeer(id: "fx-near-5", name: "Kai Wong", transport: .lan),
        ]
    )
}

extension ScreenshotFixture {
    static func seedMessageBody(label: String, index: Int) -> String {
        let body = "\(label) lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor incididunt ut labore et dolore magna aliqua"
        guard ProcessInfo.processInfo.environment["IRIS_UI_TEST_SEED_MIXED_HEIGHTS"] == "1" else { return body }
        if index % 3 == 0 { return label }
        return body + String(repeating: "\nA taller synthetic message keeps a different measured row height.", count: index % 3 == 2 ? 3 : 0)
    }

    static func configured(environment: [String: String]) -> ScreenshotFixture? {
        guard enabled(environment: environment) else { return nil }
        var fixture = environment["IRIS_UI_TEST_SCREENSHOT_STYLE"] == "marketing" ? Self.marketing : Self.default
        if let peers = environment["IRIS_UI_TEST_GROUP_CONTACTS"] {
            // Only the known-contact presentation is seeded. Creation and
            // membership actions still go through the real core.
            let contacts = peers.split(separator: ",").enumerated().map { index, peer in
                let name = String(format: "Contact %02d", index + 1)
                return Thread(chatId: String(peer), kind: .direct, displayName: name, subtitle: nil,
                    lastMessagePreview: "", lastMessageAgeSecs: Double(index), lastMessageIsOutgoing: false,
                    unreadCount: 0, memberCount: 2, isPinned: false, isMuted: false, profileName: name)
            }
            fixture = ScreenshotFixture(ownerDisplayName: "Alex", threads: contacts, timelines: [:], nearbyPeers: [])
        }
        if environment["IRIS_UI_TEST_MESSAGE_REQUEST"] == "1" {
            fixture.messageRequestChatId = "\(chatIdPrefix)1"
        }
        fixture.prepareAvatars(environment: environment)
        var timelines = fixture.timelines
        if environment["IRIS_UI_TEST_GROUP_NOTICE"] == "1" {
            timelines["\(chatIdPrefix)2"] = [Message(
                body: "Sam Park was added to the group", isOutgoing: false,
                ageSecs: 60, delivery: .received,
                systemNoticeOwnerPubkeyHex: "\(chatIdPrefix)3")]
            if let count = environment["IRIS_UI_TEST_GROUP_NOTICE_PREFIX_COUNT"].flatMap(Int.init), count > 0 {
                let prefix: [Message] = (0..<min(count, 160)).map { index in
                    let body = "Earlier group message \(index)"
                        + String(repeating: "\nSynthetic mixed-height history.", count: index % 4)
                    let age = TimeInterval(120 + count - index)
                    return Message(body: body, isOutgoing: index % 2 == 0,
                                   ageSecs: age, delivery: .seen, groupAuthorName: "Sam Park")
                }
                timelines["\(chatIdPrefix)2"] = prefix + (timelines["\(chatIdPrefix)2"] ?? [])
            }
        } else if environment["IRIS_UI_TEST_AUDIO_MESSAGES"] == "1" {
            timelines["\(chatIdPrefix)1"] = [false, true].map { outgoing in
                Message(body: "", isOutgoing: outgoing, ageSecs: outgoing ? 30 : 60, delivery: .seen,
                        attachments: [MessageAttachmentSnapshot(
                            nhash: "fixture-voice", filename: "Voice message.m4a", filenameEncoded: "Voice%20message.m4a",
                            htreeUrl: "htree://fixture-voice/Voice%20message.m4a", isImage: false, isVideo: false,
                            // Exercise both explicit audio metadata and legacy extension detection.
                            isAudio: !outgoing)])
            }
        } else if let body = environment["IRIS_UI_TEST_MESSAGE_BODY"] {
            timelines["\(chatIdPrefix)1"] = [
                Message(body: body, isOutgoing: environment["IRIS_UI_TEST_MESSAGE_OUTGOING"] == "1",
                        ageSecs: 60, delivery: .seen),
            ]
        } else {
            return fixture
        }
        return ScreenshotFixture(
            ownerDisplayName: fixture.ownerDisplayName,
            threads: fixture.threads,
            timelines: timelines,
            nearbyPeers: fixture.nearbyPeers,
            messageRequestChatId: fixture.messageRequestChatId
        )
    }

    static func enabled(environment: [String: String]) -> Bool {
        environment["IRIS_UI_TEST_SCREENSHOT_FIXTURE"] == "1"
    }

    func chatIsFixture(_ chatId: String) -> Bool {
        chatId.hasPrefix(Self.chatIdPrefix)
    }

    /// Apply the fixture overrides on top of a state snapshot. Called from
    /// AppManager.apply(update:) on the iOS dispatch path.
    func applyTo(
        state: AppState,
        referenceDate: Date,
        showNearbyTransportPeers: Bool = false
    ) -> AppState {
        guard let account = state.account else {
            return state
        }
        var next = state

        if let phase = ProcessInfo.processInfo.environment["IRIS_UI_TEST_HISTORY_SYNC"] {
            let phases: [String: DeviceHistorySyncPhase] = [
                "discovering": .discovering, "transferring": .transferring,
                "waiting": .waiting, "complete": .complete,
            ]
            if let value = phases[phase] {
                next.deviceHistorySync = DeviceHistorySyncSnapshot(
                    phase: value,
                    importedMessages: value == .complete ? 1_284 : 342,
                    totalMessages: value == .discovering ? nil : 1_284
                )
            }
        }

        // Override account display name / picture for the chrome avatar.
        var overriddenAccount = account
        overriddenAccount.displayName = ownerDisplayName
        overriddenAccount.pictureUrl = Self.avatarURL(for: ownerDisplayName)
        next.account = overriddenAccount

        if ProcessInfo.processInfo.environment["IRIS_UI_TEST_DEVICE_NAMES"] == "1", var roster = next.deviceRoster {
            roster.devices = [
                DeviceEntrySnapshot(displayName: "Study laptop", devicePubkeyHex: account.devicePublicKeyHex, deviceNpub: account.deviceNpub,
                    isCurrentDevice: true, isConnected: true, isAuthorized: true, isStale: false, addedAtSecs: UInt64(referenceDate.timeIntervalSince1970) - 86400,
                    deviceLabel: "Study laptop", clientLabel: "Iris Chat macOS"),
                DeviceEntrySnapshot(displayName: "Travel phone", devicePubkeyHex: String(repeating: "a", count: 64), deviceNpub: "",
                    isCurrentDevice: false, isConnected: true, isAuthorized: true, isStale: false, addedAtSecs: UInt64(referenceDate.timeIntervalSince1970) - 172800,
                    deviceLabel: "Travel phone", clientLabel: "Iris Chat iOS"),
                DeviceEntrySnapshot(displayName: "Calm Otter (unnamed device)", devicePubkeyHex: String(repeating: "b", count: 64), deviceNpub: "",
                    isCurrentDevice: false, isConnected: false, isAuthorized: true, isStale: false, addedAtSecs: UInt64(referenceDate.timeIntervalSince1970) - 5961600,
                    deviceLabel: nil, clientLabel: "Iris Chat")
            ]
            next.deviceRoster = roster
        }

        // Force the Nearby row visible in the chat list — the row only
        // renders when `preferences.nearbyEnabled` is true.
        next.preferences.nearbyEnabled = true
        if showNearbyTransportPeers {
            next.preferences.nearbyBluetoothEnabled = true
            next.preferences.nearbyLanEnabled = true
        }

        // Replace the chat list with our curated threads.
        let ownerHex = account.publicKeyHex
        next.chatList = threads.map { thread in
            self.threadSnapshot(thread, referenceDate: referenceDate)
        }

        // If the active screen is a fixture chat, inject the timeline.
        let fixtureChatID: String? = switch state.router.screenStack.last {
        case .chat(let id), .directChatInfo(let id): id
        default: nil
        }
        if let chatId = fixtureChatID, chatIsFixture(chatId),
           let thread = threads.first(where: { $0.chatId == chatId }) {
            next.currentChat = currentChatSnapshot(
                thread: thread,
                ownerHex: ownerHex,
                referenceDate: referenceDate
            )
        } else if next.currentChat?.chatId.hasPrefix(Self.chatIdPrefix) == true {
            // Clear when we navigate away.
            next.currentChat = nil
        }

        return next
    }

    private func threadSnapshot(
        _ thread: Thread,
        referenceDate: Date
    ) -> ChatThreadSnapshot {
        let timestamp = referenceDate.addingTimeInterval(-thread.lastMessageAgeSecs)
        return ChatThreadSnapshot(socialConnection: thread.socialConnection, chatId: thread.chatId,
            kind: thread.kind,
            displayName: thread.displayName,
            nickname: nil,
            contactNote: nil,
            profileName: thread.profileName,
            subtitle: thread.subtitle,
            pictureUrl: Self.avatarURL(for: thread.displayName),
            about: nil,
            memberCount: thread.memberCount,
            lastMessagePreview: thread.lastMessagePreview,
            lastMessageAuthor: thread.lastMessageAuthor,
            lastMessageAtSecs: UInt64(max(0, timestamp.timeIntervalSince1970)),
            lastMessageIsOutgoing: thread.lastMessageIsOutgoing,
            lastMessageDelivery: thread.lastMessageIsOutgoing ? .seen : nil,
            unreadCount: thread.unreadCount,
            isTyping: false,
            isMuted: thread.isMuted,
            isPinned: thread.isPinned,
            draft: "",
            isRequest: messageRequestChatId == thread.chatId
        )
    }

    private func currentChatSnapshot(
        thread: Thread,
        ownerHex: String,
        referenceDate: Date
    ) -> CurrentChatSnapshot {
        let timeline = timelines[thread.chatId] ?? defaultTimeline(for: thread)
        let messages = timeline.enumerated().map { index, message in
            messageSnapshot(
                message,
                index: index,
                chat: thread,
                ownerHex: ownerHex,
                referenceDate: referenceDate
            )
        }
        let identity: ContactIdentitySnapshot? = thread.kind == .direct ? ContactIdentitySnapshot(
            isFollowing: thread.socialConnection?.followDistance == 1, canFollow: true, updatingFollow: false,
            firstSeenName: thread.displayName, savedName: thread.displayName, pendingName: nil,
            isFavorite: thread.isFavorite) : nil
        return CurrentChatSnapshot(contactIdentity: identity, socialConnection: thread.socialConnection, chatId: thread.chatId,
            kind: thread.kind,
            displayName: thread.displayName,
            nickname: nil,
            contactNote: nil,
            profileName: nil,
            subtitle: thread.subtitle,
            pictureUrl: Self.avatarURL(for: thread.displayName),
            about: nil,
            groupId: thread.kind == .group ? thread.chatId : nil,
            memberCount: thread.memberCount,
            messageTtlSeconds: nil,
            isMuted: thread.isMuted,
            participants: thread.kind == .group ? [ChatParticipantSnapshot(
                socialConnection: nil, ownerPubkeyHex: ownerHex, displayName: ownerDisplayName,
                pictureUrl: Self.avatarURL(for: ownerDisplayName), isLocalOwner: true)] : [],
            messages: messages,
            typingIndicators: [],
            draft: "",
            isRequest: messageRequestChatId == thread.chatId,
            directChatCapability: thread.kind == .direct ? .available : nil
        )
    }

    private func defaultTimeline(for thread: Thread) -> [Message] {
        [
            Message(
                body: thread.lastMessagePreview,
                isOutgoing: thread.lastMessageIsOutgoing,
                ageSecs: thread.lastMessageAgeSecs,
                delivery: thread.lastMessageIsOutgoing ? .seen : .seen,
                reactions: []
            ),
        ]
    }

    private func messageSnapshot(
        _ message: Message,
        index: Int,
        chat: Thread,
        ownerHex: String,
        referenceDate: Date
    ) -> ChatMessageSnapshot {
        let timestamp = referenceDate.addingTimeInterval(-message.ageSecs)
        let createdAt = UInt64(max(0, timestamp.timeIntervalSince1970))
        let author: String
        if message.isOutgoing {
            author = ownerHex
        } else if let name = message.groupAuthorName {
            author = name
        } else {
            author = Self.syntheticPeerHex(for: chat.chatId, index: index)
        }
        let authorOwnerPubkeyHex: String?
        if message.isOutgoing {
            authorOwnerPubkeyHex = ownerHex
        } else if message.groupAuthorName == nil {
            authorOwnerPubkeyHex = author
        } else {
            authorOwnerPubkeyHex = threads.first {
                $0.kind == .direct && $0.displayName == message.groupAuthorName
            }?.chatId
        }
        let id = "\(chat.chatId)-msg-\(index)"
        return ChatMessageSnapshot(
            systemNoticeOwnerPubkeyHex: message.systemNoticeOwnerPubkeyHex,
            id: id,
            chatId: chat.chatId,
            kind: message.systemNoticeOwnerPubkeyHex == nil ? .user : .system,
            author: message.systemNoticeOwnerPubkeyHex == nil ? author : "Iris",
            authorOwnerPubkeyHex: authorOwnerPubkeyHex,
            authorPictureUrl: nil,
            body: message.body,
            attachments: message.attachments,
            reactions: message.reactions,
            reactors: [],
            isOutgoing: message.isOutgoing,
            createdAtSecs: createdAt,
            expiresAtSecs: nil,
            delivery: message.delivery,
            recipientDeliveries: [],
            deliveryTrace: MessageDeliveryTraceSnapshot(
                outerEventIds: [],
                pendingRelayEventIds: [],
                queuedProtocolTargets: [],
                transportChannels: [],
                lastTransportError: nil
            ),
            sourceEventId: nil,
            call: nil
        )
    }

    /// IrisNearbyPeer values for the synthetic nearby fixture peers.
    /// `firstPeerOwnerHex` lets the nearby→chat e2e test wire the first
    /// peer's tap target to a fixture chat id without disturbing the
    /// screenshot-test output (where peers stay disabled).
    func nearbyPeerSnapshots(firstPeerOwnerHex: String? = nil) -> [IrisNearbyPeer] {
        return nearbyPeers.enumerated().map { index, peer in
            IrisNearbyPeer(
                id: peer.id,
                name: peer.name,
                ownerPubkeyHex: index == 0 ? firstPeerOwnerHex : nil,
                pictureURL: Self.avatarURL(for: peer.name),
                profileEventID: nil,
                bluetoothRSSI: peer.transport == .bluetooth ? -45 - index : nil
            )
        }
    }

    func nearbyBluetoothPeerIDs() -> [String] {
        nearbyPeers.filter { $0.transport == .bluetooth }.map(\.id)
    }

    func nearbyLanPeerIDs() -> [String] {
        nearbyPeers.filter { $0.transport == .lan }.map(\.id)
    }

    private static func syntheticPeerHex(for chatId: String, index: Int) -> String {
        // 64-hex pubkey-shaped string. Doesn't need to be a real pubkey
        // because nothing decrypts it — the chat UI just hashes it for
        // grouping author bubbles in groups.
        let seed = "fixture-\(chatId)-\(index)"
        var hash: UInt64 = 1469598103934665603
        for byte in seed.utf8 {
            hash ^= UInt64(byte)
            hash = hash &* 1099511628211
        }
        let hex = String(hash, radix: 16, uppercase: false)
        return String(String(repeating: hex, count: 8).prefix(64))
    }
}
#endif
