//! What the Android app's folder-pair options do in a one-shot sync, through a real rclone: unticked cloud folders and
//! "download only". Skipped when rclone is not installed. Its own test binary: it sets the data folder for the whole
//! process.
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

use fastsync_core::{
    accounts::Account,
    engine::trash_dir,
    rclone::{Rclone, available},
    runner::{Status, run_once},
    settings::set_data_dir,
};

/// Every file under `dir` (relative paths), not looking into `.fastsync`.
fn files(dir: &Path) -> Vec<String> {
    fn go(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            if e.file_name() == ".fastsync" {
                continue;
            }
            if e.path().is_dir() {
                go(base, &e.path(), out);
            } else {
                out.push(e.path().strip_prefix(base).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    go(dir, dir, &mut out);
    out.sort();
    out
}

/// The paths of everything in the trash (`trash/<time>/<path>`).
fn trashed(local: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(batches) = fs::read_dir(trash_dir(local)) {
        for b in batches.flatten() {
            out.extend(files(&b.path()));
        }
    }
    out.sort();
    out
}

#[test]
fn unticked_folders_and_download_only_work_in_a_one_shot_sync() {
    if !available() {
        eprintln!("skipped: rclone not found");
        return;
    }
    let base: PathBuf = std::env::temp_dir().join(format!("fastsync-once-options-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (local, cloud) = (base.join("local"), base.join("cloud"));
    let docs = cloud.join("Docs");
    fs::create_dir_all(docs.join("Photos")).unwrap();
    fs::create_dir_all(docs.join("Notes")).unwrap();
    fs::write(docs.join("top.txt"), "top").unwrap();
    fs::write(docs.join("Photos/a.jpg"), "photo a").unwrap();
    fs::write(docs.join("Photos/b.jpg"), "photo b").unwrap();
    fs::write(docs.join("Notes/n.md"), "note").unwrap();
    set_data_dir(base.join("data"));
    let conf = base.join("rclone.conf");
    fs::write(&conf, format!("[login]\ntype = alias\nremote = {}\n", cloud.display())).unwrap();
    let rc = Arc::new(Rclone::start(&conf).expect("rclone rcd starts"));
    rc.create_alias("a1", "login:Docs").unwrap();
    let mut acct = Account {
        id: "a1".into(),
        kind: "dropbox".into(),
        local: local.to_string_lossy().into_owned(),
        ..Account::default()
    };
    let run = |a: &Account| run_once(a, &rc, Arc::new(AtomicBool::new(false)), Default::default());
    let idle = |st: Status| assert!(matches!(st, Status::Idle(_)), "{st:?}");

    idle(run(&acct));
    assert_eq!(files(&local), ["Notes/n.md", "Photos/a.jpg", "Photos/b.jpg", "top.txt"]);

    // Unticked: what was synced from the folder goes to the trash, and the cloud keeps it.
    acct.excluded = vec!["Photos".into()];
    idle(run(&acct));
    assert_eq!(files(&local), ["Notes/n.md", "top.txt"]);
    assert_eq!(trashed(&local), ["Photos/a.jpg", "Photos/b.jpg"]);
    assert!(
        docs.join("Photos/a.jpg").exists() && docs.join("Photos/b.jpg").exists(),
        "the cloud copy stays"
    );
    // A new file in the unticked cloud folder is not downloaded.
    fs::write(docs.join("Photos/c.jpg"), "photo c").unwrap();
    idle(run(&acct));
    assert_eq!(files(&local), ["Notes/n.md", "top.txt"]);

    // Ticked again: it comes back, and nothing was deleted in the cloud meanwhile.
    acct.excluded.clear();
    idle(run(&acct));
    assert_eq!(
        files(&local),
        ["Notes/n.md", "Photos/a.jpg", "Photos/b.jpg", "Photos/c.jpg", "top.txt"]
    );
    assert!(docs.join("Photos/a.jpg").exists());

    // A file edited on the phone since the last sync stays when its folder is unticked.
    fs::write(local.join("Photos/a.jpg"), "my edit").unwrap();
    acct.excluded = vec!["Photos".into()];
    idle(run(&acct));
    assert_eq!(fs::read_to_string(local.join("Photos/a.jpg")).unwrap(), "my edit");
    acct.excluded.clear();
    idle(run(&acct));

    // Download only: what is only on the phone and the edits made there are replaced by the cloud, through the trash.
    acct.download_only = true;
    fs::write(local.join("only-here.txt"), "mine").unwrap();
    fs::write(local.join("top.txt"), "edited").unwrap();
    let before = trashed(&local).len();
    idle(run(&acct));
    assert!(!local.join("only-here.txt").exists());
    assert_eq!(fs::read_to_string(local.join("top.txt")).unwrap(), "top");
    assert!(trashed(&local).len() > before, "the removed copies are in the trash");
    assert!(!docs.join("only-here.txt").exists(), "the cloud is never changed");
    assert_eq!(fs::read_to_string(docs.join("top.txt")).unwrap(), "top");

    // Two-way again: a new phone file uploads.
    acct.download_only = false;
    fs::write(local.join("new.txt"), "new").unwrap();
    idle(run(&acct));
    assert!(docs.join("new.txt").exists());
    let _ = fs::remove_dir_all(&base);
}
