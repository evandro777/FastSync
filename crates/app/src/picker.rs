//! The selective-sync folder picker (its state is the UI thread's `PICKER`).

use super::*;

/// The folder picker's state, on the UI thread only (`PICKER`): worker threads hand their results over with
/// `upgrade_in_event_loop`, so nothing here needs a lock.
#[derive(Default)]
pub(crate) struct Picker {
    pub(crate) id: String,
    pub(crate) kind: String,
    /// `<id>:<cloud folder>`: the rclone fs every path below is relative to.
    pub(crate) fs: String,
    /// The local folder to save (Edit may have changed it).
    pub(crate) local: String,
    /// A new account (saved paused until the picker's Save) rather than an edit.
    pub(crate) adding: bool,
    /// Exclude mode: the unchecked folders.
    pub(crate) excluded: Vec<String>,
    /// Include mode (`include_only`): the checked folders, and nothing else syncs.
    pub(crate) include_only: bool,
    pub(crate) included: Vec<String>,
    pub(crate) download_only: bool,
    /// Flat: the children of an expanded row follow it.
    pub(crate) rows: Vec<PickRow>,
}

/// The folder choice an account is saved with. "All folders" is Exclude mode with nothing unchecked.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Choice {
    pub(crate) include_only: bool,
    pub(crate) included: Vec<String>,
    pub(crate) excluded: Vec<String>,
}

impl Picker {
    pub(crate) fn choice(&self) -> Choice {
        Choice {
            include_only: self.include_only,
            included: self.included.clone(),
            excluded: self.excluded.clone(),
        }
    }
}

pub(crate) struct PickRow {
    pub(crate) path: String,
    pub(crate) depth: i32,
    pub(crate) expanded: bool,
    pub(crate) loading: bool,
    /// Found by `probe` to contain folders: only then does the row show an arrow.
    pub(crate) has_children: bool,
}

thread_local! {
    pub(crate) static PICKER: RefCell<Picker> = RefCell::default();
}

pub(crate) fn remote_fs(a: &Account) -> String {
    format!("{}:", a.id)
}

pub(crate) fn dir_rows(dirs: Vec<String>, depth: i32) -> Vec<PickRow> {
    dirs.into_iter()
        .map(|path| PickRow {
            path,
            depth,
            expanded: false,
            loading: false,
            has_children: false,
        })
        .collect()
}

/// A folder under an unchecked one cannot be ticked on its own.
pub(crate) fn under_unchecked(path: &str, list: &[String]) -> bool {
    path.rsplit_once('/').is_some_and(|(parent, _)| excluded(parent, list))
}

/// `(checked, enabled)` of a folder. Exclude mode: checked unless it is, or sits in, an unchecked folder, and locked
/// under one. Include mode: checked when it is, or sits in, a ticked folder, and locked under one (a folder is ticked
/// whole; to leave a subfolder out, tick the others instead). A parent of a ticked folder shows unchecked.
pub(crate) fn pick_state(p: &Picker, path: &str) -> (bool, bool) {
    if p.include_only {
        let under = p.included.iter().any(|i| path != i && is_within(path, i));
        (p.included.iter().any(|i| is_within(path, i)), !under)
    } else {
        (!excluded(path, &p.excluded), !under_unchecked(path, &p.excluded))
    }
}

/// A click on a row of the picker. Nothing for a locked row.
pub(crate) fn toggle_row(p: &mut Picker, path: &str) {
    let (checked, enabled) = pick_state(p, path);
    if !enabled {
        return;
    }
    if p.include_only {
        p.included = toggle_included(&p.included, path, !checked);
    } else {
        p.excluded = toggle_excluded(&p.excluded, path, !checked);
    }
}

/// Pushes the picker's rows to the window. UI thread only; the picker's borrow ends before Slint reads the model.
pub(crate) fn show_picker(ui: &Main) {
    let (include, rows): (bool, Vec<FolderRow>) = PICKER.with_borrow(|p| {
        let rows = p
            .rows
            .iter()
            .map(|r| {
                let (checked, enabled) = pick_state(p, &r.path);
                FolderRow {
                    path: r.path.as_str().into(),
                    name: r.path.rsplit('/').next().unwrap_or(&r.path).into(),
                    depth: r.depth,
                    checked,
                    enabled,
                    expanded: r.expanded,
                    loading: r.loading,
                    has_children: r.has_children,
                }
            })
            .collect();
        (p.include_only, rows)
    });
    ui.set_folders_include(include);
    ui.set_folders(ModelRc::new(VecModel::from(rows)));
}

/// Asks the cloud, a few folders at a time, which of `paths` contain folders, so that only those get an arrow. A
/// failed probe counts as "yes": the click then lists the folder again and shows the error. Results come back one by
/// one; the picker may have been reopened meanwhile, which is harmless (a path has one answer).
pub(crate) fn probe(ui: slint::Weak<Main>, id: String, fs: String, kind: String, paths: Vec<String>) {
    let workers = paths.len().min(4);
    let queue = Arc::new(Mutex::new(paths));
    for _ in 0..workers {
        let (queue, ui, id, fs, kind) = (queue.clone(), ui.clone(), id.clone(), fs.clone(), kind.clone());
        std::thread::spawn(move || {
            while let Some(path) = queue.lock().unwrap_or_else(|e| e.into_inner()).pop() {
                let has = rclone()
                    .and_then(|rc| rc.list_dirs(&fs, &path, &exclusions(&kind)))
                    .map_or(true, |dirs| !dirs.is_empty());
                let id = id.clone();
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    PICKER.with_borrow_mut(|p| {
                        if let (true, Some(r)) = (p.id == id, p.rows.iter_mut().find(|r| r.path == path)) {
                            r.has_children = has;
                        }
                    });
                    show_picker(&ui);
                });
            }
        });
    }
}

pub(crate) fn open_picker(ui: &Main, mut picker: Picker, dirs: Vec<String>) {
    let probes = (picker.id.clone(), picker.fs.clone(), picker.kind.clone(), dirs.clone());
    picker.rows = dir_rows(dirs, 0);
    PICKER.with_borrow_mut(|p| *p = picker);
    ui.set_folders_error("".into());
    ui.set_folders_busy(false);
    show_picker(ui);
    ui.set_folders_open(true);
    let (id, fs, kind, paths) = probes;
    probe(ui.as_weak(), id, fs, kind, paths);
}

/// Saves the picker's choice: stops the account's runner (waiting until it lets go of the DB), resets the DB when the
/// local folder changed (the new folder is then merged with the cloud, never read as "everything was deleted"), and
/// starts a runner again. Off the UI thread: a run in progress finishes first. False, and nothing saved, when the
/// access changes but the mounted cloud folder cannot be unmounted.
pub(crate) fn apply_folders(
    id: &str,
    local: &str,
    adding: bool,
    choice: Choice,
    download_only: bool,
    ui: slint::Weak<Main>,
) -> bool {
    let Some(old) = state().accounts.iter().find(|a| a.id == id).cloned() else {
        return true;
    };
    let local_changed = old.local != local;
    let same_choice =
        old.include_only == choice.include_only && old.included == choice.included && old.excluded == choice.excluded;
    if !adding && !local_changed && same_choice && old.download_only == download_only {
        return true;
    }
    // A cloud folder mounted read-write must not outlive a switch to download only, nor the reverse.
    // Saved at once: stopping the runner below can take long, and a mount made meanwhile must get the new access.
    let save_access = || {
        let mut s = state();
        if let Some(a) = s.accounts.iter_mut().find(|a| a.id == id) {
            a.download_only = download_only;
            accounts::save(&s.accounts);
        }
    };
    if old.download_only != download_only && !unmount_idle_then(id, save_access) {
        return false;
    }
    let runner = state().runners.remove(id);
    if let Some(r) = runner {
        r.stop_and_wait();
    }
    if local_changed && let Some(dir) = accounts::account_dir(id) {
        let _ = std::fs::remove_dir_all(dir);
    }
    let acct = {
        let mut s = state();
        let Some(a) = s.accounts.iter_mut().find(|a| a.id == id) else {
            return true;
        };
        a.local = local.to_string();
        (a.include_only, a.included, a.excluded) = (choice.include_only, choice.included, choice.excluded);
        a.download_only = download_only;
        if adding {
            a.paused = false;
        }
        let acct = a.clone();
        s.status.remove(id);
        accounts::save(&s.accounts);
        acct
    };
    // Only now: the mount takes its access from the saved account.
    if old.download_only != download_only {
        remount_kept(id, ui.clone());
    }
    start_account(&acct, ui);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker(include_only: bool, included: &[&str], excluded: &[&str]) -> Picker {
        Picker {
            include_only,
            included: included.iter().map(|s| s.to_string()).collect(),
            excluded: excluded.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn include_mode_checks_what_is_in_a_ticked_folder_and_locks_what_is_under_it() {
        let p = picker(true, &["Photos/2024"], &["Stale"]);
        assert_eq!(pick_state(&p, "Photos/2024"), (true, true));
        assert_eq!(pick_state(&p, "Photos/2024/raw"), (true, false), "ticked whole: locked");
        assert_eq!(
            pick_state(&p, "Photos"),
            (false, true),
            "a parent of a ticked folder is not ticked"
        );
        assert_eq!(
            pick_state(&p, "Stale"),
            (false, true),
            "the unchecked list means nothing here"
        );
    }

    #[test]
    fn clicking_in_either_mode_changes_only_that_modes_list() {
        let mut p = picker(true, &["Photos/2024"], &["Old"]);
        toggle_row(&mut p, "Photos");
        assert_eq!(
            p.included,
            ["Photos"],
            "ticking a parent takes in what was ticked under it"
        );
        toggle_row(&mut p, "Photos/2024");
        assert_eq!(p.included, ["Photos"], "a folder under a ticked one is locked");
        toggle_row(&mut p, "Photos");
        assert!(p.included.is_empty() && p.excluded == ["Old"]);
        let mut p = picker(false, &["Kept"], &[]);
        toggle_row(&mut p, "Docs");
        assert_eq!(p.excluded, ["Docs"]);
        assert_eq!(pick_state(&p, "Docs"), (false, true));
        assert_eq!(pick_state(&p, "Docs/a"), (false, false));
        assert_eq!(p.included, ["Kept"], "the other mode's list is kept for a switch back");
    }
}
