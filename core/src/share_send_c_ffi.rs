use std::ffi::{c_char, c_void, CStr, CString};

use crate::core::share_send::{send_shared_content, ShareSendRequest, ShareSendResponse};
use crate::ffi_or;

pub type ShareSendProgressCallback =
    Option<extern "C" fn(*const c_void, *const c_char, u64, u64)>;
pub type ShareSendCancelCallback = Option<extern "C" fn(*const c_void) -> bool>;

fn response_to_c_json(response: ShareSendResponse) -> *mut c_char {
    let json = serde_json::to_string(&response)
        .unwrap_or_else(|_| r#"{"status":"failed","error":"Serialization failed."}"#.to_string());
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

struct CallbackBox {
    context: usize,
    on_progress: ShareSendProgressCallback,
    is_cancelled: ShareSendCancelCallback,
}

impl CallbackBox {
    fn progress(&self, phase: &str, bytes_done: u64, bytes_total: u64) {
        if let Some(callback) = self.on_progress {
            if let Ok(phase_c) = CString::new(phase) {
                callback(
                    self.context as *const c_void,
                    phase_c.as_ptr(),
                    bytes_done,
                    bytes_total,
                );
            }
        }
    }

    fn cancelled(&self) -> bool {
        self.is_cancelled
            .is_some_and(|callback| callback(self.context as *const c_void))
    }
}

/// Minimal C ABI entry point used by the iOS Share Extension so it can upload
/// attachments, encrypt with the persisted ratchet/group state, and publish
/// directly over send-only anonymous relay connections without loading UniFFI
/// bindings or unrelated subsystems (calls, FIPS, social graph).
///
/// # Safety
/// `request_json` must be either null or a valid NUL-terminated UTF-8 C string.
/// `context`, if non-null, must remain valid until this call returns.
/// The returned pointer must be released with `iris_share_extension_free_string`.
#[no_mangle]
pub unsafe extern "C" fn iris_share_extension_send_json(
    request_json: *const c_char,
    context: *const c_void,
    on_progress: ShareSendProgressCallback,
    is_cancelled: ShareSendCancelCallback,
) -> *mut c_char {
    let fallback = ShareSendResponse {
        status: "failed".to_string(),
        error: Some("Couldn’t send right now.".to_string()),
        retry_event_ids: Vec::new(),
        active_chat_id: None,
    };
    let response = ffi_or("iris_share_extension_send_json", fallback, || {
        let raw = c_str_to_string(request_json);
        let request: ShareSendRequest = match serde_json::from_str(&raw) {
            Ok(request) => request,
            Err(_) => {
                return ShareSendResponse {
                    status: "failed".to_string(),
                    error: Some("Couldn’t read share request.".to_string()),
                    retry_event_ids: Vec::new(),
                    active_chat_id: None,
                };
            }
        };
        let callbacks = CallbackBox {
            context: context as usize,
            on_progress,
            is_cancelled,
        };
        send_shared_content(
            request,
            &|phase, done, total| callbacks.progress(phase, done, total),
            &|| callbacks.cancelled(),
        )
    });
    response_to_c_json(response)
}

/// Releases a string previously returned by `iris_share_extension_send_json`.
///
/// # Safety
/// `ptr` must be null or a pointer returned by `iris_share_extension_send_json`
/// that has not already been freed.
#[no_mangle]
pub unsafe extern "C" fn iris_share_extension_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = CString::from_raw(ptr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_abi_handles_null_and_invalid_json_safely() {
        unsafe {
            let null_ptr = iris_share_extension_send_json(
                std::ptr::null(),
                std::ptr::null(),
                None,
                None,
            );
            assert!(!null_ptr.is_null());
            let parsed: ShareSendResponse =
                serde_json::from_str(&CStr::from_ptr(null_ptr).to_string_lossy()).unwrap();
            iris_share_extension_free_string(null_ptr);
            assert_eq!(parsed.status, "failed");

            let bad = CString::new("{not-json").unwrap();
            let bad_ptr =
                iris_share_extension_send_json(bad.as_ptr(), std::ptr::null(), None, None);
            assert!(!bad_ptr.is_null());
            let parsed_bad: ShareSendResponse =
                serde_json::from_str(&CStr::from_ptr(bad_ptr).to_string_lossy()).unwrap();
            iris_share_extension_free_string(bad_ptr);
            assert_eq!(parsed_bad.status, "failed");

            iris_share_extension_free_string(std::ptr::null_mut());
        }
    }
}
