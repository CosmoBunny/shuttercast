# Changelog

All notable changes to this project are documented in this file. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-24

### Added

- Protocol core: media packet framing and reassembly, CBOR control messages,
  TLS pairing with trust on first use, AES-128-GCM media encryption, mDNS
  discovery, sender and receiver sessions over UDP and TCP, rate control.
- Desktop decoding: FFmpeg decoders for H.264, HEVC, VP9 and AV1, rotation and
  mirroring in the YUV domain, conversion to YUYV and RGBA with BT.601 and
  BT.709 handling.
- Virtual camera abstraction with a v4l2loopback backend for Linux.
- Desktop application: Slint window with discovery, pairing by code, live
  preview, quick actions, latency history, event log and diagnostics; headless
  mode; USB through `adb forward`.
- Desktop quick actions (camera, torch, mirror, rotation, zoom, fullscreen),
  paired phone management, automatic reconnect and diagnostics export.
- Phone approval prompt for new computers, a list of known computers, live
  sending statistics and a torch switch.
- Synthetic phone sender and end-to-end tests that compare every delivered
  frame with the source.
- Android application: Slint UI and streaming core in Rust, Camera2 and
  MediaCodec service in Kotlin, Gradle project.

### Changed

- A computer that is not known yet needs approval on the phone. Approved
  computers are remembered by name and can be forgotten from the phone.
