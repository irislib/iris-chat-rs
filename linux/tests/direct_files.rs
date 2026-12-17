// Native GTK widgets and the exported production FIPS-TCP transport fixture.
#[path = "../src/app_manager.rs"]
mod app_manager;
#[path = "../src/calls.rs"]
mod calls;
#[path = "../src/platform/mod.rs"]
mod platform;
#[path = "../src/screens/mod.rs"]
mod screens;
#[path = "../src/secure_storage.rs"]
mod secure_storage;
#[path = "../src/updater.rs"]
mod updater;
#[path = "../src/widgets/mod.rs"]
mod widgets;
#[path = "../src/window.rs"]
mod window;

fn main() {
    let data = tempfile::tempdir().unwrap();
    let result =
        iris_chat_core::run_direct_file_transfer_smoke(data.path().to_string_lossy().into_owned());
    println!("{result}");
    let report: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(report["ok"], true, "{result}");
    assert_eq!(report["files"].as_array().unwrap().len(), 3);
    assert_eq!(report["bytes_before_accept"], 0);
    assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
    std::env::set_var("IRIS_UI_TEST_RUN_ID", "native-direct-files");
    std::env::set_var("IRIS_UI_TEST_DATA_DIR", data.path());
    std::env::set_var("IRIS_DEMO_RELAYS", "ws://127.0.0.1:9");
    std::env::set_var("IRIS_FIPS_WEBSOCKET_SEED_URLS", "");
    std::env::set_var("XDG_CONFIG_HOME", data.path().join("config"));
    std::env::set_var("XDG_DATA_HOME", data.path().join("data"));
    adw::init().expect("GTK requires a native display or Xvfb");
    verify_safe_open_allowlist();
    screens::chat::verify_direct_files_ui(std::rc::Rc::new(app_manager::AppManager::new()));
}

fn verify_safe_open_allowlist() {
    const PNG: &[u8] = include_bytes!("../resources/iris-chat-16.png");
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };

    let safe_png = write("photo.png", PNG);
    let safe_pdf = write("doc.pdf", b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\n%%EOF\n");
    let safe_txt = write("notes.txt", b"Hello from Iris\n");
    for safe in [&safe_png, &safe_pdf, &safe_txt] {
        assert_eq!(
            screens::chat::direct_files_open_target(safe),
            *safe,
            "safe file should open directly: {}",
            safe.display()
        );
    }

    let dangerous = [
        write(
            "launcher.desktop",
            b"[Desktop Entry]\nType=Application\nName=Bad\nExec=sh\n",
        ),
        write(
            "icon.svg",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
        ),
        write("script.sh", b"#!/bin/sh\necho hi\n"),
        write("spoofed.txt", b"#!/bin/sh\necho pwned\n"),
        write(
            "spoofed.png",
            b"[Desktop Entry]\nType=Application\nName=Bad\nExec=sh\n",
        ),
        write(
            "elf.png",
            b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\x3e\x00",
        ),
        write("padded.png ", PNG),
        write("dotted.txt.", b"Hello\n"),
        write("noext", b"Hello\n"),
    ];
    for unsafe_file in &dangerous {
        assert_eq!(
            screens::chat::direct_files_open_target(unsafe_file),
            dir.path(),
            "unsafe/spoofed file must open containing folder instead: {}",
            unsafe_file.display()
        );
    }
    println!("PASS: direct-file open enforces safe extension and GIO-sniffed MIME allowlist");
}
