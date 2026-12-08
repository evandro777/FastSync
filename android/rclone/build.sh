#!/usr/bin/env bash
# Builds rclone for Android arm64 as jniLibs/librclone.so: an executable, named so Android installs it where it may run.
# Needs Go, git and ANDROID_NDK_HOME.
set -euo pipefail

VERSION=v1.76.0 # keep in step with flatpak/, ci.yml and MIN_RCLONE
: "${ANDROID_NDK_HOME:?set ANDROID_NDK_HOME to the NDK folder}"

out="$(cd "$(dirname "$0")/.." && pwd)/app/src/main/jniLibs/arm64-v8a/librclone.so"
src="${XDG_CACHE_HOME:-$HOME/.cache}/fastsync-android/rclone-$VERSION" # outside the repo (and Dropbox)
[ -d "$src" ] || git clone --depth 1 --branch "$VERSION" https://github.com/rclone/rclone.git "$src"

mkdir -p "$(dirname "$out")"
cd "$src"
# CGO so DNS goes through Android's resolver; 16 KB pages for Android 15+ phones.
CGO_ENABLED=1 GOOS=android GOARCH=arm64 \
    CC="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android30-clang" \
    go build -trimpath -ldflags "-s -w -X github.com/rclone/rclone/fs.Version=$VERSION -extldflags=-Wl,-z,max-page-size=16384" -o "$out" .
echo "$out"
