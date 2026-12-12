# AGENTS.md: FastSync for Android

Read the root `AGENTS.md` first: the engine rules (never lose a file, the delete guard) are the same here. What the engine
found on the phone is in `docs/ENGINE.md` ("Android shared storage", "One-shot sync").

## What this is

A Kotlin/Compose app that syncs Dropbox folders with folders on the phone's shared storage (`/storage/emulated/<Android user>`: 0 for the owner, another number in Samsung's Secure Folder or a work profile, so never hardcode it; with
"All files access"). Dropbox only, arm64 only, minSdk 30, installed from a release APK (no Play Store). The sync engine is
`crates/core`; Kotlin is a thin UI and a worker.

```txt
rust/            own Cargo workspace and lock (the desktop's CI, vendoring and audit never see it): crate fastsync-android, the UniFFI bridge (cdylib) over crates/core
app/             Gradle + Compose: State.kt (shared state, error texts, sign-in), Main.kt (main page, cards, Sync now), Screens.kt (add, log, edit, folders, trash, settings), Background.kt (schedule, SyncWorker, notifications, the Quick Settings tile), App.kt (environment, BusyService); res/values and res/values-pt-rBR hold every string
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
- **Who may cancel what:** `BACKGROUND` says whether the run holding `BUSY` is `sync_all`'s. The worker's `onStopped` calls
  `cancel_background_sync`, never `cancel_sync`: Android stops a worker that never ran too, and that must not cancel the
  user's Sync now. The tile and the schedule share `SyncWorker`.
- **What `run_once` does not do, the bridge does:** `run` purges the trash (`settings.trash_days`; the desktop app does it
  itself), and `init`/`set_settings` set `engine::TRANSFERS` (the desktop app sets it at start). Settings live in
  `settings.toml` of the app's data folder; the schedule is in `SharedPreferences`.
- **Pair options** (`update_pair`, under `BUSY`, checked by reading the file back): `download_only`, `paused` (skipped by
  `sync` and `sync_all`) and `excluded` (`toggle_excluded`/`excluded` of the engine; paths are relative to the pair's
  alias, so list with `list_dirs("<id>:", …)`). Unticking trashes the synced phone copy at the next sync, never the cloud
  copy; turning on download only trashes what exists only on the phone and replaces edits. Both are tested through a real
  rclone in `crates/core/tests/run_once_options.rs`, and the UI asks first. A download-only pair has no Restore on a stop:
  `resolve_held` would record nothing and the card never clears.
- **Trash** (`trash`, `trash_restore`, `trash_empty`): `trash/<seconds>/<path>`; only numbered batches are listed.
  Restore never overwrites (`NameTaken`) and refuses a path with anything but plain components or a link on the way.
  Restoring a file Dropbox deleted uploads it again; one from an unchecked folder stays phone-only.
- **Sign in again** (`relogin`) uses `Rclone::reauth`: the new login is made and checked under a temporary name and
  replaces the old only if it works and `LOGIN_CANCELLED` is false. A different Dropbox account is not detected; the guard
  and the trash are what protect the files then. The Dropbox space gauge is asked once for the login (`about("login:")`)
  and hidden when it fails.
- **Strings:** every UI string is in both `strings.xml` files with the same names. The build does not notice a missing
  translation (tried: a release built without one, the phone would show English there); the `check` job of `android.yml`
  compares the two lists of names. FastSync's own
  errors are `Failure` variants Kotlin translates (`Throwable.text`); `Failure::Message` is raw rclone/OS text, shown as is.
- **Quick runs:** `run_once` asks Dropbox's change feed instead of listing the folder (cursor in the pair's DB, a full
  scan at least daily or when settings change; details in `docs/ENGINE.md`, "One-shot sync"). Look for the log's `feed`
  vs `full:rescan` scan rows when testing; untested against a real Dropbox. The Edit page's "Force full check"
  (`force_full_scan`) forgets the cursor and then runs Sync now. "Open on dropbox.com" is `web_url` (`web::dropbox_url`).
  The progress line's speed is `Rclone::speed` of the running pair's id (`RUNNING`), asked on every `progress()` poll.
- Release builds are not minified: the UniFFI bindings and JNA load the library by reflection.
- Dropbox login: `Rclone::login` with rclone's callback on `127.0.0.1:53682`, opened in the phone's browser. The embedded
  client ID is used only when CI passes `FASTSYNC_DROPBOX_CLIENT_ID`; a local build uses rclone's shared one.
- **One login per pair (several Dropbox accounts), as on the desktop.** Add = `login` (makes the id, the login remote
  `<id>login` and the alias `<id>` → `<id>login:`; returns the id) → the folders page lists through `pair_dirs(id)` → `add_pair(id, …)`
  saves. Between the two the alias is no pair: `discard_login` (under `try_busy`: it never races an `add_pair`) drops it
  when Add is left (`MainActivity`'s effect on `page`/`adding`/`signingNew`, which also cancels a sign-in still open), and
  `sweep` in `init` (only the first call of the process, never when pairs are empty but aliases exist: a pairs file
  that failed to load) deletes aliases without a pair and logins no kept alias points at (`unused_remotes`, tested).
  Pairs made before this keep the shared remote `login`; "Sign in again" on such a pair gives it its own `<id>login`
  (the shared one is never touched, so a different account there cannot switch the other old pairs) and resets its feed
  cursor; once no alias points at `login`, the next start's sweep removes it. `login_of(id)` reads the login behind an
  alias. The card shows who is signed in (`account_name` → `runner::user_name` → `delta::account_user`: Dropbox
  `users/get_current_account`, Drive `about`, OneDrive drive owner; untested against real accounts) and that account's
  space (`space(id)`), both asked by `State.refreshSpace`.

## Folders page (Include / Exclude)

Same choice as the desktop's folders dialog (`docs/ENGINE.md`, "Folder choice"): two radio rows, **All but the unchecked folders** (Exclude) and **Only the checked folders** (Include). The engine already honoured both (`Account::scope`). Ticks are **staged, saved once** as on the desktop: the page holds a `Choice` (`include_only`, `included`, `excluded`), `row_state` and `toggle_choice` are pure bridge functions over it (rows from the shared `accounts::pick_state`), and `save_choice` / `add_pair(.., choice)` write it in one `update_pair`. `folderChoice` (Screens.kt) is the picker shared by the Add and Folders pages. Each mode keeps its own list. An Include choice may never be empty (`Failure::TickOne`; the Save button is off then). Saving a choice that takes folders out asks for a yes first (`narrows`: what is out goes to the phone folder's trash, never the cloud copy). A `stopped` row `include:<dir>` has its own text. Untested on a phone.

A pair is always the **whole Dropbox** (the alias is `<login>:`, `Pair.cloud` is `""`, the UI says "the whole Dropbox"), narrowed by the choice; there is no per-pair cloud folder any more. The feed, web link and engine already handled an empty base. Pairs made by older builds with a cloud folder keep working.

## Look and card status

Wording follows the desktop (Activity, Sent/Received, Problem, "Force full check", "checked/unchecked"). Colours: dynamic from Android 12 (`MainActivity`), the stock Material palette before; the window theme is `Theme.FastSync` (platform DayNight, no action bar). The launcher icon is an adaptive icon built by hand from `packaging/io.github.evandro777.FastSync.svg` (flat tile colour, no skew: a vector drawable cannot skew). A card's state word and dot (`StatusLine`, Main.kt) come only from fields that already exist: `State.syncing`, `Pair.held`, `Pair.paused`, `State.failed`, `Pair.lastRun`. `State.failed` (pair id → message) is the only place a **whole-run** failure (dead login, no network) shows on the card: such a run writes no `scan` row, so `lastRun` would read "Up to date". It is in memory and set by `runSync` and `SyncWorker`; a restart shows the last finished run again. A background run (`SyncWorker`) does not set `State.syncing`, so a card shows no "Syncing…" for it. Untested on a phone (nothing renders without one).

## Not done

Drive/OneDrive/MEGA, SD cards, instant sync, Browse cloud, share links, editing a pair's phone or cloud folder (remove and add again), a test
for the Kotlin, untested on a phone: the space gauge through the alias login, sign-in with an own client ID, the tile,
a real run of the APK scan in `virustotal.yml`, a run of `android.yml` and a signed APK on a real phone over a previous one.
