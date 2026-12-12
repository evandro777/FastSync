# Releasing

Releases are Git tags. CI builds the AppImage (+ `.zsync`), the Flatpak and the signed Android APK, publishes the signed Flatpak remote and the landing page to GitHub Pages, and attaches the three to the GitHub release; VirusTotal then scans each and adds its report to the notes. The APK has the version of `Cargo.toml` (its `versionCode` is `major*10000 + minor*100 + patch`, so keep minor and patch below 100).

1. Pick the version (`0.2.0`). Update:
    - [Cargo.toml](./Cargo.toml) → `version`
    - [io.github.evandro777.FastSync.metainfo.xml](./packaging/io.github.evandro777.FastSync.metainfo.xml) → add a `<release version="0.2.0" date="YYYY-MM-DD">` entry with notes (newest first). `flatpak.yml` fails the tag without it.
2. Run `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && cargo audit`
    - Then run `cargo update --manifest-path android/rust/Cargo.toml -p fastsync-core`: Android has its own lock.
    - Commit `Cargo.toml` and both `Cargo.lock` files (CI uses `--locked` and fails on a stale lock).
3. Stage the files, commit and push, and Merge to `master` through a pull request, wait for CI.
4. Tag and push (the tag must equal the version, or `appimage.yml` and `flatpak.yml` fail):

    ```bash
    git tag v0.2.0 -m "FastSync 0.2.0"
    git push origin v0.2.0
    ```

5. The `Flatpak` workflow checks that the tag equals the `Cargo.toml` version and that the metainfo has the `<release>` entry, builds the bundle, and publishes `*-x86_64.flatpak` on the release page.
    - The `AppImage` workflow adds `*-x86_64.AppImage`, and its `.zsync` (delta updates) to the same release (it waits up to 30 min for the release to exist).
    - The `Android` workflow checks the same, builds and signs `FastSync-<version>-arm64.apk` and adds it too. It fails the tag if the two Android secrets (below) are missing.
6. Smoke-test the downloaded AppImage on a clean user, and the Flatpak: `flatpak update` from the previous version should offer the new one. Install the APK **over the previous release** (no uninstall): that proves it has the same key.
7. To try a signed APK before tagging, run the `Android` workflow by hand (Actions → Android → Run workflow, from `master`): it builds the signed release and keeps it as an artifact, without publishing anything.

## Notes

- Every Pages deploy replaces the whole site (the OSTree repo is part of it), so the landing page changes only with a tag. Never add a Pages deploy from `master`: it would wipe the Flatpak repo.
- The release is created by whichever of the AppImage and Flatpak workflows gets there first; the Flatpak one waits for Pages.
- Flathub: [`docs/FLATHUB.md`](docs/FLATHUB.md).
- The AppImage `.DirIcon` comes from `packaging/io.github.evandro777.FastSync.png`: regenerate it when the SVG changes (command in `AGENTS.md`).

## One-time setup

Actions and settings, that needs to be done once.

### Flatpak remote & GitHub Pages

- Settings → Pages → Source: **GitHub Actions**.
- Settings → Environments → `github-pages` → deployment branches and tags → Add deployment branch or tag
    - Ref type: Tag
    - Name pattern: `v*`
    - ℹ️ Pages creates the environment with a default-branch-only rule, so the first tag deploy is refused ("Tag v… is not allowed to deploy").
- Create a pair signing key. Details are in [FLATPAK-SIGNING](docs/FLATPAK-SIGNING.md):
    - In terminal: `flatpak/new-signing-key.sh`
    - `flatpak/signing-key.b64` is the **public** half, committed, users check signatures with it.
    - CI needs the **private** half to sign each release, so store it as a secret named `FLATPAK_GPG_PRIVATE_KEY`
- Settings → Secrets and variables → Actions → New repository secret
    - Name: `FLATPAK_GPG_PRIVATE_KEY`
    - Secret: Paste the contents of the private key, whole file, from `-----BEGIN PGP PRIVATE KEY BLOCK-----` to the `END` line, as the secret's value
    - **Never commit the private file!** GitHub will not show the secret again, so keep a private backup (a password manager); if the key is lost, a new key breaks every user's existing remote and they must re-add it.

### Android signing key

- In terminal: `android/new-keystore.sh` (needs `keytool` and `openssl`). It writes `fastsync-release.jks` and two text files to `~/.local/share/fastsync-android-signing/`, and refuses a path inside the repository or Dropbox.
- Settings → Secrets and variables → Actions → New repository secret, once for each of:
    - `ANDROID_KEYSTORE_B64`: the contents of `ANDROID_KEYSTORE_B64.txt`
    - `ANDROID_KEYSTORE_PASSWORD`: the contents of `ANDROID_KEYSTORE_PASSWORD.txt`
- **Back up the whole folder in a private place (a password manager).** Android installs an update only when it is signed with the same key as the installed app: lose the key and every user must uninstall FastSync (which wipes its login and folder pairs) before installing a release signed with a new one. Nothing can recover it from GitHub, which never shows a secret again.
- Never commit the key. A debug build (what the local `android/build.sh` makes) has another key: installing a release over it needs an uninstall first.
- The Dropbox client secrets of the next section are used by this build too.

### Embedded OAuth client (Google Drive, Dropbox and OneDrive)

Optional. The AppImage and Flatpak builds bake in the project's own client IDs, so users do not share rclone's rate-limited one. Without these secrets the builds still work and fall back to rclone's shared ID. How to create the IDs: [`docs/OWN-CLIENT-ID.md`](docs/OWN-CLIENT-ID.md).

- Settings → Secrets and variables → Actions → New repository secret, once for each of:
    - `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`
    - `DROPBOX_CLIENT_ID`, `DROPBOX_CLIENT_SECRET`
    - `ONEDRIVE_CLIENT_ID`, `ONEDRIVE_CLIENT_SECRET` (the Azure secret **expires**, at most after 24 months: note the date, create a new one and release again before it does)
- `appimage.yml`, `flatpak.yml` and `android.yml` (Dropbox only) pass them to the build as `FASTSYNC_*` environment variables (read with `option_env!` in `crates/core/src/rclone.rs`). Secrets are empty on PRs from forks, so those builds use the shared ID.
- A user's own ID in the Add account dialog always wins over the embedded one.
- The secret is readable inside the binary (`strings`). It cannot read anyone's files, but all users share its quota; Google's unverified app is also capped at 100 users and shows the "unverified app" warning (Dropbox: 500 users until production approval).
- Rotated a secret? Update it here and release again: older builds keep the old one.

### Virus Total checking

Automatically check for virus on deploy, or delete `virustotal.yml`.

- Settings → Secrets and variables → Actions → New repository secret
- Name: `VIRUSTOTAL_API_KEY`
- Secret: Your Virus total api key
- Some antivirus may identify it as trojan, so you need to send the file to reanalyze:
    - [Microsoft Windows Defender](https://www.microsoft.com/en-us/wdsi/filesubmission)
