//! What Kotlin calls. Every function blocks: call it off the main thread.
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, OnceLock, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use fastsync_core::{
    accounts::{self, Account},
    db,
    engine::{self, Phase},
    rclone::Rclone,
    runner::{self, Decision, Status},
    settings,
};

uniffi::setup_scaffolding!();

/// The rclone remote holding the Dropbox login; `accounts::new_id` only makes `a` + hex.
const LOGIN: &str = "login";
/// Where folder pairs may live: the phone's own shared storage.
const SHARED: &str = "/storage/emulated/0";

#[derive(Debug, uniffi::Error)]
#[uniffi(flat_error)]
pub enum Failure {
    Message(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Message(m) = self;
        f.write_str(m)
    }
}

impl From<String> for Failure {
    fn from(m: String) -> Self {
        Self::Message(m)
    }
}

#[derive(uniffi::Record)]
pub struct Pair {
    pub id: String,
    pub local: String,
    pub cloud: String,
    /// A stop of the delete guard still waiting for an answer.
    pub held: Option<Stop>,
    /// The last finished run: epoch seconds and how many files failed.
    pub last_run: Option<LastRun>,
}

#[derive(uniffi::Record)]
pub struct Stop {
    pub deletes: u64,
    pub known: u64,
    pub paths: Vec<String>,
}

#[derive(uniffi::Record)]
pub struct LastRun {
    pub time: i64,
    pub errors: u64,
}

#[derive(uniffi::Record)]
pub struct LogLine {
    pub time: i64,
    pub kind: String,
    pub path: String,
    pub message: String,
}

/// Where the run under way is. All zero and empty when nothing is known yet.
#[derive(uniffi::Record)]
pub struct Progress {
    /// `cloud`, `local`, `compare` or `transfer`.
    pub phase: String,
    pub done: u64,
    pub total: u64,
    pub path: String,
}

#[derive(uniffi::Enum)]
pub enum SyncResult {
    Done,
    Cancelled,
    Stopped,
    Failed { message: String },
}

static RCLONE: OnceLock<Arc<Rclone>> = OnceLock::new();
static CANCEL: LazyLock<Arc<AtomicBool>> = LazyLock::new(Default::default);
static PROGRESS: LazyLock<Arc<Mutex<engine::Progress>>> = LazyLock::new(Default::default);

/// One change of the pairs or their files at a time. `progress` and `cancel_sync` stay outside it.
static BUSY: Mutex<()> = Mutex::new(());

/// `None` instead of waiting: a screen action queued behind a background run would spin for minutes, and its Cancel
/// would stop the other run.
fn try_busy() -> Option<MutexGuard<'static, ()>> {
    match BUSY.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

fn busy() -> Result<MutexGuard<'static, ()>, Failure> {
    try_busy().ok_or_else(|| Failure::Message("a background sync is running, try again when it ends".into()))
}

fn rclone() -> Result<&'static Arc<Rclone>, Failure> {
    RCLONE.get().ok_or_else(|| Failure::Message("not started".into()))
}

/// Starts rclone. The caller has already set `FASTSYNC_RCLONE`, `HOME`, `TMPDIR` and the XDG folders.
#[uniffi::export]
pub fn init(files_dir: String) -> Result<(), Failure> {
    settings::set_data_dir(PathBuf::from(files_dir));
    // The screen and the background worker may both be first: never two rclones on one config.
    static STARTING: Mutex<()> = Mutex::new(());
    let _starting = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    if RCLONE.get().is_none() {
        let config = accounts::rclone_config().ok_or_else(|| "no data folder".to_string())?;
        let rc = Rclone::start(&config)?;
        let _ = RCLONE.set(Arc::new(rc));
    }
    Ok(())
}

#[uniffi::export]
pub fn logged_in() -> Result<bool, Failure> {
    // rclone writes the token only when the login finishes.
    Ok(rclone()?.config_get(LOGIN)?["token"].as_str().is_some())
}

/// Returns when the user has finished in the browser; `login_url` gives the page to open meanwhile.
#[uniffi::export]
pub fn login() -> Result<(), Failure> {
    let rc = rclone()?;
    rc.login(LOGIN, "dropbox", None, None)
        .inspect_err(|_| rc.config_delete(LOGIN))?;
    Ok(())
}

/// The sign-in page of the login under way, once rclone's callback server is up.
#[uniffi::export]
pub fn login_url() -> Result<Option<String>, Failure> {
    let v = rclone()?.call("config/oauthstatus", Default::default())?;
    Ok(v["authUrl"].as_str().filter(|u| !u.is_empty()).map(str::to_string))
}

#[uniffi::export]
pub fn cancel_login() -> Result<(), Failure> {
    rclone()?.cancel_login();
    Ok(())
}

/// The cloud folders directly in `path` (`""` = the root).
#[uniffi::export]
pub fn list_dirs(path: String) -> Result<Vec<String>, Failure> {
    Ok(rclone()?.list_dirs(&format!("{LOGIN}:"), &path, &[])?)
}

#[uniffi::export]
pub fn pairs() -> Result<Vec<Pair>, Failure> {
    let rc = rclone()?;
    Ok(accounts::load()
        .into_iter()
        .map(|a| {
            let held = match runner::held_status(&a) {
                Some(Status::Stopped(deletes, known, paths)) => Some(Stop {
                    deletes: deletes as u64,
                    known: known as u64,
                    paths,
                }),
                _ => None,
            };
            let target = rc.config_get(&a.id).ok();
            let cloud = target
                .as_ref()
                .and_then(|c| c["remote"].as_str())
                .and_then(|r| r.strip_prefix(&format!("{LOGIN}:")))
                .unwrap_or_default()
                .to_string();
            // Every run ends with a `scan` row (message: "<transferred> <errors>"), the last it writes.
            // The whole log: a cancelled run writes many rows after the last `scan` one.
            let last_run = read_log(&a.id, db::LOG_ROWS as usize)
                .unwrap_or_default()
                .into_iter()
                .find(|e| e.kind == "scan")
                .map(|e| LastRun {
                    time: e.ts,
                    errors: e.msg.split(' ').nth(1).and_then(|n| n.parse().ok()).unwrap_or(0),
                });
            Pair {
                id: a.id,
                local: a.local,
                cloud,
                held,
                last_run,
            }
        })
        .collect())
}

fn read_log(id: &str, limit: usize) -> Result<Vec<db::LogEntry>, String> {
    let dir = accounts::account_dir(id).ok_or("no data folder")?;
    db::read_log(&dir.join("state.db"), limit).map_err(|e| e.to_string())
}

/// The newest entries of a pair's log, newest first.
#[uniffi::export]
pub fn log(id: String) -> Result<Vec<LogLine>, Failure> {
    Ok(read_log(&id, 500)?
        .into_iter()
        .map(|e| LogLine {
            time: e.ts,
            kind: e.kind,
            path: e.path,
            message: e.msg,
        })
        .collect())
}

/// Forgets a pair. The files stay, on the phone and in the cloud, and so does the login.
#[uniffi::export]
pub fn remove_pair(id: String) -> Result<(), Failure> {
    let _busy = busy()?;
    let rc = rclone()?;
    pair(&id)?;
    let mut all = accounts::load();
    all.retain(|a| a.id != id);
    accounts::save(&all);
    // `save` only prints a failure.
    if pair(&id).is_ok() {
        return Err("the folder pair could not be removed".to_string().into());
    }
    // The alias only, never `LOGIN`.
    rc.config_delete(&id);
    // The DB too: a new pair given this id must not read these rows as deleted files.
    let dir = accounts::account_dir(&id).ok_or_else(|| "no data folder".to_string())?;
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string().into()),
        _ => Ok(()),
    }
}

/// Syncs the cloud folder `cloud_dir` with the phone folder `local`, which must be new or empty.
#[uniffi::export]
pub fn add_pair(cloud_dir: String, local: String) -> Result<(), Failure> {
    let _busy = busy()?;
    let rc = rclone()?;
    let mut all = accounts::load();
    check_local(&local, &all)?;
    if cloud_dir.trim_matches('/').is_empty() {
        return Err("choose a cloud folder, not the whole cloud".to_string().into());
    }
    let id = accounts::new_id(&all);
    rc.create_alias(&id, &format!("{LOGIN}:{}", cloud_dir.trim_matches('/')))?;
    all.push(Account {
        id: id.clone(),
        kind: "dropbox".into(),
        local,
        ..Account::default()
    });
    accounts::save(&all);
    // `save` only prints a failure.
    if !accounts::load().iter().any(|a| a.id == id) {
        rc.config_delete(&id);
        return Err("the folder pair could not be saved".to_string().into());
    }
    Ok(())
}

fn check_local(local: &str, pairs: &[Account]) -> Result<(), String> {
    let path = Path::new(local);
    let inside = path.strip_prefix(SHARED).is_ok_and(|rest| {
        rest.components().next().is_some() && rest.components().all(|c| matches!(c, std::path::Component::Normal(_)))
    });
    if !inside {
        return Err(format!("the folder must be inside {SHARED}"));
    }
    // Lower case: shared storage takes two spellings for one folder.
    let lower = |p: &str| PathBuf::from(p.to_lowercase());
    if pairs
        .iter()
        .any(|a| accounts::overlaps(&lower(&a.local), &lower(local)))
    {
        return Err("another folder pair already uses this folder".into());
    }
    match std::fs::read_dir(path) {
        Ok(mut entries) => match entries.next() {
            None => Ok(()),
            Some(_) => Err("the folder is not empty".into()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{local}: {e}")),
    }
}

fn pair(id: &str) -> Result<Account, Failure> {
    accounts::load()
        .into_iter()
        .find(|a| a.id == id)
        .ok_or_else(|| Failure::Message("no such folder pair".into()))
}

/// One full sync. Kotlin checks "All files access" first: without it files are hidden and would read as deleted.
#[uniffi::export]
pub fn sync(id: String) -> Result<SyncResult, Failure> {
    let _busy = busy()?;
    CANCEL.store(false, Ordering::Relaxed);
    Ok(run(&pair(&id)?, rclone()?))
}

#[derive(uniffi::Record)]
pub struct PairRun {
    pub id: String,
    pub local: String,
    pub result: SyncResult,
    /// Files this run uploaded, downloaded, moved or deleted.
    pub changes: u64,
}

fn changes(log: &[db::LogEntry], since: i64) -> u64 {
    log.iter()
        .filter(|e| e.ts >= since)
        .filter(|e| {
            matches!(
                e.kind.as_str(),
                "up" | "down" | "trash" | "delcloud" | "conflict" | "move" | "movedir"
            )
        })
        .count() as u64
}

/// The background run: every pair that is not waiting for an answer, so each `Stopped` here is a new stop. Empty when
/// another sync or change is under way. Kotlin checks "All files access" first, as for `sync`.
#[uniffi::export]
pub fn sync_all() -> Result<Vec<PairRun>, Failure> {
    let Some(_busy) = try_busy() else { return Ok(Vec::new()) };
    CANCEL.store(false, Ordering::Relaxed);
    let rc = rclone()?;
    let mut done = Vec::new();
    for a in accounts::load() {
        if CANCEL.load(Ordering::Relaxed) {
            break;
        }
        if runner::held_status(&a).is_none() {
            // The log's own clock (epoch seconds).
            let since = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let result = run(&a, rc);
            let log = read_log(&a.id, db::LOG_ROWS as usize).unwrap_or_default();
            done.push(PairRun {
                changes: changes(&log, since),
                id: a.id,
                local: a.local,
                result,
            });
        }
    }
    Ok(done)
}

fn run(acct: &Account, rc: &Arc<Rclone>) -> SyncResult {
    *PROGRESS.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
    match runner::run_once(acct, rc, CANCEL.clone(), PROGRESS.clone()) {
        Status::Idle(_) => SyncResult::Done,
        Status::Paused => SyncResult::Cancelled,
        // `pairs` has the details.
        Status::Stopped(..) => SyncResult::Stopped,
        Status::Error(message) => SyncResult::Failed { message },
        Status::Problems(first, n) => SyncResult::Failed {
            message: format!("{n} problems, first: {first}"),
        },
        Status::Syncing(..) => SyncResult::Failed {
            message: "unfinished".into(),
        },
    }
}

/// Ends the `sync` under way: no new file is started and the transfers under way are stopped.
#[uniffi::export]
pub fn cancel_sync() {
    CANCEL.store(true, Ordering::Relaxed);
    stop_transfers();
}

/// The engine would let the running transfers finish, minutes for a big file. A stopped one is a failed one: a download
/// stays in `.fastsync/tmp` and no row is written. Every transfer's stats group is its pair's id.
fn stop_transfers() {
    let Ok(rc) = rclone() else { return };
    for a in accounts::load() {
        rc.stop_group(&a.id);
    }
}

#[uniffi::export]
pub fn progress() -> Progress {
    // Again: a transfer may have started just as `cancel_sync` ran.
    if CANCEL.load(Ordering::Relaxed) {
        stop_transfers();
    }
    let p = PROGRESS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let phase = match p.phase {
        Phase::ListCloud => "cloud",
        Phase::ScanLocal => "local",
        Phase::Compare => "compare",
        Phase::Transfer => "transfer",
    };
    Progress {
        phase: phase.into(),
        done: p.done as u64,
        total: p.total as u64,
        path: p.path,
    }
}

/// Answers a stopped sync: delete the files (`true`) or restore them. The next `sync` carries it out.
#[uniffi::export]
pub fn resolve(id: String, delete: bool) -> Result<(), Failure> {
    let _busy = busy()?;
    let decision = if delete { Decision::Delete } else { Decision::Restore };
    runner::resolve_held(&pair(&id)?, decision)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_background_run_does_not_wait_for_another() {
        let _other = try_busy().unwrap();
        assert!(sync_all().is_ok_and(|done| done.is_empty()));
        assert!(sync("a1".into()).is_err());
        assert!(resolve("a1".into(), false).is_err());
    }

    #[test]
    fn only_this_runs_file_changes_are_counted() {
        let row = |ts, kind: &str| db::LogEntry {
            ts,
            kind: kind.into(),
            path: "f".into(),
            size: None,
            msg: String::new(),
        };
        let log = [
            row(10, "scan"),
            row(10, "down"),
            row(11, "trash"),
            row(11, "error"),
            row(9, "up"),
        ];
        assert_eq!(changes(&log, 10), 2);
    }

    #[test]
    fn a_pair_folder_stays_inside_shared_storage_and_apart_from_others() {
        let taken = [Account {
            local: format!("{SHARED}/Docs"),
            ..Account::default()
        }];
        for bad in [
            SHARED.to_string(),
            "/data/data/x".into(),
            format!("{SHARED}/../x"),
            format!("{SHARED}/docs/inner"),
            format!("{SHARED}/Docs"),
        ] {
            assert!(check_local(&bad, &taken).is_err(), "{bad}");
        }
        assert!(check_local(&format!("{SHARED}/Other"), &taken).is_ok());
    }
}
