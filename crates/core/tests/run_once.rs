//! `run_once`, the one-shot sync Android uses, through a real rclone. The login is an `alias` of a plain folder and the
//! pair an `alias` of `Docs` inside it. Skipped when rclone is not installed. Its own test binary: it sets the data
//! folder for the whole process.
use std::{
    fs,
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};

use fastsync_core::{
    accounts::Account,
    rclone::{Rclone, available},
    runner::{Decision, Status, held_status, resolve_held, run_once},
    settings::{data_dir, set_data_dir},
};

fn count(dir: &Path) -> usize {
    // Not `.fastsync` (the local folder's trash and temp files).
    fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .count()
}

#[test]
fn one_shot_syncs_hold_a_mass_delete_until_answered() {
    if !available() {
        eprintln!("skipped: rclone not found");
        return;
    }
    let base = std::env::temp_dir().join(format!("fastsync-once-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (local, cloud) = (base.join("local"), base.join("cloud"));
    let docs = cloud.join("Docs");
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&docs).unwrap();
    fs::write(cloud.join("outside.txt"), "not part of the pair").unwrap();
    set_data_dir(base.join("data"));
    assert_eq!(data_dir(), Some(base.join("data")), "the set folder wins over XDG");
    let conf = base.join("rclone.conf");
    fs::write(&conf, format!("[login]\ntype = alias\nremote = {}\n", cloud.display())).unwrap();
    let rc = Arc::new(Rclone::start(&conf).expect("rclone rcd starts"));
    rc.create_alias("a1", "login:Docs").unwrap();
    let acct = Account {
        id: "a1".into(),
        kind: "dropbox".into(),
        local: local.to_string_lossy().into_owned(),
        ..Account::default()
    };
    let run = || run_once(&acct, &rc, Arc::new(AtomicBool::new(false)), Default::default());
    let write_all = || {
        for i in 0..12 {
            fs::write(local.join(format!("f{i:02}.txt")), format!("file {i}")).unwrap();
        }
    };
    let remove = |n: usize| {
        for i in 0..n {
            let _ = fs::remove_file(local.join(format!("f{i:02}.txt")));
        }
    };

    // An answer with nothing held must not wait around for a later stop.
    resolve_held(&acct, Decision::Delete).unwrap();
    write_all();
    // An empty cloud file is just that: the alias must not be asked for a symlink's target.
    fs::write(docs.join("empty"), "").unwrap();
    let st = run();
    assert!(matches!(st, Status::Idle(_)), "{st:?}");
    assert_eq!((count(&local), count(&docs)), (13, 13), "only the pair's folder");

    remove(8);
    let st = run();
    assert!(matches!(st, Status::Stopped(8, ..)), "{st:?}");
    assert_eq!(count(&docs), 13);
    assert!(matches!(held_status(&acct), Some(Status::Stopped(8, ..))));

    // Held: nothing moves, not even a new file.
    fs::write(local.join("new.txt"), "new").unwrap();
    assert!(matches!(run(), Status::Stopped(8, ..)));
    assert_eq!(count(&docs), 13, "a held account synced");

    resolve_held(&acct, Decision::Restore).unwrap();
    assert_eq!(held_status(&acct), None, "an answered stop still asks");
    let st = run();
    assert!(matches!(st, Status::Idle(_)), "{st:?}");
    assert_eq!((count(&local), count(&docs)), (14, 14));
    assert_eq!(held_status(&acct), None);

    // "Delete them" covers what the card showed, not what vanished afterwards.
    remove(8);
    assert!(matches!(run(), Status::Stopped(8, ..)));
    for e in fs::read_dir(&local).unwrap().flatten().filter(|e| e.path().is_file()) {
        fs::remove_file(e.path()).unwrap();
    }
    resolve_held(&acct, Decision::Delete).unwrap();
    let st = run();
    assert!(matches!(st, Status::Stopped(14, ..)), "{st:?}");
    // The new hold starts unanswered.
    assert!(matches!(run(), Status::Stopped(14, ..)));
    assert_eq!(count(&docs), 14);
    resolve_held(&acct, Decision::Delete).unwrap();
    let st = run();
    assert!(matches!(st, Status::Idle(_)), "{st:?}");
    assert_eq!(count(&docs), 0);
    assert!(cloud.join("outside.txt").exists());

    // The cloud folder renamed away: an error or a stop, never local files removed.
    write_all();
    assert!(matches!(run(), Status::Idle(_)));
    fs::rename(&docs, cloud.join("Documents")).unwrap();
    let st = run();
    println!("renamed away: {st:?}");
    assert!(matches!(st, Status::Error(_) | Status::Problems(..)), "{st:?}");
    assert_eq!(count(&local), 12);

    // The local folder gone (unmounted) after files were synced: refused, not recreated empty.
    fs::remove_dir_all(&local).unwrap();
    assert!(matches!(run(), Status::Error(_)));
    assert!(!local.exists());
    let _ = fs::remove_dir_all(&base);
}
