# Roadmap

The goal of 1.0 is a product that is as easy as DroidCam and free of its
limits: every camera, every resolution, no watermark, no paywall, on Linux,
Windows and macOS.

## 0.1, in progress

- [x] Protocol core with tests: framing, control messages, TLS pairing,
      encrypted media, mDNS discovery, sessions over UDP and TCP, rate control
- [x] Desktop decoding and pixel conversion
- [x] Virtual camera abstraction and the Linux backend
- [x] Desktop application with live preview, device list and settings
- [x] Synthetic phone sender and end-to-end tests
- [x] Windows and macOS virtual camera backends, type-checked only
- [x] Android application: camera service, hardware encoder, Slint UI,
      compiled for arm64 but not yet run on a phone
- [ ] Run the phone app and the Windows and macOS cameras on real hardware

## 0.2

- [ ] Audio: Opus from the phone, virtual microphone on the desktop
- [ ] Hardware decode on the desktop (VAAPI, D3D11VA, VideoToolbox)
- [ ] Signed releases for Linux, Windows, macOS and Android
- [ ] Move the macOS camera to a CoreMediaIO camera extension

## 0.3

- [ ] Camera controls: exposure, focus mode, white balance
- [ ] Adaptive resolution and frame rate on weak networks
- [ ] Background mode and autostart on the desktop
- [ ] Translations

## 1.0

- [ ] Installer and driver packages for each platform
- [ ] Automatic updates
- [ ] Documentation for troubleshooting and corporate networks
