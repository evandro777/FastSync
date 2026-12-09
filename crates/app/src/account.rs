//! Add / Edit / Remove account: the login flow and the checks on the local folder.

use super::*;

/// Clears the Add/Edit dialog and closes it.
pub(crate) fn reset_add(ui: &Main) {
    state().edit_client = None;
    ui.set_add_busy(false);
    ui.set_add_auth_busy(false);
    ui.set_add_email("".into());
    ui.set_add_error("".into());
    ui.set_add_password("".into());
    ui.set_add_client_id("".into());
    ui.set_add_client_secret("".into());
    ui.set_add_own_client(false);
    ui.set_add_relogin(false);
    ui.set_add_open(false);
    ui.set_add_edit_id("".into());
    ui.set_add_local(accounts::default_local("dropbox").into());
    ui.set_add_download_only(false);
    ui.set_add_online_only(false);
    ui.set_add_read_write(false);
    ui.set_add_kind(0);
    ui.set_add_mount_dir(suggested_mount_dir("dropbox").into());
}

pub(crate) fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// What the Mount folder field starts with when adding.
pub(crate) fn suggested_mount_dir(kind: &str) -> String {
    let accounts = state().accounts.clone();
    accounts::suggested_mount(&accounts, kind, &home())
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The Mount folder field as it is saved; empty = the automatic folder.
pub(crate) fn typed_mount_dir(ui: &Main) -> String {
    let text = ui.get_add_mount_dir();
    let text = text.trim();
    let dir = match text.trim_end_matches('/') {
        // "/" must not turn into "the default".
        "" => text,
        dir => dir,
    };
    // Editing an account on the automatic folder and leaving it there keeps it automatic (and mounted).
    let id = ui.get_add_edit_id();
    let accounts = state().accounts.clone();
    let untouched = accounts.iter().any(|a| a.id == id.as_str() && a.mount_dir.is_empty())
        && accounts::mount_point(&accounts, &id, &home()).is_some_and(|d| d == Path::new(dir));
    if untouched { String::new() } else { dir.to_owned() }
}

/// Rules for a chosen mount folder. Emptiness is left to rclone, which refuses to mount over files.
pub(crate) fn check_mount_dir(ui: &Main, dir: &str, except: &str) -> Result<(), String> {
    let tr = ui.global::<Tr>();
    let accounts = state().accounts.clone();
    // Unchanged: it may be mounted right now, and a mount is never `stat`ed on the UI thread.
    if dir.is_empty() || accounts.iter().any(|a| a.id == except && a.mount_dir == dir) {
        return Ok(());
    }
    let home_dir = home();
    // Other mounts are compared as text first, so none of them is `stat`ed.
    let taken = accounts
        .iter()
        .filter(|a| a.id != except)
        .filter_map(|a| accounts::mount_point(&accounts, &a.id, &home_dir))
        .any(|other| accounts::overlaps(Path::new(dir), &other));
    if !dir.starts_with('/') {
        return Err(tr.invoke_error_mount_relative().into());
    }
    if taken {
        return Err(tr.invoke_error_mount_dir().into());
    }
    let data = fastsync_core::settings::data_dir().unwrap_or_default();
    let real = real_path(dir);
    let home = home_dir.to_string_lossy();
    if bad_folder(dir, &home, &data) || bad_folder(&real, &home, &data) {
        return Err(tr.invoke_error_bad_folder().into());
    }
    if accounts
        .iter()
        .filter(|a| a.has_folder())
        .any(|a| clashes(&a.local, dir))
    {
        return Err(tr.invoke_error_mount_dir().into());
    }
    Ok(())
}

/// Saves an online-only account's access and mount folder. A mounted cloud folder is unmounted first; when that is
/// refused nothing is saved, so a folder is never writable while the account says read-only.
pub(crate) fn set_access(ui: &Main, id: &str, read_only: bool, mount_dir: String) {
    let changes = |a: &Account| a.download_only != read_only || a.mount_dir != mount_dir;
    if !state().accounts.iter().any(|a| a.id == id && changes(a)) {
        return;
    }
    let (weak, id) = (ui.as_weak(), id.to_string());
    std::thread::spawn(move || {
        let save = || {
            let mut s = state();
            if let Some(a) = s.accounts.iter_mut().find(|a| a.id == id) {
                a.download_only = read_only;
                a.mount_dir = mount_dir;
                accounts::save(&s.accounts);
            }
        };
        if unmount_idle_then(&id, save) {
            remount_kept(&id, weak.clone());
        } else {
            warn_busy(&weak);
        }
        // The badge and the folder line follow.
        let _ = weak.upgrade_in_event_loop(|ui| refresh(&ui));
    });
}

/// The local folder rules shared by Add and Edit. `except` is the account being edited: its own folder is not a clash.
pub(crate) fn check_local(ui: &Main, local: &str, except: &str) -> Result<(), String> {
    let tr = ui.global::<Tr>();
    if !local.starts_with('/') || local.len() < 2 {
        return Err(tr.invoke_error_no_folder().into());
    }
    // Moving an account's folder inside or around its own old one would upload the old tree again as a subfolder.
    if state()
        .accounts
        .iter()
        .any(|a| a.id == except && a.local != local && clashes(&a.local, local))
    {
        return Err(tr.invoke_error_nested().into());
    }
    if state()
        .accounts
        .iter()
        .any(|a| a.id != except && clashes(&a.local, local))
    {
        return Err(tr.invoke_error_taken().into());
    }
    let home_dir = home();
    let home = home_dir.to_string_lossy();
    let data = fastsync_core::settings::data_dir().unwrap_or_default();
    // A symlink is judged by where it leads (`~/Sync` -> `~` would upload the whole home folder).
    let real = real_path(local);
    if bad_folder(local, &home, &data) || bad_folder(&real, &home, &data) {
        return Err(tr.invoke_error_bad_folder().into());
    }
    // A synced folder where "Browse cloud" mounts (or inside it) would sync the cloud into itself.
    let accounts = state().accounts.clone();
    if let Some(dir) = accounts
        .iter()
        .filter_map(|a| accounts::mount_point(&accounts, &a.id, &home_dir))
        .find(|dir| accounts::overlaps(dir, Path::new(local)) || accounts::overlaps(dir, Path::new(&real)))
    {
        return Err(tr
            .invoke_error_mount_folder(dir.to_string_lossy().as_ref().into())
            .into());
    }
    Ok(())
}

/// Edit's Save, when the login has to be renewed (a changed client ID, a typed MEGA password, or an expired token):
/// log in again and replace the saved login, then go on to the folder picker (`begin_edit`, which will not renew
/// again). The old login stays unless the new one works (`Rclone::reauth`). `then` is `(local folder, download only)`.
pub(crate) fn reauth(ui: &Main, then: (String, bool)) {
    let tr = ui.global::<Tr>();
    let edit_id = ui.get_add_edit_id().to_string();
    let Some(acct) = state().accounts.iter().find(|a| a.id == edit_id).cloned() else {
        return;
    };
    let creds =
        (acct.kind == "mega").then(|| (ui.get_add_email().trim().to_string(), ui.get_add_password().to_string()));
    // Unchecked means rclone's shared client or the built-in one, whatever is left in the fields.
    let (id, secret) = if ui.get_add_own_client() {
        (
            ui.get_add_client_id().trim().to_string(),
            ui.get_add_client_secret().trim().to_string(),
        )
    } else {
        Default::default()
    };
    if acct.kind != "mega" && !valid_client(&id, &secret) {
        return ui.set_add_error(tr.invoke_error_client());
    }
    // An empty password must never replace a working login.
    if creds
        .as_ref()
        .is_some_and(|(user, pass)| user.is_empty() || pass.is_empty())
    {
        return;
    }
    let wanted = (id.clone(), secret.clone());
    let client = (acct.kind != "mega" && !id.is_empty()).then_some((id, secret));
    ui.set_add_error("".into());
    ui.set_add_busy(true);
    ui.set_add_auth_busy(true);
    let my_gen = {
        let mut s = state();
        s.login_gen += 1;
        s.login_gen
    };
    let weak = ui.as_weak();
    // Blocks until the user finishes in the browser, so it runs off the UI thread.
    std::thread::spawn(move || {
        let result = rclone().and_then(|rc| {
            rc.reauth(
                &acct.id,
                &acct.kind,
                creds.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
                client.as_ref().map(|(i, s)| (i.as_str(), s.as_str())),
                &|| state().login_gen == my_gen,
            )
        });
        // Cancelled: the dialog is already reset, and a login that arrived late was dropped.
        if state().login_gen != my_gen {
            return;
        }
        if result.is_ok() {
            // So a second Save does not log in again; and the next pass asks who is signed in now.
            let mut s = state();
            s.edit_client = Some(wanted);
            s.users.remove(&acct.id);
            drop(s);
            // The mounted cloud folder still holds the old login. With uploads waiting it stays until Quit.
            if unmount_idle(&acct.id) {
                remount_kept(&acct.id, weak.clone());
            }
            if let Some(r) = state().runners.get(&acct.id) {
                // A "needs attention" caused by the old login clears at once. A held account (stopped by the delete
                // guard) ignores it: a login for another cloud account is exactly what the guard must still catch.
                r.rescan();
            }
        }
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_add_busy(false);
            ui.set_add_auth_busy(false);
            let tr = ui.global::<Tr>();
            match result {
                Ok(()) => {
                    ui.set_add_password("".into());
                    if acct.online_only {
                        // No folder and no picker.
                        set_access(&ui, &acct.id, then.1, typed_mount_dir(&ui));
                        reset_add(&ui);
                    } else {
                        begin_edit(&ui, &acct.id, then.0, then.1, false);
                    }
                }
                Err(e) => {
                    let e: slint::SharedString = e.chars().take(500).collect::<String>().into();
                    ui.set_add_error(if missing_backend(&e) {
                        tr.invoke_error_backend()
                    } else {
                        tr.invoke_error_login(e)
                    });
                }
            }
            refresh(&ui);
        });
    });
}

/// Whether a provider or rclone error means the saved login is no longer accepted (expired or revoked token), as
/// opposed to a network or server problem, where opening the browser would not help.
pub(crate) fn login_expired(error: &str) -> bool {
    const SIGNS: [&str; 11] = [
        "invalid_grant",
        "authenticationexception", // OneDrive's 401 body: "HTTP 401 AuthenticationException"
        "token expired",
        "expired_access_token",
        "invalid_access_token",
        "invalidauthenticationtoken",
        "unauthorized",
        "couldn't fetch token",
        "failed to refresh",
        "empty token",
        "token revoked",
    ];
    let e = error.to_lowercase();
    SIGNS.iter().any(|s| e.contains(s))
}

/// Edit, step one done: the folder list of the existing connection is the validation. Opens the picker on success.
/// `renew`: a listing that fails because the login expired goes through `reauth` instead of showing the error (once:
/// `reauth` passes false, so a fresh login that still fails shows its error). MEGA has no token to expire.
pub(crate) fn begin_edit(ui: &Main, id: &str, local: String, download_only: bool, renew: bool) {
    let Some(acct) = state().accounts.iter().find(|a| a.id == id).cloned() else {
        return;
    };
    ui.set_add_error("".into());
    ui.set_add_busy(true);
    let my_gen = {
        let mut s = state();
        s.login_gen += 1;
        s.login_gen
    };
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let fs = remote_fs(&acct);
        let result = rclone().and_then(|rc| rc.list_dirs(&fs, "", &exclusions(&acct.kind)));
        // Cancelled while listing: the dialog is already closed.
        if state().login_gen != my_gen {
            return;
        }
        let _ = weak.upgrade_in_event_loop(move |ui| match result {
            Ok(dirs) => {
                reset_add(&ui);
                let picker = Picker {
                    id: acct.id,
                    kind: acct.kind,
                    fs,
                    local,
                    adding: false,
                    excluded: acct.excluded,
                    include_only: acct.include_only,
                    included: acct.included,
                    download_only,
                    ..Default::default()
                };
                open_picker(&ui, picker, dirs);
            }
            Err(e) if renew && acct.kind != "mega" && login_expired(&e) => {
                ui.set_add_busy(false);
                reauth(&ui, (local, download_only));
            }
            Err(e) => {
                ui.set_add_busy(false);
                let msg = ui
                    .global::<Tr>()
                    .invoke_error_folders(e.chars().take(500).collect::<String>().into());
                ui.set_add_error(msg);
            }
        });
    });
}

/// The dialog's Save (Edit) or Log in (Add).
pub(crate) fn add_submit(ui: &Main) {
    let tr = ui.global::<Tr>();
    let fail = |m: String| ui.set_add_error(m.into());
    let edit_id = ui.get_add_edit_id().to_string();
    // Chosen when adding and fixed after that: changing it would be a new account in all but the login.
    let online_only = if edit_id.is_empty() {
        ui.get_add_online_only() && can_mount()
    } else {
        state().accounts.iter().any(|a| a.id == edit_id && a.online_only)
    };
    let local = if online_only {
        accounts::NO_FOLDER.to_string()
    } else {
        ui.get_add_local().trim().trim_end_matches('/').to_string()
    };
    if !online_only && let Err(m) = check_local(ui, &local, &edit_id) {
        return fail(m);
    }
    let mount_dir = if online_only {
        typed_mount_dir(ui)
    } else {
        String::new()
    };
    if let Err(m) = check_mount_dir(ui, &mount_dir, &edit_id) {
        return fail(m);
    }
    // The cloud is never changed: a mirror folder, or a read-only mount for an online-only account.
    let download_only = if online_only {
        !ui.get_add_read_write()
    } else {
        ui.get_add_download_only()
    };
    if !edit_id.is_empty() {
        let is_mega = state().accounts.iter().any(|a| a.id == edit_id && a.kind == "mega");
        // The client fields only take effect through a new login (a token belongs to its client), so a
        // changed pair logs in first and then goes on to the picker. Not yet read = only a filled pair counts.
        let wanted = if ui.get_add_own_client() {
            (
                ui.get_add_client_id().trim().to_string(),
                ui.get_add_client_secret().trim().to_string(),
            )
        } else {
            Default::default()
        };
        let changed = match state().edit_client.clone() {
            Some(saved) => saved != wanted,
            None => !wanted.0.is_empty(),
        };
        // MEGA: a typed password is the request to update the login (the field is never prefilled).
        if (is_mega && !ui.get_add_password().is_empty()) || (!is_mega && (changed || ui.get_add_relogin())) {
            return reauth(ui, (local, download_only));
        }
        if online_only {
            set_access(ui, &edit_id, download_only, mount_dir);
            return reset_add(ui);
        }
        return begin_edit(ui, &edit_id, local, download_only, true);
    }
    let kind = accounts::PROVIDERS[ui.get_add_kind().clamp(0, 3) as usize].0;
    let creds = (kind == "mega").then(|| (ui.get_add_email().to_string(), ui.get_add_password().to_string()));
    // The user's own OAuth app (empty = rclone's shared one). MEGA has no OAuth, so it is ignored there.
    let (id, secret) = (
        ui.get_add_client_id().trim().to_string(),
        ui.get_add_client_secret().trim().to_string(),
    );
    if kind != "mega" && !valid_client(&id, &secret) {
        return fail(tr.invoke_error_client().into());
    }
    let client = (kind != "mega" && !id.is_empty()).then_some((id, secret));
    ui.set_add_error("".into());
    ui.set_add_busy(true);
    let my_gen = {
        let mut s = state();
        s.login_gen += 1;
        s.login_gen
    };
    let acct = Account {
        id: accounts::new_id(&state().accounts),
        kind: kind.into(),
        local,
        download_only,
        online_only,
        mount_dir,
        ..Default::default()
    };
    let weak = ui.as_weak();
    // The login blocks until the user finishes in the browser, so it runs off the UI thread. Listing the
    // folders right after it is the check that the connection works: only then is the account kept.
    std::thread::spawn(move || {
        let fs = remote_fs(&acct);
        // The flag tells a failed listing (`true`) from a failed login.
        let result = rclone()
            .and_then(|rc| {
                rc.login(
                    &acct.id,
                    kind,
                    creds.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
                    client.as_ref().map(|(i, s)| (i.as_str(), s.as_str())),
                )
            })
            .map_err(|e| (false, e))
            .and_then(|()| {
                rclone()
                    .and_then(|rc| rc.list_dirs(&fs, "", &exclusions(kind)))
                    .map_err(|e| (true, e))
            });
        let mut s = state();
        let current = s.login_gen == my_gen;
        match result {
            Ok(dirs) if current => {
                // Saved paused: nothing downloads until the picker's Save (or Resume after its Cancel).
                let mut saved = acct.clone();
                saved.paused = true;
                s.accounts.push(saved);
                accounts::save(&s.accounts);
                drop(s);
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    reset_add(&ui);
                    // Nothing to pick: the whole cloud is browsed.
                    if acct.online_only {
                        return refresh(&ui);
                    }
                    let picker = Picker {
                        id: acct.id,
                        kind: acct.kind,
                        fs,
                        local: acct.local,
                        adding: true,
                        download_only: acct.download_only,
                        ..Default::default()
                    };
                    open_picker(&ui, picker, dirs);
                    refresh(&ui);
                });
            }
            Err((listing, e)) if current => {
                let rc = s.rc.clone();
                drop(s);
                // The login may have worked and only the listing failed: no half-made account is kept.
                if let Some(rc) = rc {
                    rc.config_delete(&acct.id);
                }
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_add_busy(false);
                    let tr = ui.global::<Tr>();
                    let e: slint::SharedString = e.chars().take(500).collect::<String>().into();
                    let msg = if missing_backend(&e) {
                        tr.invoke_error_backend()
                    } else if listing {
                        tr.invoke_error_folders(e)
                    } else {
                        tr.invoke_error_login(e)
                    };
                    ui.set_add_error(msg);
                });
            }
            _ => {
                // Cancelled while the browser was open: forget the token that just arrived.
                let rc = s.rc.clone();
                drop(s);
                if let Some(rc) = rc {
                    rc.config_delete(&acct.id);
                }
            }
        }
    });
}

/// rclone's answer when it was compiled without a backend (Debian and Ubuntu's package leaves some out, MEGA among them).
pub(crate) fn missing_backend(error: &str) -> bool {
    error.contains("couldn't find backend")
}

/// The guide to creating one's own OAuth client (in the repository, so it can be fixed without a release).
pub(crate) const HELP_URL: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/blob/master/docs/OWN-CLIENT-ID.md");

/// Both empty (use rclone's shared client) or both filled without spaces (a pasted value with a space is a typo).
pub(crate) fn valid_client(id: &str, secret: &str) -> bool {
    id.is_empty() == secret.is_empty() && !id.contains(char::is_whitespace) && !secret.contains(char::is_whitespace)
}

/// The whole home folder, a folder above it, or anything touching FastSync's own data (tokens, DBs) must not be
/// synced: it would upload the tokens and loop on its own database writes.
pub(crate) fn bad_folder(local: &str, home: &str, data: &Path) -> bool {
    let local = Path::new(local);
    // `..` is never normalised by `starts_with`: `/home/u/x/..` would pass as "not the home folder".
    local.components().any(|c| c == std::path::Component::ParentDir)
        || (!home.is_empty() && Path::new(home).starts_with(local))
        || overlaps(&local.to_string_lossy(), &data.to_string_lossy())
}

/// Two synced folders must not be the same or inside each other: they would sync each other's files.
pub(crate) fn overlaps(a: &str, b: &str) -> bool {
    accounts::overlaps(Path::new(a), Path::new(b))
}

/// `overlaps` for the typed paths, and for where they really lead: `~/link` -> an account's folder passes the text
/// check, and two engines on one folder would delete each other's files (a delete in one cloud trashes the local file,
/// which the other account then deletes in its own cloud).
pub(crate) fn clashes(a: &str, b: &str) -> bool {
    overlaps(a, b) || overlaps(&real_path(a), &real_path(b))
}

/// Where a path leads, also when it does not exist yet (Add types a new folder): the nearest existing parent is
/// resolved and the rest appended, so `~/link/New` with `link` -> another account's folder is seen for what it is.
pub(crate) fn real_path(p: &str) -> String {
    let (mut cur, mut rest) = (Path::new(p), std::path::PathBuf::new());
    loop {
        if let Ok(real) = std::fs::canonicalize(cur) {
            return real.join(&rest).to_string_lossy().into_owned();
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest = Path::new(name).join(&rest);
                cur = parent;
            }
            _ => return p.to_string(),
        }
    }
}
