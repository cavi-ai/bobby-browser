#!/usr/bin/env bash
# Install bobby (+ mcp-gateway, acp-gateway) from the latest (or $BOBBY_VERSION)
# GitHub Release archive, verified against the SHA-256 GitHub records for it.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/cavi-ai/bobby-browser/main/scripts/install.sh | bash
# Optional env:
#   BOBBY_VERSION=0.6.0   # without leading v; default = latest release
#   INSTALL_DIR=~/.local/bin
#   BOBBY_SHARE_DIR=~/.local/share/bobby-browser
#   BOBBY_ARCHIVE=/path/to/release.tar.gz
#   BOBBY_RELEASES_URL=https://api.github.com/repos/cavi-ai/bobby-browser/releases
set -euo pipefail

RELEASES_URL="${BOBBY_RELEASES_URL:-https://api.github.com/repos/cavi-ai/bobby-browser/releases}"
RELEASES_URL="${RELEASES_URL%/}"
INSTALL_DIR="${INSTALL_DIR:-${HOME}/.local/bin}"
BOBBY_SHARE_DIR="${BOBBY_SHARE_DIR:-$(dirname "$INSTALL_DIR")/share/bobby-browser}"

need() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "install.sh: need \`$1\` on PATH" >&2
    exit 1
  }
}

need tar
need uname

os="$(uname -s | tr '[:upper:]' '[:lower:]')"
arch="$(uname -m)"
case "$os" in
  linux) asset_os=linux ;;
  darwin) asset_os=macos ;;
  *)
    echo "install.sh: unsupported OS: $os (use install.ps1 on Windows)" >&2
    exit 1
    ;;
esac
case "$arch" in
  x86_64 | amd64) asset_arch=x64 ;;
  arm64 | aarch64) asset_arch=arm64 ;;
  *)
    echo "install.sh: unsupported arch: $arch" >&2
    exit 1
    ;;
esac

if [[ -n "${BOBBY_VERSION:-}" ]]; then
  VERSION="${BOBBY_VERSION#v}"
  release_path="tags/v${VERSION}"
else
  if [[ -n "${BOBBY_ARCHIVE:-}" ]]; then
    echo "install.sh: BOBBY_VERSION is required with BOBBY_ARCHIVE" >&2
    exit 1
  fi
  release_path="latest"
fi

if [[ -z "${BOBBY_ARCHIVE:-}" ]]; then
  need curl
  need python3
  if ! release="$(curl -fsSL "${RELEASES_URL}/${release_path}")"; then
    echo "install.sh: no release at ${RELEASES_URL}/${release_path}" >&2
    exit 1
  fi
  asset_info="$(python3 -c '
import json, sys
release = json.load(sys.stdin)
version = release["tag_name"].removeprefix("v")
name = f"bobby-browser-{version}-{sys.argv[1]}.tar.gz"
asset = next((a for a in release["assets"] if a["name"] == name), {})
digest = (asset.get("digest") or "").removeprefix("sha256:")
print(version, asset.get("browser_download_url", "-"), digest)
' "${asset_os}-${asset_arch}" <<<"$release")"
  read -r VERSION URL expected <<<"$asset_info"
  if [[ "$URL" == "-" ]]; then
    echo "install.sh: no ${asset_os}-${asset_arch} archive in release ${VERSION}" >&2
    exit 1
  fi
fi

ASSET="bobby-browser-${VERSION}-${asset_os}-${asset_arch}.tar.gz"
STAGE="bobby-browser-${VERSION}-${asset_os}-${asset_arch}"

tmpdir="$(mktemp -d)"
destinations=()
slots=()
promoting=()
component_count=0
complete=false

finish_install() {
  local status=$?
  local index destination slot
  for ((index = component_count - 1; index >= 0; index--)); do
    destination="${destinations[index]}"
    slot="${slots[index]}"
    if [[ "$complete" == false ]]; then
      if [[ -e "$slot/previous" || -L "$slot/previous" ]]; then
        if [[ -e "$destination" || -L "$destination" ]]; then
          if ! mv "$destination" "$slot/failed"; then
            echo "install.sh: could not roll back ${destination}; backup at ${slot}/previous" >&2
            continue
          fi
        fi
        if ! mv "$slot/previous" "$destination"; then
          echo "install.sh: could not restore ${destination}; backup at ${slot}/previous" >&2
          continue
        fi
      elif [[ "${promoting[index]:-0}" == 1 && ! -e "$slot/pending" ]]; then
        if ! mv "$destination" "$slot/failed"; then
          echo "install.sh: could not roll back ${destination}" >&2
          continue
        fi
      fi
    fi
    rm -rf "$slot" || echo "install.sh: could not remove ${slot}" >&2
  done
  rm -rf "$tmpdir" || echo "install.sh: could not remove ${tmpdir}" >&2
  return "$status"
}

trap finish_install EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [[ -n "${BOBBY_ARCHIVE:-}" ]]; then
  archive="${BOBBY_ARCHIVE}"
  if [[ ! -f "$archive" ]]; then
    echo "install.sh: archive not found: ${archive}" >&2
    exit 1
  fi
else
  archive="${tmpdir}/${ASSET}"
  echo "install.sh: fetching ${URL}"
  curl -fsSL -o "$archive" "$URL"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$archive")"
  else
    need shasum
    actual="$(shasum -a 256 "$archive")"
  fi
  actual="${actual%%[[:space:]]*}"
  if [[ -z "$expected" || "$actual" != "$expected" ]]; then
    echo "install.sh: SHA-256 mismatch for ${ASSET}" >&2
    exit 1
  fi
fi
tar -xzf "$archive" -C "$tmpdir"

src_dir="${tmpdir}/${STAGE}"
if [[ ! -f "${src_dir}/bobby" ]]; then
  echo "install.sh: archive missing ${STAGE}/bobby" >&2
  exit 1
fi

stage_component() {
  local source="$1"
  local destination="$2"
  local slot
  mkdir -p "$(dirname "$destination")"
  if [[ -e "$destination" && ! -L "$destination" ]]; then
    if [[ -d "$source" && ! -d "$destination" || ! -d "$source" && ! -f "$destination" ]]; then
      echo "install.sh: unexpected destination type: ${destination}" >&2
      return 1
    fi
  fi
  slot="$(mktemp -d "${destination}.install.XXXXXX")"
  destinations[component_count]="$destination"
  slots[component_count]="$slot"
  component_count=$((component_count + 1))
  if [[ -d "$source" ]]; then
    cp -R "$source" "$slot/pending"
  else
    install -m 755 "$source" "$slot/pending"
  fi
}

stage_component "${src_dir}/bobby" "${INSTALL_DIR}/bobby"
for bin in mcp-gateway acp-gateway; do
  if [[ -f "${src_dir}/${bin}" ]]; then
    stage_component "${src_dir}/${bin}" "${INSTALL_DIR}/${bin}"
  else
    echo "install.sh: warn: archive missing ${bin} (older release?); MCP/ACP hosts need it beside bobby" >&2
  fi
done

vision_share="${BOBBY_SHARE_DIR}/scripts/vision-mlx"
if [[ -d "${src_dir}/scripts/vision-mlx" ]]; then
  stage_component "${src_dir}/scripts/vision-mlx" "$vision_share"
fi

companion_share="${BOBBY_SHARE_DIR}/firefox-companion"
if [[ -d "${src_dir}/firefox-companion" ]]; then
  stage_component "${src_dir}/firefox-companion" "$companion_share"
fi

for ((index = 0; index < component_count; index++)); do
  destination="${destinations[index]}"
  slot="${slots[index]}"
  if [[ -e "$destination" || -L "$destination" ]]; then
    mv "$destination" "$slot/previous"
  fi
  promoting[index]=1
  mv "$slot/pending" "$destination"
done
complete=true
for destination in "${destinations[@]}"; do
  echo "install.sh: installed ${destination}"
done

if ! command -v bobby >/dev/null 2>&1; then
  echo "install.sh: add ${INSTALL_DIR} to PATH, then run: bobby doctor" >&2
else
  echo "install.sh: next: bobby doctor"
fi
