#!/usr/bin/env sh
set -eu

REPO="${NPM_MOUNT_GITHUB_REPO:-cristicretu/npm-mount}"
VERSION="${NPM_MOUNT_VERSION:-latest}"
INSTALL_DIR="${NPM_MOUNT_INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS-$ARCH" in
  Darwin-arm64)  TARGET="aarch64-apple-darwin" ;;
  Darwin-x86_64) TARGET="x86_64-apple-darwin" ;;
  *)
    echo "npm-mount: unsupported platform $OS-$ARCH (macOS arm64/x86_64 only)" >&2
    exit 1
    ;;
esac

ASSET="npm-mount-${TARGET}.tar.gz"
if [ "$VERSION" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${REPO}/releases/download/v${VERSION#v}"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading ${BASE_URL}/${ASSET}..."
curl -fsSL "${BASE_URL}/${ASSET}" -o "${TMP_DIR}/${ASSET}"
curl -fsSL "${BASE_URL}/${ASSET}.sha256" -o "${TMP_DIR}/${ASSET}.sha256"

(cd "$TMP_DIR" && shasum -a 256 -c "${ASSET}.sha256" >/dev/null)
tar -xzf "${TMP_DIR}/${ASSET}" -C "$TMP_DIR"

mkdir -p "$INSTALL_DIR"
install -m 755 "${TMP_DIR}/npm-mount" "${INSTALL_DIR}/npm-mount"

echo "Installed npm-mount to ${INSTALL_DIR}/npm-mount"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *) echo "Add ${INSTALL_DIR} to your PATH to run npm-mount directly." ;;
esac
