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

struct GroupDetailsDraftState: Equatable {
    var syncedGroupId: String?
    var syncedName = ""
    var syncedAbout = ""
    var name = ""
    var about = ""

    mutating func sync(groupId: String, name serverName: String, about serverAbout: String?) {
        let normalizedAbout = serverAbout ?? ""
        if syncedGroupId != groupId {
            syncedGroupId = groupId
            syncedName = serverName
            syncedAbout = normalizedAbout
            name = serverName
            about = normalizedAbout
            return
        }
        if serverName != syncedName {
            if name == syncedName {
                name = serverName
            }
            syncedName = serverName
        }
        if normalizedAbout != syncedAbout {
            if about == syncedAbout {
                about = normalizedAbout
            }
            syncedAbout = normalizedAbout
        }
    }
}

struct GroupDetailsScreen: View {
    @Environment(\.irisPalette) private var palette
    @ScaledMetric(relativeTo: .body) private var memberRowHeight = 52.0
    @ObservedObject var manager: AppManager
    let groupId: String

    @State private var draft: GroupDetailsDraftState
    @State private var memberInput = ""
    @State private var selectedAddMemberOwners = Set<String>()
    @State private var addMemberSuggestionsVisible = true
    @State private var showingScanner = false
    @State private var showingGroupPicturePicker = false
    @State private var showingGroupPictureSourceMenu = false
    @State private var groupPictureViewerItem: IrisProfilePictureViewerItem?
    @State private var groupPictureTask: Task<Void, Never>?
    @State private var pendingAdminPromotion: GroupMemberSnapshot?
    #if os(iOS)
    @State private var showingGroupPictureCamera = false
    #endif
    #if canImport(PhotosUI)
    @State private var showingGroupPicturePhotoPicker = false
    @State private var pickedGroupPicturePhotos: [PhotosPickerItem] = []
    #endif

    init(manager: AppManager, groupId: String) {
        self.manager = manager
        self.groupId = groupId
        var initialDraft = GroupDetailsDraftState()
        if let details = manager.state.groupDetails, details.groupId == groupId {
            initialDraft.sync(groupId: details.groupId, name: details.name, about: details.about)
        }
        _draft = State(initialValue: initialDraft)
    }

    private var normalizedMemberInput: String {
        normalizePeerInput(input: memberInput)
    }

    private var adminPromotionTitle: String {
        guard let member = pendingAdminPromotion else { return "Make admin?" }
        let name = PersonNamePresentation(member.displayName, identity: member.ownerPubkeyHex,
            explicitName: explicitPersonName(for: member.ownerPubkeyHex, state: manager.state)).name
        return "Make \(name) an admin?"
    }

    private var addMemberInputBinding: Binding<String> {
        Binding(
            get: { memberInput },
            set: { value in
                memberInput = value
                addMemberSuggestionsVisible = true
            }
        )
    }

    var body: some View {
        IrisScrollScreen {
            Color.clear
                .frame(height: 0)
                .accessibilityIdentifier("groupDetailsScreen")

            if let details = manager.state.groupDetails {
                IrisSectionCard(accent: true) {
                    CardHeader(
                        title: "Group settings",
                        subtitle: "Created by \(details.createdByDisplayName). Revision \(details.revision)."
                    )

                    HStack(spacing: 14) {
                        groupAvatar(details)
                        if details.canManage {
                            Button(manager.state.busy.uploadingAttachment ? "Uploading…" : "Change photo") {
                                presentGroupPictureSource()
                            }
                            .buttonStyle(IrisSecondaryButtonStyle(compact: true))
                            .disabled(manager.state.busy.uploadingAttachment)
                            .accessibilityIdentifier("groupDetailsChangePhotoButton")
                        }
                    }

                    if details.canManage {
                        TextField("Name", text: $draft.name)
                            .textFieldStyle(.plain)
                            .irisInputField()
                            .accessibilityIdentifier("groupDetailsNameInput")

                        Button(manager.state.busy.updatingGroup ? "Renaming…" : "Rename") {
                            let nextName = draft.name.trimmingCharacters(in: .whitespacesAndNewlines)
                            guard !nextName.isEmpty else { return }
                            manager.dispatch(.updateGroupName(groupId: groupId, name: nextName))
                        }
                        .buttonStyle(IrisPrimaryButtonStyle())
                        .disabled(
                            manager.state.busy.updatingGroup
                                || draft.name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                        )
                        .accessibilityIdentifier("groupDetailsRenameButton")
                    } else {
                        Text(details.name)
                            .font(.system(.headline, design: .rounded, weight: .semibold))
                            .foregroundStyle(palette.textPrimary)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .accessibilityIdentifier("groupDetailsNameLabel")
                    }

                    if details.canManage {
                        TextField("Add a description", text: $draft.about, axis: .vertical)
                        .lineLimit(2...5)
                        .textFieldStyle(.plain)
                        .irisInputField()
                        .accessibilityIdentifier("groupDetailsAboutInput")

                        Button("Save description") {
                            let trimmed = draft.about.trimmingCharacters(in: .whitespacesAndNewlines)
                            manager.dispatch(.updateGroupAbout(
                                groupId: groupId,
                                about: trimmed.isEmpty ? nil : trimmed
                            ))
                        }
                        .buttonStyle(IrisSecondaryButtonStyle(compact: true))
                        .disabled(manager.state.busy.updatingGroup)
                        .accessibilityIdentifier("groupDetailsAboutSaveButton")
                    } else if let about = details.about, !about.isEmpty {
                        Text(about)
                            .font(.system(.body, design: .rounded))
                            .foregroundStyle(palette.textPrimary)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }

                if details.canManage {
                    GroupInviteLinksView(manager: manager, details: details)
                }

                IrisSectionCard {
                    CardHeader(
                        title: "Disappearing messages",
                        subtitle: "Messages auto-delete after the chosen interval."
                    )
                    let chatId = "group:\(groupId)"
                    let currentTtl = manager.state.currentChat?.chatId == chatId
                        ? manager.state.currentChat?.messageTtlSeconds
                        : nil
                    VStack(spacing: 0) {
                        ForEach(disappearingMessageOptions, id: \.0) { label, ttlSeconds in
                            Button {
                                manager.dispatch(.setChatMessageTtl(chatId: chatId, ttlSeconds: ttlSeconds))
                            } label: {
                                HStack {
                                    Text(label)
                                        .foregroundStyle(palette.textPrimary)
                                    Spacer()
                                    if currentTtl == ttlSeconds {
                                        Image(systemName: "checkmark")
                                            .font(.system(size: 14, weight: .semibold))
                                            .foregroundStyle(palette.textPrimary)
                                    }
                                }
                                .padding(.vertical, 10)
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(.irisPlain)
                        }
                    }
                }

                IrisSectionCard {
                    InChatSearchButton(manager: manager, target: InChatSearchTarget(chatId: "group:\(groupId)", displayName: details.name))
                    Divider().overlay(palette.border)
                    ChatPinButton(manager: manager, chatId: "group:\(groupId)")
                    Divider().overlay(palette.border)
                    Menu {
                        ChatMuteOptions(manager: manager, chatId: "group:\(groupId)", muted: details.isMuted)
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: details.isMuted ? "bell.fill" : "bell.slash.fill")
                            Text("Mute notifications")
                            Spacer()
                        }
                        .foregroundStyle(palette.textPrimary)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.irisPlain)
                    .accessibilityIdentifier("groupDetailsMuteButton")
                }

                IrisSectionCard {
                    CardHeader(
                        title: "Members",
                        subtitle: "\(details.members.count) people in this conversation."
                    )

                    LazyVStack(spacing: 0) {
                        ForEach(details.members, id: \.ownerPubkeyHex) { member in
                            memberRow(member, canManage: details.canManage)
                        }
                    }
                }

                if details.canManage {
                    IrisSectionCard {
                        CardHeader(
                            title: "Add members",
                            subtitle: "Search, paste, or scan a user ID."
                        )

                        TextField("Search or paste user ID", text: addMemberInputBinding)
                            .irisIdentifierInputModifiers()
                            .textFieldStyle(.plain)
                            .irisInputField()
                            .accessibilityIdentifier("groupDetailsAddMemberInput")

                        selectedAddMemberChips(details: details)

                        VStack(spacing: 10) {
                            if irisSupportsQrScanning {
                                Button("Scan code") { showingScanner = true }
                                    .buttonStyle(IrisSecondaryButtonStyle())
                                    .accessibilityIdentifier("groupDetailsScanQrButton")
                            }

                            let pendingInputs = pendingAddMemberInputs(details: details)
                            Button(addMembersButtonTitle(inputCount: pendingInputs.count)) {
                                manager.dispatch(.addGroupMembers(groupId: groupId, memberInputs: pendingInputs))
                                selectedAddMemberOwners.removeAll()
                                memberInput = ""
                                addMemberSuggestionsVisible = true
                            }
                            .buttonStyle(IrisPrimaryButtonStyle())
                            .disabled(pendingInputs.isEmpty || manager.state.busy.updatingGroup)
                            .accessibilityIdentifier("groupDetailsAddMembersButton")
                        }
                    }

                    let candidateChats = knownUsersForAdding(details: details)
                    if addMemberSuggestionsVisible && !candidateChats.isEmpty {
                        GroupMemberCandidates(
                            chats: candidateChats,
                            query: memberInput,
                            selectedOwners: selectedAddMemberOwners,
                            isBusy: manager.state.busy.updatingGroup,
                            manager: manager,
                            onSelect: toggleSelectedAddMember,
                            onClose: { addMemberSuggestionsVisible = false }
                        )
                    }
                }

                IrisSectionCard {
                    CardHeader(
                        title: "Delete chat",
                        subtitle: "Removes this group from your chat list and forgets local messages."
                    )
                    Button(role: .destructive) {
                        manager.dispatch(.deleteChat(chatId: "group:\(groupId)"))
                    } label: {
                        HStack(spacing: 8) {
                            Image(systemName: "trash")
                            Text("Delete chat")
                        }
                    }
                    .buttonStyle(IrisSecondaryButtonStyle())
                    .accessibilityIdentifier("groupDetailsDeleteChatButton")
                }
            }
        }
        .alert(
            adminPromotionTitle,
            isPresented: Binding(
                get: { pendingAdminPromotion != nil },
                set: { if !$0 { pendingAdminPromotion = nil } }
            ),
            presenting: pendingAdminPromotion
        ) { member in
            Button("Make admin") {
                manager.setGroupAdmin(
                    groupId: groupId,
                    ownerPubkeyHex: member.ownerPubkeyHex,
                    isAdmin: true
                )
                pendingAdminPromotion = nil
            }
            .accessibilityIdentifier("groupDetailsConfirmAdminButton")
            Button("Cancel", role: .cancel) { pendingAdminPromotion = nil }
        } message: { _ in
            Text("Admins can change the group and manage members.")
        }
        .irisProfilePictureViewer(
            item: $groupPictureViewerItem,
            preferences: manager.state.preferences,
            manager: manager
        )
        .sheet(isPresented: $showingScanner) {
            QrScannerSheet { code in
                memberInput = normalizePeerInput(input: code)
                addMemberSuggestionsVisible = true
                showingScanner = false
            }
            .irisModalSurface()
            .irisDismissOnMacOutsideClick { showingScanner = false }
        }
        .fileImporter(
            isPresented: $showingGroupPicturePicker,
            allowedContentTypes: [.image],
            allowsMultipleSelection: false
        ) { result in
            if case let .success(urls) = result, let url = urls.first {
                selectGroupPicture { url }
            }
        }
        .confirmationDialog(
            "Choose a group photo",
            isPresented: $showingGroupPictureSourceMenu,
            titleVisibility: .hidden
        ) {
            #if os(iOS)
            if UIImagePickerController.isSourceTypeAvailable(.camera) {
                Button("Take Photo") { showingGroupPictureCamera = true }
            }
            #endif
            #if canImport(PhotosUI)
            Button("Photo Library") { showingGroupPicturePhotoPicker = true }
            #endif
            Button("Files") { showingGroupPicturePicker = true }
            Button("Cancel", role: .cancel) {}
        }
        #if os(iOS)
        .sheet(isPresented: $showingGroupPictureCamera) {
            IrisCameraImagePicker { url in
                selectGroupPicture { url }
            }
            .ignoresSafeArea()
        }
        #endif
        #if canImport(PhotosUI)
        .photosPicker(
            isPresented: $showingGroupPicturePhotoPicker,
            selection: $pickedGroupPicturePhotos,
            maxSelectionCount: 1,
            matching: .images
        )
        .irisOnChange(of: pickedGroupPicturePhotos) { items in
            handlePickedGroupPicturePhotos(items)
        }
        #endif
        .onAppear {
            if let details = manager.state.groupDetails, details.groupId == groupId {
                draft.sync(groupId: details.groupId, name: details.name, about: details.about)
            }
        }
        .irisOnChange(of: manager.state.groupDetails) { details in
            if let details, details.groupId == groupId {
                draft.sync(groupId: details.groupId, name: details.name, about: details.about)
            }
        }
        .irisOnChange(of: groupId) { nextGroupId in
            if let details = manager.state.groupDetails, details.groupId == nextGroupId {
                draft.sync(groupId: details.groupId, name: details.name, about: details.about)
            }
        }
        .onDisappear {
            groupPictureTask?.cancel()
            groupPictureTask = nil
        }
    }

    private func presentGroupPictureSource() {
        #if os(iOS)
        showingGroupPictureSourceMenu = true
        #else
        showingGroupPicturePicker = true
        #endif
    }

    private func selectGroupPicture(loadFile: @escaping () async -> URL?) {
        groupPictureTask?.cancel()
        groupPictureTask = Task {
            defer { if !Task.isCancelled { groupPictureTask = nil } }
            await manager.updateGroupPicture(groupId: groupId, loadFile: loadFile)
        }
    }

    #if canImport(PhotosUI)
    private func handlePickedGroupPicturePhotos(_ items: [PhotosPickerItem]) {
        guard let item = items.first else { return }
        pickedGroupPicturePhotos = []
        selectGroupPicture {
            await loadPickedPhotoItem(item, directoryName: "iris-group-picks")
        }
    }
    #endif

    @ViewBuilder
    private func groupAvatar(_ details: GroupDetailsSnapshot) -> some View {
        if let item = IrisProfilePictureViewerItem(
            label: details.name,
            pictureUrl: details.pictureUrl,
            accessibilityIdentifier: "groupDetailsProfilePictureViewer"
        ) {
            Button {
                groupPictureViewerItem = item
            } label: {
                groupAvatarImage(details)
            }
            .buttonStyle(.irisPlain)
            .accessibilityLabel("Open group photo")
            .accessibilityIdentifier("groupDetailsProfilePictureButton")
        } else {
            groupAvatarImage(details)
        }
    }

    private func groupAvatarImage(_ details: GroupDetailsSnapshot) -> some View {
        IrisAvatar(
            label: details.name,
            size: 56,
            emphasize: true,
            pictureUrl: details.pictureUrl,
            preferences: manager.state.preferences,
            manager: manager,
            loadedImageIdentifier: "groupDetailsAvatarImage"
        )
    }

    private func knownUsersForAdding(details: GroupDetailsSnapshot) -> [ChatThreadSnapshot] {
        groupMemberCandidates(
            chats: manager.state.chatList,
            localOwner: manager.state.account?.publicKeyHex,
            memberOwners: Set(details.members.map(\.ownerPubkeyHex)),
            query: memberInput
        )
    }

    private func pendingAddMemberInputs(details: GroupDetailsSnapshot) -> [String] {
        let memberHexes = Set(details.members.map { $0.ownerPubkeyHex })
        let localOwnerHex = manager.state.account?.publicKeyHex
        var inputs = Set(
            selectedAddMemberOwners
                .filter { $0 != localOwnerHex && !memberHexes.contains($0) }
        )

        if isValidPeerInput(input: normalizedMemberInput),
           normalizedMemberInput != localOwnerHex,
           !memberHexes.contains(normalizedMemberInput)
        {
            inputs.insert(normalizedMemberInput)
        }

        return inputs.sorted()
    }

    private func addMembersButtonTitle(inputCount: Int) -> String {
        if manager.state.busy.updatingGroup {
            return "Adding…"
        }
        return inputCount > 1 ? "Add \(inputCount) members" : "Add member"
    }

    @ViewBuilder
    private func selectedAddMemberChips(details: GroupDetailsSnapshot) -> some View {
        let pendingOwners = selectedAddMemberOwners
            .filter { owner in details.members.allSatisfy { $0.ownerPubkeyHex != owner } }
            .sorted()

        if !pendingOwners.isEmpty {
            FlowWrap(spacing: 8, lineSpacing: 8) {
                ForEach(pendingOwners, id: \.self) { owner in
                    let presentation = addMemberPresentation(for: owner)
                    SelectedMemberChip(
                        title: presentation.primary,
                        subtitle: presentation.secondary,
                        personIdentity: owner,
                        explicitName: explicitPersonName(for: owner, state: manager.state),
                        onRemove: { selectedAddMemberOwners.remove(owner) }
                    )
                }
            }
        }
    }

    private func toggleSelectedAddMember(_ owner: String) {
        if selectedAddMemberOwners.contains(owner) {
            selectedAddMemberOwners.remove(owner)
        } else {
            selectedAddMemberOwners.insert(owner)
        }
    }

    private func addMemberPresentation(for owner: String) -> OwnerPresentation {
        if let chat = manager.state.chatList.first(where: { sameOwner(owner, hex: $0.chatId, npub: $0.subtitle) }) {
            let primary = PersonNamePresentation(chat.displayName, identity: owner, explicitName: explicitPersonName(nickname: chat.nickname, profileName: chat.profileName)).name
            return OwnerPresentation(
                primary: primary,
                secondary: secondaryDisplayName(chat.subtitle, primary: primary)
            )
        }

        let normalized = normalizePeerInput(input: owner)
        return OwnerPresentation(primary: fallbackProfileNameForIdentity(normalized), secondary: nil)
    }

    private func memberRow(_ member: GroupMemberSnapshot, canManage: Bool) -> some View {
        let name = PersonNamePresentation(member.displayName, identity: member.ownerPubkeyHex,
            explicitName: explicitPersonName(for: member.ownerPubkeyHex, state: manager.state)).name
        return HStack(spacing: 8) {
            let header = HStack(spacing: 12) {
                IrisAvatar(ownerPubkeyHex: member.ownerPubkeyHex, size: 36, emphasize: member.isLocalOwner)
                personNameText(member.displayName, identity: member.ownerPubkeyHex,
                    explicitName: explicitPersonName(for: member.ownerPubkeyHex, state: manager.state))
                    .font(.system(.body, design: .rounded, weight: .semibold))
                    .foregroundStyle(palette.textPrimary)
                    .lineLimit(1)
                if member.isLocalOwner {
                    Text("(You)")
                        .font(.system(.caption, design: .rounded))
                        .foregroundStyle(palette.muted)
                }
                Spacer(minLength: 4)
            }
            .frame(minHeight: memberRowHeight)
            .contentShape(Rectangle())

            if member.isLocalOwner {
                header
            } else {
                Button {
                    manager.dispatch(.createChat(peerInput: member.ownerPubkeyHex))
                } label: { header }
                .buttonStyle(.irisPlain)
                .accessibilityIdentifier("groupDetailsOpenMember-\(String(member.ownerPubkeyHex.prefix(12)))")
            }

            if member.isCreator || member.isAdmin {
                Text(member.isCreator ? "Creator" : "Admin")
                    .font(.system(.caption, design: .rounded))
                    .foregroundStyle(palette.muted)
                    .fixedSize()
                    .accessibilityIdentifier("groupDetailsMemberRole-\(String(member.ownerPubkeyHex.prefix(12)))")
            }
            if canManage && !member.isLocalOwner && !member.isCreator {
                Menu {
                    memberAdminButton(member)
                    removeMemberButton(member)
                } label: {
                    Image(systemName: "ellipsis")
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                #if os(macOS)
                .menuStyle(.borderlessButton)
                .menuIndicator(.hidden)
                #endif
                .fixedSize()
                .accessibilityLabel("Actions for \(name)")
                .accessibilityIdentifier("groupDetailsMemberMenu-\(String(member.ownerPubkeyHex.prefix(12)))")
                .disabled(manager.state.busy.updatingGroup)
            }
        }
    }

    private func memberAdminButton(_ member: GroupMemberSnapshot) -> some View {
        Button(member.isAdmin ? "Dismiss admin" : "Make admin") {
            if member.isAdmin {
                manager.setGroupAdmin(
                    groupId: groupId,
                    ownerPubkeyHex: member.ownerPubkeyHex,
                    isAdmin: false
                )
            } else {
                pendingAdminPromotion = member
            }
        }
        .disabled(manager.state.busy.updatingGroup || member.isCreator)
        .accessibilityIdentifier("groupDetailsAdminMember-\(String(member.ownerPubkeyHex.prefix(12)))")
    }

    private func removeMemberButton(_ member: GroupMemberSnapshot) -> some View {
        Button("Remove from group", role: .destructive) {
            manager.dispatch(.removeGroupMember(groupId: groupId, ownerPubkeyHex: member.ownerPubkeyHex))
        }
        .disabled(manager.state.busy.updatingGroup || member.isCreator)
        .accessibilityIdentifier("groupDetailsRemoveMember-\(String(member.ownerPubkeyHex.prefix(12)))")
    }
}


private struct GroupInviteLinksView: View {
    @ObservedObject var manager: AppManager
    let details: GroupDetailsSnapshot
    @State private var maxUses: UInt32 = 0
    @State private var expiryDays = 30
    @State private var shownCode: String?

    var body: some View {
        IrisSectionCard {
            DisclosureGroup("Invite links") {
                VStack(spacing: 14) {
                    Picker("Uses", selection: $maxUses) {
                        Text("No limit").tag(UInt32(0))
                        Text("1").tag(UInt32(1))
                        Text("10").tag(UInt32(10))
                        Text("100").tag(UInt32(100))
                    }
                    .irisHoverPointer()
                    Picker("Expires", selection: $expiryDays) {
                        Text("In 7 days").tag(7)
                        Text("In 30 days").tag(30)
                        Text("Never").tag(0)
                    }
                    .irisHoverPointer()
                    Button(manager.state.busy.creatingInvite ? "Creating…" : "Create link") {
                        manager.dispatch(.createGroupInvite(
                            groupId: details.groupId,
                            maxUses: maxUses == 0 ? nil : maxUses,
                            expiresInSeconds: expiryDays == 0 ? nil : UInt64(expiryDays * 86400)))
                    }
                    .buttonStyle(IrisPrimaryButtonStyle())
                    .disabled(manager.state.busy.creatingInvite)
                    .accessibilityIdentifier("groupInviteCreateButton")
                    ForEach(details.inviteLinks, id: \.id) { invite in
                        VStack(spacing: 10) {
                            Text(invite.title).font(.headline).multilineTextAlignment(.center)
                            Text(invite.maxUses.map { "\(invite.useCount) of \($0) joined" } ?? "\(invite.useCount) joined")
                                .font(.footnote)
                            if let expiry = invite.expiresAt {
                                Text("Expires \(Date(timeIntervalSince1970: TimeInterval(expiry)).formatted(date: .abbreviated, time: .omitted))")
                                    .font(.footnote)
                            }
                            if shownCode == invite.id {
                                QrCodeImage(text: invite.url)
                                    .accessibilityIdentifier("groupInviteQrCode")
                            }
                            HStack {
                                Button("Copy") { manager.copyToClipboard(invite.url) }
                                ShareLink("Share", item: invite.url)
                                Button(shownCode == invite.id ? "Hide code" : "Show code") {
                                    shownCode = shownCode == invite.id ? nil : invite.id
                                }
                            }.buttonStyle(IrisSecondaryButtonStyle(compact: true))
                            Button("Revoke", role: .destructive) {
                                manager.dispatch(.revokeGroupInvite(groupId: details.groupId, inviteId: invite.id))
                            }.irisHoverPointer().accessibilityIdentifier("groupInviteRevokeButton")
                        }.padding(.top, 8)
                    }
                }.padding(.top, 12)
            }
            .irisDisclosurePointer()
        }
    }
}
