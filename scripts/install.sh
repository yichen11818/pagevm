#!/usr/bin/env sh
# PageVM one-line installer for Linux (x86_64) and macOS (arm64 / x86_64).
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.sh | sh
# Optional env vars:
#   PAGEVM_VERSION=v0.2.0           Pin a specific release tag (default: latest)
#   PAGEVM_INSTALL_DIR=~/.local/bin Override target binary directory
#   PAGEVM_SKIP_VERIFY=1            Skip SHA-256 checksum check (not recommended)

set -eu

REPO="yichen11818/pagevm"
INSTALL_DIR="${PAGEVM_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${PAGEVM_VERSION:-}"

say() {
    printf '%s\n' "$*"
}

err() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        err "required command not found: $1"
    fi
}

need_cmd curl
need_cmd tar
need_cmd mktemp

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
    Linux)
        case "$ARCH" in
            x86_64|amd64)
                ASSET="pagevm-linux-x86_64.tar.gz"
                ;;
            *)
                err "no prebuilt Linux binary for architecture '$ARCH' (build from source with: cargo install --git https://github.com/$REPO)"
                ;;
        esac
        ;;
    Darwin)
        case "$ARCH" in
            arm64|aarch64)
                ASSET="pagevm-macos-arm64.tar.gz"
                ;;
            x86_64|amd64)
                ASSET="pagevm-macos-x86_64.tar.gz"
                ;;
            *)
                err "no prebuilt macOS binary for architecture '$ARCH'"
                ;;
        esac
        ;;
    *)
        err "unsupported OS '$OS' (on Windows, use scripts/install.ps1)"
        ;;
esac

# Resolve latest tag via HTML redirect (avoids GitHub REST API 60 req/hr rate limit)
if [ -z "$VERSION" ]; then
    FINAL_URL="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest")" || err "failed to resolve latest release tag"
    VERSION="${FINAL_URL##*/}"
    case "$VERSION" in
        v*) ;;
        *) err "unexpected release tag resolved: '$VERSION' (set PAGEVM_VERSION=v0.2.0 explicitly)" ;;
    esac
fi

BASE_URL="https://github.com/$REPO/releases/download/$VERSION"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

say "Installing PageVM $VERSION ($ASSET)..."
curl -fL --progress-bar "$BASE_URL/$ASSET" -o "$TMP_DIR/$ASSET" || err "failed to download $BASE_URL/$ASSET"

if [ "${PAGEVM_SKIP_VERIFY:-0}" != "1" ]; then
    curl -fsSL "$BASE_URL/SHA256SUMS.txt" -o "$TMP_DIR/SHA256SUMS.txt" || err "failed to download SHA256SUMS.txt"
    EXPECTED="$(awk -v f="$ASSET" '$2 == f || $2 == ("*" f) { print $1; exit }' "$TMP_DIR/SHA256SUMS.txt")"
    [ -n "$EXPECTED" ] || err "checksum entry for $ASSET not found in SHA256SUMS.txt"
    if command -v sha256sum >/dev/null 2>&1; then
        ACTUAL="$(sha256sum "$TMP_DIR/$ASSET" | awk '{ print $1 }')"
    elif command -v shasum >/dev/null 2>&1; then
        ACTUAL="$(shasum -a 256 "$TMP_DIR/$ASSET" | awk '{ print $1 }')"
    else
        err "neither sha256sum nor shasum found (set PAGEVM_SKIP_VERIFY=1 to bypass)"
    fi
    if [ "$EXPECTED" != "$ACTUAL" ]; then
        err "SHA-256 mismatch for $ASSET (expected $EXPECTED, got $ACTUAL)"
    fi
    say "✓ SHA-256 verified ($ACTUAL)"
fi

tar -xzf "$TMP_DIR/$ASSET" -C "$TMP_DIR"
mkdir -p "$INSTALL_DIR"
install -m 0755 "$TMP_DIR/pagevm" "$INSTALL_DIR/pagevm" 2>/dev/null || {
    cp "$TMP_DIR/pagevm" "$INSTALL_DIR/pagevm"
    chmod +x "$INSTALL_DIR/pagevm"
}

INSTALLED_VER="$("$INSTALL_DIR/pagevm" --version 2>/dev/null || printf 'pagevm %s' "$VERSION")"
say "✓ Installed $INSTALLED_VER -> $INSTALL_DIR/pagevm"

case ":$PATH:" in
    *":$INSTALL_DIR:"*)
        say "Run 'pagevm --help' to get started."
        ;;
    *)
        say ""
        say "Add PageVM to your PATH:"
        say "  export PATH=\"$INSTALL_DIR:\$PATH\""
        ;;
esac
