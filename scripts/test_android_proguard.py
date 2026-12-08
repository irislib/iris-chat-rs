#!/usr/bin/env python3
"""Unit tests for Android ProGuard rules and minified APK/AAB JNI verification."""

from __future__ import annotations

from pathlib import Path
import struct
import tempfile
import unittest
import zipfile

import verify_android_proguard as verifier


ROOT = Path(__file__).resolve().parents[1]


def _encode_uleb128(value: int) -> bytes:
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def _make_minimal_dex(class_names: list[str]) -> bytes:
    descriptors = sorted(f"L{name};" for name in class_names)
    header_size = 112
    n = len(descriptors)
    string_ids_off = header_size
    type_ids_off = string_ids_off + n * 4
    class_defs_off = type_ids_off + n * 4
    data_off = class_defs_off + n * 32

    string_data = bytearray()
    string_offsets = []
    for desc in descriptors:
        string_offsets.append(data_off + len(string_data))
        encoded = desc.encode("utf-8")
        string_data.extend(_encode_uleb128(len(desc)))
        string_data.extend(encoded)
        string_data.append(0)

    header = bytearray(header_size)
    header[0:8] = b"dex\n035\0"
    struct.pack_into("<II", header, 56, n, string_ids_off)
    struct.pack_into("<II", header, 64, n, type_ids_off)
    struct.pack_into("<II", header, 96, n, class_defs_off)

    string_ids = b"".join(struct.pack("<I", off) for off in string_offsets)
    type_ids = b"".join(struct.pack("<I", idx) for idx in range(n))
    class_defs = b"".join(struct.pack("<I28s", idx, b"\x00" * 28) for idx in range(n))
    return bytes(header) + string_ids + type_ids + class_defs + bytes(string_data)


def _write_archive(path: Path, dex_entry: str, classes: list[str], so_payload: bytes | None) -> None:
    with zipfile.ZipFile(path, "w") as archive:
        if classes is not None:
            archive.writestr(dex_entry, _make_minimal_dex(classes))
        if so_payload is not None:
            archive.writestr("lib/arm64-v8a/libjingle_peerconnection_so.so", so_payload)


class AndroidProguardVerificationTests(unittest.TestCase):
    def test_proguard_rules_keep_webrtc_and_jni_zero_packages(self) -> None:
        rules = (ROOT / "android/app/proguard-rules.pro").read_text(encoding="utf-8")
        for expected in (
            "-dontwarn org.jni_zero.JniZeroJni",
            "-keep class org.webrtc.** { *; }",
            "-keep class org.jni_zero.** { *; }",
            "-keep class to.iris.chat.rust.** { *; }",
            "-keep class com.sun.jna.** { *; }",
        ):
            self.assertIn(expected, rules)

    def test_verify_archive_passes_for_apk_and_aab_with_all_jni_classes(self) -> None:
        so_payload = b"\x00>org.jni_zero.JniZero\x00()Lorg/webrtc/VideoFrame;\x00"
        classes = list(verifier.REQUIRED_JNI_CLASSES) + ["org/webrtc/VideoFrame"]
        with tempfile.TemporaryDirectory() as directory:
            for filename, dex_entry in (
                ("app.apk", "classes2.dex"),
                ("app.aab", "base/dex/classes.dex"),
            ):
                with self.subTest(filename=filename):
                    archive = Path(directory) / filename
                    _write_archive(archive, dex_entry, classes, so_payload)
                    result = verifier.verify_archive(archive)
                    self.assertEqual(result["dex_files"], 1)
                    self.assertEqual(result["dex_classes"], len(classes))
                    self.assertEqual(result["webrtc_jni_refs"], 2)

    def test_verify_archive_rejects_stripped_jni_zero_class(self) -> None:
        so_payload = b"\x00>org.jni_zero.JniZero\x00"
        classes = [cls for cls in verifier.REQUIRED_JNI_CLASSES if not cls.startswith("org/jni_zero/")]
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / "broken.apk"
            _write_archive(archive, "classes.dex", classes, so_payload)
            with self.assertRaisesRegex(ValueError, "org/jni_zero/JniZero"):
                verifier.verify_archive(archive)

    def test_verify_archive_rejects_dynamically_referenced_missing_webrtc_class(self) -> None:
        so_payload = b"\x00org.webrtc.NewFutureHelper\x00"
        classes = list(verifier.REQUIRED_JNI_CLASSES)
        with tempfile.TemporaryDirectory() as directory:
            archive = Path(directory) / "missing-ref.apk"
            _write_archive(archive, "classes.dex", classes, so_payload)
            with self.assertRaisesRegex(ValueError, "org/webrtc/NewFutureHelper"):
                verifier.verify_archive(archive)

    def test_verify_archive_requires_dex_and_webrtc_native_library(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            no_so = Path(directory) / "no-so.apk"
            _write_archive(no_so, "classes.dex", list(verifier.REQUIRED_JNI_CLASSES), None)
            with self.assertRaisesRegex(ValueError, "libjingle_peerconnection_so.so"):
                verifier.verify_archive(no_so)


if __name__ == "__main__":
    unittest.main()
