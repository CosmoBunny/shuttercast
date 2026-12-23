# Shuttercast

**Your phone is the webcam. No watermark, no paywall, no account.**

Shuttercast streams the camera of an Android phone to a computer and exposes it
as a regular webcam. It is free software under the GNU General Public License
v3.0: no watermarks, no locked resolutions, no subscriptions, no telemetry.

> Early development. The protocol core is implemented and tested; the desktop
> and Android applications are being built on top of it. See the
> [roadmap](docs/ROADMAP.md) for what exists today and what comes next.

## Design

| Layer | Choice |
| --- | --- |
| Core | Rust, shared by both ends ([crates/core](crates/core)) |
| User interface | [Slint](https://slint.dev) on Android and on the desktop |
| Video | Hardware H.264, HEVC or AV1 encode on the phone, FFmpeg decode on the desktop |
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

## Repository layout

| Path | Contents |
| --- | --- |
| `crates/core` | Wire protocol, transport, discovery, pairing, sender and receiver sessions |
| `crates/codec` | Desktop video decoding and pixel format conversion |
| `crates/vcam` | Virtual camera backends for Linux, Windows and macOS |
| `crates/desktop` | Desktop receiver application |
| `crates/android` | Android sender library: Slint UI, JNI bridge, streaming core |
| `android` | Gradle project: camera service, permissions, packaging |
| `tools/synth` | Synthetic phone sender used by end-to-end tests and benchmarks |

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
