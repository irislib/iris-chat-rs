import Intents
import UIKit
import UniformTypeIdentifiers

private struct ShareSendAttempt {
    let payload: StoredSharePayload
    let targetChatIds: [String]
    let donatedEntries: [ShareSuggestionEntry]
    var retryEventIds: [String]
}

final class ShareViewController: UIViewController {
    private let titleBar = UIView()
    private let titleLabel = UILabel()
    private let searchBar = UISearchBar(frame: .zero)
    private let statusLabel = UILabel()
    private let activityIndicator = UIActivityIndicatorView(style: .medium)
    private let progressView = UIProgressView(progressViewStyle: .default)
    private let chatTable = UITableView(frame: .zero, style: .plain)
    private let sendButton = UIButton(type: .system)
    private let retryButton = UIButton(type: .system)
    private let doneButton = UIButton(type: .system)
    private let cancelButton = UIButton(type: .system)
    private let footerView = UIView()
    private let footerHairline = UIView()
    private let footerStack = UIStackView()
    private let selectedNamesScrollView = UIScrollView()
    private let selectedNamesLabel = UILabel()

    private var suggestions: [ShareSuggestionEntry] = []
    private var searchText = ""
    private var selectedChatIds = Set<String>()
    private var stagedPayload: StoredSharePayload?
    private var draftFiles: URL?
    private var preparation: Task<Void, Never>?
    private var sendTask: Task<Void, Never>?
    private var activeSendHandle: ShareExtensionSendHandle?
    private var lastAttempt: ShareSendAttempt?
    private var isSending = false

    private var filteredSuggestions: [ShareSuggestionEntry] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !query.isEmpty else { return suggestions }
        return suggestions.filter { entry in
            shareDisplayName(for: entry).lowercased().contains(query)
                || (entry.subtitle?.lowercased().contains(query) ?? false)
        }
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        configureView()
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        guard preparation == nil else { return }
        preparation = Task {
            await stageShare()
        }
    }

    override func viewDidDisappear(_ animated: Bool) {
        super.viewDidDisappear(animated)
        let dismissing = isBeingDismissed
            || isMovingFromParent
            || (parent?.isBeingDismissed ?? false)
            || (navigationController?.isBeingDismissed ?? false)
        if dismissing {
            preparation?.cancel()
            preparation = nil
            activeSendHandle?.cancel()
            sendTask?.cancel()
            cleanupDraftFiles()
        }
    }

    deinit {
        preparation?.cancel()
        activeSendHandle?.cancel()
        sendTask?.cancel()
        if let draftFiles {
            try? FileManager.default.removeItem(at: draftFiles)
        }
    }

    private func configureView() {
        view.backgroundColor = ShareColors.presentedBackground

        titleBar.translatesAutoresizingMaskIntoConstraints = false

        titleLabel.text = "Choose recipients"
        titleLabel.font = .systemFont(ofSize: 17, weight: .semibold)
        titleLabel.textColor = .label
        titleLabel.textAlignment = .center
        titleLabel.translatesAutoresizingMaskIntoConstraints = false

        cancelButton.setImage(UIImage(systemName: "xmark"), for: .normal)
        cancelButton.tintColor = .label
        cancelButton.backgroundColor = ShareColors.cellBackground
        cancelButton.layer.cornerRadius = 20
        cancelButton.clipsToBounds = true
        cancelButton.addTarget(self, action: #selector(cancelShare), for: .touchUpInside)
        cancelButton.translatesAutoresizingMaskIntoConstraints = false
        cancelButton.accessibilityLabel = "Close"

        searchBar.placeholder = "Search"
        searchBar.searchBarStyle = .minimal
        searchBar.delegate = self
        searchBar.isHidden = true
        searchBar.translatesAutoresizingMaskIntoConstraints = false

        statusLabel.text = "Preparing..."
        statusLabel.font = .preferredFont(forTextStyle: .footnote)
        statusLabel.textColor = .secondaryLabel
        statusLabel.textAlignment = .center
        statusLabel.numberOfLines = 0
        statusLabel.translatesAutoresizingMaskIntoConstraints = false

        activityIndicator.startAnimating()
        activityIndicator.translatesAutoresizingMaskIntoConstraints = false

        progressView.progressTintColor = ShareColors.action
        progressView.trackTintColor = ShareColors.disabledControl
        progressView.isHidden = true
        progressView.translatesAutoresizingMaskIntoConstraints = false

        chatTable.dataSource = self
        chatTable.delegate = self
        chatTable.register(ShareChatCell.self, forCellReuseIdentifier: ShareChatCell.reuseId)
        chatTable.register(ShareSectionHeaderView.self, forHeaderFooterViewReuseIdentifier: ShareSectionHeaderView.reuseId)
        chatTable.rowHeight = 60
        chatTable.backgroundColor = ShareColors.presentedBackground
        chatTable.tableFooterView = UIView()
        chatTable.separatorStyle = .none
        if #available(iOS 15.0, *) {
            chatTable.sectionHeaderTopPadding = 0
        }
        chatTable.isHidden = true
        chatTable.translatesAutoresizingMaskIntoConstraints = false

        sendButton.addTarget(self, action: #selector(sendSelectedChats), for: .touchUpInside)
        sendButton.isEnabled = false
        sendButton.translatesAutoresizingMaskIntoConstraints = false
        sendButton.accessibilityLabel = "Send"

        var retryConfig = UIButton.Configuration.filled()
        retryConfig.title = "Try Again"
        retryConfig.cornerStyle = .capsule
        retryConfig.baseBackgroundColor = ShareColors.action
        retryConfig.baseForegroundColor = .white
        retryConfig.contentInsets = NSDirectionalEdgeInsets(top: 10, leading: 22, bottom: 10, trailing: 22)
        retryButton.configuration = retryConfig
        retryButton.addTarget(self, action: #selector(retrySend), for: .touchUpInside)
        retryButton.isHidden = true
        retryButton.translatesAutoresizingMaskIntoConstraints = false

        doneButton.setTitle("Done", for: .normal)
        doneButton.titleLabel?.font = .preferredFont(forTextStyle: .body)
        doneButton.addTarget(self, action: #selector(cancelShare), for: .touchUpInside)
        doneButton.isHidden = true
        doneButton.translatesAutoresizingMaskIntoConstraints = false

        footerView.backgroundColor = ShareColors.footerBackground
        footerView.isHidden = true
        footerView.translatesAutoresizingMaskIntoConstraints = false

        footerHairline.backgroundColor = ShareColors.separator
        footerHairline.translatesAutoresizingMaskIntoConstraints = false

        selectedNamesScrollView.showsHorizontalScrollIndicator = false
        selectedNamesScrollView.translatesAutoresizingMaskIntoConstraints = false

        selectedNamesLabel.font = .systemFont(ofSize: 15)
        selectedNamesLabel.textColor = .secondaryLabel
        selectedNamesLabel.lineBreakMode = .byClipping
        selectedNamesLabel.numberOfLines = 1
        selectedNamesLabel.translatesAutoresizingMaskIntoConstraints = false

        footerStack.axis = .horizontal
        footerStack.alignment = .center
        footerStack.spacing = 12
        footerStack.translatesAutoresizingMaskIntoConstraints = false
        footerStack.addArrangedSubview(selectedNamesScrollView)
        footerStack.addArrangedSubview(sendButton)

        selectedNamesScrollView.setContentHuggingPriority(.defaultLow, for: .horizontal)
        sendButton.setContentHuggingPriority(.required, for: .horizontal)

        view.addSubview(titleBar)
        titleBar.addSubview(titleLabel)
        titleBar.addSubview(cancelButton)
        view.addSubview(searchBar)
        view.addSubview(activityIndicator)
        view.addSubview(progressView)
        view.addSubview(statusLabel)
        view.addSubview(retryButton)
        view.addSubview(doneButton)
        view.addSubview(chatTable)
        view.addSubview(footerView)
        footerView.addSubview(footerHairline)
        footerView.addSubview(footerStack)
        selectedNamesScrollView.addSubview(selectedNamesLabel)

        NSLayoutConstraint.activate([
            titleBar.topAnchor.constraint(equalTo: view.safeAreaLayoutGuide.topAnchor, constant: 6),
            titleBar.leadingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 12),
            titleBar.trailingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.trailingAnchor, constant: -12),
            titleBar.heightAnchor.constraint(equalToConstant: 44),

            titleLabel.centerXAnchor.constraint(equalTo: titleBar.centerXAnchor),
            titleLabel.centerYAnchor.constraint(equalTo: titleBar.centerYAnchor),
            titleLabel.leadingAnchor.constraint(greaterThanOrEqualTo: titleBar.leadingAnchor, constant: 48),
            titleLabel.trailingAnchor.constraint(lessThanOrEqualTo: cancelButton.leadingAnchor, constant: -12),

            cancelButton.trailingAnchor.constraint(equalTo: titleBar.trailingAnchor),
            cancelButton.centerYAnchor.constraint(equalTo: titleBar.centerYAnchor),
            cancelButton.widthAnchor.constraint(equalToConstant: 40),
            cancelButton.heightAnchor.constraint(equalToConstant: 40),

            searchBar.topAnchor.constraint(equalTo: titleBar.bottomAnchor, constant: 2),
            searchBar.leadingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 8),
            searchBar.trailingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.trailingAnchor, constant: -8),

            activityIndicator.topAnchor.constraint(equalTo: searchBar.bottomAnchor, constant: 18),
            activityIndicator.centerXAnchor.constraint(equalTo: view.centerXAnchor),

            progressView.topAnchor.constraint(equalTo: activityIndicator.bottomAnchor, constant: 16),
            progressView.leadingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 36),
            progressView.trailingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.trailingAnchor, constant: -36),

            statusLabel.topAnchor.constraint(equalTo: progressView.bottomAnchor, constant: 12),
            statusLabel.leadingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 24),
            statusLabel.trailingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.trailingAnchor, constant: -24),

            retryButton.topAnchor.constraint(equalTo: statusLabel.bottomAnchor, constant: 18),
            retryButton.centerXAnchor.constraint(equalTo: view.centerXAnchor),

            doneButton.topAnchor.constraint(equalTo: statusLabel.bottomAnchor, constant: 16),
            doneButton.centerXAnchor.constraint(equalTo: view.centerXAnchor),

            chatTable.topAnchor.constraint(equalTo: searchBar.bottomAnchor, constant: 8),
            chatTable.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            chatTable.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            chatTable.bottomAnchor.constraint(equalTo: footerView.topAnchor),

            footerView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            footerView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            footerView.bottomAnchor.constraint(equalTo: view.bottomAnchor),

            footerHairline.topAnchor.constraint(equalTo: footerView.topAnchor),
            footerHairline.leadingAnchor.constraint(equalTo: footerView.leadingAnchor),
            footerHairline.trailingAnchor.constraint(equalTo: footerView.trailingAnchor),
            footerHairline.heightAnchor.constraint(equalToConstant: 0.5),

            footerStack.topAnchor.constraint(equalTo: footerView.topAnchor, constant: 9),
            footerStack.leadingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.leadingAnchor, constant: 16),
            footerStack.trailingAnchor.constraint(equalTo: view.safeAreaLayoutGuide.trailingAnchor, constant: -16),
            footerStack.bottomAnchor.constraint(equalTo: view.safeAreaLayoutGuide.bottomAnchor, constant: -9),

            selectedNamesScrollView.heightAnchor.constraint(equalToConstant: 44),
            selectedNamesLabel.leadingAnchor.constraint(equalTo: selectedNamesScrollView.contentLayoutGuide.leadingAnchor, constant: 2),
            selectedNamesLabel.trailingAnchor.constraint(equalTo: selectedNamesScrollView.contentLayoutGuide.trailingAnchor, constant: -2),
            selectedNamesLabel.centerYAnchor.constraint(equalTo: selectedNamesScrollView.frameLayoutGuide.centerYAnchor),

            sendButton.widthAnchor.constraint(equalToConstant: 48),
            sendButton.heightAnchor.constraint(equalToConstant: 48),
        ])

        updateActionButtons()
    }

    private func stageShare() async {
        let intentChatId = suggestedChatIdFromIntent
        guard let payload = await stageShareToDisk(suggestedChatId: intentChatId) else {
            await MainActor.run {
                showTerminalNotice(title: "Couldn’t read this share", message: nil)
            }
            return
        }
        guard !Task.isCancelled else { return }
        stagedPayload = payload
        donateSuggestedInteraction()

        guard loadShareExtensionSession() != nil else {
            await MainActor.run {
                showTerminalNotice(
                    title: "Sign in to Iris Chat",
                    message: "Open Iris Chat to sign in first."
                )
            }
            return
        }

        if let intentChatId {
            // The user picked a specific contact suggestion in iOS's share sheet.
            // Upload, encrypt, and publish directly without asking to open Iris Chat.
            await MainActor.run {
                startDirectSend(
                    payload: payload,
                    targetChatIds: [intentChatId],
                    donatedEntries: [],
                    retryEventIds: []
                )
            }
            return
        }

        var loaded = readSuggestions()
        if loaded.isEmpty {
            loaded = [
                ShareSuggestionEntry(
                    chatId: shareExtensionNoteToSelfTarget,
                    displayName: "Note to self",
                    subtitle: nil,
                    pictureUrl: nil,
                    isGroup: false,
                    lastMessageAtSecs: nil,
                    avatarData: nil
                )
            ]
        }
        await MainActor.run {
            activityIndicator.stopAnimating()
            activityIndicator.isHidden = true
            progressView.isHidden = true
            retryButton.isHidden = true
            doneButton.isHidden = true
            suggestions = loaded
            searchText = ""
            searchBar.text = nil
            selectedChatIds.removeAll()
            titleLabel.text = "Choose recipients"
            statusLabel.text = nil
            statusLabel.isHidden = true
            searchBar.isHidden = false
            chatTable.isHidden = false
            footerView.isHidden = false
            chatTable.reloadData()
            updateActionButtons()
        }
    }

    @objc private func retrySend() {
        guard !isSending, let attempt = lastAttempt else { return }
        startDirectSend(
            payload: attempt.payload,
            targetChatIds: attempt.targetChatIds,
            donatedEntries: attempt.donatedEntries,
            retryEventIds: attempt.retryEventIds
        )
    }

    @objc private func cancelShare() {
        preparation?.cancel()
        activeSendHandle?.cancel()
        sendTask?.cancel()
        cleanupDraftFiles()
        complete()
    }

    @objc private func sendSelectedChats() {
        guard !isSending, let payload = stagedPayload else { return }
        let selectedEntries = suggestions.filter { selectedChatIds.contains($0.chatId) }
        let selectedIds = selectedEntries.map(\.chatId)
        guard !selectedIds.isEmpty else { return }

        let updated = StoredSharePayload(
            id: payload.id,
            text: payload.text,
            attachments: payload.attachments,
            suggestedChatId: selectedIds.first,
            suggestedChatIds: selectedIds,
            autoSend: true
        )
        startDirectSend(
            payload: updated,
            targetChatIds: selectedIds,
            donatedEntries: selectedEntries,
            retryEventIds: []
        )
    }

    @MainActor
    private func startDirectSend(
        payload: StoredSharePayload,
        targetChatIds: [String],
        donatedEntries: [ShareSuggestionEntry],
        retryEventIds: [String]
    ) {
        guard !isSending else { return }
        isSending = true
        lastAttempt = ShareSendAttempt(
            payload: payload,
            targetChatIds: targetChatIds,
            donatedEntries: donatedEntries,
            retryEventIds: retryEventIds
        )
        showSendingProgress(hasAttachments: !payload.attachments.isEmpty && retryEventIds.isEmpty)

        let handle = ShareExtensionSendHandle { [weak self] phase, bytesDone, bytesTotal in
            Task { @MainActor [weak self] in
                self?.updateSendProgress(phase: phase, bytesDone: bytesDone, bytesTotal: bytesTotal)
            }
        }
        activeSendHandle = handle
        let draftDirectory = draftFiles

        sendTask = Task { [weak self] in
            guard let self else { return }
            guard let session = loadShareExtensionSession() else {
                await MainActor.run {
                    self.finishAttempt()
                    self.showTerminalNotice(
                        title: "Sign in to Iris Chat",
                        message: "Open Iris Chat to sign in first."
                    )
                }
                return
            }

            let resolvedChatIds = resolveShareTargetChatIds(
                targetChatIds,
                ownerPubkeyHex: session.account.ownerPubkeyHex
            )
            guard !resolvedChatIds.isEmpty else {
                await MainActor.run {
                    self.finishAttempt()
                    self.showFailure(message: "Choose at least one chat.", retryEventIds: [])
                }
                return
            }

            var prepared: PreparedShareAttachments?
            defer { prepared?.cleanup() }

            if retryEventIds.isEmpty && !payload.attachments.isEmpty {
                do {
                    prepared = try await Task.detached(priority: .userInitiated) {
                        try prepareShareAttachmentsForDirectSend(payload.attachments)
                    }.value
                } catch {
                    await MainActor.run {
                        self.finishAttempt()
                        self.showFailure(message: "Attachment could not be opened.", retryEventIds: [])
                    }
                    return
                }
            }

            guard !handle.isCancelled && !Task.isCancelled else {
                await MainActor.run {
                    self.finishAttempt()
                    self.cleanupDraftFiles()
                }
                return
            }

            let request = ShareSendRequestPayload(
                dataDir: session.dataDir.path,
                ownerNsec: session.account.ownerNsec,
                ownerPubkeyHex: session.account.ownerPubkeyHex,
                deviceNsec: session.account.deviceNsec,
                chatIds: resolvedChatIds,
                text: payload.text,
                attachments: prepared?.inputs ?? [],
                retryEventIds: retryEventIds
            )
            let result = await handle.send(request)

            guard !handle.isCancelled && !Task.isCancelled else {
                await MainActor.run {
                    self.finishAttempt()
                    self.cleanupDraftFiles()
                }
                return
            }

            switch result.status {
            case .sent:
                await MainActor.run {
                    donatedEntries.forEach(self.donateChatInteraction)
                    postShareExtensionDarwinNotification(shareExtensionStorageUpdatedNotificationName)
                    self.finishAttempt()
                    self.cleanupDraftFiles()
                    self.complete()
                }
            case .appActive:
                if !retryEventIds.isEmpty {
                    // Messages and ratchet state were already committed on disk during the
                    // first attempt. Signal the active main app to reload and retry pending
                    // publishes instead of handing off a fresh payload that would duplicate them.
                    await MainActor.run {
                        donatedEntries.forEach(self.donateChatInteraction)
                        postShareExtensionDarwinNotification(shareExtensionStorageUpdatedNotificationName)
                        self.finishAttempt()
                        self.cleanupDraftFiles()
                        self.complete()
                    }
                    return
                }
                await MainActor.run {
                    self.titleLabel.text = "Sending..."
                    self.statusLabel.text = "Sending..."
                    self.progressView.isHidden = true
                }
                let handoff = await handOffShareToActiveApp(
                    payload: payload,
                    draftFiles: draftDirectory,
                    isCancelled: { handle.isCancelled }
                )
                guard !handle.isCancelled && !Task.isCancelled else {
                    await MainActor.run {
                        self.finishAttempt()
                        self.cleanupDraftFiles()
                    }
                    return
                }
                await MainActor.run {
                    self.finishAttempt()
                    if handoff?.ok == true {
                        donatedEntries.forEach(self.donateChatInteraction)
                        self.cleanupDraftFiles()
                        self.complete()
                    } else {
                        self.showFailure(
                            message: handoff?.error ?? "Couldn’t send right now.",
                            retryEventIds: []
                        )
                    }
                }
            case .cancelled:
                await MainActor.run {
                    if !result.retryEventIds.isEmpty || !retryEventIds.isEmpty {
                        postShareExtensionDarwinNotification(shareExtensionStorageUpdatedNotificationName)
                    }
                    self.finishAttempt()
                    self.cleanupDraftFiles()
                    self.complete()
                }
            case .failed:
                await MainActor.run {
                    if !result.retryEventIds.isEmpty || !retryEventIds.isEmpty {
                        postShareExtensionDarwinNotification(shareExtensionStorageUpdatedNotificationName)
                    }
                    self.finishAttempt()
                    self.showFailure(
                        message: result.error ?? "Couldn’t send right now.",
                        retryEventIds: result.retryEventIds
                    )
                }
            }
        }
    }

    @MainActor
    private func finishAttempt() {
        isSending = false
        activeSendHandle = nil
        sendTask = nil
    }

    @MainActor
    private func showSendingProgress(hasAttachments: Bool) {
        chatTable.isHidden = true
        searchBar.isHidden = true
        footerView.isHidden = true
        retryButton.isHidden = true
        doneButton.isHidden = true
        cancelButton.isHidden = false
        cancelButton.isEnabled = true
        titleLabel.text = hasAttachments ? "Uploading..." : "Sending..."
        statusLabel.text = hasAttachments ? "Preparing..." : "Sending..."
        statusLabel.isHidden = false
        progressView.progress = 0
        progressView.isHidden = true
        activityIndicator.isHidden = false
        activityIndicator.startAnimating()
        updateActionButtons()
    }

    @MainActor
    private func updateSendProgress(phase: String, bytesDone: UInt64, bytesTotal: UInt64) {
        guard isSending else { return }
        let isUploading = phase == "uploading"
        titleLabel.text = isUploading ? "Uploading..." : "Sending..."
        if bytesTotal > 0 {
            let clamped = min(bytesDone, bytesTotal)
            progressView.isHidden = false
            progressView.setProgress(Float(clamped) / Float(bytesTotal), animated: true)
            if isUploading && clamped > 0 && clamped < bytesTotal {
                let doneText = ByteCountFormatter.string(fromByteCount: Int64(clamped), countStyle: .file)
                let totalText = ByteCountFormatter.string(fromByteCount: Int64(bytesTotal), countStyle: .file)
                statusLabel.text = "Uploading \(doneText) of \(totalText)"
            } else {
                statusLabel.text = isUploading ? "Uploading..." : "Sending..."
            }
        } else {
            progressView.isHidden = true
            statusLabel.text = isUploading ? "Uploading..." : "Sending..."
        }
    }

    @MainActor
    private func showFailure(message: String, retryEventIds: [String]) {
        lastAttempt?.retryEventIds = retryEventIds
        activityIndicator.stopAnimating()
        activityIndicator.isHidden = true
        progressView.isHidden = true
        chatTable.isHidden = true
        searchBar.isHidden = true
        footerView.isHidden = true
        doneButton.isHidden = true
        cancelButton.isHidden = false
        cancelButton.isEnabled = true
        titleLabel.text = "Couldn’t send"
        statusLabel.text = message
        statusLabel.isHidden = false
        retryButton.isHidden = false
        updateActionButtons()
    }

    @MainActor
    private func showTerminalNotice(title: String, message: String?) {
        activityIndicator.stopAnimating()
        activityIndicator.isHidden = true
        progressView.isHidden = true
        chatTable.isHidden = true
        searchBar.isHidden = true
        footerView.isHidden = true
        retryButton.isHidden = true
        cancelButton.isHidden = false
        titleLabel.text = title
        statusLabel.text = message
        statusLabel.isHidden = (message == nil)
        doneButton.isHidden = false
        updateActionButtons()
    }

    private func cleanupDraftFiles() {
        if let draftFiles {
            try? FileManager.default.removeItem(at: draftFiles)
            self.draftFiles = nil
        }
    }

    private func toggleChatSelection(_ entry: ShareSuggestionEntry, at indexPath: IndexPath) {
        if selectedChatIds.contains(entry.chatId) {
            selectedChatIds.remove(entry.chatId)
        } else {
            selectedChatIds.insert(entry.chatId)
        }
        chatTable.reloadRows(at: [indexPath], with: .none)
        updateActionButtons()
    }

    private func updateActionButtons() {
        let count = selectedChatIds.count
        let enabled = !isSending && count > 0 && stagedPayload != nil
        var sendConfig = sendButton.configuration ?? UIButton.Configuration.filled()
        sendConfig.title = nil
        sendConfig.image = UIImage(systemName: "arrow.up")
        sendConfig.imagePlacement = .leading
        sendConfig.cornerStyle = .capsule
        sendConfig.contentInsets = NSDirectionalEdgeInsets(top: 0, leading: 0, bottom: 0, trailing: 0)
        sendConfig.baseForegroundColor = enabled ? .white : .secondaryLabel
        sendConfig.baseBackgroundColor = enabled ? ShareColors.action : ShareColors.disabledControl
        sendButton.configuration = sendConfig
        sendButton.isEnabled = enabled
        sendButton.accessibilityLabel = count > 1 ? "Send \(count)" : "Send"

        let names = suggestions
            .filter { selectedChatIds.contains($0.chatId) }
            .map { shareDisplayName(for: $0) }
            .joined(separator: ", ")
        selectedNamesLabel.text = names.isEmpty ? " " : names
        selectedNamesLabel.textColor = names.isEmpty ? .secondaryLabel : .label
        selectedNamesScrollView.isAccessibilityElement = !names.isEmpty
        selectedNamesScrollView.accessibilityLabel = names
    }

    private func readSuggestions() -> [ShareSuggestionEntry] {
        guard let container = FileManager.default.containerURL(
            forSecurityApplicationGroupIdentifier: shareExtensionAppGroupIdentifier
        ) else {
            return []
        }
        let url = container.appendingPathComponent("share-suggestions.json")
        guard let data = try? Data(contentsOf: url),
              let entries = try? JSONDecoder().decode([ShareSuggestionEntry].self, from: data) else {
            return []
        }
        return entries
    }

    private func stageShareToDisk(suggestedChatId: String?) async -> StoredSharePayload? {
        let shareID = UUID().uuidString
        let filesDir = FileManager.default.temporaryDirectory.appendingPathComponent("\(shareID)-files", isDirectory: true)
        draftFiles = filesDir

        do {
            try FileManager.default.createDirectory(at: filesDir, withIntermediateDirectories: true)
        } catch {
            return nil
        }

        guard let collected = await collectSharedItems(filesDir: filesDir),
              !collected.text.isEmpty || !collected.attachments.isEmpty else {
            try? FileManager.default.removeItem(at: filesDir)
            return nil
        }
        return StoredSharePayload(
            id: shareID,
            text: collected.text,
            attachments: collected.attachments,
            suggestedChatId: suggestedChatId,
            suggestedChatIds: suggestedChatId.map { [$0] },
            autoSend: suggestedChatId != nil
        )
    }

    private func collectSharedItems(filesDir: URL) async -> (text: String, attachments: [StoredShareAttachment])? {
        var textParts = [String]()
        var attachments = [StoredShareAttachment]()

        let inputItems = extensionContext?.inputItems.compactMap { $0 as? NSExtensionItem } ?? []
        for item in inputItems {
            for provider in item.attachments ?? [] {
                if let imageType = provider.registeredTypeIdentifiers.first(where: { UTType($0)?.conforms(to: .image) == true }) {
                    guard let photo = await copyAttachment(from: provider, to: filesDir, type: imageType) else { return nil }
                    attachments.append(photo)
                    continue
                }
                if let urlText = await provider.sharedURLText() {
                    textParts.append(urlText)
                    continue
                }
                if let plainText = await loadPlainText(from: provider) {
                    textParts.append(plainText)
                    continue
                }
                if let attachment = await copyAttachment(from: provider, to: filesDir) {
                    attachments.append(attachment)
                }
            }
        }

        return (textParts.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines), attachments)
    }

    private var suggestedChatIdFromIntent: String? {
        let chatId = (extensionContext?.intent as? INSendMessageIntent)?
            .conversationIdentifier?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        return chatId?.isEmpty == false ? chatId : nil
    }

    private func donateSuggestedInteraction() {
        guard let intent = extensionContext?.intent as? INSendMessageIntent,
              let chatId = suggestedChatIdFromIntent else {
            return
        }
        let interaction = INInteraction(intent: intent, response: nil)
        interaction.direction = .outgoing
        interaction.identifier = "share-extension-\(chatId)-\(Int(Date().timeIntervalSince1970))"
        interaction.groupIdentifier = "iris-chat-share-suggestions"
        interaction.donate(completion: nil)
    }

    private func donateChatInteraction(_ entry: ShareSuggestionEntry) {
        let chatId = entry.chatId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !chatId.isEmpty else { return }
        let displayName = entry.displayName.trimmingCharacters(in: .whitespacesAndNewlines)
        let title = displayName.isEmpty ? "Chat" : displayName
        let recipient = INPerson(
            personHandle: INPersonHandle(value: chatId, type: .unknown),
            nameComponents: nil,
            displayName: title,
            image: entry.avatarData.map { INImage(imageData: $0) },
            contactIdentifier: nil,
            customIdentifier: chatId,
            isContactSuggestion: false,
            suggestionType: .instantMessageAddress
        )
        let groupName = entry.isGroup ? INSpeakableString(spokenPhrase: title) : nil
        let intent = INSendMessageIntent(
            recipients: entry.isGroup ? nil : [recipient],
            outgoingMessageType: .outgoingMessageText,
            content: nil,
            speakableGroupName: groupName,
            conversationIdentifier: chatId,
            serviceName: "Iris Chat",
            sender: nil,
            attachments: nil
        )
        if entry.isGroup, let data = entry.avatarData {
            intent.setImage(INImage(imageData: data), forParameterNamed: \.speakableGroupName)
        }
        let interaction = INInteraction(intent: intent, response: nil)
        interaction.direction = .outgoing
        interaction.identifier = "share-extension-pick-\(chatId)-\(Int(Date().timeIntervalSince1970))"
        interaction.groupIdentifier = "iris-chat-share-suggestions"
        interaction.donate(completion: nil)
    }

    private func loadPlainText(from provider: NSItemProvider) async -> String? {
        guard provider.hasItemConformingToTypeIdentifier(UTType.plainText.identifier) ||
            provider.hasItemConformingToTypeIdentifier(UTType.text.identifier) else {
            return nil
        }
        let type = provider.hasItemConformingToTypeIdentifier(UTType.plainText.identifier)
            ? UTType.plainText.identifier
            : UTType.text.identifier
        return await withCheckedContinuation { continuation in
            provider.loadItem(forTypeIdentifier: type, options: nil) { item, _ in
                if let url = item as? URL, url.isFileURL {
                    continuation.resume(returning: nil)
                } else if let nsurl = item as? NSURL, (nsurl as URL).isFileURL {
                    continuation.resume(returning: nil)
                } else if let string = item as? String {
                    continuation.resume(returning: string)
                } else if let data = item as? Data {
                    continuation.resume(returning: String(data: data, encoding: .utf8))
                } else {
                    continuation.resume(returning: nil)
                }
            }
        }
    }

    private func copyAttachment(from provider: NSItemProvider, to filesDir: URL, type preferredType: String? = nil) async -> StoredShareAttachment? {
        let type = preferredType
            ?? provider.registeredTypeIdentifiers.first {
                $0 != UTType.url.identifier &&
                    $0 != UTType.plainText.identifier &&
                    $0 != UTType.text.identifier
            }
            ?? provider.registeredTypeIdentifiers.first {
                $0 == UTType.plainText.identifier || $0 == UTType.text.identifier
            }
        guard let type else {
            return nil
        }
        let suggestedName = provider.suggestedName.flatMap {
            let trimmed = $0.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        }
        let fallbackExtension = UTType(type)?.preferredFilenameExtension
        let copiedFile = await withCheckedContinuation { continuation in
            provider.loadFileRepresentation(forTypeIdentifier: type) { sourceURL, _ in
                if let sourceURL {
                    continuation.resume(
                        returning: copySharedAttachment(
                            from: sourceURL,
                            to: filesDir,
                            suggestedName: suggestedName,
                            fallbackExtension: fallbackExtension
                        )
                    )
                    return
                }
                continuation.resume(returning: nil)
            }
        }
        if let copiedFile {
            return copiedFile
        }
        if let preferredType, let ext = UTType(preferredType)?.preferredFilenameExtension {
            let saved: StoredShareAttachment? = await withCheckedContinuation { continuation in
                provider.loadDataRepresentation(forTypeIdentifier: preferredType) { data, _ in
                    let name = safeFilename(suggestedName, fallbackExtension: ext)
                    let destination = uniqueDestination(in: filesDir, filename: name)
                    guard let data, !data.isEmpty, (try? data.write(to: destination, options: .atomic)) != nil else {
                        continuation.resume(returning: nil)
                        return
                    }
                    continuation.resume(returning: StoredShareAttachment(path: destination.path, filename: destination.lastPathComponent))
                }
            }
            if let saved { return saved }
        }
        return await withCheckedContinuation { continuation in
            provider.loadItem(forTypeIdentifier: type, options: nil) { item, _ in
                var fileURL: URL?
                if let url = item as? URL, url.isFileURL {
                    fileURL = url
                } else if let nsurl = item as? NSURL, (nsurl as URL).isFileURL {
                    fileURL = nsurl as URL
                }
                if let sourceURL = fileURL {
                    continuation.resume(
                        returning: copySharedAttachment(
                            from: sourceURL,
                            to: filesDir,
                            suggestedName: suggestedName,
                            fallbackExtension: fallbackExtension
                        )
                    )
                } else {
                    continuation.resume(returning: nil)
                }
            }
        }
    }

    private func complete() {
        extensionContext?.completeRequest(returningItems: nil)
    }
}

extension ShareViewController: UITableViewDataSource, UITableViewDelegate {
    func tableView(_ tableView: UITableView, numberOfRowsInSection section: Int) -> Int {
        filteredSuggestions.count
    }

    func tableView(_ tableView: UITableView, cellForRowAt indexPath: IndexPath) -> UITableViewCell {
        let cell = tableView.dequeueReusableCell(
            withIdentifier: ShareChatCell.reuseId,
            for: indexPath
        ) as? ShareChatCell ?? ShareChatCell(style: .default, reuseIdentifier: ShareChatCell.reuseId)
        let entry = filteredSuggestions[indexPath.row]
        cell.configure(with: entry, selected: selectedChatIds.contains(entry.chatId))
        return cell
    }

    func tableView(_ tableView: UITableView, viewForHeaderInSection section: Int) -> UIView? {
        guard !filteredSuggestions.isEmpty else { return nil }
        let header = tableView.dequeueReusableHeaderFooterView(withIdentifier: ShareSectionHeaderView.reuseId)
            as? ShareSectionHeaderView ?? ShareSectionHeaderView(reuseIdentifier: ShareSectionHeaderView.reuseId)
        header.configure(title: "Chats")
        return header
    }

    func tableView(_ tableView: UITableView, heightForHeaderInSection section: Int) -> CGFloat {
        filteredSuggestions.isEmpty ? .leastNormalMagnitude : 34
    }

    func tableView(_ tableView: UITableView, didSelectRowAt indexPath: IndexPath) {
        tableView.deselectRow(at: indexPath, animated: true)
        toggleChatSelection(filteredSuggestions[indexPath.row], at: indexPath)
    }
}

extension ShareViewController: UISearchBarDelegate {
    func searchBar(_ searchBar: UISearchBar, textDidChange searchText: String) {
        self.searchText = searchText
        chatTable.reloadData()
    }

    func searchBarSearchButtonClicked(_ searchBar: UISearchBar) {
        searchBar.resignFirstResponder()
    }
}
