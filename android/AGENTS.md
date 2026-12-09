# AGENTS.md: FastSync for Android

Read the root `AGENTS.md` first: the engine rules (never lose a file, the delete guard) are the same here. What the engine
found on the phone is in `docs/ENGINE.md` ("Android shared storage", "One-shot sync").

## What this is

A Kotlin/Compose app that syncs Dropbox folders with folders on the phone's shared storage (`/storage/emulated/0`, with
"All files access"). Dropbox only, arm64 only, minSdk 30, installed from a release APK (no Play Store). The sync engine is
`crates/core`; Kotlin is a thin UI and a worker.

```txt
rust/            own Cargo workspace and lock (the desktop's CI, vendoring and audit never see it): crate fastsync-android, the UniFFI bridge (cdylib) over crates/core
app/             Gradle + Compose: MainActivity.kt (screens), Background.kt (schedule, SyncWorker, notifications), App.kt (environment, BusyService)
rclone/build.sh  rclone v1.76.0 for Android (Go + NDK clang), installed as librclone.so: `rcd` runs from the app's native library folder, exactly as on the desktop
build.sh         debug (default) or release APK; new-keystore.sh makes the signing key (RELEASING.md)
```

## Build

`android/build.sh [debug|release]`, with `ANDROID_HOME=~/Android/Sdk`, `ANDROID_NDK_HOME=$ANDROID_HOME/ndk/27.3.13750724` and
`~/.local/go/bin` in `PATH` (cargo-ndk and the `aarch64-linux-android` Rust target too). Everything built goes to
`~/.cache/fastsync-android` (the repo is in Dropbox), the APK to `gradle/app/outputs/apk/<kind>/`. The bridge's own checks:
`cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked && cargo audit` inside
`android/rust`, **with `CARGO_TARGET_DIR=~/.cache/fastsync-android/target`**, or `android/rust/target` lands in the repo.
The Android Kotlin has no tests: try it on a phone (`adb install -r`). After a change to `crates/core`, run the desktop
checks too. The version is the desktop's (`Cargo.toml`); `versionCode = major*10000 + minor*100 + patch`.
CI: `android.yml` (checks; debug APK on PRs; signed release on a tag or by hand; the tag adds the APK to the release).
It has never been run in anger: the first PR is its real test.

## Rules that are not visible in the code

- **All files access is checked before every run** (`syncNow` and `SyncWorker`, `Environment.isExternalStorageManager()`).
  Without it Android hides files other apps made, and the walk would read them as local deletes, which a small pair can
  slip under the delete guard. Never add a path that syncs without that check.
- **Nothing waits for `BUSY`** (`lib.rs`): `sync`, `sync_all`, `resolve`, `add_pair` and `remove_pair` use `try_busy` and
  fail at once with "a background sync is running". A sync queued behind another would, on Cancel, stop the other one.
  `progress`, `cancel_sync` and `pairs` stay outside it.
- **Cancel** sets `CANCEL` and calls `Rclone::stop_group` for every pair (a transfer's stats group is the pair's id): the
  engine's own cancel lets running transfers finish, which for a big file is minutes. `CANCEL` is reset once per `sync` /
  `sync_all`, so a cancel between two pairs of a background run is not lost.
- **The worker** is a plain `Worker` (a native call cannot be interrupted by a coroutine), `onStopped` cancels from another
  thread, and `doWork` always returns success: `retry` would add runs on top of the period. `sync_all` skips a pair that
  waits for an answer to a stop, so each `Stopped` it returns is new and notified once; an answered stop still runs.
- Screens refresh the cards in `onResume` (a background run changes them) and never through `State.run`, which clears the
  message. `State.run(service = true)` keeps a long job alive with `BusyService`; Sync now uses it, not expedited work.
- Settings (interval, Wi-Fi only, charging) are in `SharedPreferences` and applied with WorkManager; default Off.
  "Wi-Fi only" is `UNMETERED`. Notifications: `alerts` (problems) and `synced` (quiet), one per pair via the tag.
- The environment (`FASTSYNC_RCLONE`, `HOME`, `TMPDIR`, XDG folders) is set in `App.onCreate`, so the worker has it when
  the app was not running. `init` is serialised: the screen and the worker may both be first.
- `check_local` refuses a phone folder that is not empty or not inside shared storage; a removed pair's folder keeps its
  files, so it cannot be added again until emptied.
- Release builds are not minified: the UniFFI bindings and JNA load the library by reflection.
- Dropbox login: `Rclone::login` with rclone's callback on `127.0.0.1:53682`, opened in the phone's browser. The embedded
  client ID is used only when CI passes `FASTSYNC_DROPBOX_CLIENT_ID`; a local build uses rclone's shared one.

## Not done

Signing in again after a revoked login, translations (the plan has pt_BR), Drive/OneDrive/MEGA, SD cards, instant sync,
Browse cloud, share links, a test for the Kotlin, a real run of the APK scan in `virustotal.yml`, a run of `android.yml` and a signed APK on a real phone over a previous one.
