# Architecture

## Components

| Crate | Role |
| --- | --- |
| `shuttercast-core` | The protocol. Used by the phone and by the desktop, so both ends always agree on the wire format. |
| `shuttercast-codec` | Desktop decoding: FFmpeg decoders, pixel format conversion, rotation and mirroring. |
| `shuttercast-vcam` | Virtual camera backends, one per operating system, behind one interface. |
| `shuttercast-desktop` | The desktop application: Slint UI, discovery, session management, decode pipeline. |
| `shuttercast-android` | The phone application library: Slint UI, JNI bridge to the Kotlin camera service, sender session. |
| `shuttercast-synth` | A synthetic phone sender that produces test video for end-to-end tests and benchmarks. |

## Data flow on the desktop

```
UDP socket ─► header ─► AES-GCM ─► depacketizer ─► frame queue ─► decoder ─► converter ─┬─► Slint preview
                        open      (30 ms window)   (4 frames)   (FFmpeg)   rotate/mirror  └─► virtual webcam
```

The control connection runs on a Tokio runtime. Decoding runs on its own
thread because FFmpeg is synchronous. The frame queue is short on purpose: when
it is full the receiver drops the frame, asks the phone for a keyframe and
waits for it, so latency never grows and the decoder never sees a broken
reference chain.

## Data flow on the phone

```
Camera2 ─► MediaCodec input surface ─► MediaCodec ─► JNI ─► core: fragment, seal, send
            (hardware encoder)         (Annex B)            (UDP or TCP)
```

The camera feeds the encoder surface directly, so frames are never copied
through application memory. The phone UI shows status and settings; it does not
render a preview, which lets the screen stay off while streaming.

### Pieces of the phone application

| Piece | Where | Role |
| --- | --- | --- |
| UI and streaming core | `crates/android`, a `cdylib` loaded by the activity | Slint window, sender session, TLS, mDNS, packetisation, encryption |
| Camera service | `CameraService.kt` | Camera2 into the MediaCodec input surface, hardware H.264 encoder, torch and zoom |
| Bridge | `bridge.rs`, `Native.kt`, `Commands.kt` | Encoded frames pass from Kotlin to Rust as direct byte buffers; control passes back as static calls |
| Activity | `MainActivity.kt` | Permissions, multicast lock, Wi-Fi address, camera list |

The activity extends `NativeActivity`, which is the activity type the Slint
Android backend supports. The service runs in the foreground with the camera
type so that streaming continues when the window is not in front.

## Latency budget on a LAN

| Stage | Typical |
| --- | --- |
| Camera exposure and encoder | 15 to 25 ms |
| Wi-Fi | 2 to 8 ms |
| Reassembly window | 0 ms in order, up to 30 ms after a loss |
| Decode | 3 to 8 ms |
| Convert and present | 2 to 4 ms |

## Security

The control channel is TLS with a self-signed certificate that the receiver
pins after the user confirms a six digit code. Media keys are exported from the
TLS session and protect UDP packets with AES-128-GCM. The phone keeps a list
of approved receivers. See [SECURITY.md](../SECURITY.md).

## Why these choices

**A small custom protocol instead of WebRTC.** WebRTC brings ICE, DTLS, SRTP
and a large dependency tree. On a LAN they buy nothing, and they cost binary
size, startup time and CPU on the phone. A 24 byte header, hardware encoders
and a tight jitter window give lower latency with far less code.

**Slint for both user interfaces.** One language and one component model for
the phone and the desktop, with a Rust core underneath. The UI is compiled to
native code and rendered without a browser engine.

**FFmpeg for decoding.** One decoder library covers H.264, HEVC, VP9 and AV1 on
all three desktop operating systems, with hardware acceleration available
through VAAPI, D3D11VA and VideoToolbox.

**ring for cryptography.** Smaller than the alternatives and it builds without
a C toolchain on every target. The TLS provider is swappable if post-quantum
key exchange becomes a requirement.
