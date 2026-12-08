#!/usr/bin/env bash
# Builds the debug APK. Needs ANDROID_HOME, ANDROID_NDK_HOME, Go, cargo-ndk and the aarch64-linux-android Rust target.
# Everything built goes to ~/.cache/fastsync-android, outside the repo (and Dropbox).
set -euo pipefail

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
./gradlew --project-cache-dir "$cache/gradle-project" assembleDebug
echo "$cache/gradle/app/outputs/apk/debug/app-debug.apk"
