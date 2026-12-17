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
import CoreTransferable
import PhotosUI
#endif

let irisSourceURL = URL(string: "https://git.iris.to/#/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/iris-chat-rs")!
let irisSourceLabel = "Iris Chat source code"
let irisPrivacyURL = URL(string: "https://chat.iris.to/privacy")!
let irisTermsURL = URL(string: "https://chat.iris.to/terms")!
let irisChildSafetyURL = URL(string: "https://chat.iris.to/csae")!
let irisSupportEmail = "irismessenger@pm.me"
let irisTermsAcceptedDefaultsKey = "legal.termsAccepted.v1"
let chatListRelativeTimeTicker = Timer.publish(every: 30, tolerance: 5, on: .main, in: .common).autoconnect()
func irisChatProfileURL(npub: String) -> URL {
    URL(string: "https://chat.iris.to/#/\(npub)")!
}
let disappearingMessageOptions: [(String, UInt64?)] = [
    ("Off", nil),
    ("5 minutes", 300),
    ("1 hour", 3_600),
    ("24 hours", 86_400),
    ("1 week", 604_800),
    ("1 month", 2_592_000),
    ("3 months", 7_776_000),
]

// Compact label for the chat header subtitle when disappearing-messages is
// on. Tries the canonical menu options first so the wording matches what
// the user picked, then falls back to a generic unit-based string for any
// odd value that arrives over the wire.
func irisDisappearingLabel(seconds: UInt64) -> String {
    for (label, value) in disappearingMessageOptions {
        if let v = value, v == seconds {
            return label
        }
    }
    if seconds < 3_600 { return "\(seconds / 60) min" }
    if seconds < 86_400 { return "\(seconds / 3_600) h" }
    if seconds < 604_800 { return "\(seconds / 86_400) d" }
    if seconds < 2_592_000 { return "\(seconds / 604_800) wk" }
    return "\(seconds / 2_592_000) mo"
}

func hasHttpPicture(_ url: String?) -> Bool {
    guard let trimmed = url?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
        return false
    }
    return trimmed.hasPrefix("http://") || trimmed.hasPrefix("https://")
}

func hasHashtreePicture(_ url: String?) -> Bool {
    guard let trimmed = url?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
        return false
    }
    return trimmed.hasPrefix("htree://") || trimmed.hasPrefix("nhash://")
}

#if os(iOS)
struct IrisCameraImagePicker: UIViewControllerRepresentable {
    let onPick: (URL) -> Void

    @Environment(\.dismiss) private var dismiss

    func makeCoordinator() -> Coordinator {
        Coordinator(onPick: onPick, dismiss: dismiss)
    }

    func makeUIViewController(context: Context) -> UIImagePickerController {
        let picker = UIImagePickerController()
        picker.sourceType = .camera
        picker.mediaTypes = ["public.image"]
        picker.delegate = context.coordinator
        return picker
    }

    func updateUIViewController(_ uiViewController: UIImagePickerController, context: Context) {}

    @MainActor
    final class Coordinator: NSObject, UINavigationControllerDelegate, UIImagePickerControllerDelegate {
        private let onPick: (URL) -> Void
        private let dismiss: DismissAction
        private var preparationTask: Task<Void, Never>?
        private weak var preparationIndicator: UIActivityIndicatorView?
        private var isFinished = false

        init(onPick: @escaping (URL) -> Void, dismiss: DismissAction) {
            self.onPick = onPick
            self.dismiss = dismiss
        }

        deinit {
            preparationTask?.cancel()
        }

        func imagePickerController(
            _ picker: UIImagePickerController,
            didFinishPickingMediaWithInfo info: [UIImagePickerController.InfoKey: Any]
        ) {
            guard !isFinished, preparationTask == nil else { return }
            guard let image = info[.originalImage] as? UIImage else {
                isFinished = true
                dismiss()
                return
            }

            showPreparationIndicator(in: picker.view)
            preparationTask = Task { [weak self] in
                let url = await Self.prepareImage(image)
                guard let self, !Task.isCancelled, !self.isFinished else {
                    await Self.removePreparedImage(at: url)
                    return
                }
                self.preparationTask = nil
                self.preparationIndicator?.removeFromSuperview()
                self.isFinished = true
                if let url {
                    self.onPick(url)
                }
                self.dismiss()
            }
        }

        func imagePickerControllerDidCancel(_ picker: UIImagePickerController) {
            guard !isFinished else { return }
            isFinished = true
            preparationTask?.cancel()
            preparationTask = nil
            preparationIndicator?.removeFromSuperview()
            dismiss()
        }

        private func showPreparationIndicator(in view: UIView) {
            let indicator = UIActivityIndicatorView(style: .large)
            indicator.translatesAutoresizingMaskIntoConstraints = false
            indicator.backgroundColor = .secondarySystemBackground
            indicator.layer.cornerRadius = 16
            indicator.isAccessibilityElement = true
            indicator.accessibilityLabel = "Adding photo"
            view.addSubview(indicator)
            NSLayoutConstraint.activate([
                indicator.centerXAnchor.constraint(equalTo: view.centerXAnchor),
                indicator.centerYAnchor.constraint(equalTo: view.centerYAnchor),
                indicator.widthAnchor.constraint(equalToConstant: 72),
                indicator.heightAnchor.constraint(equalToConstant: 72),
            ])
            indicator.startAnimating()
            preparationIndicator = indicator
        }

        nonisolated private static func prepareImage(_ image: UIImage) async -> URL? {
            guard !Task.isCancelled,
                  let data = image.jpegData(compressionQuality: 0.92),
                  !Task.isCancelled else { return nil }
            let directory = FileManager.default.temporaryDirectory
                .appendingPathComponent("iris-camera-picks", isDirectory: true)
            let url = directory.appendingPathComponent("\(UUID().uuidString).jpg")
            do {
                try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
                try data.write(to: url, options: [.atomic])
                return url
            } catch {
                return nil
            }
        }

        nonisolated private static func removePreparedImage(at url: URL?) async {
            guard let url else { return }
            try? FileManager.default.removeItem(at: url)
        }
    }
}
#endif

#if canImport(PhotosUI)
func irisPickedMediaExtension(
    transferredURL: URL?,
    supportedContentTypes: [UTType]
) -> String {
    if let ext = transferredURL?.pathExtension.trimmingCharacters(in: .whitespacesAndNewlines),
       !ext.isEmpty {
        return ext.lowercased()
    }
    for type in supportedContentTypes {
        if let ext = type.preferredFilenameExtension?.trimmingCharacters(in: .whitespacesAndNewlines),
           !ext.isEmpty {
            return ext.lowercased()
        }
    }
    if supportedContentTypes.contains(where: { $0.conforms(to: .movie) || $0.conforms(to: .audiovisualContent) }) {
        return "mov"
    }
    if supportedContentTypes.contains(where: { $0.conforms(to: .image) }) {
        return "jpg"
    }
    return "bin"
}

private struct IrisPickedMediaFile: Transferable, Sendable {
    let url: URL

    static var transferRepresentation: some TransferRepresentation {
        FileRepresentation(importedContentType: .item) { received in
            let directory = FileManager.default.temporaryDirectory
                .appendingPathComponent("iris-media-imports", isDirectory: true)
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            let ext = received.file.pathExtension.trimmingCharacters(in: .whitespacesAndNewlines)
            let filename = ext.isEmpty ? UUID().uuidString : "\(UUID().uuidString).\(ext)"
            let destination = directory.appendingPathComponent(filename)
            try FileManager.default.copyItem(at: received.file, to: destination)
            return Self(url: destination)
        }
    }
}

func irisPreparePickedMediaFile(
    at sourceURL: URL,
    supportedContentTypes: [UTType],
    directoryName: String,
    fileManager: FileManager = .default
) -> URL? {
    defer { try? fileManager.removeItem(at: sourceURL) }
    let ext = irisPickedMediaExtension(
        transferredURL: sourceURL,
        supportedContentTypes: supportedContentTypes
    )
    let directory = fileManager.temporaryDirectory
        .appendingPathComponent(directoryName, isDirectory: true)
    do {
        try fileManager.createDirectory(at: directory, withIntermediateDirectories: true)
        let probeFilename = "picked.\(ext)"
        if let photo = try irisSharedPhotoForConversion(at: sourceURL, filename: probeFilename) {
            let destination = directory.appendingPathComponent("\(UUID().uuidString).jpg")
            do {
                try irisWriteSharedPhoto(photo, to: destination)
                return destination
            } catch {
                try? fileManager.removeItem(at: destination)
                return nil
            }
        }
        let destination = directory.appendingPathComponent("\(UUID().uuidString).\(ext)")
        try fileManager.moveItem(at: sourceURL, to: destination)
        return destination
    } catch {
        return nil
    }
}

func loadPickedPhotoItem(_ item: PhotosPickerItem, directoryName: String) async -> URL? {
    if let transferred = try? await item.loadTransferable(type: IrisPickedMediaFile.self) {
        return irisPreparePickedMediaFile(
            at: transferred.url,
            supportedContentTypes: item.supportedContentTypes,
            directoryName: directoryName
        )
    }
    // Never load videos into RAM via Data.self; only allow a Data fallback for
    // non-video items when a file representation is unavailable.
    let isVideo = item.supportedContentTypes.contains {
        $0.conforms(to: .movie) || $0.conforms(to: .audiovisualContent)
    }
    guard !isVideo,
          let data = try? await item.loadTransferable(type: Data.self) else {
        return nil
    }
    let ext = irisPickedMediaExtension(
        transferredURL: nil,
        supportedContentTypes: item.supportedContentTypes
    )
    guard let prepared = irisPreparePickedPhoto(data: data, filenameExtension: ext) else {
        return nil
    }
    let directory = FileManager.default.temporaryDirectory
        .appendingPathComponent(directoryName, isDirectory: true)
    try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    let url = directory.appendingPathComponent("\(UUID().uuidString).\(prepared.filenameExtension)")
    do {
        try prepared.data.write(to: url, options: [.atomic])
        return url
    } catch {
        return nil
    }
}
#endif

func irisMailtoURL(to email: String, subject: String, body: String) -> URL? {
    var components = URLComponents()
    components.scheme = "mailto"
    components.path = email
    components.queryItems = [
        URLQueryItem(name: "subject", value: subject),
        URLQueryItem(name: "body", value: body),
    ]
    return components.url
}

@MainActor
private func irisCopyReportDetails(manager: AppManager, body: String) {
    let fallback = """
    To: \(irisSupportEmail)
    Subject: Iris Chat user report

    \(body)
    """
    PlatformClipboard.setString(fallback)
    manager.toasts.show("Report details copied")
}

@MainActor
func irisReportUser(
    manager: AppManager,
    chatId: String,
    displayName: String,
    block: Bool
) {
    if block {
        manager.setUserBlocked(chatId, blocked: true)
    }

    let userId = peerInputToNpub(input: chatId)
    let body = """
    Reported user: \(displayName)
    User ID: \(userId)
    App: Iris Chat \(manager.buildSummaryText())

    What happened:
    """
    guard let url = irisMailtoURL(
        to: irisSupportEmail,
        subject: "Iris Chat user report",
        body: body
    ) else {
        irisCopyReportDetails(manager: manager, body: body)
        return
    }
    PlatformExternalURL.open(url) { opened in
        guard !opened else { return }
        Task { @MainActor in
            irisCopyReportDetails(manager: manager, body: body)
        }
    }
}

/// Identifies the chat the message-request safety dialog is acting on.
/// `Identifiable` lets `.confirmationDialog(item:)` rebuild the sheet
/// when the user changes target without a separate `isPresented` flag.
struct MessageRequestActionTarget: Identifiable {
    let chatId: String
    let displayName: String
    var id: String { chatId }
}

/// Message-request safety actions stay beside Accept so report/block are
/// reachable before a stranger is accepted.
struct MessageRequestSafetyModifier: ViewModifier {
    @Binding var blockTarget: MessageRequestActionTarget?
    @Binding var reportTarget: MessageRequestActionTarget?
    @Binding var deleteTarget: MessageRequestActionTarget?
    let manager: AppManager

    func body(content: Content) -> some View {
        content
        .confirmationDialog(
            blockTarget.map { "Block \($0.displayName)?" } ?? "Block?",
            isPresented: Binding(
                get: { blockTarget != nil },
                set: { presented in
                    if !presented { blockTarget = nil }
                }
            ),
            titleVisibility: .visible,
            presenting: blockTarget,
            actions: { item in
                Button("Block", role: .destructive) {
                    manager.setUserBlocked(item.chatId, blocked: true)
                    blockTarget = nil
                }
                .accessibilityIdentifier("messageRequestBlockConfirmKeep")
                Button("Block and report", role: .destructive) {
                    blockTarget = nil
                    irisReportUser(
                        manager: manager,
                        chatId: item.chatId,
                        displayName: item.displayName,
                        block: true
                    )
                }
                .accessibilityIdentifier("messageRequestBlockAndReportButton")
                Button("Delete chat", role: .destructive) {
                    blockTarget = nil
                    deleteTarget = item
                }
                .accessibilityIdentifier("messageRequestBlockDeleteChatButton")
                Button("Cancel", role: .cancel) {
                    blockTarget = nil
                }
                .accessibilityIdentifier("messageRequestBlockCancelButton")
            },
            message: { _ in
                Text("Their new messages and calls will be blocked. Your chat history will be kept.")
            }
        )
        .confirmationDialog(
            reportTarget.map { "Block and report \($0.displayName)?" } ?? "Block and report?",
            isPresented: Binding(
                get: { reportTarget != nil },
                set: { presented in
                    if !presented { reportTarget = nil }
                }
            ),
            titleVisibility: .visible,
            presenting: reportTarget,
            actions: { item in
                Button("Block and report", role: .destructive) {
                    reportTarget = nil
                    irisReportUser(
                        manager: manager,
                        chatId: item.chatId,
                        displayName: item.displayName,
                        block: true
                    )
                }
                .accessibilityIdentifier("messageRequestBlockAndReportConfirmButton")
                Button("Delete chat", role: .destructive) {
                    reportTarget = nil
                    deleteTarget = item
                }
                .accessibilityIdentifier("messageRequestBlockAndReportDeleteChatButton")
                Button("Cancel", role: .cancel) {
                    reportTarget = nil
                }
                .accessibilityIdentifier("messageRequestBlockAndReportCancelButton")
            },
            message: { _ in
                Text("Their new messages and calls will be blocked, and a report prepared for support. Your chat history will be kept.")
            }
        )
        .confirmationDialog(
            deleteTarget.map { "Delete chat with \($0.displayName)?" } ?? "Delete chat?",
            isPresented: Binding(
                get: { deleteTarget != nil },
                set: { presented in
                    if !presented { deleteTarget = nil }
                }
            ),
            titleVisibility: .visible,
            presenting: deleteTarget,
            actions: { item in
                Button("Delete chat", role: .destructive) {
                    manager.dispatch(.deleteChat(chatId: item.chatId))
                    manager.navigateBack()
                    deleteTarget = nil
                }
                .accessibilityIdentifier("messageRequestDeleteChatConfirmButton")
                Button("Cancel", role: .cancel) {
                    deleteTarget = nil
                }
                .accessibilityIdentifier("messageRequestDeleteChatCancelButton")
            },
            message: { _ in
                Text("This removes the chat from this device. No notification is sent.")
            }
        )
    }
}

func proxiedImageURL(
    _ rawURL: String?,
    preferences: PreferencesSnapshot,
    width: UInt32? = nil,
    height: UInt32? = nil,
    square: Bool = false
) -> String? {
    guard let rawURL else {
        return nil
    }
    let trimmed = rawURL.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty else {
        return nil
    }
    return proxiedImageUrl(
        originalSrc: trimmed,
        preferences: preferences,
        width: width,
        height: height,
        square: square
    )
}

enum SecretExportKind: Identifiable {
    case owner

    var id: String {
        switch self {
        case .owner: return "owner"
        }
    }
}

enum SettingsFocusSection: Hashable {
    case messageServers
    case messaging
}

#if os(iOS)
/// Posted with a `SettingsFocusSection` in `userInfo["focus"]` (or
/// `nil`) when a deep child wants the settings sheet opened on a
/// specific page. `IrisRoot` listens and flips its `@State`.
let irisOpenSettingsNotification = Notification.Name("fi.siriusbusiness.irischat.open-settings")
#endif

enum SettingsPage: String, CaseIterable, Identifiable {
    case profile
    case general
    case devices
    case messaging
    case notifications
    case media
    case nearby
    case messageServers
    case security
    case updates
    case about
    case legal
    case support
    case accountData

    var id: String { rawValue }

    var title: String {
        switch self {
        case .profile: return "Profile"
        case .general: return "General"
        case .devices: return "Devices"
        case .messaging: return "Messaging"
        case .notifications: return "Notifications"
        case .media: return "Media"
        case .nearby: return "Nearby"
        case .messageServers: return "Message servers"
        case .security: return "Keys"
        case .updates: return "Updates"
        case .about: return "About"
        case .legal: return "Legal"
        case .support: return "Support"
        case .accountData: return "Account data"
        }
    }

    var systemImage: String {
        switch self {
        case .profile: return "person.crop.circle.fill"
        case .general: return "gearshape.fill"
        case .devices: return "laptopcomputer.and.iphone"
        case .messaging: return "bubble.left.and.bubble.right.fill"
        case .notifications: return "bell.fill"
        case .media: return "photo.fill"
        case .nearby: return "dot.radiowaves.left.and.right"
        case .messageServers: return "server.rack"
        case .security: return "key.fill"
        case .updates: return "arrow.down.circle.fill"
        case .about: return "info.circle.fill"
        case .legal: return "doc.text.fill"
        case .support: return "wrench.and.screwdriver.fill"
        case .accountData: return "trash.fill"
        }
    }

    var accessibilityID: String {
        switch self {
        case .profile: return "settingsProfileRow"
        case .general: return "settingsGeneralRow"
        case .devices: return "settingsDevicesRow"
        case .messaging: return "settingsMessagingRow"
        case .notifications: return "settingsNotificationsRow"
        case .media: return "settingsMediaRow"
        case .nearby: return "settingsNearbyRow"
        case .messageServers: return "settingsMessageServersRow"
        case .security: return "settingsSecurityRow"
        case .updates: return "settingsUpdatesRow"
        case .about: return "settingsAboutRow"
        case .legal: return "settingsLegalRow"
        case .support: return "settingsSupportRow"
        case .accountData: return "settingsAccountDataRow"
        }
    }

    static var primaryMenuPages: [SettingsPage] {
        var pages: [SettingsPage] = []
        #if os(macOS)
        pages.append(.general)
        #endif
        pages.append(contentsOf: [
            .notifications,
            .messaging,
            .nearby,
            .devices,
            .security,
        ])
        return pages
    }

    static var infoMenuPages: [SettingsPage] {
        var pages: [SettingsPage] = []
        #if os(macOS)
        pages.append(.updates)
        #endif
        pages.append(contentsOf: [.support, .about])
        #if os(iOS)
        pages.append(.legal)
        #endif
        pages.append(.accountData)
        return pages
    }

    static var advancedMenuPages: [SettingsPage] {
        [.media, .messageServers]
    }
}
