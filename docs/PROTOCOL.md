# Shuttercast protocol, version 1

This document specifies the wire protocol between the **sender** (the Android
app, acting as the server) and the **receiver** (the desktop app, acting as the
client). Version 1 is implemented by `shuttercast-core`.

| Concern | Choice |
| --- | --- |
| Discovery | mDNS / DNS-SD, service `_shuttercast._udp.local.` |
| Control | TCP with TLS 1.3 (TLS 1.2 permitted), default port 4747 |
| Media, Wi-Fi | UDP, one datagram per packet |
| Media, USB | TCP, multiplexed on the control connection |
| Control encoding | CBOR, length-prefixed records |
| Media encryption | AES-128-GCM with keys exported from the TLS session |

## 1. Discovery

The sender registers a DNS-SD service of type `_shuttercast._udp.local.` on its
control port. TXT properties:

| Key | Meaning |
| --- | --- |
| `v` | Protocol version, `1` |
| `id` | Device id, lowercase hex; the phone uses the SHA-256 fingerprint of its certificate |
| `name` | Human readable device name |
| `code` | Six digit pairing code (section 2) |
| `caps` | Comma separated video codecs, e.g. `h264,hevc,av1` |

The receiver browses for the service type. It may also connect directly to an
address, which is how USB works: the receiver asks `adb` to forward a local
port to port 4747 on the phone and connects to `127.0.0.1`.

## 2. Security and pairing

The sender owns a persistent self-signed ECDSA P-256 certificate. Its
**fingerprint** is the SHA-256 digest of the DER encoding.

```
pairing_code = zero_pad(u32_be(SHA-256(fingerprint)[0..4]) mod 1000000, 6)
```

The sender shows this code in its UI and publishes it over mDNS.

The receiver trusts on first use. On every connection it computes the
fingerprint of the certificate presented by the sender. If the device id is
already pinned, the fingerprints must match. Otherwise the receiver shows the
code it derived and the user confirms that it equals the code on the phone; the
fingerprint is then pinned for that device id.

The receiver identifies itself with a persistent random `client_id` (32 hex
characters). The sender keeps a list of approved client ids. An unknown client
is approved by the user on the phone, or automatically when the sender is
configured to trust its network.

Media keys are derived from the TLS session with the RFC 5705 exporter:

```
exporter = TLS.export_keying_material("EXPORTER-shuttercast-v1", no context, 32)
key_s2r  = exporter[0..16]
key_r2s  = exporter[16..32]
```

UDP media is always encrypted. TCP media is already protected by TLS and is
sent in the clear inside the record layer.

## 3. Control channel

Every record on the TLS connection is

```
u32_be  length      (bytes that follow, including the type byte, at most 2 MiB)
u8      type        0x01 control message, 0x02 media packet
bytes   body        CBOR message, or a media packet (section 4)
```

Record type `0x02` appears only when media uses TCP. UDP media travels on a
separate socket and never on the control connection. `media_port` is the
receiver's UDP port in `start_stream` and the sender's UDP port in
`stream_ready`; video, audio and probes share that one socket and are told
apart by the packet `kind`.

Messages are a CBOR map with a single key naming the message (serde externally
tagged enum, snake case). Unknown fields inside a message are ignored.

### Sender to receiver

| Message | Fields |
| --- | --- |
| `hello` | `protocol`, `device_id`, `device_name`, `model`, `os`, `app`, `cameras[]`, `video[]`, `audio[]` |
| `pair_result` | `approved`, `reason` |
| `stream_ready` | `session_id`, `media_port`, `encrypted` |
| `stream_stopped` | `reason` |
| `pong` | `t1`, `t2`, `t3` (microseconds) |
| `camera_state` | `camera_id`, `rotation`, `mirror`, `torch`, `zoom` |
| `stats` | `fps`, `bitrate_kbps`, `dropped_frames` |
| `error` | `code`, `message` |
| `goodbye` | none |

### Receiver to sender

| Message | Fields |
| --- | --- |
| `pair_request` | `client_id`, `client_name`, `protocol` |
| `start_stream` | `video`, `audio`, `transport`, `media_port` |
| `stop_stream` | none |
| `keyframe_request` | none |
| `feedback` | `rtt_us`, `loss_permille`, `jitter_us`, `decode_us`, `received_kbps` |
| `ping` | `t1` |
| `set_camera` | `camera_id` |
| `set_torch` | `on` |
| `set_zoom` | `factor` |
| `set_mirror` | `on` |
| `set_rotation` | `quarter_turns` |
| `goodbye` | none |

`video` is `{ codec, width, height, fps, bitrate_kbps, gop_seconds, low_latency }`
with `codec` one of `h264`, `hevc`, `vp9`, `av1`. `audio` is
`{ codec, sample_rate, channels, bitrate_kbps }` with `codec` `opus`, or
absent for video only. `transport` is `udp` or `tcp`.

### Handshake

1. The receiver opens the TLS connection and reads `hello`.
2. The receiver checks the protocol version, then the certificate fingerprint
   (section 2).
3. The receiver sends `pair_request` and reads `pair_result`.
4. The receiver sends `start_stream` and reads `stream_ready` or `error`.
5. Media flows. Either side may send the control messages above at any time.
6. Either side sends `goodbye` or closes the connection.

## 4. Media packets

Every media packet starts with a 24 byte big-endian header:

```
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|          magic 0x5343         |  version 1    |     kind      |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                          session_id                          |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                             seq                             |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                          frame_id                            |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                        timestamp_us                          |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|     flags     |  frag_index   |  frag_count  |   reserved    |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                          payload                             |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

| Field | Meaning |
| --- | --- |
| `kind` | 1 video, 2 audio, 3 probe |
| `session_id` | Chosen by the sender in `stream_ready`; packets from other sessions are discarded |
| `seq` | Per session packet counter, used for loss measurement |
| `frame_id` | Per stream frame counter |
| `timestamp_us` | Capture time in microseconds, wrapping at 2^32 |
| `frag_index`, `frag_count` | Fragment position within the frame, count from 1 to 255 |
| `flags` | See below |

Flags: bit 0 `KEY` (keyframe), bit 1 `END` (last fragment), bit 2 `CONFIG`
(codec configuration such as SPS/PPS precedes the frame data in this fragment),
bits 3-4 rotation in quarter turns, bit 5 `MIRROR`, bit 6 `DISCONT`
(decoder must be flushed before this frame), bit 7 `ECHO` (probe reply).

A frame is split into fragments of at most 1200 payload bytes over UDP and at
most 60000 over TCP. All fragments of a keyframe carry `KEY`, and the first
fragment of a keyframe carries the codec configuration with `CONFIG`, so any
keyframe is self contained.

When the session is encrypted the payload is
`AES-128-GCM(key, nonce, aad = header, plaintext)` followed by the 16 byte tag,
with `nonce = session_id || seq || 0x00000000`. `seq` never repeats within a
session, so the nonce is unique.

### Reassembly

The receiver keeps fragments per `frame_id` and emits a frame once every
fragment has arrived. A frame that stays incomplete for 30 ms is dropped. After
any loss the receiver discards frames until the next keyframe and sends
`keyframe_request`, rate limited to one request per 500 ms.

### Probes

With UDP media the receiver sends a probe packet to the sender's media address
once per second. The probe payload is the receiver's monotonic clock in
microseconds (8 bytes). The sender replies with a packet carrying `ECHO`, the
same 8 bytes and its own clock (8 bytes), and from then on sends media to the
address the probe came from. Probes keep NAT and firewall mappings alive and
let both sides measure round trip time and clock offset.

## 5. Feedback and rate control

Every 500 ms the receiver sends `feedback` with the round trip time, the
packet loss of the last interval in permille, the inter-arrival jitter and the
time its decoder spent on the last frame.

The sender adjusts its encoder bitrate between a floor and the bitrate
requested in `start_stream`: it multiplies the target by 0.85 when loss
exceeds 2 %, and by 1.05 when loss is below 0.5 % and the measured receive rate
is at least 90 % of the target. After a loss event the encoder is asked for a
keyframe.

## 6. Versioning

`hello.protocol` and `pair_request.protocol` carry the version. A peer that
does not implement the same version answers with `error` and closes the
connection. Future versions may add message fields and TXT keys; peers ignore
what they do not know.
