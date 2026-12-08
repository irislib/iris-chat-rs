#!/usr/bin/env python3
"""Verify minified Android APKs/AABs retain native JNI classes required at runtime."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import struct
import sys
import zipfile


REQUIRED_JNI_CLASSES = (
    "org/jni_zero/JniZero",
    "org/jni_zero/CommonApis",
    "org/webrtc/PeerConnectionFactory",
    "org/webrtc/NativeLibrary$DefaultLoader",
    "org/webrtc/EglBase",
    "org/webrtc/Camera2Enumerator",
    "org/webrtc/SurfaceTextureHelper",
    "com/sun/jna/Native",
    "to/iris/chat/rust/FfiApp",
)

WEBRTC_JNI_DESCRIPTOR_RE = re.compile(rb"L(org/(?:webrtc|jni_zero)/[A-Za-z0-9_/$]+);")
WEBRTC_JNI_DOTTED_RE = re.compile(
    rb"(?:^|[^A-Za-z0-9_.$])(org\.(?:webrtc|jni_zero)\.[a-z0-9_.]*[A-Z][A-Za-z0-9_$]*)"
)


def _read_uleb128(data: bytes, offset: int) -> tuple[int, int]:
    result = 0
    shift = 0
    while True:
        byte = data[offset]
        offset += 1
        result |= (byte & 0x7F) << shift
        if (byte & 0x80) == 0:
            return result, offset
        shift += 7
        if shift > 35:
            raise ValueError("Malformed ULEB128 in DEX string table")


def dex_class_descriptors(dex_bytes: bytes) -> set[str]:
    """Return internal class names (e.g. 'org/jni_zero/JniZero') defined in a DEX file."""
    if len(dex_bytes) < 112 or not dex_bytes.startswith(b"dex\n"):
        raise ValueError("Invalid DEX header")
    string_ids_size, string_ids_off = struct.unpack_from("<II", dex_bytes, 56)
    type_ids_size, type_ids_off = struct.unpack_from("<II", dex_bytes, 64)
    class_defs_size, class_defs_off = struct.unpack_from("<II", dex_bytes, 96)

    def read_string(idx: int) -> str:
        if idx >= string_ids_size:
            raise ValueError(f"DEX string index out of range: {idx}")
        (string_data_off,) = struct.unpack_from("<I", dex_bytes, string_ids_off + idx * 4)
        _, pos = _read_uleb128(dex_bytes, string_data_off)
        end = dex_bytes.index(0, pos)
        return dex_bytes[pos:end].decode("utf-8", errors="replace")

    classes: set[str] = set()
    for i in range(class_defs_size):
        (class_type_idx,) = struct.unpack_from("<I", dex_bytes, class_defs_off + i * 32)
        if class_type_idx >= type_ids_size:
            raise ValueError(f"DEX type index out of range: {class_type_idx}")
        (descriptor_idx,) = struct.unpack_from("<I", dex_bytes, type_ids_off + class_type_idx * 4)
        descriptor = read_string(descriptor_idx)
        if descriptor.startswith("L") and descriptor.endswith(";"):
            classes.add(descriptor[1:-1])
    return classes


def extract_webrtc_jni_references(so_bytes: bytes) -> set[str]:
    """Extract Java class names referenced by libjingle_peerconnection_so.so."""
    refs: set[str] = set()
    for match in WEBRTC_JNI_DESCRIPTOR_RE.finditer(so_bytes):
        refs.add(match.group(1).decode("ascii"))
    for match in WEBRTC_JNI_DOTTED_RE.finditer(so_bytes):
        refs.add(match.group(1).decode("ascii").replace(".", "/"))
    return refs


def verify_archive(archive_path: Path) -> dict[str, object]:
    """Verify an APK or AAB contains all required and WebRTC-referenced JNI classes."""
    dex_files = 0
    dex_classes: set[str] = set()
    webrtc_refs: set[str] = set()
    webrtc_libs = 0

    with zipfile.ZipFile(archive_path) as archive:
        for name in archive.namelist():
            if re.fullmatch(r"(?:base/dex/)?classes\d*\.dex", name):
                dex_files += 1
                dex_classes.update(dex_class_descriptors(archive.read(name)))
            elif name.endswith("/libjingle_peerconnection_so.so"):
                webrtc_libs += 1
                webrtc_refs.update(extract_webrtc_jni_references(archive.read(name)))

    if dex_files == 0:
        raise ValueError(f"{archive_path}: no DEX files found")
    if webrtc_libs == 0:
        raise ValueError(f"{archive_path}: libjingle_peerconnection_so.so not found")

    expected = set(REQUIRED_JNI_CLASSES) | webrtc_refs
    missing = sorted(cls for cls in expected if cls not in dex_classes)
    if missing:
        preview = ", ".join(missing[:20])
        suffix = f" (+{len(missing) - 20} more)" if len(missing) > 20 else ""
        raise ValueError(
            f"{archive_path}: missing {len(missing)} JNI class(es) from DEX "
            f"(likely stripped by R8): {preview}{suffix}"
        )

    return {
        "archive": str(archive_path),
        "dex_files": dex_files,
        "dex_classes": len(dex_classes),
        "webrtc_jni_refs": len(webrtc_refs),
        "required_checked": len(expected),
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archives", nargs="+", type=Path, help="APK or AAB archive(s) to verify")
    args = parser.parse_args(argv)
    results = []
    for archive in args.archives:
        try:
            results.append(verify_archive(archive))
        except (OSError, ValueError, zipfile.BadZipFile) as exc:
            print(str(exc), file=sys.stderr)
            return 1
    print(json.dumps(results))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
