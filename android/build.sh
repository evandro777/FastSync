#!/usr/bin/env bash
# Builds the APK: debug (the default) or `release`, which CI signs with FASTSYNC_KEYSTORE and FASTSYNC_KEYSTORE_PASSWORD.
#   android/build.sh [debug|release]
# Needs ANDROID_HOME, ANDROID_NDK_HOME, Go, cargo-ndk and the aarch64-linux-android Rust target.
# Everything built goes to ~/.cache/fastsync-android, outside the repo (and Dropbox).
set -euo pipefail

kind=${1:-debug}
case "$kind" in debug | release) ;; *) echo "usage: $0 [debug|release]" >&2; exit 1 ;; esac

here="$(cd "$(dirname "$0")" && pwd)"
cache="${XDG_CACHE_HOME:-$HOME/.cache}/fastsync-android"
export CARGO_TARGET_DIR="$cache/target"

[ -x "$cache/jniLibs/arm64-v8a/librclone.so" ] || "$here/rclone/build.sh"

cd "$here/rust"
cargo ndk -t arm64-v8a -P 30 -o "$cache/jniLibs" build --release --locked
rm -rf "$cache/uniffi"
cargo run --release --locked --bin uniffi-bindgen -- generate \
    "$CARGO_TARGET_DIR/aarch64-linux-android/release/libfastsync_android.so" \
    --language kotlin --out-dir "$cache/uniffi" --no-format

cd "$here"
./gradlew --project-cache-dir "$cache/gradle-project" "assemble${kind^}"
echo "$cache/gradle/app/outputs/apk/$kind/app-$kind.apk"
