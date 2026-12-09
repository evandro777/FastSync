//! The linked accounts, in `accounts.toml` next to the settings. The OAuth tokens live in rclone's own config file
//! (`rclone.conf`, 0600, ours alone), never in here.
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    files::{create_private_dir, read_or_backup, write_atomic},
    settings::data_dir,
};

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Account {
    /// Also the rclone remote name, and the folder of this account's DB.
    pub id: String,
    /// rclone backend type: dropbox, drive, onedrive, mega...
    pub kind: String,
    /// The local folder.
    pub local: String,
    pub paused: bool,
    /// Folders (relative to the synced folder, `/` separated) the user unchecked: neither side is synced for them.
    pub excluded: Vec<String>,
    /// Include mode: only the folders in `included` sync, and a folder created later, in the cloud or here, does not.
    /// `excluded` is then ignored (and kept, for a switch back).
    pub include_only: bool,
    /// The ticked folders of Include mode (relative to the synced folder, `/` separated).
    pub included: Vec<String>,
    /// One-way: the folder mirrors the cloud, which is never changed (local edits go to the trash). Browse cloud is
    /// then read-only, which is all this means for an online-only account.
    pub download_only: bool,
    /// Never synced: no local folder, only "Browse cloud". Such an account is also saved paused.
    pub online_only: bool,
    /// The cloud folder was mounted and not unmounted by the user: mounted again at the next start.
    pub keep_mounted: bool,
    /// Where "Browse cloud" mounts, when the user chose it (online-only accounts). Empty = `mount_point`'s default.
    pub mount_dir: String,
}

/// The `local` of an online-only account. Nothing can be created under a file, so an older FastSync reading the same
/// `accounts.toml` (it does not know `online_only`) fails with an error instead of syncing the working directory.
pub const NO_FOLDER: &str = "/dev/null/online-only";

impl Account {
    /// Whether there is a local folder to sync. Everything that uses `local` must ask first: an empty path is a prefix
    /// of every path and, joined, means the working directory.
    pub fn has_folder(&self) -> bool {
        !self.online_only && Path::new(&self.local).is_absolute()
    }

    /// What the account's folder choice is, for the engine: `(unchecked folders, ticked folders in Include mode)`. The
    /// unchecked list is ignored while Include mode is on, so a stale one cannot hide folders after a switch.
    pub fn scope(&self) -> (Vec<String>, Option<Vec<String>>) {
        if self.include_only {
            (Vec::new(), Some(self.included.clone()))
        } else {
            (self.excluded.clone(), None)
        }
    }

    /// The text the runner's `excluded` meta key keeps for the folder choice. In Exclude mode it is the plain list, as
    /// before Include existed, so an upgrade does not start a full scan on every account.
    pub fn scope_text(&self) -> String {
        if self.include_only {
            format!("+include\n{}", self.included.join("\n"))
        } else {
            self.excluded.join("\n")
        }
    }
}

/// `(checked, enabled)` of a folder in the folder picker (the desktop's and the phone's). Exclude mode: checked unless
/// it is, or sits in, an unchecked folder, and locked under one. Include mode: checked when it is, or sits in, a
/// ticked folder, and locked under one (a folder is ticked whole; to leave a subfolder out, tick the others instead).
/// A parent of a ticked folder shows unchecked.
pub fn pick_state(include_only: bool, included: &[String], excluded: &[String], path: &str) -> (bool, bool) {
    use crate::engine::{excluded as is_excluded, is_within};
    if include_only {
        let under = included.iter().any(|i| path != i && is_within(path, i));
        (included.iter().any(|i| is_within(path, i)), !under)
    } else {
        let under = path
            .rsplit_once('/')
            .is_some_and(|(parent, _)| is_excluded(parent, excluded));
        (!is_excluded(path, excluded), !under)
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Store {
    accounts: Vec<Account>,
}

/// The providers offered in the Add account dialog: (rclone type, display name).
pub const PROVIDERS: [(&str, &str); 4] = [
    ("dropbox", "Dropbox"),
    ("drive", "Google Drive"),
    ("onedrive", "OneDrive"),
    ("mega", "MEGA"),
];

pub fn provider_name(kind: &str) -> &str {
    PROVIDERS.iter().find(|(k, _)| *k == kind).map_or(kind, |(_, n)| n)
}

/// Where "Browse cloud" mounts an account: the chosen `mount_dir`, else `<home>/<Provider> (cloud)`.
// shortcut: the number of a second account of a kind shifts when the first is removed or gets its own folder;
// nothing is stored at the mount point, so only a bookmark to it would notice.
pub fn mount_point(accounts: &[Account], id: &str, home: &Path) -> Option<PathBuf> {
    let acct = accounts.iter().find(|a| a.id == id)?;
    if Path::new(&acct.mount_dir).is_absolute() {
        return Some(PathBuf::from(&acct.mount_dir));
    }
    // Accounts with their own folder take no number.
    let nth = accounts
        .iter()
        .filter(|a| a.kind == acct.kind && a.mount_dir.is_empty())
        .position(|a| a.id == id)?;
    // A name some account has as its own folder is skipped.
    (1..)
        .map(|n| {
            let number = if n == 1 { String::new() } else { format!(" {n}") };
            home.join(format!("{} (cloud){number}", provider_name(&acct.kind)))
        })
        .filter(|dir| accounts.iter().all(|a| Path::new(&a.mount_dir) != dir))
        .nth(nth)
}

/// The folder the Add dialog fills in for a new account of this kind.
pub fn suggested_mount(accounts: &[Account], kind: &str, home: &Path) -> Option<PathBuf> {
    let mut all = accounts.to_vec();
    all.push(Account {
        kind: kind.into(),
        ..Account::default()
    });
    mount_point(&all, "", home)
}

/// Whether one folder is the other, or inside it. A path that is not absolute (an online-only account's empty folder)
/// overlaps nothing: `Path::starts_with("")` is true for every path.
pub fn overlaps(a: &Path, b: &Path) -> bool {
    a.is_absolute() && b.is_absolute() && (a.starts_with(b) || b.starts_with(a))
}

/// Whether an rclone fs name (`id:`, or `id{hash}:` when options override the config) is this account's.
pub fn owns_fs(id: &str, fs: &str) -> bool {
    fs.split([':', '{']).next() == Some(id)
}

/// Deletes what rclone cached of the account's mounts (the contents of opened files) below its cache folder. `Err`,
/// and nothing deleted, when a file may not have reached the cloud: the folders named then hold the only copy.
pub fn drop_vfs_cache(cache: &Path, id: &str) -> Result<(), Vec<PathBuf>> {
    // rclone marks such a file `"Dirty": true`. Anything unreadable counts as one.
    fn unsent(path: &Path) -> bool {
        if path.is_dir() {
            return std::fs::read_dir(path).map_or(true, |mut d| d.any(|e| e.map_or(true, |e| unsent(&e.path()))));
        }
        let meta: Option<serde_json::Value> = std::fs::read(path).ok().and_then(|t| serde_json::from_slice(&t).ok());
        meta.and_then(|m| m["Dirty"].as_bool()) != Some(false)
    }
    let ours = |sub: &str| -> std::io::Result<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(cache.join(sub)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            r => r?,
        };
        let mut found = Vec::new();
        for e in entries {
            let e = e?;
            if e.file_name().to_str().is_some_and(|n| owns_fs(id, n)) {
                found.push(e.path());
            }
        }
        Ok(found)
    };
    let (Ok(meta), Ok(files)) = (ours("vfsMeta"), ours("vfs")) else {
        return Err(vec![cache.join("vfs")]);
    };
    if meta.iter().any(|p| unsent(p)) {
        return Err(files);
    }
    for dir in files.iter().chain(&meta) {
        if let Err(e) = std::fs::remove_dir_all(dir) {
            eprintln!("cannot remove the cache {}: {e}", dir.display());
        }
    }
    Ok(())
}

/// Where `/proc/self/mountinfo` shows the account's cloud mounted, wherever that is (the folder's number can shift).
pub fn mounted_at(mountinfo: &str, id: &str) -> Vec<PathBuf> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let (left, right) = line.split_once(" - ")?;
            let mut right = right.split(' ');
            let ours = right.next() == Some("fuse.rclone") && right.next().is_some_and(|fs| owns_fs(id, fs));
            let dir = left.split(' ').nth(4).filter(|_| ours)?;
            // The kernel's octal escapes; the backslash last, or it would make new ones.
            let dir = dir.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n");
            Some(PathBuf::from(dir.replace("\\134", "\\")))
        })
        .collect()
}

/// Whether `/proc/self/mountinfo` shows an rclone mount of one of our accounts at `dir`.
pub fn is_our_mount(mountinfo: &str, dir: &Path, accounts: &[Account]) -> bool {
    accounts
        .iter()
        .any(|a| mounted_at(mountinfo, &a.id).iter().any(|d| d == dir))
}

pub fn load() -> Vec<Account> {
    let Some(dir) = data_dir() else { return Vec::new() };
    read_or_backup(&dir.join("accounts.toml"), |t| {
        toml::from_str::<Store>(t).map_err(|e| e.to_string())
    })
    .0
    .accounts
}

pub fn save(accounts: &[Account]) {
    let Some(dir) = data_dir() else { return };
    // Never write an empty file over the account list because serialising failed.
    let Ok(text) = toml::to_string_pretty(&Store {
        accounts: accounts.to_vec(),
    }) else {
        eprintln!("cannot save accounts: serialisation failed");
        return;
    };
    if let Err(e) = create_private_dir(&dir).and_then(|()| write_atomic(&dir.join("accounts.toml"), text)) {
        eprintln!("cannot save accounts: {e}");
    }
}

pub fn rclone_config() -> Option<PathBuf> {
    data_dir().map(|d| d.join("rclone.conf"))
}

pub fn account_dir(id: &str) -> Option<PathBuf> {
    data_dir().map(|d| d.join("accounts").join(id))
}

/// A fresh id (`a` + 8 random hex digits) that no account in `taken` has. Letters and digits only: it is an rclone
/// remote name and a folder name, and a repeat would share another account's login and database.
pub fn new_id(taken: &[Account]) -> String {
    loop {
        let id = format!("a{}", &crate::rclone::random_hex()[..8]);
        if !taken.iter().any(|a| a.id == id) {
            return id;
        }
    }
}

/// `~/Name` for a new account's default local folder.
pub fn default_local(kind: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    format!("{home}/{}", provider_name(kind).replace(' ', ""))
}

/// The account whose local folder holds `path`, and the path's place inside the cloud (the same, below the root).
/// None for a path outside every account, the folder itself, `.fastsync` (our trash/tmp) or an unchecked folder.
/// Compares path components, so `/h/Drop` does not hold `/h/Dropbox2/x`.
pub fn locate<'a>(accounts: &'a [Account], path: &Path) -> Option<(&'a Account, String)> {
    accounts.iter().filter(|a| a.has_folder()).find_map(|a| {
        let rel = path.strip_prefix(&a.local).ok()?;
        let rel = rel.to_str()?;
        let hidden = rel == ".fastsync" || rel.starts_with(".fastsync/");
        let (except, only) = a.scope();
        let scope = crate::engine::Scope {
            except: &except,
            only: only.as_deref(),
        };
        // A folder that only holds a ticked one (Include mode) is a real folder of the cloud: it has a link, its files not.
        let out = if Path::new(&a.local).join(rel).is_dir() {
            scope.skips_dir(rel)
        } else {
            scope.skips(rel)
        };
        if rel.is_empty() || hidden || out || rel.split('/').any(|c| c == "..") {
            return None;
        }
        Some((a, rel.to_owned()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_under_an_unchecked_one_cannot_be_ticked_alone() {
        let list = vec!["Photos".to_string()];
        let state = |p: &str| pick_state(false, &[], &list, p);
        assert_eq!(state("Photos"), (false, true));
        assert_eq!(state("Photos/2020"), (false, false));
        assert_eq!(state("Photos/2020/x"), (false, false));
        assert_eq!(state("Docs/Photos"), (true, true));
    }

    #[test]
    fn the_mount_cache_of_a_removed_account_stays_only_while_a_file_is_unsent() {
        let cache = std::env::temp_dir().join(format!("fastsync-vfs-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cache);
        let put = |rel: &str, text: &str| {
            let p = cache.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        put("vfs/a1{x}/sub/f", "data");
        put("vfsMeta/a1{x}/sub/f", r#"{"Dirty": true}"#);
        put("vfs/a12/f", "other account");
        assert_eq!(drop_vfs_cache(&cache, "a1"), Err(vec![cache.join("vfs/a1{x}")]));
        assert!(cache.join("vfs/a1{x}/sub/f").exists());
        put("vfsMeta/a1{x}/sub/f", "half writ");
        assert!(drop_vfs_cache(&cache, "a1").is_err());
        put("vfsMeta/a1{x}/sub/f", r#"{"Dirty": false}"#);
        assert_eq!(drop_vfs_cache(&cache, "a1"), Ok(()));
        assert!(!cache.join("vfs/a1{x}").exists() && !cache.join("vfsMeta/a1{x}").exists());
        assert!(cache.join("vfs/a12/f").exists());
        std::fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn locate_finds_the_account_and_the_cloud_path() {
        let acct = |id: &str, local: &str, excluded: &[&str]| Account {
            id: id.into(),
            local: local.into(),
            excluded: excluded.iter().map(|s| s.to_string()).collect(),
            ..Account::default()
        };
        let all = [acct("a", "/h/Drop", &[]), acct("b", "/h/Dropbox2", &["Skip"])];
        let find = |p: &str| locate(&all, Path::new(p)).map(|(a, r)| (a.id.clone(), r));
        assert_eq!(find("/h/Drop/x/y.txt"), Some(("a".into(), "x/y.txt".into())));
        assert_eq!(find("/h/Dropbox2/y.txt"), Some(("b".into(), "y.txt".into())));
        assert_eq!(find("/h/Dropbox2/Skip/y.txt"), None);
        assert_eq!(
            find("/h/Dropbox2/Skipper/y.txt").map(|x| x.1),
            Some("Skipper/y.txt".into())
        );
        assert_eq!(find("/h/Drop/.fastsync/trash/y"), None);
        assert_eq!(find("/h/Drop"), None);
        assert_eq!(find("/h/Drop/../etc/passwd"), None);
        assert_eq!(find("/h/Other/y"), None);
    }

    #[test]
    fn a_new_id_is_a_letter_and_hex_and_never_one_in_use() {
        let id = new_id(&[]);
        assert!(id.len() == 9 && id.starts_with('a') && id[1..].bytes().all(|b| b.is_ascii_hexdigit()));
        let taken = [Account {
            id: id.clone(),
            ..Account::default()
        }];
        assert_ne!(new_id(&taken), id);
    }

    #[test]
    fn the_include_options_default_to_off_and_the_unchecked_list_is_ignored_while_on() {
        let s: Store = toml::from_str("[[accounts]]\nid = \"a1\"\nexcluded = [\"x\"]").unwrap();
        let a = &s.accounts[0];
        assert!(!a.include_only && a.included.is_empty());
        assert_eq!(a.scope(), (vec!["x".to_string()], None));
        assert_eq!(
            a.scope_text(),
            "x",
            "the key of an Exclude account is what it always was"
        );
        let s: Store = toml::from_str(
            "[[accounts]]\nid = \"a1\"\nexcluded = [\"x\"]\ninclude_only = true\nincluded = [\"a\", \"b/c\"]",
        )
        .unwrap();
        let a = &s.accounts[0];
        assert_eq!(a.scope(), (vec![], Some(vec!["a".to_string(), "b/c".to_string()])));
        assert_eq!(a.scope_text(), "+include\na\nb/c");
    }

    #[test]
    fn old_and_partial_files_load() {
        let s: Store = toml::from_str("[[accounts]]\nid = \"a1\"\nkind = \"drive\"").unwrap();
        assert_eq!(s.accounts[0].kind, "drive");
        assert!(!s.accounts[0].paused);
        assert!(s.accounts[0].excluded.is_empty());
        let s: Store = toml::from_str("[[accounts]]\nid = \"a1\"\nexcluded = [\"Photos\", \"a/b\"]").unwrap();
        assert_eq!(s.accounts[0].excluded, ["Photos", "a/b"]);
        assert!(!s.accounts[0].download_only);
        let s: Store = toml::from_str("[[accounts]]\nid = \"a1\"\ndownload_only = true").unwrap();
        assert!(s.accounts[0].download_only);
        assert!(!s.accounts[0].online_only);
        let s: Store = toml::from_str("[[accounts]]\nid = \"a1\"\nonline_only = true").unwrap();
        assert!(s.accounts[0].online_only);
        assert!(!s.accounts[0].keep_mounted);
        assert!(s.accounts[0].mount_dir.is_empty());
        let s: Store = toml::from_str("[[accounts]]\nid = \"a1\"\nkeep_mounted = true").unwrap();
        assert!(s.accounts[0].keep_mounted);
    }

    #[test]
    fn mount_points_and_their_overlaps() {
        let acct = |id: &str, kind: &str| Account {
            id: id.into(),
            kind: kind.into(),
            ..Account::default()
        };
        let list = [acct("a1", "dropbox"), acct("a2", "drive"), acct("a3", "dropbox")];
        let at = |id| mount_point(&list, id, Path::new("/h")).unwrap();
        assert_eq!(at("a1"), Path::new("/h/Dropbox (cloud)"));
        assert_eq!(at("a2"), Path::new("/h/Google Drive (cloud)"));
        assert_eq!(at("a3"), Path::new("/h/Dropbox (cloud) 2"));
        assert!(mount_point(&list, "zz", Path::new("/h")).is_none());
        let mut own = list.clone();
        own[0].mount_dir = "/h/Cloud".into();
        let at_own = |id| mount_point(&own, id, Path::new("/h")).unwrap();
        assert_eq!(at_own("a1"), Path::new("/h/Cloud"));
        assert_eq!(at_own("a3"), Path::new("/h/Dropbox (cloud)"));
        // A kept suggestion is nobody else's automatic folder.
        own[0].mount_dir = "/h/Dropbox (cloud)".into();
        assert_eq!(
            mount_point(&own, "a3", Path::new("/h")).unwrap(),
            Path::new("/h/Dropbox (cloud) 2")
        );
        let suggest = |kind| suggested_mount(&list, kind, Path::new("/h")).unwrap();
        assert_eq!(suggest("dropbox"), Path::new("/h/Dropbox (cloud) 3"));
        assert_eq!(suggest("mega"), Path::new("/h/MEGA (cloud)"));
        let dir = at("a1");
        assert!(overlaps(&dir, Path::new("/h")));
        assert!(overlaps(&dir, Path::new("/h/Dropbox (cloud)/sub")));
        assert!(!overlaps(&dir, Path::new("/h/Dropbox")));
        assert!(!overlaps(&dir, Path::new("/h/Drop")));
    }

    #[test]
    fn an_account_without_a_folder_holds_no_path() {
        let online = Account {
            id: "a1".into(),
            online_only: true,
            ..Account::default()
        };
        assert!(!online.has_folder());
        // Also with a folder left in the file, and for a relative one.
        assert!(
            !Account {
                local: "/h/x".into(),
                ..online.clone()
            }
            .has_folder()
        );
        assert!(
            !Account {
                local: "x".into(),
                ..Account::default()
            }
            .has_folder()
        );
        assert!(locate(&[online], Path::new("/h/file")).is_none());
        assert!(!overlaps(Path::new("/h/x"), Path::new("")));
        assert!(!overlaps(Path::new(""), Path::new("/h/x")));
    }

    #[test]
    fn mounts_are_told_apart_by_the_account_id() {
        assert!(owns_fs("a1", "a1:"));
        assert!(owns_fs("a1", "a1{xY9}:"));
        assert!(!owns_fs("a1", "a12:"));
        let info = "36 35 0:50 / /h/Dropbox\\040(cloud) rw shared:1 - fuse.rclone a1: rw\n\
                    37 35 0:51 / /h/Other rw - fuse.sshfs a1: rw";
        let list = [Account {
            id: "a1".into(),
            ..Account::default()
        }];
        assert_eq!(mounted_at(info, "a1"), [Path::new("/h/Dropbox (cloud)")]);
        assert!(mounted_at(info, "a2").is_empty());
        assert!(is_our_mount(info, Path::new("/h/Dropbox (cloud)"), &list));
        assert!(!is_our_mount(info, Path::new("/h/Other"), &list));
        assert!(!is_our_mount(info, Path::new("/h/Dropbox (cloud)"), &[]));
    }

    #[test]
    fn provider_names() {
        assert_eq!(provider_name("drive"), "Google Drive");
        assert_eq!(provider_name("sftp"), "sftp");
    }
}
