import SwiftUI
import UIKit

final class ShareChatCell: UITableViewCell {
    static let reuseId = "ShareChatCell"

    func configure(with entry: ShareSuggestionEntry, selected: Bool) {
        let display = shareDisplayName(for: entry)
        let image = entry.avatarData.flatMap(UIImage.init(data:))
        selectionStyle = .none
        backgroundColor = ShareColors.cellBackground
        contentConfiguration = UIHostingConfiguration {
            HStack(spacing: 12) {
                IrisAvatarContent(
                    image: image.map { Image(uiImage: $0) }, label: display, size: 40,
                    background: Color(uiColor: .secondarySystemFill),
                    foreground: Color(uiColor: .label), border: Color(uiColor: .separator)
                )
                VStack(alignment: .leading, spacing: 2) {
                    Text(display).font(.system(size: 17)).foregroundStyle(Color(uiColor: .label)).lineLimit(1)
                    if let subtitle = entry.subtitle?.trimmingCharacters(in: .whitespacesAndNewlines), !subtitle.isEmpty {
                        Text(subtitle).font(.system(size: 13)).foregroundStyle(Color(uiColor: .secondaryLabel)).lineLimit(1)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                    .font(.system(size: 24, weight: .semibold))
                    .foregroundStyle(Color(uiColor: selected ? ShareColors.action : .tertiaryLabel))
                    .frame(width: 32, height: 40)
            }
        }.margins(.horizontal, 16).margins(.vertical, 9)
        accessibilityLabel = "\(display), \(selected ? "selected" : "not selected")"
    }
}

final class ShareSectionHeaderView: UITableViewHeaderFooterView {
    static let reuseId = "ShareSectionHeaderView"

    private let titleLabel = UILabel()

    override init(reuseIdentifier: String?) {
        super.init(reuseIdentifier: reuseIdentifier)

        contentView.backgroundColor = ShareColors.presentedBackground
        titleLabel.font = .systemFont(ofSize: 13, weight: .semibold)
        titleLabel.textColor = .secondaryLabel
        titleLabel.translatesAutoresizingMaskIntoConstraints = false
        contentView.addSubview(titleLabel)

        NSLayoutConstraint.activate([
            titleLabel.leadingAnchor.constraint(equalTo: contentView.leadingAnchor, constant: 16),
            titleLabel.trailingAnchor.constraint(equalTo: contentView.trailingAnchor, constant: -16),
            titleLabel.bottomAnchor.constraint(equalTo: contentView.bottomAnchor, constant: -7),
        ])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    func configure(title: String) {
        titleLabel.text = title
    }
}

enum ShareColors {
    static let presentedBackground = UIColor { trait in
        trait.userInterfaceStyle == .dark
            ? UIColor(red: 28.0 / 255.0, green: 28.0 / 255.0, blue: 30.0 / 255.0, alpha: 1)
            : UIColor(red: 239.0 / 255.0, green: 239.0 / 255.0, blue: 240.0 / 255.0, alpha: 1)
    }

    static let cellBackground = UIColor { trait in
        trait.userInterfaceStyle == .dark
            ? UIColor(red: 44.0 / 255.0, green: 44.0 / 255.0, blue: 46.0 / 255.0, alpha: 1)
            : .white
    }

    static let footerBackground = UIColor { trait in
        trait.userInterfaceStyle == .dark
            ? UIColor(red: 27.0 / 255.0, green: 27.0 / 255.0, blue: 27.0 / 255.0, alpha: 1)
            : UIColor(red: 246.0 / 255.0, green: 246.0 / 255.0, blue: 246.0 / 255.0, alpha: 1)
    }

    static let action = UIColor { trait in
        trait.userInterfaceStyle == .dark
            ? UIColor(red: 45.0 / 255.0, green: 112.0 / 255.0, blue: 250.0 / 255.0, alpha: 1)
            : UIColor(red: 34.0 / 255.0, green: 103.0 / 255.0, blue: 245.0 / 255.0, alpha: 1)
    }

    static let disabledControl = UIColor { trait in
        trait.userInterfaceStyle == .dark
            ? UIColor(white: 1, alpha: 0.18)
            : UIColor(white: 0, alpha: 0.12)
    }

    static let separator = UIColor { trait in
        trait.userInterfaceStyle == .dark
            ? UIColor(white: 1, alpha: 0.12)
            : UIColor(white: 0, alpha: 0.08)
    }
}

func shareDisplayName(for entry: ShareSuggestionEntry) -> String {
    let trimmed = entry.displayName.trimmingCharacters(in: .whitespacesAndNewlines)
    return trimmed.isEmpty ? "Chat" : trimmed
}

func safeFilename(_ suggestedName: String?, fallbackExtension: String?) -> String {
    var basename = suggestedName?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
    basename = basename
        .components(separatedBy: CharacterSet(charactersIn: "/\\:"))
        .filter { !$0.isEmpty }
        .last ?? ""
    if basename.isEmpty {
        basename = "attachment"
    }
    if !basename.contains("."), let fallbackExtension, !fallbackExtension.isEmpty {
        basename += ".\(fallbackExtension)"
    }
    return basename
}

func uniqueDestination(in dir: URL, filename: String) -> URL {
    let base = (filename as NSString).deletingPathExtension
    let ext = (filename as NSString).pathExtension
    var candidate = dir.appendingPathComponent(filename)
    var index = 2
    while FileManager.default.fileExists(atPath: candidate.path) {
        let suffix = ext.isEmpty ? "-\(index)" : "-\(index).\(ext)"
        candidate = dir.appendingPathComponent("\(base)\(suffix)")
        index += 1
    }
    return candidate
}

func copySharedAttachment(
    from sourceURL: URL,
    to filesDir: URL,
    suggestedName: String?,
    fallbackExtension: String?
) -> StoredShareAttachment? {
    let filename = safeFilename(
        suggestedName ?? sourceURL.lastPathComponent,
        fallbackExtension: fallbackExtension
    )
    let destination = uniqueDestination(in: filesDir, filename: filename)
    let accessed = sourceURL.startAccessingSecurityScopedResource()
    defer {
        if accessed {
            sourceURL.stopAccessingSecurityScopedResource()
        }
    }
    do {
        try FileManager.default.copyItem(at: sourceURL, to: destination)
        return StoredShareAttachment(
            path: destination.path,
            filename: destination.lastPathComponent
        )
    } catch {
        return nil
    }
}
