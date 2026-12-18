#!/bin/bash

set -euo pipefail

RED='\033[1;31m'
BLUE='\033[1;34m'
YELLOW='\033[1;33m'
GREEN='\033[1;32m'
CYAN='\033[1;36m'
BOLD='\033[1m'
RESET='\033[0m'
REPO="https://github.com/tunafysh/strata"
RELEASE_URL="$REPO/releases/latest/download"

info() {
    printf '%b\n' "${BLUE}Info${RESET}: $1"
}

warn() {
    printf '%b\n' "${YELLOW}Warning${RESET}: $1"
}

error() {
    printf '%b\n' "${RED}Error${RESET}: $1"
}

debug() {
    printf '%b\n' "${CYAN}Debug${RESET}: $1"
}

print() {
    printf '%b\n' "${BOLD}$1${RESET}"
}

check() {
    command -v "$1" >/dev/null 2>&1
}

if check curl; then
    DOWNLOADER="curl"
elif check wget; then
    DOWNLOADER="wget"
else
    error "Neither curl nor wget is installed."
    exit 2
fi

download() {
    local url="$1"
    local output="$2"

    case "$DOWNLOADER" in
        curl)
            curl -fL --progress-bar "$url" -o "$output"
            ;;
        wget)
            wget --progress=bar:force -O "$output" "$url"
            ;;
    esac
}

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
    Linux)
        PLATFORM="linux"
        ;;
    Darwin)
        PLATFORM="macos"
        ;;
    *)
        error "Unsupported operating system: $OS"
        exit 1
        ;;
esac

TARGET="${PLATFORM}-${ARCH}"
info "Detected platform: $TARGET"

ASSET="strata-${TARGET}.tar.gz"
DOWNLOAD_URL="$RELEASE_URL/$ASSET"

# Installation target
if [[ $EUID -eq 0 ]]; then
    TARGET_PATH="/usr/local/bin"
    info "Installing system-wide."
else
    TARGET_PATH="${HOME}/.local/bin"
    info "Installing locally for user: ${USER:-unknown}"
fi

# Prepare temporary directory
TEMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TEMP_DIR"' EXIT

ARCHIVE_PATH="$TEMP_DIR/$ASSET"

# Download
info "Downloading Strata..."
download "$DOWNLOAD_URL" "$ARCHIVE_PATH"

# Extract
info "Extracting archive..."
tar -xzf "$ARCHIVE_PATH" -C "$TEMP_DIR"

# Install
info "Installing Strata to $TARGET_PATH..."
mkdir -p "$TARGET_PATH"
install -m 755 "$TEMP_DIR/strata" "$TARGET_PATH/strata"

# Verify
if [[ -x "$TARGET_PATH/strata" ]]; then
    info "Strata installed successfully!"
    "$TARGET_PATH/strata" --version
else
    error "Installation failed."
    exit 1
fi

SHELL_NAME="$(basename "$SHELL")"
"$TARGET_PATH/strata" completions "$SHELL_NAME"

# PATH check
case ":${PATH}:" in
    *":${TARGET_PATH}:"*)
        ;;
    *)
        warn "$TARGET_PATH is not in your PATH."
        ;;
esac
