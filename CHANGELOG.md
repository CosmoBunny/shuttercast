# Changelog

All notable changes to this project are documented in this file. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Protocol core: media packet framing and reassembly, CBOR control messages,
  TLS pairing with trust on first use, AES-128-GCM media encryption, mDNS
  discovery, sender and receiver sessions over UDP and TCP, rate control.
- Desktop decoding: FFmpeg decoders for H.264, HEVC, VP9 and AV1, rotation and
  mirroring in the YUV domain, conversion to YUYV and RGBA with BT.601 and
  BT.709 handling.
- Virtual camera abstraction with a v4l2loopback backend for Linux.
- Desktop application: Slint window with discovery, pairing by code, live
  preview and statistics; headless mode; USB through `adb forward`.
- Synthetic phone sender and end-to-end tests that compare every delivered
  frame with the source.
- Android application: Slint UI and streaming core in Rust, Camera2 and
  MediaCodec service in Kotlin, Gradle project.
