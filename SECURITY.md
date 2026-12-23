# Security policy

## Threat model

The sender runs on the phone and listens on the local network. Anyone on the
same network can reach it, so the protocol assumes an untrusted network:

- The control channel is TLS 1.3 (or 1.2) with a self-signed certificate. The
  receiver pins the certificate fingerprint on first use after the user
  confirms a six digit code that both sides derive from the fingerprint.
- A receiver must be approved on the phone before the phone streams to it.
- UDP media is encrypted and authenticated with AES-128-GCM. The keys come
  from the TLS session, so they never travel on the network.
- Nothing is sent to the internet. Shuttercast has no accounts, no telemetry
  and no update pings.
- The receiver's `client_id` is a bearer secret: a computer that learns an
  approved id can connect as that computer. It is stored in the desktop
  configuration file and never sent in the clear.

## Known limits

- Audio is specified in the protocol but not implemented yet.
- The media nonce is derived from a per-session packet counter. A session ends
  before the counter can wrap.

## Reporting a vulnerability

Please report security issues privately through GitHub's
[private vulnerability reporting](https://docs.github.com/code-security/security-advisories/guidance-on-reporting-and-writing-information-about-vulnerabilities/privately-reporting-a-security-vulnerability)
on this repository. Do not open a public issue for a vulnerability.

Include the affected version or commit, the platform, and steps to reproduce.
You can expect an acknowledgement within a week.
