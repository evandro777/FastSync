//! The engine through a real `rclone rcd`, with rclone's `local` backend as the "cloud". Skipped (with a note) when
//! rclone is not installed, so CI needs nothing extra: `FASTSYNC_RCLONE=/path/to/rclone cargo test` to run it.
use std::{fs, sync::Arc};

use fastsync_core::{
    accounts::{self, Account},
    db::Db,
    engine::Engine,
    rclone::{Rclone, RcloneRemote, available, scope_rules},
};

#[test]
fn sync_through_rclone_both_ways() {
    if !available() {
        eprintln!("skipped: rclone not found");
        return;
    }
    let base = std::env::temp_dir().join(format!("fastsync-rc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (local, remote) = (base.join("local"), base.join("remote"));
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&remote).unwrap();
    fs::write(base.join("rclone.conf"), "").unwrap();
    let rc = Arc::new(Rclone::start(&base.join("rclone.conf")).expect("rclone rcd starts"));

    fs::write(local.join("up.txt"), "up").unwrap();
    fs::create_dir_all(remote.join("sub")).unwrap();
    fs::write(remote.join("sub/down.txt"), "down").unwrap();
    // An absolute path as the fs is rclone's local backend.
    let fs_name = remote.to_string_lossy().to_string();
    // OneDrive's locked vault is never listed or synced: the filter must keep it out.
    fs::create_dir_all(remote.join("Personal Vault")).unwrap();
    fs::write(remote.join("Personal Vault/secret.txt"), "vault").unwrap();
    let exclude = fastsync_core::rclone::exclusions("onedrive");
    let mut engine = Engine::new(
        local.clone(),
        RcloneRemote::new(rc, fs_name, exclude, false),
        Db::memory().unwrap(),
    );

    let r = engine.full_scan();
    assert!(r.errors.is_empty() && r.aborted.is_none(), "{r:?}");
    assert_eq!(fs::read_to_string(remote.join("up.txt")).unwrap(), "up");
    assert_eq!(fs::read_to_string(local.join("sub/down.txt")).unwrap(), "down");
    assert!(!local.join("Personal Vault").exists());
    assert_eq!(engine.full_scan().transferred, 0, "a second pass finds nothing to do");

    fs::write(local.join("up.txt"), "up, edited").unwrap();
    assert_eq!(engine.sync_paths(&["up.txt".into()]).transferred, 1);
    assert_eq!(fs::read_to_string(remote.join("up.txt")).unwrap(), "up, edited");

    // A one-level listing of a sub-folder names its files from the root, like `stat` does: the engine matches on it.
    use fastsync_core::engine::Remote;
    let dir = engine.remote.list_dir("sub").unwrap();
    assert_eq!(dir.len(), 1, "{dir:?}");
    assert_eq!(dir[0].path, "sub/down.txt");
    assert_eq!(Some(dir[0].clone()), engine.remote.stat("sub/down.txt").unwrap());
    // `stat_file` (the checks around a transfer) sees a file like `stat`, and nothing for a folder or a missing name.
    assert_eq!(Some(dir[0].clone()), engine.remote.stat_file("sub/down.txt").unwrap());
    assert!(engine.remote.stat("sub").unwrap().is_some_and(|i| i.is_dir));
    assert_eq!(engine.remote.stat_file("sub").unwrap(), None);
    assert_eq!(engine.remote.stat_file("sub/nope.txt").unwrap(), None);
    assert!(
        engine.remote.list_dir("nope").is_err(),
        "a missing folder is an error, not an empty list"
    );

    // The same bytes with other times (an upload cut short by a quit, a file put there by another tool): the hashes
    // from rclone's listing and its local stat must agree, so no "(conflict …)" copy appears.
    fs::write(local.join("same.bin"), "identical").unwrap();
    fs::write(remote.join("same.bin"), "identical").unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
    fs::File::options()
        .write(true)
        .open(remote.join("same.bin"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let r = engine.full_scan();
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(r.transferred, 0);
    let names: Vec<_> = fs::read_dir(&local)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n.contains("conflict")), "{names:?}");

    // A rename here is `operations/movefile` in the cloud (the same file there, not a copy), a rename in the cloud
    // is a local rename: nothing crosses the network either way.
    use std::os::unix::fs::MetadataExt;
    let ino = fs::metadata(remote.join("up.txt")).unwrap().ino();
    fs::create_dir_all(local.join("moved")).unwrap();
    fs::rename(local.join("up.txt"), local.join("moved/up.txt")).unwrap();
    let r = engine.full_scan();
    assert!(r.errors.is_empty() && r.aborted.is_none(), "{r:?}");
    assert_eq!(fs::metadata(remote.join("moved/up.txt")).unwrap().ino(), ino);
    assert!(!remote.join("up.txt").exists());
    let ino = fs::metadata(local.join("sub/down.txt")).unwrap().ino();
    fs::rename(remote.join("sub"), remote.join("renamed")).unwrap();
    let r = engine.full_scan();
    assert!(r.errors.is_empty() && r.aborted.is_none(), "{r:?}");
    assert_eq!(fs::metadata(local.join("renamed/down.txt")).unwrap().ino(), ino);
    assert!(!local.join("sub").exists());

    // A folder emptied by a delete stays on both sides; one the user then deletes goes in the cloud too
    // (`operations/rmdir`), and a new empty folder is made there (`operations/mkdir`).
    fs::create_dir_all(local.join("gone/deep")).unwrap();
    fs::write(local.join("gone/deep/x.txt"), "x").unwrap();
    fs::write(local.join("gone/stay.txt"), "stay").unwrap();
    fs::create_dir_all(local.join("empty/nested")).unwrap();
    let r = engine.full_scan();
    assert!(r.errors.is_empty(), "{r:?}");
    assert!(remote.join("empty/nested").is_dir());
    fs::remove_file(local.join("gone/deep/x.txt")).unwrap();
    let r = engine.full_scan();
    assert!(r.errors.is_empty() && r.aborted.is_none(), "{r:?}");
    assert!(
        remote.join("gone/deep").is_dir(),
        "the emptied folder stays in the cloud"
    );
    fs::remove_dir(local.join("gone/deep")).unwrap();
    let r = engine.full_scan();
    assert!(r.errors.is_empty() && r.aborted.is_none(), "{r:?}");
    assert!(!remote.join("gone/deep").exists());
    assert!(remote.join("gone/stay.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

/// Many new files in a folder the cloud does not have yet: one listing says "not found", and the uploads must still
/// create the folder (it was "directory not found" on OneDrive, 84 times).
#[test]
fn many_new_files_in_a_new_cloud_folder_upload_through_rclone() {
    if !available() {
        eprintln!("skipped: rclone not found");
        return;
    }
    let base = std::env::temp_dir().join(format!("fastsync-rc-new-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (local, remote) = (base.join("local"), base.join("remote"));
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&remote).unwrap();
    fs::write(base.join("rclone.conf"), "").unwrap();
    let rc = Arc::new(Rclone::start(&base.join("rclone.conf")).expect("rclone rcd starts"));
    let mut engine = Engine::new(
        local.clone(),
        RcloneRemote::new(rc, remote.to_string_lossy().to_string(), vec![], false),
        Db::memory().unwrap(),
    );
    fs::create_dir_all(local.join("tmp")).unwrap();
    let paths: Vec<String> = (0..20).map(|i| format!("tmp/Untitled Document ({i} copy)")).collect();
    for p in &paths {
        fs::write(local.join(p), "").unwrap();
    }
    let r = engine.sync_paths(&paths);
    assert!(r.errors.is_empty() && r.transferred == 20, "{r:?}");
    assert_eq!(fs::read_dir(remote.join("tmp")).unwrap().count(), 20);
    let _ = fs::remove_dir_all(&base);
}

/// A folder renamed here is one `sync/move` of the folder in the cloud (the same folder there, not new files), and a
/// local copy of a synced file reaches the cloud with the right bytes and a clean second pass.
#[test]
fn a_renamed_folder_and_a_local_copy_go_through_rclone() {
    if !available() {
        eprintln!("skipped: rclone not found");
        return;
    }
    use std::os::unix::fs::MetadataExt;
    let base = std::env::temp_dir().join(format!("fastsync-rc-dir-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (local, remote) = (base.join("local"), base.join("remote"));
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&remote).unwrap();
    fs::write(base.join("rclone.conf"), "").unwrap();
    let rc = Arc::new(Rclone::start(&base.join("rclone.conf")).expect("rclone rcd starts"));
    let mut engine = Engine::new(
        local.clone(),
        RcloneRemote::new(rc, remote.to_string_lossy().to_string(), vec![], false),
        Db::memory().unwrap(),
    );
    for (p, text) in [
        ("Teste/a.txt", "aa"),
        ("Teste/deep/b.txt", "bbb"),
        ("Teste/deep/er/c.txt", "cccc"),
    ] {
        fs::create_dir_all(local.join(p).parent().unwrap()).unwrap();
        fs::write(local.join(p), text).unwrap();
    }
    let r = engine.full_scan();
    assert!(r.errors.is_empty(), "{r:?}");
    let ino = fs::metadata(remote.join("Teste")).unwrap().ino();

    fs::rename(local.join("Teste"), local.join("Teste with apps")).unwrap();
    let r = engine.full_scan();
    assert!(r.errors.is_empty() && r.aborted.is_none(), "{r:?}");
    assert_eq!(r.transferred, 3);
    assert!(!remote.join("Teste").exists());
    assert_eq!(
        fs::metadata(remote.join("Teste with apps")).unwrap().ino(),
        ino,
        "the folder itself was renamed"
    );
    assert_eq!(
        fs::read_to_string(remote.join("Teste with apps/deep/er/c.txt")).unwrap(),
        "cccc"
    );
    assert_eq!(engine.full_scan().transferred, 0);

    // A copy of a synced file, big enough to be looked at: the same bytes in the cloud, nothing left to do.
    let big = "y".repeat((1 << 20) + 5);
    fs::write(local.join("big.bin"), &big).unwrap();
    assert!(engine.full_scan().errors.is_empty());
    fs::copy(local.join("big.bin"), local.join("Teste with apps/copy.bin")).unwrap();
    let r = engine.full_scan();
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(
        fs::read_to_string(remote.join("Teste with apps/copy.bin")).unwrap(),
        big
    );
    assert_eq!(engine.full_scan().transferred, 0);
    let _ = fs::remove_dir_all(&base);
}

/// A copied folder (big and small files) reaches the cloud with the right bytes, whether through one `sync/copy` or,
/// on a doubt, file by file, and the second pass has nothing to do.
#[test]
fn a_copied_folder_goes_through_rclone() {
    if !available() {
        eprintln!("skipped: rclone not found");
        return;
    }
    let base = std::env::temp_dir().join(format!("fastsync-rc-dircopy-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (local, remote) = (base.join("local"), base.join("remote"));
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&remote).unwrap();
    fs::write(base.join("rclone.conf"), "").unwrap();
    let rc = Arc::new(Rclone::start(&base.join("rclone.conf")).expect("rclone rcd starts"));
    let mut engine = Engine::new(
        local.clone(),
        RcloneRemote::new(rc, remote.to_string_lossy().to_string(), vec![], false),
        Db::memory().unwrap(),
    );
    let big = |c: &str| c.repeat((1 << 20) + 5);
    for (p, text) in [
        ("Casa/one.bin", big("1")),
        ("Casa/deep/two.bin", big("2")),
        ("Casa/note.txt", "small".into()),
    ] {
        fs::create_dir_all(local.join(p).parent().unwrap()).unwrap();
        fs::write(local.join(p), text).unwrap();
    }
    assert!(engine.full_scan().errors.is_empty());
    for p in ["one.bin", "deep/two.bin", "note.txt"] {
        let to = local.join("Casa (copy)").join(p);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(local.join("Casa").join(p), to).unwrap();
    }
    let r = engine.full_scan();
    assert!(r.errors.is_empty(), "{r:?}");
    assert_eq!(
        fs::read_to_string(remote.join("Casa (copy)/note.txt")).unwrap(),
        "small"
    );
    assert_eq!(
        fs::read_to_string(remote.join("Casa (copy)/deep/two.bin")).unwrap(),
        big("2")
    );
    assert_eq!(engine.full_scan().transferred, 0);
    let _ = fs::remove_dir_all(&base);
}

/// The listing split per top-level folder (parallel, with a count) is the same list as one recursive call: root
/// files, nested folders and the excluded vault included, and it counts every top-level folder.
#[test]
fn an_include_filter_lists_only_the_ticked_trees_and_still_walks_their_parents() {
    if !available() {
        eprintln!("skipped: rclone not found");
        return;
    }
    let base = std::env::temp_dir().join(format!("fastsync-rc-include-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let remote = base.join("remote");
    for f in [
        "Photos/2024/x/a.jpg",
        "Photos/2023/old.jpg",
        "Photos/readme.txt",
        "Work/w.txt",
        "top.txt",
        "rules.fastsyncignore",
        "Personal Vault/s.txt",
    ] {
        fs::create_dir_all(remote.join(f).parent().unwrap()).unwrap();
        fs::write(remote.join(f), "x").unwrap();
    }
    fs::write(base.join("rclone.conf"), "").unwrap();
    let rc = Rclone::start(&base.join("rclone.conf")).expect("rclone rcd starts");
    let fs_name = remote.to_string_lossy().to_string();
    let files = |rules: &[String]| -> Vec<String> {
        let mut v: Vec<String> = rc
            .list(&fs_name, "", rules, true)
            .unwrap()
            .into_iter()
            .filter(|i| !i.is_dir)
            .map(|i| i.path)
            .collect();
        v.sort();
        v
    };
    let only = ["Photos/2024".to_string(), "Work".to_string()];
    let rules = scope_rules("onedrive", &[], Some(&only));
    assert_eq!(
        files(&rules),
        ["Photos/2024/x/a.jpg", "Work/w.txt", "rules.fastsyncignore"],
        "{rules:?}"
    );
    // A ticked name with a glob character, or nothing ticked: no include filter, the engine skips by itself.
    let odd = ["a[1]".to_string()];
    assert_eq!(files(&scope_rules("dropbox", &[], Some(&odd))).len(), 7);
    assert_eq!(files(&scope_rules("dropbox", &[], Some(&[]))).len(), 7);
    // Exclude mode is what it was.
    let off = ["Photos".to_string()];
    assert_eq!(
        files(&scope_rules("dropbox", &off, None)),
        ["Personal Vault/s.txt", "Work/w.txt", "rules.fastsyncignore", "top.txt"]
    );
    drop(rc);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn a_listing_split_by_folder_equals_the_recursive_one() {
    if !available() {
        eprintln!("skipped: rclone not found");
        return;
    }
    use fastsync_core::engine::Remote;
    use std::sync::Mutex;
    let base = std::env::temp_dir().join(format!("fastsync-rc-split-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let remote = base.join("remote");
    fs::create_dir_all(&remote).unwrap();
    fs::write(base.join("rclone.conf"), "").unwrap();
    for (dir, files) in [
        ("a", 3),
        ("b/deep/er", 2),
        ("c", 0),
        // Deeper than the split levels: the last folders go in one recursive call each.
        ("d/e/f/g/h", 2),
        ("Personal Vault", 1),
    ] {
        fs::create_dir_all(remote.join(dir)).unwrap();
        for i in 0..files {
            fs::write(remote.join(dir).join(format!("f{i}.txt")), "x").unwrap();
        }
    }
    fs::write(remote.join("root.txt"), "r").unwrap();
    let rc = Arc::new(Rclone::start(&base.join("rclone.conf")).expect("rclone rcd starts"));
    let r = RcloneRemote::new(
        rc,
        remote.to_string_lossy().to_string(),
        fastsync_core::rclone::exclusions("onedrive"),
        false,
    );
    let seen = Mutex::new(Vec::new());
    let mut split = r
        .list_progress(&|d, t| seen.lock().unwrap().push((d, t)), &|| false)
        .unwrap();
    let mut whole = r.list().unwrap();
    split.sort_by(|a, b| a.path.cmp(&b.path));
    whole.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(split, whole);
    assert!(split.iter().any(|i| i.path == "b/deep/er/f1.txt") && split.iter().all(|i| !i.path.contains("Vault")));
    let seen = seen.into_inner().unwrap();
    assert_eq!(seen.first(), Some(&(0, 1)), "{seen:?}");
    // The total grows as folders are found, and the end meets it: root, a, b, c, d, b/deep, d/e (one level per call)
    // plus b/deep/er and d/e/f (depth 3: one recursive call each; the vault is filtered out).
    assert_eq!(seen.last(), Some(&(9, 9)), "{seen:?}");
    assert!(split.iter().any(|i| i.path == "d/e/f/g/h/f1.txt"));
    let _ = fs::remove_dir_all(&base);
}

/// A Drive login made before shortcuts were skipped gets the setting added, with its token and client kept; a login
/// that has it, or is not Drive, is left alone. No network: the token is a made-up one and nothing is listed.
#[test]
fn an_old_drive_login_gets_skip_shortcuts_and_keeps_the_rest() {
    if !available() {
        eprintln!("skipped: rclone not found");
        return;
    }
    let base = std::env::temp_dir().join(format!("fastsync-rc-sc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let token = r#"{"access_token":"a","token_type":"Bearer","refresh_token":"r","expiry":"2099-01-01T00:00:00Z"}"#;
    fs::write(
        base.join("rclone.conf"),
        format!("[old]\ntype = drive\nclient_id = cid\nskip_gdocs = true\ntoken = {token}\n\n[plain]\ntype = local\n"),
    )
    .unwrap();
    let rc = Rclone::start(&base.join("rclone.conf")).expect("rclone rcd starts");
    rc.skip_shortcuts("old").unwrap();
    let cfg = rc.config_get("old").unwrap();
    assert_eq!(cfg["skip_shortcuts"], "true");
    assert_eq!(cfg["skip_gdocs"], "true");
    assert_eq!(cfg["client_id"], "cid");
    assert_eq!(cfg["token"].as_str().unwrap(), token);
    // Again: nothing to do. And a remote that is not Drive is not touched.
    rc.skip_shortcuts("old").unwrap();
    rc.skip_shortcuts("plain").unwrap();
    assert!(rc.config_get("plain").unwrap().get("skip_shortcuts").is_none());
    let _ = fs::remove_dir_all(&base);
}

/// "Browse cloud": the rc answers it relies on. Also skipped without FUSE.
#[test]
fn mount_uploads_and_unmount() {
    if !available() || !std::path::Path::new("/dev/fuse").exists() {
        eprintln!("skipped: rclone or FUSE not found");
        return;
    }
    let base = std::env::temp_dir().join(format!("fastsync-mount-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (cloud, dir) = (base.join("cloud"), base.join("My (cloud)"));
    // Before the mount: it keeps its folder listing, so a folder made later is not seen.
    fs::create_dir_all(cloud.join("locked")).unwrap();
    fs::create_dir_all(&dir).unwrap();
    // A named remote that wraps nothing, like the real providers': mounts are matched to accounts by its name.
    fs::write(base.join("rclone.conf"), "[a1]\ntype = local\n").unwrap();
    let rc = Rclone::start(&base.join("rclone.conf")).expect("rclone rcd starts");
    let fs_name = format!("a1:{}", cloud.to_string_lossy());
    if let Err(e) = rc.mount(&fs_name, &dir, false, true) {
        eprintln!("skipped: cannot mount here ({e})");
        return;
    }
    let mounts = rc.list_mounts().unwrap();
    assert_eq!(mounts.len(), 1);
    assert_eq!(mounts[0].1, dir.to_string_lossy());
    assert!(accounts::owns_fs("a1", &mounts[0].0), "{}", mounts[0].0);
    let info = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let ours = [Account {
        id: "a1".into(),
        ..Account::default()
    }];
    assert!(accounts::is_our_mount(&info, &dir, &ours), "{info}");
    // What the card's "Mounted" reads, against the kernel's own escaping.
    // `contains`: an earlier run that failed may have left its own mount behind.
    assert!(accounts::mounted_at(&info, "a1").contains(&dir), "{info}");
    fs::write(dir.join("new.txt"), "new").unwrap();
    // rclone holds the upload back for some seconds: it must show as pending until the file is in the cloud.
    // FUSE hands the closed file over a moment after `write` returns, so it is not queued at once.
    let queued = (0..50).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        rc.pending_uploads(&mounts[0].0).unwrap() == 1
    });
    assert!(queued, "the upload never showed as pending");
    // Remove account's rule, against rclone's real cache layout: an unsent file keeps the account's cache folder.
    let kept = accounts::drop_vfs_cache(&rc.cache_dir().unwrap(), "a1").expect_err("kept while unsent");
    assert!(
        kept.iter()
            .any(|d| d.join(cloud.strip_prefix("/").unwrap()).join("new.txt").exists()),
        "{kept:?}"
    );
    for _ in 0..300 {
        if rc.pending_uploads(&mounts[0].0).unwrap() == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(fs::read_to_string(cloud.join("new.txt")).unwrap(), "new");
    // An upload that cannot work stays queued and counts its attempts, which is what the card warns about.
    use std::os::unix::fs::PermissionsExt;
    let locked = cloud.join("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    // Root writes through the permissions, so there is nothing to fail there.
    if fs::write(locked.join("probe"), "x").is_err() {
        fs::write(dir.join("locked/stuck.txt"), "x").unwrap();
        type Check<'a> = &'a dyn Fn(&[(String, u64)]) -> bool;
        let wait_for = |done: Check| {
            (0..600).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                done(&rc.upload_queue(&mounts[0].0).unwrap())
            })
        };
        // Not yet tried: a healthy waiting file must not look failed.
        assert!(wait_for(&|q| q == [("locked/stuck.txt".to_owned(), 0)]), "never queued");
        assert!(
            wait_for(&|q| q.iter().any(|f| f.1 >= 2)),
            "the attempts never counted up"
        );
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(wait_for(&|q| q.is_empty()), "never retried successfully");
    }
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    rc.unmount(&mounts[0].1).unwrap();
    assert!(rc.list_mounts().unwrap().is_empty());
    rc.mount(&fs_name, &dir, true, false).unwrap();
    assert!(
        fs::write(dir.join("no.txt"), "x").is_err(),
        "a read-only mount refuses writes"
    );
    rc.unmount(&dir.to_string_lossy()).unwrap();
    rc.shutdown();
    let _ = fs::remove_dir_all(&base);
}
