import Foundation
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

func irisHtreeNhash(from rawURL: String?) -> String? {
    guard let rawURL else { return nil }
    let trimmed = rawURL.trimmingCharacters(in: .whitespacesAndNewlines)
    let prefix: String
    if trimmed.hasPrefix("htree://") {
        prefix = "htree://"
    } else if trimmed.hasPrefix("nhash://") {
        prefix = "nhash://"
    } else {
        return nil
    }
    let remainder = trimmed.dropFirst(prefix.count)
    return remainder.split(separator: "/", maxSplits: 1).first.map(String.init)
}

func irisCanOpenProfilePicture(_ rawURL: String?) -> Bool {
    guard let rawURL else { return false }
    let trimmed = rawURL.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty else { return false }
    return irisHtreeNhash(from: trimmed) != nil
        || trimmed.hasPrefix("http://")
        || trimmed.hasPrefix("https://")
}

private enum IrisAvatarProxyURLCache {
    private static let cache: NSCache<NSString, NSArray> = {
        let cache = NSCache<NSString, NSArray>()
        cache.countLimit = 1_000
        return cache
    }()

    static func key(originalSrc: String, preferences: PreferencesSnapshot, pixelSize: UInt32) -> NSString {
        var hasher = Hasher()
        hasher.combine(preferences)
        return "\(pixelSize)|\(hasher.finalize())|\(originalSrc)" as NSString
    }

    static func value(for key: NSString) -> [String]? {
        cache.object(forKey: key) as? [String]
    }

    static func store(_ value: [String], for key: NSString) {
        cache.setObject(value as NSArray, forKey: key)
    }
}

func irisHttpAvatarURLs(
    _ rawURL: String?,
    preferences: PreferencesSnapshot,
    pixelSize: CGFloat
) -> [String]? {
    guard let rawURL else { return nil }
    let trimmed = rawURL.trimmingCharacters(in: .whitespacesAndNewlines)
    guard trimmed.hasPrefix("http://") || trimmed.hasPrefix("https://") else {
        return nil
    }
    let dim = UInt32(max(1, pixelSize.rounded()))
    let cacheKey = IrisAvatarProxyURLCache.key(
        originalSrc: trimmed,
        preferences: preferences,
        pixelSize: dim
    )
    if let cached = IrisAvatarProxyURLCache.value(for: cacheKey) {
        return cached
    }
    let urls = imageLoadUrls(
        originalSrc: trimmed,
        preferences: preferences,
        width: dim,
        height: dim,
        square: true
    )
    IrisAvatarProxyURLCache.store(urls, for: cacheKey)
    return urls
}

enum IrisAvatarImageSource: Equatable {
    case hashtree(String)
    case http([String], originalURL: String, allowOriginalRedirects: Bool)

    var cacheKey: String {
        switch self {
        case .hashtree(let nhash): return "htree:\(nhash)"
        case .http(let urls, _, let redirects): return "http:\(redirects)|\(urls.joined(separator: "\u{1F}"))"
        }
    }
}

enum IrisAvatarImageCache {
    private static let cache: NSCache<NSString, PlatformImage> = {
        let cache = NSCache<NSString, PlatformImage>()
        cache.countLimit = 160
        cache.totalCostLimit = 24 * 1024 * 1024
        return cache
    }()

    static func image(for key: String) -> PlatformImage? {
        cache.object(forKey: key as NSString)
    }

    static func store(_ image: PlatformImage, for key: String) {
        cache.setObject(image, forKey: key as NSString, cost: irisAvatarImageCost(image))
    }
}

private let maxHttpAvatarBytes = 10 * 1024 * 1024

func loadIrisHttpAvatarImage(
    urls: [String],
    originalURL: String,
    allowOriginalRedirects: Bool = false,
    maxPixelSize: Int,
    session: URLSession = .shared
) async -> PlatformImage? {
    for urlString in urls {
        guard !Task.isCancelled else { return nil }
        guard let url = URL(string: urlString) else { continue }
        do {
            let redirectDelegate = allowOriginalRedirects && urlString == originalURL
                ? nil : IrisImageProxyRedirectDelegate(origin: url)
            let (bytes, response) = try await session.bytes(for: URLRequest(url: url), delegate: redirectDelegate)
            guard !Task.isCancelled else { return nil }
            guard let response = response as? HTTPURLResponse,
                  (200..<300).contains(response.statusCode),
                  response.expectedContentLength <= Int64(maxHttpAvatarBytes) else {
                continue
            }
            var data = Data()
            if response.expectedContentLength > 0 {
                data.reserveCapacity(Int(response.expectedContentLength))
            }
            var exceeded = false
            for try await byte in bytes {
                if data.count >= maxHttpAvatarBytes {
                    exceeded = true
                    break
                }
                data.append(byte)
            }
            guard !exceeded,
                  !Task.isCancelled,
                  let image = await loadIrisAvatarImage(data: data, maxPixelSize: maxPixelSize) else {
                continue
            }
            return image
        } catch {
            if Task.isCancelled || (error as? URLError)?.code == .cancelled {
                return nil
            }
        }
    }
    return nil
}

private final class IrisImageProxyRedirectDelegate: NSObject, URLSessionTaskDelegate, @unchecked Sendable {
    private let origin: URL
    private var redirectCount = 0

    init(origin: URL) { self.origin = origin }

    func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping (URLRequest?) -> Void
    ) {
        guard redirectCount < 5, let target = request.url,
              target.scheme?.lowercased() == origin.scheme?.lowercased(),
              target.host?.lowercased() == origin.host?.lowercased(),
              effectivePort(target) == effectivePort(origin) else {
            completionHandler(nil)
            return
        }
        redirectCount += 1
        completionHandler(request)
    }

    private func effectivePort(_ url: URL) -> Int? {
        url.port ?? (url.scheme?.lowercased() == "https" ? 443 : 80)
    }
}

func irisAvatarImageCost(_ image: PlatformImage) -> Int {
    #if os(iOS)
    let width = max(1, Int(image.size.width * image.scale))
    let height = max(1, Int(image.size.height * image.scale))
    return width * height * 4
    #elseif os(macOS)
    let width = max(1, Int(image.size.width))
    let height = max(1, Int(image.size.height))
    return width * height * 4
    #else
    return 1
    #endif
}

func irisAvatarImageSource(
    pictureUrl: String?,
    preferences: PreferencesSnapshot?,
    pixelSize: CGFloat
) -> IrisAvatarImageSource? {
    guard let pictureUrl else { return nil }
    if let nhash = irisHtreeNhash(from: pictureUrl) {
        return .hashtree(nhash)
    }
    guard let preferences,
          let httpURLs = irisHttpAvatarURLs(pictureUrl, preferences: preferences, pixelSize: pixelSize),
          !httpURLs.isEmpty else {
        return nil
    }
    return .http(
        httpURLs,
        originalURL: pictureUrl.trimmingCharacters(in: .whitespacesAndNewlines),
        allowOriginalRedirects: !preferences.imageProxyEnabled || preferences.imageProxyFallbackEnabled
    )
}

struct IrisAvatar: View {
    @Environment(\.irisAvatarContext) private var context
    private let appearance: IrisAvatarImage
    private let manager: AppManager?

    init(
        socialConnection: SocialConnectionSnapshot? = nil,
        ownerPubkeyHex: String? = nil,
        label: String = "",
        size: CGFloat = 42,
        emphasize: Bool = false,
        pictureUrl: String? = nil,
        preferences: PreferencesSnapshot? = nil,
        manager: AppManager? = nil,
        loadedImageIdentifier: String? = nil,
        showsNearbyBadge: Bool = true,
        groupSenderColorKey: String? = nil
    ) {
        self.manager = manager
        appearance = IrisAvatarImage(socialConnection: socialConnection, ownerPubkeyHex: ownerPubkeyHex,
            label: label, size: size, emphasize: emphasize, pictureUrl: pictureUrl, preferences: preferences,
            manager: manager, loadedImageIdentifier: loadedImageIdentifier, showsNearbyBadge: showsNearbyBadge,
            groupSenderColorKey: groupSenderColorKey)
    }

    @ViewBuilder var body: some View {
        if let owner = appearance.ownerPubkeyHex, !owner.isEmpty {
            if let context = context ?? manager.map({ IrisAvatarContext(manager: $0) }) {
                IrisUserAvatar(profiles: context.profiles, owner: owner, appearance: appearance, context: context)
                    .id(owner)
            } else {
                appearance.forUser(owner, profile: nil, context: nil)
            }
        } else {
            appearance
        }
    }
}

private struct IrisUserAvatar: View {
    @ObservedObject var profiles: IrisProfileStore
    let owner: String
    let appearance: IrisAvatarImage
    let context: IrisAvatarContext

    var body: some View {
        appearance.forUser(owner, profile: profiles[owner], context: context)
    }
}

private struct IrisAvatarImage: View {
    @Environment(\.irisPalette) private var palette
    @Environment(\.colorScheme) private var colorScheme

    let socialConnection: SocialConnectionSnapshot?
    let ownerPubkeyHex: String?
    let label: String
    let size: CGFloat
    let emphasize: Bool
    let pictureUrl: String?
    let preferences: PreferencesSnapshot?
    let manager: AppManager?
    let loadedImageIdentifier: String?
    let showsNearbyBadge: Bool
    let groupSenderColorKey: String?

    @State private var avatarImage: PlatformImage?
    @State private var loadedSourceKey: String?

    func forUser(_ owner: String, profile: IrisUserProfile?, context: IrisAvatarContext?) -> Self {
        Self(socialConnection: profile?.socialConnection, ownerPubkeyHex: owner,
             label: profile?.name ?? fallbackProfileNameForIdentity(owner), size: size,
             emphasize: emphasize, pictureUrl: profile?.pictureUrl, preferences: context?.preferences,
             manager: context?.manager, loadedImageIdentifier: loadedImageIdentifier,
             showsNearbyBadge: showsNearbyBadge, groupSenderColorKey: groupSenderColorKey)
    }

    init(
        socialConnection: SocialConnectionSnapshot? = nil,
        ownerPubkeyHex: String? = nil,
        label: String,
        size: CGFloat = 42,
        emphasize: Bool = false,
        pictureUrl: String? = nil,
        preferences: PreferencesSnapshot? = nil,
        manager: AppManager? = nil,
        loadedImageIdentifier: String? = nil,
        showsNearbyBadge: Bool = true,
        groupSenderColorKey: String? = nil
    ) {
        self.socialConnection = socialConnection
        self.ownerPubkeyHex = ownerPubkeyHex
        self.label = label
        self.size = size
        self.emphasize = emphasize
        self.pictureUrl = pictureUrl
        self.preferences = preferences
        self.manager = manager
        self.loadedImageIdentifier = loadedImageIdentifier
        self.showsNearbyBadge = showsNearbyBadge
        self.groupSenderColorKey = groupSenderColorKey
        let source = irisAvatarImageSource(
            pictureUrl: pictureUrl,
            preferences: preferences,
            pixelSize: size * 2
        )
        _avatarImage = State(initialValue: source.flatMap { IrisAvatarImageCache.image(for: $0.cacheKey) })
        _loadedSourceKey = State(initialValue: source?.cacheKey)
    }

    var body: some View {
        IrisAvatarContent(
            image: avatarImage.flatMap { loadedSourceKey == imageSourceKey ? Image(platformImage: $0) : nil },
            label: label,
            size: size,
            background: (avatarImage == nil ? groupSenderColorKey : nil).map {
                irisGroupSenderNameColor(for: $0, isDarkMode: colorScheme == .dark)
            } ?? (emphasize ? palette.accent : palette.panelAlt),
            foreground: groupSenderColorKey == nil
                ? (emphasize ? palette.onAccent : palette.textPrimary)
                : (colorScheme == .dark ? Color.black : Color.white),
            border: palette.border
        )
        .overlay {
            if avatarImage != nil, loadedSourceKey == imageSourceKey, let loadedImageIdentifier {
                Color.clear
                    .frame(width: 1, height: 1)
                    .accessibilityIdentifier(loadedImageIdentifier)
                    .allowsHitTesting(false)
            }
        }
        .overlay(alignment: .topLeading) {
            if socialConnection?.isFavorite == true {
                IrisFavoriteBadge(size: max(14, min(22, size * 0.3)))
                    .offset(x: -2, y: -2)
            }
        }
        .overlay(alignment: .topTrailing) {
            if let socialConnection, socialConnection.badge != nil {
                IrisSocialBadge(connection: socialConnection, size: max(14, min(22, size * 0.3)))
                    .offset(x: 2, y: -2)
            }
        }
        .overlay(alignment: .bottomTrailing) {
            if showsNearbyBadge, let ownerPubkeyHex, let manager {
                IrisNearbyAvatarBadge(ownerPubkeyHex: ownerPubkeyHex, manager: manager, size: max(14, min(22, size * 0.36)))
                    .offset(x: 2, y: 2)
            }
        }
        .task(id: imageSourceKey) {
            await loadAvatarImage()
        }
    }

    private var imageSource: IrisAvatarImageSource? {
        irisAvatarImageSource(
            pictureUrl: pictureUrl,
            preferences: preferences,
            pixelSize: size * 2
        )
    }

    private var imageSourceKey: String? {
        imageSource?.cacheKey
    }

    private func loadAvatarImage() async {
        guard let source = imageSource else {
            avatarImage = nil
            loadedSourceKey = nil
            return
        }
        let key = source.cacheKey
        if let cached = IrisAvatarImageCache.image(for: key) {
            avatarImage = cached
            loadedSourceKey = key
            return
        }

        let image = await loadIrisAvatarImage(source: source, manager: manager, maxPixelSize: Int(ceil(size * 3)))

        guard !Task.isCancelled, imageSourceKey == key else { return }
        guard let image else {
            avatarImage = nil
            loadedSourceKey = nil
            return
        }
        IrisAvatarImageCache.store(image, for: key)
        avatarImage = image
        loadedSourceKey = key
    }
}

// Both in-app avatars and system share thumbnails use the same privacy-aware loader.
func loadIrisAvatarImage(source: IrisAvatarImageSource, manager: AppManager?, maxPixelSize: Int) async -> PlatformImage? {
    switch source {
    case .hashtree(let nhash):
        guard let manager, let data = await manager.resolveHashtreePictureBytes(nhash: nhash) else { return nil }
        return await loadIrisAvatarImage(data: data, maxPixelSize: maxPixelSize)
    case .http(let urls, let originalURL, let allowOriginalRedirects):
        return await loadIrisHttpAvatarImage(
            urls: urls, originalURL: originalURL,
            allowOriginalRedirects: allowOriginalRedirects, maxPixelSize: maxPixelSize
        )
    }
}
