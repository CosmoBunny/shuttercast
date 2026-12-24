# Shuttercast

**Your phone is the webcam. No watermark, no paywall, no account.**

Shuttercast streams the camera of an Android phone to a computer and exposes it
as a regular webcam. It is free software under the GNU General Public License
v3.0: no watermarks, no locked resolutions, no subscriptions, no telemetry.

![The desktop app while streaming](docs/screenshots/desktop.png)

> Early development. The protocol, the desktop app and the Linux virtual camera
> are implemented and tested. The phone app and the Windows and macOS virtual
> cameras are written but have not been run on real hardware yet. See the
> [roadmap](docs/ROADMAP.md).

## Download

The first build is on the [releases page](https://github.com/shubhu121/shuttercast/releases/tag/v0.1.0).

| Platform | File |
| --- | --- |
| Android, arm64 | [shuttercast-android-arm64.apk](https://github.com/shubhu121/shuttercast/releases/latest/download/shuttercast-android-arm64.apk) |
| Windows x64 | [shuttercast-windows-x86_64.zip](https://github.com/shubhu121/shuttercast/releases/latest/download/shuttercast-windows-x86_64.zip) |
| macOS, Apple silicon | [shuttercast-macos-arm64.dmg](https://github.com/shubhu121/shuttercast/releases/latest/download/shuttercast-macos-arm64.dmg) |
| Linux x64 | [shuttercast-linux-x86_64.tar.gz](https://github.com/shubhu121/shuttercast/releases/latest/download/shuttercast-linux-x86_64.tar.gz) |

The Windows zip holds `shuttercast.exe` together with the FFmpeg DLLs it
needs. The macOS app is not signed, so the first launch takes a right-click
and Open. The Linux binary needs the FFmpeg shared libraries installed.

## What works today

| Piece | State | How it was checked |
| --- | --- | --- |
| Protocol core | done | 37 unit and session tests over real TLS, on UDP and TCP |
| Desktop decoding | done | decoded frames compared with the FFmpeg command line |
| Linux virtual camera | done | unit tests; the build sandbox has no loopback device, so it has not been driven on one |
| Windows virtual camera | written | type-checked for Windows; not run on Windows |
| macOS virtual camera | written | type-checked for macOS; not run on macOS |
| Desktop app | done | end-to-end with a synthetic phone; window rendered under Xvfb |
| Phone app | written | the debug APK builds in GitHub Actions; not run on a phone |

## Design

| Layer | Choice |
| --- | --- |
| Core | Rust, shared by both ends ([crates/core](crates/core)) |
| User interface | [Slint](https://slint.dev) on Android and on the desktop |
| Video | Hardware H.264 encode on the phone, FFmpeg decode on the desktop |
| Transport | UDP over Wi-Fi, TCP over USB (`adb forward`), TLS 1.3 control channel |
| Encryption | AES-128-GCM media keys exported from the TLS session |
| Discovery | mDNS, with pairing by a six digit code |
| Virtual webcam | v4l2loopback on Linux, Media Foundation on Windows, CoreMediaIO on macOS |

## How it works

```
┌──────────────────────────────┐          Wi-Fi (UDP) or USB (TCP)          ┌───────────────────────────────┐
│ Android phone, the sender    │ ────────────────────────────────────────► │ Desktop, the receiver         │
│                              │  TLS 1.3 control channel                  │                               │
│ Camera2 → MediaCodec         │  AES-128-GCM media packets                │ FFmpeg decoder                │
│ hardware encoder             │  mDNS discovery                           │ Slint preview                 │
│ Slint UI, Rust core          │                                            │ virtual webcam                │
└──────────────────────────────┘                                            └───────────────────────────────┘
```

## Getting started

### Desktop

Install the FFmpeg development libraries and Rust, then build:

```sh
cargo build --release -p shuttercast-desktop
```

On Linux, load the loopback module once so that a virtual camera exists:

```sh
sudo modprobe v4l2loopback exclusive_caps=1 card_label=Shuttercast
```

### Phone

The phone app is a Gradle project that builds the Rust library with the
Android NDK:

```sh
rustup target add aarch64-linux-android
cd android
gradle :app:assembleDebug
adb install app/build/outputs/apk/debug/app-debug.apk
```

Set `ANDROID_HOME` and `ANDROID_NDK_HOME` (or install the NDK through
`sdkmanager`). Gradle 8.11 and JDK 17 are expected. The build also needs the
SDK platform `android-35` and `build-tools;35.0.0`, because Slint compiles a
small Java helper for its Android backend.

### Use it

1. Start Shuttercast on the phone and press Start. It shows a six digit code.
2. Start Shuttercast on the computer. The phone appears in the list.
3. Click it and confirm the code. The first time a computer connects, the
   phone asks whether to allow it; allow it there too. The camera starts
   streaming.

For USB, enable USB debugging on the phone and plug it in. The phone appears
as a USB device when `adb` is on the PATH.

While the camera streams, the toolbar under the preview switches camera,
torch, mirror, rotation and zoom. The Details button adds a latency history,
and Fullscreen hides everything but the picture (`Esc` leaves it). Paired
phones are listed in the sidebar, where they can be forgotten, and Copy
diagnostics puts the stream statistics and the recent events on the clipboard.

The desktop app also runs without a window:

```sh
shuttercast --headless --connect 192.168.1.20:4747 --accept-new
```

## Repository layout

| Path | Contents |
| --- | --- |
| `crates/core` | Wire protocol, transport, discovery, pairing, sender and receiver sessions |
| `crates/codec` | Desktop video decoding and pixel format conversion |
| `crates/vcam` | Virtual camera backends for Linux, Windows and macOS |
| `crates/desktop` | Desktop receiver application |
| `crates/android` | Android sender library: Slint UI, JNI bridge, streaming core |
| `android` | Gradle project: camera service, permissions, packaging |
| `tools/synth` | Synthetic phone sender used by end-to-end tests |

## Documentation

- [Protocol specification](docs/PROTOCOL.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Roadmap](docs/ROADMAP.md)
- [Contributing](CONTRIBUTING.md)
- [Security policy](SECURITY.md)

## License

Copyright © 2026 Shuttercast contributors.

This program is free software: you can redistribute it and/or modify it under
the terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. See [LICENSE](LICENSE).
