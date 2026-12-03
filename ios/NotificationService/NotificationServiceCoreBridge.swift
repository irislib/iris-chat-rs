import Foundation

/// Minimal mirror of UniFFI's MobilePushNotificationResolution used by
/// NotificationService so the extension links only the push decryption
/// entry points and lets ld64 dead-strip the rest of IrisChatCore.
struct MobilePushNotificationResolution: Equatable {
    var shouldShow: Bool
    var title: String
    var body: String
    var payloadJson: String
}

@_silgen_name("iris_mobile_push_resolve_json")
private func iris_mobile_push_resolve_json(
    _ rawPayloadJson: UnsafePointer<CChar>
) -> UnsafeMutablePointer<CChar>?

@_silgen_name("iris_mobile_push_decrypt_json")
private func iris_mobile_push_decrypt_json(
    _ dataDir: UnsafePointer<CChar>,
    _ ownerPubkeyHex: UnsafePointer<CChar>,
    _ deviceNsec: UnsafePointer<CChar>,
    _ rawPayloadJson: UnsafePointer<CChar>
) -> UnsafeMutablePointer<CChar>?

@_silgen_name("iris_mobile_push_free_string")
private func iris_mobile_push_free_string(_ ptr: UnsafeMutablePointer<CChar>?)

private struct DecodedMobilePushResolution: Decodable {
    let should_show: Bool
    let title: String
    let body: String
    let payload_json: String
}

private func suppressedMobilePushResolution() -> MobilePushNotificationResolution {
    MobilePushNotificationResolution(shouldShow: false, title: "", body: "", payloadJson: "")
}

private func decodeMobilePushResolution(
    _ rawPtr: UnsafeMutablePointer<CChar>?
) -> MobilePushNotificationResolution {
    guard let rawPtr else { return suppressedMobilePushResolution() }
    defer { iris_mobile_push_free_string(rawPtr) }
    let jsonString = String(cString: rawPtr)
    guard let data = jsonString.data(using: .utf8),
          let decoded = try? JSONDecoder().decode(DecodedMobilePushResolution.self, from: data) else {
        return suppressedMobilePushResolution()
    }
    return MobilePushNotificationResolution(
        shouldShow: decoded.should_show,
        title: decoded.title,
        body: decoded.body,
        payloadJson: decoded.payload_json
    )
}

func resolveMobilePushNotificationPayload(rawPayloadJson: String) -> MobilePushNotificationResolution {
    rawPayloadJson.withCString { rawPtr in
        decodeMobilePushResolution(iris_mobile_push_resolve_json(rawPtr))
    }
}

func decryptMobilePushNotificationPayload(
    dataDir: String,
    ownerPubkeyHex: String,
    deviceNsec: String,
    rawPayloadJson: String
) -> MobilePushNotificationResolution {
    dataDir.withCString { dataDirPtr in
        ownerPubkeyHex.withCString { ownerPtr in
            deviceNsec.withCString { nsecPtr in
                rawPayloadJson.withCString { rawPtr in
                    decodeMobilePushResolution(
                        iris_mobile_push_decrypt_json(dataDirPtr, ownerPtr, nsecPtr, rawPtr)
                    )
                }
            }
        }
    }
}
