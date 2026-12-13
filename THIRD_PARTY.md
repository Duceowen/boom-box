# Third-party notices

Boom-Box is licensed under the GNU General Public License, version 3 or any later version (`GPL-3.0-or-later`). See `LICENSE`. The header on each source file says the same thing. Theme files and locale files are JSON and cannot carry a comment; they are under the same license.

This note records the other licenses that apply to code and model weights we ship or link, and why each one can sit next to GPL-3.0. It was checked against the `license` field of every crate in `Cargo.lock` on 28 November 2026, using the crates.io sources already in the local cargo registry. Nothing in that lockfile is `GPL-2.0-only`, and nothing is a proprietary license.

GPL-3.0-only would also combine with these terms. GPL-2.0-only would not: Apache-2.0 software, which we depend on, is compatible with GPL version 3 and not with GPL version 2 alone. That is one reason the grant is "or later" rather than a version-2 license. The choice itself is explained in the readme.

## Voice models

The noise models are embedded in the binary. The voiceprint and Voice Lock models are bundled unmodified under `models/` and are loaded only while My voice is active.

| Piece | What we use | License | Notes |
| --- | --- | --- | --- |
| Microphone noise reduction | `nnnoiseless` 0.5.2 | BSD-3-Clause | A Rust port of RNNoise. RNNoise itself is BSD-3-Clause (Xiph.Org). |
| My voice, noise model | `dfn3_rs` 0.1.2 | MIT OR Apache-2.0 | Independent DeepFilterNet3 inference. The crate's `NOTICE` says the upstream DeepFilterNet code and weights (revision `7b14b895fe7fc42cab72b4a4c1e49c982bd6404b`) are MIT OR Apache-2.0, and that the packed weights are reordered, padded, and partly stored as 16-bit floats. |
| My voice, voiceprint | WeSpeaker `voxceleb_resnet34_LM.onnx` | CC BY 4.0 | Unmodified 26,530,309-byte model from `Wespeaker/wespeaker-voxceleb-resnet34-LM`, revision `f0c48c298fd835726c27956a5d617bad7115627e`, SHA-256 `7bb2f06e9df17cdf1ef14ee8a15ab08ed28e8d0ef5054ee135741560df2ec068`. Trained on VoxCeleb2; see https://huggingface.co/Wespeaker/wespeaker-voxceleb-resnet34-LM and https://creativecommons.org/licenses/by/4.0/. |
| My voice, Voice Lock | VoxLock SVD 7.49M, `enroll.onnx` and `chunk_int8.onnx` | Apache-2.0 | Unmodified INT8 ONNX files from https://huggingface.co/Hansda/VoxLock-SVD-7.49M, a distilled student of VoxLock by Arbaz Siddiqui (https://github.com/arbazsiddiqui/voxlock, https://huggingface.co/arbazsiddiqui/voxlock). The Apache-2.0 licence and the NOTICE (which credits the REAL-TSE baseline by Ke Zhang) ship beside the files in `models/voxlock/`. Boom-Box uses the model only as a side check of who is talking; its audio output is never heard. |

BSD-3-Clause, MIT, Apache-2.0, and CC BY 4.0 are compatible with GPL-3.0. We keep their notices by shipping this file and by not stripping attribution from the crates Cargo vendors into the binary's source tree. Anyone who redistributes Boom-Box should keep this file with the binary.

## Pitch shifting and speaker inference

- `signalsmith-stretch` 0.1.3 is MIT. Its C++ implementation is compiled into Boom-Box for optional pitch and formant adjustment.
- The Kaldi filterbank and WeSpeaker inference path are adapted from `aria-speaker` 0.11.0, Apache-2.0, by Farhad Shabani: https://github.com/Farhad-Shabani/aria.
- ONNX Runtime 1.28.0 is MIT. The Windows CPU DLL and provider DLL come from Microsoft's official `Microsoft.ML.OnnxRuntime` NuGet package. Its license is included as `ONNX_RUNTIME_LICENSE.txt`.
- `msvcp140.dll`, `msvcp140_1.dll`, `vcruntime140.dll`, and `vcruntime140_1.dll` are the Microsoft Visual C++ runtime files required by that DLL. They are shipped app-local under the Microsoft Software License Terms for Visual Studio Professional, Enterprise, and Community 2022: https://learn.microsoft.com/en-us/visualstudio/releases/2022/redistribution.
- `libstdc++-6.dll`, `libgcc_s_seh-1.dll`, and `libwinpthread-1.dll` are the MinGW runtime files required by the pitch shifter. They are shipped app-local under the GCC Runtime Library Exception; the full exception is included as `GCC_RUNTIME_EXCEPTION.txt`.

## Headset correction data

The Astro A50 X correction in `crates/boombox-dsp/src/headphone.rs` (a preamp and nine filters) is taken from the AutoEq project's published parametric EQ for "ASTRO Gaming A50 X", measured by Filk, toward AutoEq's default target. AutoEq is © Jaakko Pasanen and is MIT licensed: https://github.com/jaakkopasanen/AutoEq. MIT is compatible with GPL-3.0. The numbers are used as published; one 0 dB shelf that does nothing was left out.

## Fonts inside the window toolkit

`epaint_default_fonts` 0.33.3 is `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0`. The code in that crate is MIT or Apache-2.0. The font files it embeds stay under the SIL Open Font License 1.1 and the Ubuntu Font License 1.0. We do not relicense those fonts. They are shipped unmodified as part of egui's default font set. OFL-1.1 is a free license the Free Software Foundation lists as GPL-compatible. The Ubuntu Font License allows embedding the unmodified font in software.

## Other Rust crates

The rest of `Cargo.lock` is permissive. The expressions that actually appear, and the choice we rely on when an expression is a disjunction:

- `MIT OR Apache-2.0`, `Apache-2.0 OR MIT`, `MIT/Apache-2.0`, `Apache-2.0/MIT`, `MIT / Apache-2.0`, and `Apache-2.0 AND MIT` — the bulk of the graph, including `dfn3_rs`, `wasapi`, and the `windows` crate.
- `MIT` and `Apache-2.0` alone.
- `BSD-3-Clause` (`nnnoiseless`), `BSD-3-Clause OR Apache-2.0`, `BSD-3-Clause OR MIT OR Apache-2.0`, `BSD-2-Clause OR Apache-2.0 OR MIT`.
- `Zlib`, `Zlib OR Apache-2.0 OR MIT`, `MIT OR Apache-2.0 OR Zlib`, `MIT OR Zlib OR Apache-2.0`.
- `0BSD OR MIT OR Apache-2.0`.
- `ISC`.
- `Unlicense OR MIT` and `Unlicense/MIT`.
- `CC0-1.0`.
- `BSL-1.0` (Boost).
- `BlueOak-1.0.0 OR MIT OR Apache-2.0`. We rely on MIT or Apache-2.0.
- `Unicode-3.0`, and `(MIT OR Apache-2.0) AND Unicode-3.0` for `unicode-ident`. The Unicode data license covers the data files; the code license covers the code.
- `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` (`rustix`, `linux-raw-sys`).
- `MIT OR Apache-2.0 OR LGPL-2.1-or-later` (`r-efi`). We rely on MIT or Apache-2.0, not on the LGPL option.

No crate in the lockfile required us to accept a GPL-2.0-only term.

## System libraries we link and do not ship

On Linux the binary links `libpulse` (the Pulse client library), which is LGPL-2.1-or-later, dynamically, as the system provides it. We do not vendor it. GPL-3.0 code may be combined with an LGPL library used this way. PipeWire itself is MIT and is also a system service, not part of the package.

The Windows build talks to system DLLs (`ole32`, `mmdevapi`, and the WinRT string runtime) through the `windows` and `wasapi` crates. Those DLLs are part of Windows. Their license is the Windows license on the machine, not a license we redistribute.

## Things we deliberately do not ship

VB-CABLE and Voicemeeter are closed donationware. Their terms are not GPL-compatible for redistribution. A user may install them on their own; Boom-Box will use their devices if they are present. We do not include the driver, the installer, or the VB-Audio license, because we do not include the software.

A signed build of any third-party virtual audio driver is that publisher's binary. MIT source upstream of such a driver does not by itself give us the right to redistribute the signed file. We do not.
