//! Opening things: folders, files in the file manager, the web, and the share link.

use super::*;

/// Opens a folder in the file manager. Waiting in a thread reaps the child; a dropped `Child` would stay a zombie.
pub(crate) fn xdg_open(what: String) {
    // A name starting with `-` would be read as an option; every real target is an absolute path or a URL.
    if what.starts_with('-') {
        return;
    }
    std::thread::spawn(move || {
        if let Err(e) = std::process::Command::new("xdg-open").arg(&what).status() {
            eprintln!("cannot open {what}: {e}");
        }
    });
}

/// `file://` URI of an absolute path: every byte outside the unreserved set and `/` is percent-encoded.
pub(crate) fn file_uri(p: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut s = String::from("file://");
    for &b in p.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// Opens the file manager with `file` selected (`FileManager1.ShowItems`: Nemo, Nautilus, Dolphin). Without that
/// service, or in the Flatpak where the call is not allowed, it opens the folder.
pub(crate) fn show_file(file: PathBuf) {
    std::thread::spawn(move || {
        let shown = zbus::blocking::Connection::session().and_then(|c| {
            c.call_method(
                Some("org.freedesktop.FileManager1"),
                "/org/freedesktop/FileManager1",
                Some("org.freedesktop.FileManager1"),
                "ShowItems",
                &(vec![file_uri(&file)], ""),
            )
        });
        if let Err(e) = shown {
            eprintln!("cannot show {}: {e}", file.display());
            xdg_open(file.parent().unwrap_or(&file).to_string_lossy().into_owned());
        }
    });
}

/// The provider's web page. shortcut: the home page, not the synced folder; Drive/OneDrive need folder ids.
pub(crate) fn web_url(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "dropbox" => "https://www.dropbox.com/home",
        "drive" => "https://drive.google.com",
        "onedrive" => "https://onedrive.live.com",
        "mega" => "https://mega.nz/fm",
        _ => return None,
    })
}

/// The command for `--share <file>` or `--web <file>` (the file manager's actions): `share <abs path>` or
/// `web <abs path>`. A newline in the path would split the one-line command sent to a running instance.
pub(crate) fn file_command() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let (verb, at) = args.iter().enumerate().find_map(|(i, a)| match a.as_str() {
        "--share" => Some(("share", i)),
        "--web" => Some(("web", i)),
        _ => None,
    })?;
    let abs = std::path::absolute(args.get(at + 1)?).ok()?.to_str()?.to_owned();
    (!abs.contains('\n')).then(|| format!("{verb} {abs}"))
}

/// Runs a `share <path>` or `web <path>` command (from the command line or the socket); false for anything else.
pub(crate) fn file_action(command: &str, weak: slint::Weak<Main>) -> bool {
    match command.split_once(' ') {
        Some(("share", path)) => share(path.to_owned(), weak),
        Some(("web", path)) => web(path.to_owned()),
        _ => return false,
    }
    true
}

/// Opens the provider's page for a local file ("View on web"). Any failure opens the provider's home page instead:
/// a page is better than none.
pub(crate) fn web(path: String) {
    std::thread::spawn(move || {
        let found = accounts::locate(&state().accounts, Path::new(&path)).map(|(a, rel)| (a.clone(), rel));
        let Some((acct, remote)) = found else { return };
        let url = rclone()
            .and_then(|rc| fastsync_core::web::page_url(&rc, &acct, &remote))
            .unwrap_or_else(|e| {
                eprintln!("cannot find the web page of {path}: {e}");
                web_url(&acct.kind).unwrap_or_default().to_owned()
            });
        if !url.is_empty() {
            xdg_open(url);
        }
    });
}

/// FUSE's unmount helper, which rclone needs to mount as a user.
fn fusermount() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    ["fusermount3", "fusermount"]
        .iter()
        .flat_map(|name| std::env::split_paths(&path).map(move |dir| dir.join(name)))
        .find(|p| p.is_file())
}

/// Whether "Browse cloud" can work. The Flatpak sandbox has no FUSE: there it needs the user's opt-in to run rclone
/// on the host.
pub(crate) fn can_mount() -> bool {
    if emblem::in_flatpak() {
        return rclone::host().is_some();
    }
    fusermount().is_some()
}

/// One mount or unmount at a time, or a double click would mount twice.
static MOUNTING: Mutex<()> = Mutex::new(());

/// How many times Quit was asked for: the first waits for the uploads, a second one stops waiting.
static QUITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn quits() -> usize {
    QUITS.load(std::sync::atomic::Ordering::SeqCst)
}

/// True for every Quit after the first.
pub(crate) fn quit_asked() -> bool {
    QUITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0
}

/// A notification worded with the window's translations.
pub(crate) fn warn(
    weak: &slint::Weak<Main>,
    text: impl FnOnce(Tr) -> (slint::SharedString, slint::SharedString) + Send + 'static,
) {
    let _ = weak.upgrade_in_event_loop(move |ui| {
        let (title, body) = text(ui.global::<Tr>());
        // D-Bus blocks.
        std::thread::spawn(move || notify::send(&title, &body, vec![], |_| {}));
    });
}

enum MountError {
    /// The mount folder and a synced folder overlap: the engine would sync the mount into itself.
    Synced(PathBuf),
    /// Another account's mount folder: a removal shifts the default numbers, which Save could not foresee.
    Taken,
    Failed(String),
}

/// What a card says about the uploads of its mounted cloud folder.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Uploads {
    pub waiting: usize,
    /// A file whose upload keeps failing, and how often it was tried.
    pub failing: Option<(String, u64)>,
}

impl Uploads {
    fn of(queue: Vec<(String, u64)>) -> Self {
        Self {
            waiting: queue.len(),
            // One failure may be a passing network error: it takes a second one.
            failing: queue.into_iter().find(|(_, tries)| *tries >= 2),
        }
    }
}

/// Watches the mounted cloud folders: a save there looks done long before (or without ever) reaching the cloud. Also
/// notices an unmount made outside the app. Its entry per mounted account is what `refresh` shows.
pub(crate) fn watch_uploads(weak: slint::Weak<Main>) {
    std::thread::spawn(move || {
        // Accounts already announced, until their queue empties: one notification, not one per file or retry.
        let mut told = HashSet::new();
        // Dead mounts already mounted again once, until seen alive: a failing remount must not repeat every 3 s.
        let mut revived = HashSet::new();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3));
            // While a mount or unmount is under way (or Quit waits) the two lists below may disagree: no reviving then,
            // but the counts go on.
            let still = MOUNTING.try_lock();
            let busy = matches!(still, Err(std::sync::TryLockError::WouldBlock));
            let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
            let (accounts, rc) = {
                let s = state();
                (s.accounts.clone(), s.rc.clone())
            };
            let mounted: Vec<&Account> = accounts
                .iter()
                .filter(|a| !accounts::mounted_at(&info, &a.id).is_empty())
                .collect();
            // An idle app asks rclone nothing.
            let rc = rc.filter(|_| !mounted.is_empty());
            let listed = rc.as_ref().and_then(|rc| rc.list_mounts().ok());
            drop(still);
            // The system shows a mount rclone does not know: it was restarted. Mounting again also resumes uploads.
            if let Some(mounts) = listed.as_ref().filter(|_| !busy) {
                for a in &mounted {
                    if mounts.iter().any(|(fs, _)| accounts::owns_fs(&a.id, fs)) {
                        revived.remove(&a.id);
                    } else if a.keep_mounted && revived.insert(a.id.clone()) {
                        remount_kept(&a.id, weak.clone());
                    }
                }
            }
            let mounts = listed.unwrap_or_default();
            let now: HashMap<String, Uploads> = mounted
                .iter()
                .map(|a| {
                    let queue = mounts
                        .iter()
                        .filter(|(fs, _)| accounts::owns_fs(&a.id, fs))
                        .filter_map(|(fs, _)| rc.as_ref()?.upload_queue(fs).ok())
                        .flatten()
                        .collect();
                    (a.id.clone(), Uploads::of(queue))
                })
                .collect();
            told.retain(|id| now.get(id).is_some_and(|u| u.waiting > 0));
            for a in &mounted {
                if let Some((file, _)) = now.get(&a.id).and_then(|u| u.failing.clone())
                    && told.insert(a.id.clone())
                {
                    let provider = accounts::provider_name(&a.kind).to_owned();
                    warn(&weak, move |tr| {
                        (
                            tr.invoke_notify_upload_failed_title(),
                            tr.invoke_notify_upload_failed(file.into(), provider.into()),
                        )
                    });
                }
            }
            let changed = {
                let mut s = state();
                let changed = s.uploads != now;
                s.uploads = now;
                changed
            };
            if changed {
                let _ = weak.upgrade_in_event_loop(|ui| refresh(&ui));
            }
        }
    });
}

/// Mounts the account's whole cloud (if it is not mounted yet) and, for "Browse cloud" (`open`), shows it.
pub(crate) fn browse(id: String, open: bool, weak: slint::Weak<Main>) {
    mount_thread(id, open, false, weak);
}

/// Whether the user (still) wants this account's cloud folder mounted.
fn kept(id: &str) -> bool {
    state().accounts.iter().any(|a| a.id == id && a.keep_mounted)
}

/// `only_kept`: a mount of our own accord, dropped if the user unmounted while it waited for its turn.
fn mount_thread(id: String, open: bool, only_kept: bool, weak: slint::Weak<Main>) {
    std::thread::spawn(move || {
        let _one = MOUNTING.lock().unwrap_or_else(|e| e.into_inner());
        if quits() > 0 || (only_kept && !kept(&id)) {
            return;
        }
        match mount(&id) {
            Ok(dir) => {
                keep_mounted(&id, true);
                if open {
                    xdg_open(dir);
                }
            }
            Err(e) => mount_failed(&weak, e),
        }
        // The card says whether it is mounted.
        let _ = weak.upgrade_in_event_loop(|ui| refresh(&ui));
    });
}

fn mount_failed(weak: &slint::Weak<Main>, error: MountError) {
    match error {
        MountError::Synced(dir) => warn(weak, move |tr| {
            let dir = dir.to_string_lossy().as_ref().into();
            (
                tr.invoke_notify_mount_failed_title(),
                tr.invoke_notify_mount_inside(dir),
            )
        }),
        MountError::Taken => warn(weak, |tr| {
            (tr.invoke_notify_mount_failed_title(), tr.invoke_error_mount_dir())
        }),
        MountError::Failed(e) => warn(weak, move |tr| (tr.invoke_notify_mount_failed_title(), e.into())),
    }
}

/// Remembers, like Pause, whether the cloud folder is to be mounted at the next start. Quit does not change it.
fn keep_mounted(id: &str, keep: bool) {
    let mut s = state();
    if let Some(a) = s.accounts.iter_mut().find(|a| a.id == id && a.keep_mounted != keep) {
        a.keep_mounted = keep;
        accounts::save(&s.accounts);
    }
}

/// After a settings change unmounted a cloud folder the user wants mounted: mounts it again, with the new settings.
pub(crate) fn remount_kept(id: &str, weak: slint::Weak<Main>) {
    if kept(id) {
        mount_thread(id.to_owned(), false, true, weak);
    }
}

/// Start-up: mounts again what was mounted. At login the network may not be up yet, so a failure is tried again a few
/// times before it is reported.
pub(crate) fn restore_mounts(weak: slint::Weak<Main>) {
    let ids: Vec<String> = state()
        .accounts
        .iter()
        .filter(|a| a.keep_mounted)
        .map(|a| a.id.clone())
        .collect();
    for id in ids {
        let weak = weak.clone();
        std::thread::spawn(move || {
            let mut error = None;
            for wait in [0, 5, 15, 60] {
                std::thread::sleep(std::time::Duration::from_secs(wait));
                // Not held while waiting: the user's own clicks must go through.
                let _one = MOUNTING.lock().unwrap_or_else(|e| e.into_inner());
                // Quitting, removed, or unmounted by the user meanwhile.
                if quits() > 0 || !state().accounts.iter().any(|a| a.id == id && a.keep_mounted) {
                    return;
                }
                error = mount(&id).err();
                if !matches!(error, Some(MountError::Failed(_))) {
                    break;
                }
            }
            if let Some(e) = error {
                mount_failed(&weak, e);
            }
            let _ = weak.upgrade_in_event_loop(|ui| refresh(&ui));
        });
    }
}

/// The card's Unmount. Refused (with a notification) while uploading or in use.
pub(crate) fn unmount(id: String, weak: slint::Weak<Main>) {
    std::thread::spawn(move || {
        if unmount_idle(&id) {
            keep_mounted(&id, false);
        } else {
            warn_busy(&weak);
        }
        let _ = weak.upgrade_in_event_loop(|ui| refresh(&ui));
    });
}

/// The folder the account's cloud is mounted on, mounting it first when needed.
fn mount(id: &str) -> Result<String, MountError> {
    use MountError::{Failed, Synced, Taken};
    let rc = rclone().map_err(Failed)?;
    let accounts = state().accounts.clone();
    let Some(acct) = accounts.iter().find(|a| a.id == id) else {
        return Err(Failed("unknown account".into()));
    };
    // rclone is asked, not remembered: a restarted rclone has no mounts any more.
    let mounts = rc.list_mounts().map_err(Failed)?;
    if let Some((_, dir)) = mounts.iter().find(|(fs, _)| accounts::owns_fs(id, fs)) {
        return Ok(dir.clone());
    }
    let Some(dir) = accounts::mount_point(&accounts, id, &home()).filter(|d| d.is_absolute()) else {
        return Err(Failed("no home folder".into()));
    };
    // Symlinks on either side are followed: a chosen folder may lead into a synced one.
    if accounts.iter().any(|a| clashes(&dir.to_string_lossy(), &a.local)) {
        return Err(Synced(dir));
    }
    // Mounting inside another account's mount would create folders in that cloud.
    if mounts
        .iter()
        .any(|(_, other)| accounts::overlaps(&dir, Path::new(other)))
    {
        return Err(Taken);
    }
    let path = dir.to_string_lossy().into_owned();
    // Left behind by a killed FastSync or rclone: it answers every access with an error until it is unmounted.
    let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    if !mounts.iter().any(|(_, d)| *d == path) && accounts::is_our_mount(&info, &dir, &accounts) {
        lazy_unmount(&dir);
    }
    std::fs::create_dir_all(&dir).map_err(|e| Failed(e.to_string()))?;
    // Not OneDrive, though rclone polls it: tried against the real service, a deleted file stayed listed.
    let follows_changes = matches!(acct.kind.as_str(), "dropbox" | "drive");
    rc.mount(&remote_fs(acct), &dir, acct.download_only, follows_changes)
        .map_err(|e| {
            let _ = std::fs::remove_dir(&dir);
            Failed(e)
        })?;
    Ok(path)
}

fn lazy_unmount(dir: &Path) {
    let mut cmd = if let Some(host) = rclone::host() {
        let mut cmd = std::process::Command::new("flatpak-spawn");
        cmd.arg("--host").arg(&host.fusermount);
        cmd
    } else if let Some(helper) = fusermount() {
        std::process::Command::new(helper)
    } else {
        return;
    };
    let _ = cmd.arg("-uz").arg(dir).status();
}

/// The notification for an unmount that was refused (and so for whatever needed it).
pub(crate) fn warn_busy(weak: &slint::Weak<Main>) {
    warn(weak, |tr| {
        (tr.invoke_notify_unmount_busy_title(), tr.invoke_notify_remove_busy())
    });
}

/// Unmounts the account's cloud folder unless uploads are waiting or something holds it. True when nothing of it is
/// left mounted. Blocks: not on the UI thread.
pub(crate) fn unmount_idle(id: &str) -> bool {
    unmount_idle_then(id, || {})
}

/// `unmount_idle`, running `then` after a successful unmount while no new mount can start: what changes how the account
/// mounts is saved there, or a mount could slip in between with the old settings. `then` must not mount or unmount.
pub(crate) fn unmount_idle_then(id: &str, then: impl FnOnce()) -> bool {
    let _one = MOUNTING.lock().unwrap_or_else(|e| e.into_inner());
    let done = unmount_locked(id);
    if done {
        then();
    }
    done
}

/// `unmount_idle`'s work; the caller holds `MOUNTING`.
fn unmount_locked(id: &str) -> bool {
    if !can_mount() {
        return true;
    }
    let rc = state().rc.clone();
    if let Some(rc) = rc {
        let Ok(mounts) = rc.list_mounts() else { return false };
        let all = mounts
            .iter()
            .filter(|(fs, _)| accounts::owns_fs(id, fs))
            .all(|(fs, dir)| {
                let done = rc.pending_uploads(fs) == Ok(0) && rc.unmount(dir).is_ok();
                if done {
                    // Only succeeds on an empty folder, so it can never delete anything.
                    let _ = std::fs::remove_dir(dir);
                }
                done
            });
        if !all {
            return false;
        }
    }
    // Still there although this rclone has no such mount: left by a killed FastSync or rclone.
    let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    for dir in accounts::mounted_at(&info, id) {
        lazy_unmount(&dir);
        let _ = std::fs::remove_dir(&dir);
    }
    true
}

/// Quit: waits for the uploads of the mounted folders (a second Quit ends the wait; rclone keeps what is left on disk
/// and sends it at the next mount), then unmounts them all. Blocks: not on the UI thread.
pub(crate) fn unmount_all(rc: &Rclone, weak: &slint::Weak<Main>) {
    let _one = MOUNTING.lock().unwrap_or_else(|e| e.into_inner());
    let mounts = rc.list_mounts().unwrap_or_default();
    let mut told = false;
    while quits() == 1 && mounts.iter().any(|(fs, _)| rc.pending_uploads(fs) != Ok(0)) {
        if !told {
            told = true;
            warn(weak, |tr| {
                (tr.invoke_notify_uploading_title(), tr.invoke_notify_uploading())
            });
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    for (_, dir) in &mounts {
        if rc.unmount(dir).is_err() {
            // A terminal or a file still open in it.
            lazy_unmount(Path::new(dir));
        }
        let _ = std::fs::remove_dir(dir);
    }
}

/// Bumped by every share request: a slow answer for an older file must never fill the dialog of a newer one, or the
/// user would copy a public link to the wrong file.
pub(crate) static SHARE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Shows the share dialog for a local file and makes its public link on a thread (rclone asks the provider).
pub(crate) fn share(path: String, weak: slint::Weak<Main>) {
    use std::sync::atomic::Ordering::SeqCst;
    let generation = SHARE_GEN.fetch_add(1, SeqCst) + 1;
    let name = Path::new(&path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        instance::raise(ui.window());
        ui.set_share_name(name.into());
        ui.set_share_link("".into());
        ui.set_share_error("".into());
        ui.set_share_busy(true);
        ui.set_share_open(true);
    });
    std::thread::spawn(move || {
        // The lock is not held across the slow rclone call.
        let found = accounts::locate(&state().accounts, Path::new(&path)).map(|(a, rel)| (a.id.clone(), rel));
        // Err(None): not in a synced folder; Err(Some(text)): rclone's own message.
        let result = match found {
            None => Err(None),
            Some((id, remote)) => rclone()
                .and_then(|rc| rc.public_link(&format!("{id}:"), &remote))
                .map_err(Some),
        };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if SHARE_GEN.load(SeqCst) != generation {
                return;
            }
            let tr = ui.global::<Tr>();
            match result {
                Ok(link) => ui.set_share_link(link.into()),
                Err(None) => ui.set_share_error(tr.invoke_error_share_outside()),
                // A file the sync has not uploaded yet is not on the provider.
                Err(Some(e)) if e.contains("not found") => ui.set_share_error(tr.invoke_error_share_unsynced()),
                Err(Some(e)) => {
                    ui.set_share_error(tr.invoke_error_share(e.chars().take(500).collect::<String>().into()));
                }
            }
            ui.set_share_busy(false);
        });
    });
}
