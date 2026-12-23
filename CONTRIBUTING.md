# Contributing

Thanks for helping to build Shuttercast.

## Prerequisites

- Rust stable with `rustfmt` and `clippy` (`rustup component add rustfmt clippy`)
- FFmpeg development libraries: `libavcodec`, `libavformat`, `libavutil`,
  `libswscale`, `libswresample`, `libavfilter`, `libavdevice`, and `libclang`
  for bindgen. On Debian and Ubuntu:

  ```sh
  sudo apt-get install libavcodec-dev libavformat-dev libavutil-dev libswscale-dev \
    libswresample-dev libavfilter-dev libavdevice-dev libclang-dev
  ```

- Linux only: `v4l2loopback` for the virtual webcam
  (`sudo modprobe v4l2loopback exclusive_caps=1`)
- Android only: Android SDK, NDK and the `aarch64-linux-android` Rust target

## Everyday commands

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Commit messages

Use [Conventional Commits](https://www.conventionalcommits.org/): `feat:`,
`fix:`, `perf:`, `docs:`, `refactor:`, `test:`, `chore:`, with an optional
scope such as `core` or `vcam`. Keep the subject in the imperative mood and
under 72 characters.

## Pull requests

1. Open an issue first for anything larger than a bug fix.
2. Keep the change focused, and add tests for protocol and codec behaviour.
3. Make sure the three commands above pass.
4. Describe what you tested and on which platform.

## Protocol changes

The wire protocol is versioned. Any incompatible change needs a version bump
and an update to [docs/PROTOCOL.md](docs/PROTOCOL.md) in the same pull request.
