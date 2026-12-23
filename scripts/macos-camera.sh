#!/usr/bin/env bash
set -euo pipefail

readonly INSTALL_DIR="/Library/CoreMediaIO/Plug-Ins/DAL"
readonly BUNDLE_NAME="Shuttercast.camera"
readonly BUNDLE_PATH="/Library/CoreMediaIO/Plug-Ins/DAL/Shuttercast.camera"
readonly EXPECTED_INSTALL_DIR="/Library/CoreMediaIO/Plug-Ins/DAL"
readonly EXPECTED_BUNDLE_NAME="Shuttercast.camera"
readonly PLUGIN_TYPE_UUID="30010C1C-93BF-11D8-8B5B-000A95AF9C6A"
readonly FACTORY_UUID="C4E7A0F2-5B1D-4A93-8F6C-2D9B7E1A3C58"
readonly FACTORY_SYMBOL="CMIOPluginInitialize"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
STAGE_DIR="${ROOT_DIR}/target/macos-camera"
STAGE_BUNDLE="${STAGE_DIR}/${BUNDLE_NAME}"
DYLIB_NAME="libshuttercast_dal.dylib"

log() {
  printf '%s\n' "$*"
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

as_root() {
  if [[ "${EUID:-$(id -u)}" -eq 0 ]]; then
    "$@"
  else
    sudo "$@"
  fi
}

host_triple() {
  local triple
  triple="$(rustc -vV | awk '/^host: / { print $2 }')"
  case "${triple}" in
    aarch64-apple-darwin | x86_64-apple-darwin) printf '%s\n' "${triple}" ;;
    *) die "unsupported host architecture: ${triple}" ;;
  esac
}

target_dir() {
  local dir="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"
  case "${dir}" in
    /*) printf '%s\n' "${dir}" ;;
    *) printf '%s\n' "${ROOT_DIR}/${dir}" ;;
  esac
}

write_plist() {
  cat > "${STAGE_BUNDLE}/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>English</string>
	<key>CFBundleExecutable</key>
	<string>Shuttercast</string>
	<key>CFBundleIdentifier</key>
	<string>app.shuttercast.dal</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>Shuttercast</string>
	<key>CFBundlePackageType</key>
	<string>BNDL</string>
	<key>CFBundleShortVersionString</key>
	<string>0.1.0</string>
	<key>CFBundleVersion</key>
	<string>1</string>
	<key>CFBundleSupportedPlatforms</key>
	<array>
		<string>MacOSX</string>
	</array>
	<key>LSMinimumSystemVersion</key>
	<string>12.0</string>
	<key>CFPlugInFactories</key>
	<dict>
		<key>${FACTORY_UUID}</key>
		<string>${FACTORY_SYMBOL}</string>
	</dict>
	<key>CFPlugInTypes</key>
	<dict>
		<key>${PLUGIN_TYPE_UUID}</key>
		<array>
			<string>${FACTORY_UUID}</string>
		</array>
	</dict>
</dict>
</plist>
PLIST
}

check_bundle_path() {
  if [[ "${INSTALL_DIR}" != "${EXPECTED_INSTALL_DIR}" || "${BUNDLE_NAME}" != "${EXPECTED_BUNDLE_NAME}" ]]; then
    die "refusing to touch unexpected location: ${BUNDLE_PATH}"
  fi
  if [[ "${BUNDLE_PATH}" != "/Library/CoreMediaIO/Plug-Ins/DAL/Shuttercast.camera" ]]; then
    die "refusing to touch unexpected path: ${BUNDLE_PATH}"
  fi
}

remove_bundle() {
  check_bundle_path
  if [[ -e "${BUNDLE_PATH}" || -L "${BUNDLE_PATH}" ]]; then
    as_root rm -rf -- "${BUNDLE_PATH}"
  fi
}

build_bundle() {
  local triple dir dylib
  command -v cargo >/dev/null 2>&1 || die "cargo was not found on PATH"
  command -v rustc >/dev/null 2>&1 || die "rustc was not found on PATH"
  command -v codesign >/dev/null 2>&1 || die "codesign was not found on PATH"
  triple="$(host_triple)"
  dir="$(target_dir)"
  log "building shuttercast-vcam-dal for ${triple}"
  cargo build --release --manifest-path "${ROOT_DIR}/Cargo.toml" -p shuttercast-vcam-dal --target "${triple}"
  dylib="${dir}/${triple}/release/${DYLIB_NAME}"
  [[ -f "${dylib}" ]] || die "built library not found: ${dylib}"
  mkdir -p "${STAGE_BUNDLE}/Contents/MacOS"
  cp -f "${dylib}" "${STAGE_BUNDLE}/Contents/MacOS/Shuttercast"
  write_plist
  chmod 0755 "${STAGE_BUNDLE}/Contents/MacOS/Shuttercast"
  chmod 0644 "${STAGE_BUNDLE}/Contents/Info.plist"
  codesign -f -s - "${STAGE_BUNDLE}"
  log "staged ${STAGE_BUNDLE}"
}

install_plugin() {
  build_bundle
  check_bundle_path
  as_root install -d "${INSTALL_DIR}"
  remove_bundle
  as_root cp -R "${STAGE_BUNDLE}" "${BUNDLE_PATH}"
  as_root chmod -R u+rwX,go+rX,go-w "${BUNDLE_PATH}"
  log "installed ${BUNDLE_PATH}"
  log "restart applications that use the camera to load the plugin"
}

uninstall_plugin() {
  remove_bundle
  log "removed ${BUNDLE_PATH}"
}

if [[ "$(uname -s)" != "Darwin" ]]; then
  die "this script only runs on macOS"
fi

case "${1:-install}" in
  install) install_plugin ;;
  --uninstall | uninstall) uninstall_plugin ;;
  *)
    printf 'usage: %s [install|--uninstall]\n' "$0" >&2
    exit 2
    ;;
esac
