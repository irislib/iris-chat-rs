import Foundation
import ImageIO
import UniformTypeIdentifiers

let irisShareExtensionMaxPhotoDimension = 4096

func irisRunningInAppExtension(bundle: Bundle = .main) -> Bool {
    bundle.bundleURL.pathExtension == "appex"
}

/// Convert still photos that the shared metadata cleaner cannot rewrite.
/// Supported containers and videos retain their original encoding. The core
/// removes private records from the resulting JPEG before any upload.
func irisPreparePickedPhoto(
    data: Data,
    filenameExtension: String,
    maxPixelDimension: Int? = irisRunningInAppExtension() ? irisShareExtensionMaxPhotoDimension : nil
) -> (data: Data, filenameExtension: String)? {
    let source = CGImageSourceCreateWithData(data as CFData, [kCGImageSourceShouldCache: false] as CFDictionary)
    guard irisSourceNeedsConversion(source, prefix: data.prefix(16)) || irisPhotoNeedsConversion(filenameExtension) else {
        return (data, filenameExtension)
    }
    guard let source else { return nil }
    let output = NSMutableData()
    guard let destination = CGImageDestinationCreateWithData(output, UTType.jpeg.identifier as CFString, 1, nil),
          irisWritePhotoAsJPEG(source, to: destination, maxPixelDimension: maxPixelDimension) else { return nil }
    return (output as Data, "jpg")
}

private func irisPhotoNeedsConversion(_ ext: String) -> Bool {
    ["heic", "heif", "avif", "tif", "tiff", "bmp", "dng"].contains(ext.lowercased())
}

private func irisIsAppleCgbiPng(_ prefix: Data) -> Bool {
    guard prefix.count >= 16,
          prefix.starts(with: [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) else { return false }
    let start = prefix.index(prefix.startIndex, offsetBy: 12)
    let end = prefix.index(start, offsetBy: 4)
    return prefix[start..<end].elementsEqual([0x43, 0x67, 0x42, 0x49])
}

private func irisFilePrefix(at url: URL, count: Int = 16) -> Data {
    guard let handle = try? FileHandle(forReadingFrom: url) else { return Data() }
    defer { try? handle.close() }
    return (try? handle.read(upToCount: count)) ?? Data()
}

private func irisSourceNeedsConversion(_ source: CGImageSource?, prefix: Data) -> Bool {
    if irisIsAppleCgbiPng(prefix) { return true }
    guard let source, let type = CGImageSourceGetType(source) as String? else { return false }
    if let ext = UTType(type)?.preferredFilenameExtension, irisPhotoNeedsConversion(ext) {
        return true
    }
    return ["public.heic", "public.heif", "public.avif", "public.tiff", "com.microsoft.bmp", "com.adobe.raw-image"]
        .contains(type.lowercased())
}

// Photos can vend a temporary file with a generic or misleading name.
func irisSharedPhotoForConversion(at url: URL, filename: String) throws -> CGImageSource? {
    let source = CGImageSourceCreateWithURL(url as CFURL, [kCGImageSourceShouldCache: false] as CFDictionary)
    if irisSourceNeedsConversion(source, prefix: irisFilePrefix(at: url)) {
        guard let source else { throw CocoaError(.fileReadCorruptFile) }
        return source
    }
    if irisPhotoNeedsConversion((filename as NSString).pathExtension) {
        guard let source else { throw CocoaError(.fileReadCorruptFile) }
        return source
    }
    return nil
}

func irisWriteSharedPhoto(
    _ source: CGImageSource,
    to url: URL,
    maxPixelDimension: Int? = irisRunningInAppExtension() ? irisShareExtensionMaxPhotoDimension : nil
) throws {
    try autoreleasepool {
        guard let destination = CGImageDestinationCreateWithURL(url as CFURL, UTType.jpeg.identifier as CFString, 1, nil),
              irisWritePhotoAsJPEG(source, to: destination, maxPixelDimension: maxPixelDimension) else {
            throw CocoaError(.fileWriteUnknown)
        }
    }
}

private func irisWritePhotoAsJPEG(
    _ source: CGImageSource,
    to destination: CGImageDestination,
    maxPixelDimension: Int? = nil
) -> Bool {
    autoreleasepool {
        guard CGImageSourceGetCount(source) == 1,
              let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = properties[kCGImagePropertyPixelWidth] as? Int,
              let height = properties[kCGImagePropertyPixelHeight] as? Int,
              width > 0, height > 0, width <= 32_768, height <= 32_768,
              width * height <= 100_000_000 else { return false }
        // Build properties from scratch. Do not copy GPS, camera, time, author or
        // thumbnail dictionaries from the source; orientation is needed for display.
        let rawOrientation = (properties[kCGImagePropertyOrientation] as? Int) ?? 1
        let orientation = rawOrientation == 0 ? 1 : rawOrientation
        guard (1...8).contains(orientation) else { return false }
        let image: CGImage?
        if let cap = maxPixelDimension, cap > 0, max(width, height) > cap {
            let options: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceThumbnailMaxPixelSize: cap,
                kCGImageSourceCreateThumbnailWithTransform: false,
                kCGImageSourceShouldCache: false,
                kCGImageSourceShouldCacheImmediately: false,
            ]
            image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary)
        } else {
            let options: [CFString: Any] = [
                kCGImageSourceShouldCache: false,
                kCGImageSourceShouldCacheImmediately: false,
            ]
            image = CGImageSourceCreateImageAtIndex(source, 0, options as CFDictionary)
        }
        guard let image else { return false }
        CGImageDestinationAddImage(destination, image, [
            kCGImageDestinationLossyCompressionQuality: 0.95,
            kCGImagePropertyOrientation: orientation,
        ] as CFDictionary)
        return CGImageDestinationFinalize(destination)
    }
}
