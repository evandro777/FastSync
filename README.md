# <img src="packaging/io.github.evandro777.FastSync.svg" width="36" height="36" alt=""> FastSync

[![CI](https://github.com/evandro777/FastSync/actions/workflows/ci.yml/badge.svg)](https://github.com/evandro777/FastSync/actions/workflows/ci.yml)
[![Flatpak](https://github.com/evandro777/FastSync/actions/workflows/flatpak.yml/badge.svg)](https://github.com/evandro777/FastSync/actions/workflows/flatpak.yml)
[![AppImage](https://github.com/evandro777/FastSync/actions/workflows/appimage.yml/badge.svg)](https://github.com/evandro777/FastSync/actions/workflows/appimage.yml)
[![VirusTotal](https://github.com/evandro777/FastSync/actions/workflows/virustotal.yml/badge.svg)](https://github.com/evandro777/FastSync/actions/workflows/virustotal.yml)
[![made-for-linux](https://img.shields.io/badge/Linux-1f425f?logo=linux)](https://www.linux.org/)
[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-orange)](https://opensource.org/licenses/GPL-3.0)

Two-way folder sync for Dropbox, Google Drive, OneDrive and MEGA, built with Rust + [Slint](https://slint.dev) (software renderer, no GL). Pick a folder, log in, and its files stay in sync both ways and available offline. It owns the sync logic (what changed, what to upload, download or delete) and uses [rclone](https://rclone.org) only to log in and move the bytes.

Page: <https://evandro777.github.io/FastSync/>

![The FastSync window: one card per linked account with its status, the Pause, Open folder and Activity buttons and a ⋯ menu (Force full check, Open in browser, Edit, Remove)](docs/screenshots/main.png)

## Disclaimer

> [!WARNING]
> **Version 1.0 is stable for Dropbox**, which is used daily (tested on Linux Mint Cinnamon). Software can still have bugs: keep a backup of your files.
> **Experimental, off by default** (turn on **Preferences → Experimental features** to add them): the **Google Drive**, **OneDrive** and **MEGA** accounts, and the cloud mode (**Online only** and **Browse cloud**). The cloud mode is very experimental and may be removed. MEGA lacks a lot of features and might have a lot of problems. Use them at your own risk. Accounts you already have keep working with the option off.
> Never sync the same local folder with FastSync and another sync client at the same time (the official Dropbox or Google Drive client, Maestral, Insync...). Two clients fighting over one folder can duplicate or delete files.
> Network drives and some external drives are not tested. File changes there may not be seen at once (the folder watcher can miss them, so FastSync falls back to a check every 2 minutes), and slow or dropped mounts look like deleted files to a sync. Keep your synced folder on a local disk.

## Why FastSync

- **One app for four clouds.** Dropbox, Google Drive, OneDrive and MEGA (all but Dropbox are [experimental](#disclaimer)), several accounts at once, each with its own local folder.
- **Light and fast.** Software renderer, no GL, no async runtime: about 27 MB of RAM. Local edits are seen at once (inotify) and cloud edits come from the service's change feed, so the whole cloud is not listed again. After the computer wakes from suspend the cloud is checked again within about 20 seconds (once the network is back). If something still seems missed, the card's ⋯ menu has **Force full check** (harmless, but it can take several minutes on a large account).
- **Never loses your files.** Deletes go to `.fastsync/trash`, downloads are written to a temp file and renamed, and a **delete guard** stops any run that would remove more than half of your files (or every file of a folder that is still there but emptied, as an unmounted drive would be) until you answer on the card. A folder you delete yourself or replace with a new one while FastSync is running (a fresh `.git`, say), or that is deleted or renamed in the cloud, is not asked about as an emptied folder (the half rule still applies). **Delete them** covers the files the card was about; other deletes found since are judged by the same two rules.
- **Real two-way sync, offline.** Everything stays on disk. A conflict keeps both copies, and renames, moves and copies are done in the cloud instead of being sent again.
- **Selective sync (Include or Exclude folders), download-only mode and ignore rules** (`rules.fastsyncignore`, gitignore syntax, shared by all your computers).
- **Your own client ID**, so you do not depend on rclone's shared one and its rate limits ([how to](docs/OWN-CLIENT-ID.md)).
- **Linux desktop integration.** Start at login (Preferences), tray, notifications, Nemo "Copy share link" and "View on web", per-file sync emblems in Nemo (needs the `python-nemo` package, `nemo-python` on Ubuntu, then `nemo -q`), activity log per account, cloud space gauge, the signed-in e-mail on each card.
- **Free and open source** (GPL-3.0). Flatpak with automatic updates, or an AppImage.

The full list, with every rule and edge case, is in [docs/FEATURES.md](docs/FEATURES.md).

## How it compares

|                                                     | FastSync   | Dropbox (official)     | \*Maestral | \*\*Insync | `rclone bisync`  |
|-----------------------------------------------------|------------|------------------------|------------|------------|------------------|
| Dropbox                                             | ✅         | ✅                     | ✅         | ✅         | ✅               |
| Google Drive                                        | ✅         | ❌                     | ❌         | ✅         | ✅               |
| OneDrive                                            | ✅         | ❌                     | ❌         | ✅         | ✅               |
| MEGA                                                | ⚠️ partial | ❌                     | ❌         | ❌         | ✅               |
| Dropbox only: Doesn't count as 3-device limit       | ✅         | ❌                     | ✅         | n/a        | n/a              |
| Dropbox only: Block-level sync (only changed parts) | ❌         | ✅                     | ❌         | ❌         | ❌               |
| Several accounts at once                            | ✅         | ⚠️ 1 personal + 1 work | ❌         | ✅         | ✅ (by hand)     |
| Graphical app and tray                              | ✅         | ✅                     | ✅         | ✅         | ❌ command line  |
| Real-time change detection                          | ✅         | ✅                     | ✅         | ✅         | ❌ you run it    |
| Selective sync                                      | ✅         | ✅                     | ✅         | ✅         | ⚠️ filters       |
| Delete guard (asks before mass deletes)             | ✅         | ❌                     | ❌         | ❌         | ⚠️ `--max-delete`|
| Deleted files kept in a local trash                 | ✅ 90 days | ❌                     | ❌         | ❌         | ❌               |
| Your own OAuth client ID                            | ✅         | n/a                    | n/a        | ❌         | ✅               |
| Online-only (on-demand) files                       | ❌         | ✅                     | ❌         | ✅         | ❌               |
| Open source                                         | ✅ GPL-3.0 | ❌                     | ✅ GPL-3.0 | ❌         | ✅ MIT           |
| Price                                               | Free       | Free tier              | Free       | Paid       | Free             |

This is a rough guide from each project's public documentation and may be out of date: check before you decide. FastSync is a young project; see the disclaimer above.

**A drawback: no block-level sync.** The official Dropbox client sends only the changed blocks of a file, which is faster when a big file changes a little (a large database, a VM image, a long document). FastSync, through rclone, sends the whole file again. To make up for it, it works hard not to transfer anything it does not need: a file that is already identical is adopted, not sent or downloaded again (size, time and hash are checked first), and renames, moves and copies are done inside the cloud (a server-side move or copy) or on your disk (a local copy), instead of a new upload or download.

**Another limitation on Dropbox: Linux file permissions are not really synced.** A permission change (such as `chmod +x`) is not sent to the cloud, so your other computers do not get it. When a download overwrites a local file, FastSync keeps that file's current permissions, also in a conflict. A file renamed and edited on the Dropbox website or by the official client usually keeps them too; renamed and edited on another computer running FastSync, it arrives as a new file. A file downloaded for the first time is not executable, unless you turn on **Make new scripts executable** (Preferences, Advanced; off by default): then a file that starts with `#!` or is a Linux binary, such as an AppImage, gets `+x`. Think twice if others can add files to your folders.

- \*[Maestral](https://maestral.app)
- \*\*[Insync](https://www.insynchq.com)

## Install

### Flatpak

#### Install from file (no updates)

A `.flatpak` file downloaded from Releases is a one-off install (will not auto update). To get automatic updates, go to [Install with automatic updates](<#Install with automatic updates>).

Download `FastSync-<version>-x86_64.flatpak` from [Releases](https://github.com/evandro777/FastSync/releases), then execute:

```bash
flatpak install --user ~/Downloads/FastSync-<version>-x86_64.flatpak
```

#### Install with automatic updates

This app is not in Flathub yet. You need to add this repository as a remote. Every release is also published as a Flatpak remote, so `flatpak update` (or your software centre) keeps the app updated.

```bash
flatpak remote-add --system --if-not-exists fastsync https://evandro777.github.io/FastSync/fastsync.flatpakrepo
flatpak install --system fastsync io.github.evandro777.FastSync
```

**`--system` vs `--user` matters for updates.** Linux Mint's Update Manager (and probably other software centres) only looks at *system-wide* Flatpaks; With `--user`, update by hand: `flatpak update --user`.

The remote is GPG-signed (system-wide installs refuse unsigned remotes), but the key lives in this same repository. It needs the Flathub remote for the runtime (`flatpak remote-add --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo`, with `--system` or `--user` to match).

### AppImage (with delta updates)

Download `FastSync-<version>-x86_64.AppImage` from [Releases](https://github.com/evandro777/FastSync/releases), then execute:

```bash
sudo chmod +x ~/Downloads/FastSync-<version>-x86_64.AppImage
~/Downloads/FastSync-<version>-x86_64.AppImage
```

It uses the fontconfig, xkbcommon and X11 libraries already on your system, and it needs `rclone` installed. Use the official build from [rclone.org](https://rclone.org/install/): Debian and Ubuntu's `apt` package is old and leaves out some services (MEGA, for one). The Flatpak bundles the official one.

The AppImage does not update itself, but it has update information built in, so a tool such as [AppImageUpdate](https://github.com/AppImageCommunity/AppImageUpdate) (`appimageupdatetool FastSync-*.AppImage`), [Gear Lever](https://github.com/mijorus/gearlever) or [AppManager](https://github.com/kem-a/AppManager) downloads only the changed parts of the next release.

## Android

A small Android app for the same two-way sync, for **Dropbox** only. Each pair is one Dropbox folder and one folder in the phone's own storage (not an SD card; inside Samsung's Secure Folder, that space's own storage). It uses the same engine, delete guard and local trash as the desktop app.

Download `FastSync-<version>-arm64.apk` from [Releases](https://github.com/evandro777/FastSync/releases) and open it (Android asks you to allow installing from your browser or file manager). It needs a 64-bit ARM phone with Android 11 or later. A new release installs over the old one; the APK is signed with one key kept by the project.

- **Allow access to all files** when the app asks. Without it Android hides files that other apps made, so the app refuses to sync.
- Sign in to Dropbox, then **Add folder pair**: open the Dropbox folder, choose a phone folder that is new or empty, and the files are merged both ways. Removing a pair keeps the files on both sides.
- **Sync now** syncs one pair with a progress line and a Cancel button; a **Quick Settings tile** "Sync now" runs every pair. **Background sync** (Settings: Off, 15 min, 1 hour or 6 hours, optionally only on Wi-Fi, while charging, or not on low battery) is off until you turn it on. Android spaces and cuts background runs to save battery, so intervals are approximate; on some phones (Samsung) add FastSync to "Never sleeping apps" if runs stop.
- **Edit** a pair: **Download only** (the phone folder mirrors Dropbox, which is never changed: files only on the phone and edits there are replaced, through the trash), **Pause**, **Choose folders to sync** (untick Dropbox subfolders you do not want on the phone: what was synced from them moves to the trash, and stays in Dropbox), and the **Trash** (`.fastsync/trash`: restore a file or empty it). A phone or Dropbox folder cannot be changed: remove the pair and add it again.
- **Several Dropbox accounts:** each pair has its own login, as on the desktop. **Add** signs in first, then you choose the folders and the phone folder. Each card shows which account it is and how full that Dropbox is. **Sign in again** (for a revoked login or your own Dropbox client ID: use the same Dropbox account) is on the pair's Edit page. **Settings** has how many files move at once and how long the trash keeps files (7 days to forever).
- Notifications: a stopped deletion, a failed sync, files that changed on both sides (both copies are kept), lost file access, and (quietly, on its own channel you can turn off) the files a background run changed.
- English and Portuguese (Brazil), following the phone's language; a problem's own text from Dropbox or Android stays as it came.
- **The delete guard** stops a sync that looks like a mistake and asks you in the app (**Delete them** or **Restore**). It stops a pair of 3 to 9 files only when all of them would go, a pair of 10 or more when over half would, and any folder of 10 or more when all its files would. Smaller deletions sync as you made them: a file you delete on the phone is deleted in Dropbox, which keeps it for a while ("Deleted files" on dropbox.com). A file deleted in Dropbox is moved out of the phone folder into its hidden `.fastsync/trash`.
- Known limits: if you uninstall the app (or switch to a build with another key) its login and pairs are lost, and a phone folder that already has files cannot be added again. Delete the phone folder itself (it holds a hidden `.fastsync` folder, so one that looks empty is not) or pick a new folder name: Dropbox has the copy.
Notes for developers: [`android/AGENTS.md`](android/AGENTS.md).

## Browse cloud (view on demand)

> [!WARNING]
> **Very experimental, and may be removed.** Turn on **Preferences → Experimental features** to get **Browse cloud** and the **Online only** mode.

The card's ⋯ menu has **Browse cloud**: it mounts the whole cloud of that account in your home folder (for example `~/Dropbox (cloud)`) and opens it. Files are downloaded only when something reads them, including folders you unchecked. While it is mounted the card says **Mounted**: unmount it with **Unmount cloud** in the ⋯ menu, or by quitting FastSync. A mounted cloud folder is mounted again the next time FastSync starts (turn on Start at login to have it after a reboot), until you unmount it yourself. An online-only card always says **Mounted** or **Not mounted**, has a plug button that mounts or unmounts it, and its folder button mounts and opens it.

- **Online only:** when adding an account, set **Mode** to *Online only* to browse that cloud without syncing it. There is no local folder and nothing is synced. **Mount folder** sets where its cloud appears, and under what name (`~/<Provider> (cloud)` is filled in, numbered if taken). It must be empty or new, outside synced folders and other mount folders, can be changed in Edit, and is removed on unmount if empty. The mode cannot be changed later: remove the account and add it again. Its **Access** is *Read-only* unless you choose *Read and write*, and can be changed in Edit.
- Needs FUSE (`fusermount3`). **In the Flatpak it is off** until you allow it (below).
- **Allowing it in the Flatpak (optional):** the sandbox cannot mount, so FastSync needs permission to run its bundled rclone outside it. Run this and restart FastSync (quit it from the tray, then open it again):

  ```bash
  flatpak override --user --talk-name=org.freedesktop.Flatpak io.github.evandro777.FastSync
  ```

  Your system also needs `fusermount3`; if the options still do not show up, `flatpak run io.github.evandro777.FastSync` in a terminal says why.

  **This effectively removes the sandbox:** the permission lets FastSync run any program as you. Everything else works without it. To take it back, run the same command with `--no-talk-name` instead of `--talk-name` and restart: the mount options disappear and nothing is deleted. In the Flatpak the cache below is `~/.var/app/io.github.evandro777.FastSync/cache/rclone`.
- It is read-write for a synced account and **talks to the cloud directly**: a delete there removes the file from the cloud. FastSync's trash and delete guard do not cover it; only the provider's own trash does. A download-only account, and an online-only one set to *Read-only*, are mounted read-only.
- What you save there is uploaded in the background. Quit waits for those uploads; choosing Quit again closes at once. Logging out or shutting down does not wait. In both cases what is left is sent the next time that cloud folder is mounted, which happens by itself at the next start unless you had unmounted it.
- On a read-write mount the card shows how many files are **waiting to upload**. If one keeps failing, the card names it and you get a notification; rclone keeps retrying. The reason is not shown: start FastSync with `--debug` to read it in the terminal.
- Thumbnailers and file indexers that walk your home folder may download files from it.
- **Cache:** what you open is kept on disk in `~/.cache/rclone` (up to about 2 GB, dropped after a week unused), so it is not downloaded twice. Removing the account deletes it, unless a file saved there never reached the cloud: then it stays and you get a notification. Folder listings are kept for an hour on Dropbox and Google Drive, which report changes, and for 5 minutes elsewhere.

## Desktop Integration (optional)

### Nemo integration

For the Nemo file manager (Linux Mint's default), FastSync adds two things inside your synced folders:

- **Status emblems** on each file and folder: up to date, syncing, error, paused, or ignored (by `rules.fastsyncignore` or an unchecked folder). A grey "?" means FastSync did not answer in time; it asks again within a second.
- **A "FastSync" submenu** in the right-click menu, with "Copy share link" and "View on web".

To turn it on:

1. Install the `python-nemo` package (`nemo-python` on Ubuntu). Linux Mint usually has it already. If not: `sudo apt install python-nemo`.
2. Start FastSync. On start it writes the Nemo extension, the emblem icons and the menu actions into your home folder (`~/.local/share/nemo-python/extensions`, `~/.local/share/icons/hicolor`, `~/.local/share/nemo/actions`).
3. Restart Nemo once so it loads them: `nemo -q`.

Good to know:

- Emblems are live: they come from the running app, and nothing is written to your files. Quit FastSync and they disappear.
- Emblems can be turned off in Settings, which removes the extension.
- Nemo hides emblems on thumbnails that are too small for them. At the default zoom, wide images and videos show none; zoom in to see them.
- Nemo only. Works in the Flatpak too (it has access to your home folder, where Nemo looks for the extension).
- Most of this is untested in a live Nemo, so tell us if something does not show.

## Build & Configurations

[Build and configurations information](BUILD.md)

## Contributing and releases

See [`CONTRIBUTING.md`](CONTRIBUTING.md) to build, test and send a change, and [`RELEASING.md`](RELEASING.md) for how a release is cut. CI (format, clippy, tests, MSRV, packaging checks, and the AppImage, Flatpak and Android builds) runs on every pull request.

## License

GPL-3.0-or-later. See [`LICENSE`](LICENSE).

The Flatpak also contains the unmodified official [rclone](https://rclone.org) binary, which is MIT licensed (copyright Nick Craig-Wood and contributors; source and licence at <https://github.com/rclone/rclone>).
