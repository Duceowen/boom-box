#!/usr/bin/env python3
# Copyright (C) 2026 Boom-Box contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Pack a portable Windows zip next to a release boombox.exe.

Usage: assemble.py path/to/boombox.exe [output-directory]
"""

import hashlib
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def version() -> str:
    for line in (ROOT / "Cargo.toml").read_text().splitlines():
        if line.startswith("version = "):
            return line.split("=", 1)[1].strip().strip('"')
    return "0.0.0"


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: assemble.py path/to/boombox.exe [output-directory]", file=sys.stderr)
        return 2
    exe = Path(sys.argv[1]).resolve()
    if not exe.is_file():
        print(f"missing executable: {exe}", file=sys.stderr)
        return 1
    out_dir = Path(sys.argv[2]).resolve() if len(sys.argv) > 2 else ROOT / "dist"
    out_dir.mkdir(parents=True, exist_ok=True)
    name = f"boom-box-{version()}-windows-x86_64.zip"
    dest = out_dir / name
    files = [
        (exe, "boom-box.exe"),
        (ROOT / "assets" / "boombox.ico", "boombox.ico"),
        (ROOT / "assets" / "boombox.png", "boombox.png"),
        (ROOT / "packaging" / "windows" / "TESTING.md", "TESTING.md"),
        (ROOT / "LICENSE", "LICENSE"),
        (ROOT / "THIRD_PARTY.md", "THIRD_PARTY.md"),
        (
            ROOT / "assets" / "models" / "voxceleb_resnet34_LM.onnx",
            "models/voxceleb_resnet34_LM.onnx",
        ),
        (ROOT / "assets" / "models" / "voxlock" / "enroll.onnx", "models/voxlock/enroll.onnx"),
        (
            ROOT / "assets" / "models" / "voxlock" / "chunk_int8.onnx",
            "models/voxlock/chunk_int8.onnx",
        ),
        (ROOT / "assets" / "models" / "voxlock" / "LICENSE", "models/voxlock/LICENSE"),
        (ROOT / "assets" / "models" / "voxlock" / "NOTICE", "models/voxlock/NOTICE"),
        (ROOT / "packaging" / "windows" / "runtime" / "onnxruntime.dll", "onnxruntime.dll"),
        (
            ROOT / "packaging" / "windows" / "runtime" / "onnxruntime_providers_shared.dll",
            "onnxruntime_providers_shared.dll",
        ),
        (ROOT / "packaging" / "windows" / "runtime" / "msvcp140.dll", "msvcp140.dll"),
        (ROOT / "packaging" / "windows" / "runtime" / "msvcp140_1.dll", "msvcp140_1.dll"),
        (ROOT / "packaging" / "windows" / "runtime" / "vcruntime140.dll", "vcruntime140.dll"),
        (
            ROOT / "packaging" / "windows" / "runtime" / "vcruntime140_1.dll",
            "vcruntime140_1.dll",
        ),
        (
            ROOT / "packaging" / "windows" / "runtime" / "ONNX_RUNTIME_LICENSE.txt",
            "ONNX_RUNTIME_LICENSE.txt",
        ),
        (ROOT / "packaging" / "windows" / "runtime" / "libstdc++-6.dll", "libstdc++-6.dll"),
        (
            ROOT / "packaging" / "windows" / "runtime" / "libgcc_s_seh-1.dll",
            "libgcc_s_seh-1.dll",
        ),
        (
            ROOT / "packaging" / "windows" / "runtime" / "libwinpthread-1.dll",
            "libwinpthread-1.dll",
        ),
        (
            ROOT / "packaging" / "windows" / "runtime" / "GCC_RUNTIME_EXCEPTION.txt",
            "GCC_RUNTIME_EXCEPTION.txt",
        ),
    ]
    missing = [str(path) for path, _ in files if not path.is_file()]
    if missing:
        print("missing files:\n  " + "\n  ".join(missing), file=sys.stderr)
        return 1
    with zipfile.ZipFile(dest, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        for path, arcname in files:
            archive.write(path, arcname)
    digest = hashlib.sha256(dest.read_bytes()).hexdigest()
    print(dest)
    print(digest)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
