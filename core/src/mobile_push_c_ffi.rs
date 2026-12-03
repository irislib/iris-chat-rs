use std::ffi::{c_char, CStr, CString};

use crate::{ffi_or, MobilePushNotificationResolution};

pub(crate) fn suppressed_mobile_push_resolution() -> MobilePushNotificationResolution {
    MobilePushNotificationResolution {
        should_show: false,
        title: String::new(),
        body: String::new(),
        payload_json: "{}".to_string(),
    }
}

fn mobile_push_resolution_to_c_json(resolution: MobilePushNotificationResolution) -> *mut c_char {
    let json = serde_json::json!({
        "should_show": resolution.should_show,
        "title": resolution.title,
        "body": resolution.body,
        "payload_json": resolution.payload_json,
    })
    .to_string();
    let sanitized = json.replace('\0', "");
    CString::new(sanitized)
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

unsafe fn c_str_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    CStr::from_ptr(ptr).to_string_lossy().into_owned()
}

/// Minimal C ABI entry point used by the iOS Notification Service Extension so
/// it does not need to compile the full UniFFI Swift bindings and the linker
/// can dead-strip unused core subsystems.
///
/// # Safety
/// `raw_payload_json` must be either null or a valid NUL-terminated C string.
/// The returned pointer must be released with `iris_mobile_push_free_string`.
#[no_mangle]
pub unsafe extern "C" fn iris_mobile_push_resolve_json(
    raw_payload_json: *const c_char,
) -> *mut c_char {
    let resolution = ffi_or(
        "iris_mobile_push_resolve_json",
        suppressed_mobile_push_resolution(),
        || {
            let raw = c_str_to_string(raw_payload_json);
            crate::core::resolve_mobile_push_notification(raw)
        },
    );
    mobile_push_resolution_to_c_json(resolution)
}

/// Minimal C ABI entry point for encrypted push preview decryption in the iOS
/// Notification Service Extension.
///
/// # Safety
/// Each argument must be either null or a valid NUL-terminated C string.
/// The returned pointer must be released with `iris_mobile_push_free_string`.
#[no_mangle]
pub unsafe extern "C" fn iris_mobile_push_decrypt_json(
    data_dir: *const c_char,
    owner_pubkey_hex: *const c_char,
    device_nsec: *const c_char,
    raw_payload_json: *const c_char,
) -> *mut c_char {
    let resolution = ffi_or(
        "iris_mobile_push_decrypt_json",
        suppressed_mobile_push_resolution(),
        || {
            let data_dir = c_str_to_string(data_dir);
            let owner_pubkey_hex = c_str_to_string(owner_pubkey_hex);
            let device_nsec = c_str_to_string(device_nsec);
            let raw = c_str_to_string(raw_payload_json);
            crate::core::decrypt_mobile_push_notification(
                data_dir,
                owner_pubkey_hex,
                device_nsec,
                raw,
            )
        },
    );
    mobile_push_resolution_to_c_json(resolution)
}

/// Releases a string previously returned by `iris_mobile_push_resolve_json` or
/// `iris_mobile_push_decrypt_json`.
///
/// # Safety
/// `ptr` must be null or a pointer returned by one of those functions that has
/// not already been freed.
#[no_mangle]
pub unsafe extern "C" fn iris_mobile_push_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = CString::from_raw(ptr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_abi_resolve_round_trips_chat_message_and_handles_null() {
        unsafe {
            let null_ptr = iris_mobile_push_resolve_json(std::ptr::null());
            assert!(!null_ptr.is_null());
            let null_json: serde_json::Value =
                serde_json::from_str(&CStr::from_ptr(null_ptr).to_string_lossy()).unwrap();
            iris_mobile_push_free_string(null_ptr);
            let empty_expected = crate::resolve_mobile_push_notification_payload(String::new());
            assert_eq!(null_json["should_show"], empty_expected.should_show);

            let suppressed =
                CString::new(r#"{"inner_kind":7,"title":"Alice","body":"Control"}"#).unwrap();
            let suppressed_ptr = iris_mobile_push_resolve_json(suppressed.as_ptr());
            assert!(!suppressed_ptr.is_null());
            let suppressed_json: serde_json::Value =
                serde_json::from_str(&CStr::from_ptr(suppressed_ptr).to_string_lossy()).unwrap();
            iris_mobile_push_free_string(suppressed_ptr);
            assert_eq!(suppressed_json["should_show"], false);

            let input =
                CString::new(r#"{"inner_kind":14,"title":"Alice","body":"Hello"}"#).unwrap();
            let ptr = iris_mobile_push_resolve_json(input.as_ptr());
            assert!(!ptr.is_null());
            let parsed: serde_json::Value =
                serde_json::from_str(&CStr::from_ptr(ptr).to_string_lossy()).unwrap();
            iris_mobile_push_free_string(ptr);
            assert_eq!(parsed["should_show"], true);
            assert_eq!(parsed["title"], "Alice");
            assert_eq!(parsed["body"], "Hello");

            iris_mobile_push_free_string(std::ptr::null_mut());
        }
    }
}
