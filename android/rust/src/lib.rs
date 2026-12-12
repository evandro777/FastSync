//! What Kotlin calls. Every function blocks: call it off the main thread.
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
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
    settings::{self, Settings},
    web,
};

uniffi::setup_scaffolding!();

/// The shared Dropbox login of pairs made before every pair got its own (`<id>login`); `accounts::new_id` only makes
/// `a` + hex, so neither name can clash with a pair.
const LOGIN: &str = "login";

/// The rclone remote that holds a pair's own login.
fn login_name(id: &str) -> String {
    format!("{id}login")
}
/// Where folder pairs may live: the phone's own shared storage. Secure Folder, a work profile and a second user are
/// other Android users, each with its own.
static SHARED: LazyLock<String> = LazyLock::new(|| shared_of(fs::metadata("/proc/self").map_or(0, |m| m.uid())));

/// An app's Linux uid is its Android user id × 100000 plus its app id.
fn shared_of(uid: u32) -> String {
    format!("/storage/emulated/{}", uid / 100_000)
}
/// The trash screen lists this many files at most (the newest).
const TRASH_SHOWN: usize = 500;

/// What went wrong. `Message` is raw text from rclone, the OS or the provider and is shown as it is; the other kinds
/// are FastSync's own words, so Kotlin can translate them (the text here is the English fallback).
#[derive(Debug, uniffi::Error)]
#[uniffi(flat_error)]
pub enum Failure {
    Message(String),
    BackgroundRunning,
    OutsideStorage,
    FolderInUse,
    FolderNotEmpty,
    TickOne,
    NameTaken,
    Paused,
    NoSuchPair,
    NotSaved,
    NeedsBothClientFields,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Message(m) => m,
            Self::BackgroundRunning => "a background sync is running, try again when it ends",
            Self::OutsideStorage => "the folder must be inside the phone's own storage",
            Self::FolderInUse => "another folder pair already uses this folder",
            Self::FolderNotEmpty => "the folder is not empty",
            Self::TickOne => "tick at least one folder, or go back to all but the unticked folders",
            Self::NameTaken => "a file or folder with that name is already there",
            Self::Paused => "this folder pair is paused",
            Self::NoSuchPair => "no such folder pair",
            Self::NotSaved => "the change could not be saved",
            Self::NeedsBothClientFields => "enter both the client ID and the client secret, or neither",
        })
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
    pub download_only: bool,
    /// Only the ticked folders sync (Include mode).
    pub include_only: bool,
    pub paused: bool,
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
    /// Bytes per second while files move; 0 when unknown.
    pub speed: u64,
}

#[derive(uniffi::Enum)]
pub enum SyncResult {
    Done,
    Cancelled,
    Stopped,
    Failed { message: String },
}

#[derive(uniffi::Record)]
pub struct PairRun {
    pub id: String,
    pub local: String,
    pub result: SyncResult,
    /// Files this run uploaded, downloaded, moved or deleted (conflicts included).
    pub changes: u64,
    /// Files that changed on both sides: both copies were kept.
    pub conflicts: u64,
}

#[derive(uniffi::Record)]
pub struct AppSettings {
    pub transfers: u32,
    pub trash_days: u32,
}

/// A cloud folder inside a pair, for the folder picker of selective sync.
#[derive(uniffi::Record)]
pub struct DirRow {
    pub path: String,
    pub checked: bool,
    /// False inside an unticked folder: it cannot be ticked on its own (as on the desktop).
    pub enabled: bool,
}

/// Which folders sync, as the page holds it while the user ticks (nothing is saved until `save_choice` or `add_pair`).
/// `include_only` = only the `included` folders sync; otherwise everything but the `excluded` ones. Each mode keeps its
/// own list, so switching back finds the ticks as they were.
#[derive(Clone, Default, uniffi::Record)]
pub struct Choice {
    pub include_only: bool,
    pub included: Vec<String>,
    pub excluded: Vec<String>,
}

/// How a folder shows in the picker for this choice.
#[uniffi::export]
pub fn row_state(choice: Choice, path: String) -> DirRow {
    let (checked, enabled) = accounts::pick_state(choice.include_only, &choice.included, &choice.excluded, &path);
    DirRow { path, checked, enabled }
}

/// The choice after one tick, in the choice's own mode.
#[uniffi::export]
pub fn toggle_choice(choice: Choice, path: String, checked: bool) -> Choice {
    let mut c = choice;
    if c.include_only {
        c.included = engine::toggle_included(&c.included, &path, checked);
    } else {
        c.excluded = engine::toggle_excluded(&c.excluded, &path, checked);
    }
    c
}

/// An Include choice may never be empty: nothing would sync and every local copy would go to the trash.
fn check_choice(c: &Choice) -> Result<(), Failure> {
    if c.include_only && c.included.is_empty() {
        Err(Failure::TickOne)
    } else {
        Ok(())
    }
}

fn apply_choice(a: &mut Account, c: Choice) {
    (a.include_only, a.included, a.excluded) = (c.include_only, c.included, c.excluded);
}

#[derive(uniffi::Record)]
pub struct TrashItem {
    /// When it was trashed (epoch seconds), and the path it had inside the pair's folder.
    pub batch: i64,
    pub path: String,
    pub size: u64,
}

#[derive(uniffi::Record)]
pub struct TrashView {
    pub files: u64,
    pub bytes: u64,
    /// The newest `TRASH_SHOWN`.
    pub items: Vec<TrashItem>,
}

#[derive(uniffi::Record)]
pub struct Space {
    pub used: u64,
    /// `None` when the plan has no limit.
    pub total: Option<u64>,
}

static RCLONE: OnceLock<Arc<Rclone>> = OnceLock::new();
static CANCEL: LazyLock<Arc<AtomicBool>> = LazyLock::new(Default::default);
static PROGRESS: LazyLock<Arc<Mutex<engine::Progress>>> = LazyLock::new(Default::default);
/// The sign-in under way was cancelled: `relogin` must not replace the working login then.
static LOGIN_CANCELLED: AtomicBool = AtomicBool::new(false);

/// One change of the pairs or their files at a time. `progress` and `cancel_sync` stay outside it.
static BUSY: Mutex<()> = Mutex::new(());
/// The run holding `BUSY` is the background one (`sync_all`): see `cancel_background_sync`.
static BACKGROUND: AtomicBool = AtomicBool::new(false);
/// The pair `run` is syncing now (its id is the stats group `progress` asks for the speed).
static RUNNING: Mutex<Option<String>> = Mutex::new(None);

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
    try_busy().ok_or(Failure::BackgroundRunning)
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
        // Only here, once per process: `init` runs again after every sign-in, and a sweep then would delete the
        // login an Add is still holding.
        sweep(&rc);
        let _ = RCLONE.set(Arc::new(rc));
    }
    // The desktop's app sets this at start-up; the engine reads it for every run.
    engine::TRANSFERS.store(Settings::load().transfers, Ordering::Relaxed);
    Ok(())
}

/// A remote of rclone.conf as `(name, type, target)`; the target is an alias's `login:folder`, else empty.
type Remote = (String, String, String);

/// Remotes nothing uses: an alias with no pair (an Add that was never finished) and a login no kept alias points at.
/// Nothing is listed when there are no pairs but aliases exist: a pairs file that failed to load looks like that, and
/// the sweep would then delete every login.
fn unused_remotes(remotes: &[Remote], ids: &[String]) -> Vec<String> {
    let is_alias = |r: &Remote| r.1 == "alias";
    // A pair whose alias is not in the list (it could not be read, or is gone) leaves its login looking unused.
    let every_pair_has_its_alias = ids.iter().all(|id| remotes.iter().any(|r| is_alias(r) && &r.0 == id));
    if !every_pair_has_its_alias || (ids.is_empty() && remotes.iter().any(is_alias)) {
        return Vec::new();
    }
    let kept: Vec<&str> = remotes
        .iter()
        .filter(|r| is_alias(r) && ids.contains(&r.0))
        .filter_map(|r| r.2.split_once(':').map(|t| t.0))
        .collect();
    remotes
        .iter()
        .filter(|r| {
            if is_alias(r) {
                !ids.contains(&r.0)
            } else {
                !kept.contains(&r.0.as_str())
            }
        })
        .map(|r| r.0.clone())
        .collect()
}

/// Deletes what `unused_remotes` names. Best effort: what stays is found again at the next start.
fn sweep(rc: &Rclone) {
    let Ok(list) = rc.call("config/listremotes", Default::default()) else {
        return;
    };
    // All or nothing: a remote that cannot be read must not make the login behind it look unused.
    let Some(remotes) = list["remotes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str())
        .map(|n| {
            let c = rc.config_get(n).ok()?;
            let text = |k: &str| c[k].as_str().unwrap_or_default().to_string();
            Some((n.to_string(), text("type"), text("remote")))
        })
        .collect::<Option<Vec<Remote>>>()
    else {
        return;
    };
    let ids: Vec<String> = accounts::load().into_iter().map(|a| a.id).collect();
    for name in unused_remotes(&remotes, &ids) {
        rc.config_delete(&name);
    }
}

/// The login remote behind a pair's alias (`login` for a pair made before every pair had its own).
fn login_of(rc: &Rclone, id: &str) -> Result<String, Failure> {
    let cfg = rc.config_get(id)?;
    cfg["remote"]
        .as_str()
        .and_then(|r| r.split_once(':'))
        .map(|t| t.0.to_string())
        .ok_or(Failure::NoSuchPair)
}

/// The client ID and secret of the user's own Dropbox app (`docs/OWN-CLIENT-ID.md`), or neither.
fn client(id: &Option<String>, secret: &Option<String>) -> Result<Option<(String, String)>, Failure> {
    let (id, secret) = (
        id.as_deref().unwrap_or("").trim(),
        secret.as_deref().unwrap_or("").trim(),
    );
    match (id.is_empty(), secret.is_empty()) {
        (true, true) => Ok(None),
        (false, false) => Ok(Some((id.to_string(), secret.to_string()))),
        _ => Err(Failure::NeedsBothClientFields),
    }
}

/// Signs in a new Dropbox account for a pair to come. Returns when the user has finished in the browser (`login_url`
/// gives the page to open meanwhile), with the id the Add page then lists (`pair_dirs`) and saves (`add_pair`) under.
/// The id is an alias of the new login and no pair yet: `discard_login` removes it if the Add is abandoned.
#[uniffi::export]
pub fn login(client_id: Option<String>, client_secret: Option<String>) -> Result<String, Failure> {
    let rc = rclone()?;
    let own = client(&client_id, &client_secret)?;
    LOGIN_CANCELLED.store(false, Ordering::Relaxed);
    let id = accounts::new_id(&accounts::load());
    let name = login_name(&id);
    let own = own.as_ref().map(|(i, s)| (i.as_str(), s.as_str()));
    rc.login(&name, "dropbox", None, own)
        .inspect_err(|_| rc.config_delete(&name))?;
    // A login the user cancelled just as it finished is not kept.
    if LOGIN_CANCELLED.load(Ordering::Relaxed) {
        rc.config_delete(&name);
        return Err("cancelled".to_string().into());
    }
    rc.create_alias(&id, &format!("{name}:"))
        .inspect_err(|_| rc.config_delete(&name))?;
    Ok(id)
}

/// Drops the login `login` made when the Add that wanted it is abandoned. Nothing happens while a change is under way
/// (an `add_pair` may be saving this very id): the sweep at the next start finds it.
#[uniffi::export]
pub fn discard_login(id: String) {
    let (Some(_busy), Ok(rc)) = (try_busy(), rclone()) else {
        return;
    };
    if pair(&id).is_ok() {
        return;
    }
    rc.config_delete(&id);
    rc.config_delete(&login_name(&id));
}

/// A new login for the same Dropbox account (the old one was revoked, or the user wants their own client ID). It is
/// made and checked under a temporary name and replaces the working one only if it works and was not cancelled: a
/// failure leaves the old login. A pair that still shares the old `login` gets its own instead (the other pairs may be
/// another account, and a different one here must not switch them): the shared login is left alone and goes with its
/// last pair at the next start.
#[uniffi::export]
pub fn relogin(id: String, client_id: Option<String>, client_secret: Option<String>) -> Result<(), Failure> {
    let rc = rclone()?;
    let own = client(&client_id, &client_secret)?;
    let own = own.as_ref().map(|(i, s)| (i.as_str(), s.as_str()));
    LOGIN_CANCELLED.store(false, Ordering::Relaxed);
    let login = login_of(rc, &id)?;
    if login != LOGIN {
        rc.reauth(&login, "dropbox", None, own, &|| {
            !LOGIN_CANCELLED.load(Ordering::Relaxed)
        })?;
        return Ok(());
    }
    let name = login_name(&id);
    let result = (|| -> Result<(), Failure> {
        rc.login(&name, "dropbox", None, own)?;
        rc.list_dirs(&format!("{name}:"), "", &[])?;
        if LOGIN_CANCELLED.load(Ordering::Relaxed) {
            return Err(Failure::Message("cancelled".into()));
        }
        // The alias changes under BUSY, so no run reads it half way; the old cursor belongs to the old login.
        let _busy = busy()?;
        let a = pair(&id)?;
        rc.create_alias(&id, &format!("{name}:"))?;
        // Not fatal: the alias already points at the new login, and a cursor the new account refuses falls back to a
        // full scan anyway. The new login must not be deleted from here on.
        let _ = runner::force_full_scan(&a);
        Ok(())
    })();
    if result.is_err() {
        rc.config_delete(&name);
    }
    result
}

/// Who is signed in for a pair (e-mail or name); empty when the provider does not say.
#[uniffi::export]
pub fn account_name(id: String) -> Result<String, Failure> {
    Ok(runner::user_name(&pair(&id)?, rclone()?)?)
}

/// The sign-in page of the login under way, once rclone's callback server is up.
#[uniffi::export]
pub fn login_url() -> Result<Option<String>, Failure> {
    let v = rclone()?.call("config/oauthstatus", Default::default())?;
    Ok(v["authUrl"].as_str().filter(|u| !u.is_empty()).map(str::to_string))
}

#[uniffi::export]
pub fn cancel_login() -> Result<(), Failure> {
    LOGIN_CANCELLED.store(true, Ordering::Relaxed);
    rclone()?.cancel_login();
    Ok(())
}

/// The space used in the Dropbox account of a pair.
#[uniffi::export]
pub fn space(id: String) -> Result<Space, Failure> {
    let rc = rclone()?;
    let (used, total) = rc.about(&format!("{}:", login_of(rc, &id)?))?;
    Ok(Space { used, total })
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
                .and_then(|r| r.split_once(':'))
                .map(|t| t.1)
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
                download_only: a.download_only,
                include_only: a.include_only,
                paused: a.paused,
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
        return Err(Failure::NotSaved);
    }
    // The alias and the pair's own login; the shared `LOGIN` of older pairs goes with the next start's sweep.
    rc.config_delete(&id);
    rc.config_delete(&login_name(&id));
    // The DB too: a new pair given this id must not read these rows as deleted files.
    let dir = accounts::account_dir(&id).ok_or_else(|| "no data folder".to_string())?;
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string().into()),
        _ => Ok(()),
    }
}

/// Syncs the whole Dropbox of the login `login` made (`id`), narrowed by `choice`, with the phone folder `local`, which
/// must be new or empty.
#[uniffi::export]
pub fn add_pair(id: String, local: String, download_only: bool, choice: Choice) -> Result<(), Failure> {
    let _busy = busy()?;
    let rc = rclone()?;
    let mut all = accounts::load();
    check_local(&local, &all)?;
    check_choice(&choice)?;
    // The alias `login` made and nothing else: a sweep or a discard may have removed it meanwhile.
    if all.iter().any(|a| a.id == id) || rc.config_get(&id)?["type"] != "alias" {
        return Err(Failure::NoSuchPair);
    }
    let mut account = Account {
        id: id.clone(),
        kind: "dropbox".into(),
        local,
        download_only,
        ..Account::default()
    };
    apply_choice(&mut account, choice);
    all.push(account);
    accounts::save(&all);
    // `save` only prints a failure.
    // The login stays, so the user can try again; leaving the Add page discards it.
    if !accounts::load().iter().any(|a| a.id == id) {
        return Err(Failure::NotSaved);
    }
    Ok(())
}

/// Changes one pair's settings and checks that the change was written. Not while a sync runs.
fn update_pair(id: &str, change: impl FnOnce(&mut Account)) -> Result<(), Failure> {
    let _busy = busy()?;
    let mut all = accounts::load();
    let a = all.iter_mut().find(|a| a.id == id).ok_or(Failure::NoSuchPair)?;
    change(a);
    let want = a.clone();
    accounts::save(&all);
    // `save` only prints a failure.
    if accounts::load().iter().find(|a| a.id == id) == Some(&want) {
        Ok(())
    } else {
        Err(Failure::NotSaved)
    }
}

/// A mirror of the cloud: what is only on the phone moves to the trash and edits are replaced at the next sync.
#[uniffi::export]
pub fn set_download_only(id: String, on: bool) -> Result<(), Failure> {
    update_pair(&id, |a| a.download_only = on)
}

/// A paused pair is skipped by every sync, the background one and Sync now.
#[uniffi::export]
pub fn set_paused(id: String, on: bool) -> Result<(), Failure> {
    update_pair(&id, |a| a.paused = on)
}

/// The cloud folders directly in `path` of a pair (`""` = the pair's cloud folder).
#[uniffi::export]
pub fn pair_dirs(id: String, path: String) -> Result<Vec<String>, Failure> {
    Ok(rclone()?.list_dirs(&format!("{id}:"), &path, &[])?)
}

/// The folder choice a pair has now: what the Folders page starts from.
#[uniffi::export]
pub fn pair_choice(id: String) -> Result<Choice, Failure> {
    let a = pair(&id)?;
    Ok(Choice {
        include_only: a.include_only,
        included: a.included,
        excluded: a.excluded,
    })
}

/// Saves what the Folders page ticked, once. Whatever is now out (unticked, or not ticked in Include mode) moves from
/// the phone into the trash at the next sync (the cloud copy stays); what is back in downloads. An empty Include
/// choice is refused (`TickOne`).
#[uniffi::export]
pub fn save_choice(id: String, choice: Choice) -> Result<(), Failure> {
    check_choice(&choice)?;
    update_pair(&id, |a| apply_choice(a, choice))
}

fn check_local(local: &str, pairs: &[Account]) -> Result<(), Failure> {
    let path = Path::new(local);
    let inside = path.strip_prefix(&*SHARED).is_ok_and(|rest| {
        rest.components().next().is_some() && rest.components().all(|c| matches!(c, Component::Normal(_)))
    });
    if !inside {
        return Err(Failure::OutsideStorage);
    }
    // Lower case: shared storage takes two spellings for one folder.
    let lower = |p: &str| PathBuf::from(p.to_lowercase());
    if pairs
        .iter()
        .any(|a| accounts::overlaps(&lower(&a.local), &lower(local)))
    {
        return Err(Failure::FolderInUse);
    }
    match fs::read_dir(path) {
        Ok(mut entries) => match entries.next() {
            None => Ok(()),
            Some(_) => Err(Failure::FolderNotEmpty),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{local}: {e}").into()),
    }
}

fn pair(id: &str) -> Result<Account, Failure> {
    accounts::load()
        .into_iter()
        .find(|a| a.id == id)
        .ok_or(Failure::NoSuchPair)
}

/// One full sync. Kotlin checks "All files access" first: without it files are hidden and would read as deleted.
#[uniffi::export]
pub fn sync(id: String) -> Result<PairRun, Failure> {
    let _busy = busy()?;
    let a = pair(&id)?;
    if a.paused {
        return Err(Failure::Paused);
    }
    BACKGROUND.store(false, Ordering::Relaxed);
    CANCEL.store(false, Ordering::Relaxed);
    Ok(run_counted(&a, rclone()?))
}

/// Marks the run that holds `BUSY` as the background one until it ends.
struct BackgroundRun;

impl BackgroundRun {
    fn start() -> Self {
        BACKGROUND.store(true, Ordering::Relaxed);
        Self
    }
}

impl Drop for BackgroundRun {
    fn drop(&mut self) {
        BACKGROUND.store(false, Ordering::Relaxed);
    }
}

/// The background run: every pair that is not paused or waiting for an answer to a stop, so each `Stopped` here is a
/// new stop. Empty when another sync or change is under way. Kotlin checks "All files access" first, as for `sync`.
#[uniffi::export]
pub fn sync_all() -> Result<Vec<PairRun>, Failure> {
    let Some(_busy) = try_busy() else { return Ok(Vec::new()) };
    let _background = BackgroundRun::start();
    CANCEL.store(false, Ordering::Relaxed);
    let rc = rclone()?;
    let mut done = Vec::new();
    for a in accounts::load() {
        if CANCEL.load(Ordering::Relaxed) {
            break;
        }
        if !a.paused && runner::held_status(&a).is_none() {
            done.push(run_counted(&a, rc));
        }
    }
    Ok(done)
}

/// How many of the log's rows, written since `since`, are of these kinds.
fn count(log: &[db::LogEntry], since: i64, kinds: &[&str]) -> u64 {
    log.iter()
        .filter(|e| e.ts >= since && kinds.contains(&e.kind.as_str()))
        .count() as u64
}

fn run_counted(acct: &Account, rc: &Arc<Rclone>) -> PairRun {
    // The log's own clock (epoch seconds).
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let result = run(acct, rc);
    let log = read_log(&acct.id, db::LOG_ROWS as usize).unwrap_or_default();
    PairRun {
        id: acct.id.clone(),
        local: acct.local.clone(),
        result,
        changes: count(
            &log,
            since,
            &["up", "down", "trash", "delcloud", "conflict", "move", "movedir"],
        ),
        conflicts: count(&log, since, &["conflict"]),
    }
}

fn run(acct: &Account, rc: &Arc<Rclone>) -> SyncResult {
    *PROGRESS.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
    *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = Some(acct.id.clone());
    let status = runner::run_once(acct, rc, CANCEL.clone(), PROGRESS.clone());
    *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let result = match status {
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
    };
    // The desktop's app ages the trash itself; nothing else would here, and it would only grow.
    if !matches!(result, SyncResult::Cancelled) {
        let _ = engine::purge_trash(Path::new(&acct.local), Settings::load().trash_days);
    }
    result
}

/// Ends the `sync` under way: no new file is started and the transfers under way are stopped.
#[uniffi::export]
pub fn cancel_sync() {
    CANCEL.store(true, Ordering::Relaxed);
    stop_transfers();
}

/// For the background worker, which Android stops when a condition (Wi-Fi, charging) ends: it must stop its own run
/// and never the one the user started on the screen.
#[uniffi::export]
pub fn cancel_background_sync() {
    if BACKGROUND.load(Ordering::Relaxed) {
        cancel_sync();
    }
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
    // The stats group of a transfer is its pair's id. Limited to 5 s inside `speed`.
    let speed = match (
        p.phase,
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        rclone(),
    ) {
        (Phase::Transfer, Some(id), Ok(rc)) => rc.speed(&id).unwrap_or(0.0) as u64,
        _ => 0,
    };
    Progress {
        phase: phase.into(),
        done: p.done as u64,
        total: p.total as u64,
        path: p.path,
        speed,
    }
}

/// Makes the next sync of the pair read the whole Dropbox folder instead of asking what changed.
#[uniffi::export]
pub fn force_full_scan(id: String) -> Result<(), Failure> {
    let _busy = busy()?;
    runner::force_full_scan(&pair(&id)?)?;
    Ok(())
}

/// The pair's Dropbox folder on dropbox.com.
#[uniffi::export]
pub fn web_url(id: String) -> Result<String, Failure> {
    let cfg = rclone()?.config_get(&pair(&id)?.id)?;
    let cloud = cfg["remote"]
        .as_str()
        .and_then(|r| r.split_once(':'))
        .map(|t| t.1)
        .ok_or(Failure::NoSuchPair)?;
    Ok(web::dropbox_url(cloud, true))
}

/// Answers a stopped sync: delete the files (`true`) or restore them. The next `sync` carries it out.
#[uniffi::export]
pub fn resolve(id: String, delete: bool) -> Result<(), Failure> {
    let _busy = busy()?;
    let decision = if delete { Decision::Delete } else { Decision::Restore };
    runner::resolve_held(&pair(&id)?, decision)?;
    Ok(())
}

#[uniffi::export]
pub fn settings() -> AppSettings {
    let s = Settings::load();
    AppSettings {
        transfers: s.transfers,
        trash_days: s.trash_days,
    }
}

/// Files moved at once (1 to 16) and how long the trash keeps them (days, 0 = for ever).
#[uniffi::export]
pub fn set_settings(transfers: u32, trash_days: u32) {
    let mut s = Settings::load();
    s.transfers = transfers.clamp(1, engine::MAX_TRANSFERS);
    s.trash_days = trash_days.min(settings::MAX_TRASH_DAYS);
    s.save();
    engine::TRANSFERS.store(s.transfers, Ordering::Relaxed);
}

/// What is in a pair's trash: what a sync removed or replaced on the phone.
#[uniffi::export]
pub fn trash(id: String) -> Result<TrashView, Failure> {
    let root = PathBuf::from(pair(&id)?.local);
    let (files, bytes) = engine::trash_usage(&root);
    Ok(TrashView {
        files,
        bytes,
        items: trash_items(&root),
    })
}

/// Puts a file of the trash back in its place; the next sync uploads it again if the cloud no longer has it.
#[uniffi::export]
pub fn trash_restore(id: String, batch: i64, path: String) -> Result<(), Failure> {
    let _busy = busy()?;
    restore(Path::new(&pair(&id)?.local), batch, &path)
}

#[uniffi::export]
pub fn trash_empty(id: String) -> Result<(), Failure> {
    let _busy = busy()?;
    engine::empty_trash(Path::new(&pair(&id)?.local)).map_err(|e| Failure::Message(e.to_string()))
}

/// The newest files of the trash (`trash/<seconds>/<path>`; anything else in there is not ours).
fn trash_items(root: &Path) -> Vec<TrashItem> {
    fn walk(base: &Path, dir: &Path, batch: i64, items: &mut Vec<TrashItem>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let Ok(m) = fs::symlink_metadata(e.path()) else {
                continue;
            };
            if m.is_dir() {
                walk(base, &e.path(), batch, items);
            } else if let Some(path) = e.path().strip_prefix(base).ok().and_then(Path::to_str) {
                items.push(TrashItem {
                    batch,
                    path: path.to_string(),
                    size: m.len(),
                });
            }
        }
    }
    let mut items = Vec::new();
    let Ok(batches) = fs::read_dir(engine::trash_dir(root)) else {
        return items;
    };
    for b in batches.flatten() {
        if let Some(batch) = b.file_name().to_str().and_then(|n| n.parse::<i64>().ok()) {
            walk(&b.path(), &b.path(), batch, &mut items);
        }
    }
    items.sort_by(|a, b| b.batch.cmp(&a.batch).then_with(|| a.path.cmp(&b.path)));
    items.truncate(TRASH_SHOWN);
    items
}

/// shortcut: the check that nothing is at the destination and the rename are two steps, and a rename replaces a file
/// that appeared between them. Sync is held off by `BUSY`; only another app could race, in a few microseconds.
fn restore(root: &Path, batch: i64, rel: &str) -> Result<(), Failure> {
    let rel_path = Path::new(rel);
    if rel.is_empty() || !rel_path.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err("not a path in the trash".to_string().into());
    }
    let trash_root = engine::trash_dir(root);
    let src = trash_root.join(batch.to_string()).join(rel_path);
    let m = fs::symlink_metadata(&src).map_err(|e| e.to_string())?;
    if m.is_dir() {
        return Err("not a file".to_string().into());
    }
    // Nothing may be in the way, and no link may lead out of the folder.
    let mut dir = root.to_path_buf();
    for part in rel_path.parent().into_iter().flat_map(Path::components) {
        dir.push(part);
        match fs::symlink_metadata(&dir) {
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => return Err(Failure::NameTaken),
            _ => {}
        }
    }
    let dest = root.join(rel_path);
    if fs::symlink_metadata(&dest).is_ok() {
        return Err(Failure::NameTaken);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::rename(&src, &dest).map_err(|e| e.to_string())?;
    // The folders it leaves empty, up to (not including) the trash itself.
    let mut up = src.parent();
    while let Some(d) = up {
        if d == trash_root || fs::remove_dir(d).is_err() {
            break;
        }
        up = d.parent();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(ts: i64, kind: &str) -> db::LogEntry {
        db::LogEntry {
            ts,
            kind: kind.into(),
            path: "f".into(),
            size: None,
            msg: String::new(),
        }
    }

    #[test]
    fn each_mode_keeps_its_own_list_and_include_never_ends_empty() {
        let c = toggle_choice(Choice::default(), "Old".into(), false);
        assert_eq!(c.excluded, ["Old"]);
        let c = toggle_choice(
            Choice {
                include_only: true,
                ..c
            },
            "Work".into(),
            true,
        );
        assert!(c.include_only && c.included == ["Work"] && c.excluded == ["Old"]);
        // Several folders are ticked before one save, and a parent takes in what was ticked under it.
        let c = toggle_choice(c, "Docs/a".into(), true);
        let c = toggle_choice(c, "Docs".into(), true);
        assert_eq!(c.included, ["Work", "Docs"]);
        let emptied = toggle_choice(toggle_choice(c.clone(), "Work".into(), false), "Docs".into(), false);
        assert!(
            matches!(check_choice(&emptied), Err(Failure::TickOne)),
            "an empty Include is refused"
        );
        assert!(check_choice(&c).is_ok());
        let back = toggle_choice(
            Choice {
                include_only: false,
                ..c
            },
            "Pics".into(),
            false,
        );
        assert!(!back.include_only && back.included == ["Work", "Docs"] && back.excluded == ["Old", "Pics"]);
    }

    #[test]
    fn a_background_run_does_not_wait_for_another() {
        let _other = try_busy().unwrap();
        assert!(sync_all().is_ok_and(|done| done.is_empty()));
        assert!(matches!(sync("a1".into()), Err(Failure::BackgroundRunning)));
        assert!(matches!(resolve("a1".into(), false), Err(Failure::BackgroundRunning)));
        assert!(matches!(set_paused("a1".into(), true), Err(Failure::BackgroundRunning)));
    }

    #[test]
    fn only_this_runs_rows_are_counted() {
        let log = [
            row(10, "scan"),
            row(10, "down"),
            row(11, "conflict"),
            row(11, "error"),
            row(9, "up"),
        ];
        assert_eq!(count(&log, 10, &["up", "down", "conflict"]), 2);
        assert_eq!(count(&log, 10, &["conflict"]), 1);
    }

    #[test]
    fn a_folder_inside_an_unticked_one_cannot_be_ticked_alone() {
        let a = Choice {
            excluded: vec!["Photos".to_string()],
            ..Choice::default()
        };
        let (top, inside, other) = (
            row_state(a.clone(), "Photos".into()),
            row_state(a.clone(), "Photos/2020".into()),
            row_state(a, "Notes".into()),
        );
        assert!(!top.checked && top.enabled, "it can be ticked again");
        assert!(!inside.checked && !inside.enabled);
        assert!(other.checked && other.enabled);
    }

    #[test]
    fn include_mode_rows_are_ticked_inside_a_ticked_folder_and_locked_under_it() {
        let a = Choice {
            include_only: true,
            included: vec!["Work".to_string()],
            ..Choice::default()
        };
        let (top, inside, other) = (
            row_state(a.clone(), "Work".into()),
            row_state(a.clone(), "Work/x".into()),
            row_state(a, "Notes".into()),
        );
        assert!(top.checked && top.enabled);
        assert!(inside.checked && !inside.enabled);
        assert!(!other.checked && other.enabled);
    }

    #[test]
    fn the_sweep_keeps_what_a_pair_uses_and_drops_the_rest() {
        let r = |n: &str, t: &str, to: &str| (n.to_string(), t.to_string(), to.to_string());
        let ids = ["a1".to_string(), "a2".to_string()];
        let remotes = [
            r("login", "dropbox", ""),
            r("a1", "alias", "login:"),
            r("a2", "alias", "a2login:"),
            r("a2login", "dropbox", ""),
            // An Add never finished, and a login nobody points at.
            r("a3", "alias", "a3login:"),
            r("a3login", "dropbox", ""),
            r("a4login", "dropbox", ""),
            r("a2x", "dropbox", ""),
        ];
        assert_eq!(unused_remotes(&remotes, &ids), ["a3", "a3login", "a4login", "a2x"]);
        // The last old pair removed (its alias went with it): the shared login goes too.
        assert_eq!(unused_remotes(&remotes[..1], &["a9".to_string()]), Vec::<String>::new());
        assert_eq!(
            unused_remotes(
                &[r("login", "dropbox", ""), r("a9", "alias", "a9login:")],
                &["a9".to_string()]
            ),
            ["login"]
        );
        // No pairs loaded but aliases exist: a pairs file that failed to load must not cost every login.
        assert!(unused_remotes(&remotes, &[]).is_empty());
        // A pair whose alias is not in the list: its login must not be swept.
        assert!(unused_remotes(&remotes[3..], &ids).is_empty());
        assert_eq!(unused_remotes(&remotes[..1], &[]), ["login"]);
    }

    #[test]
    fn a_client_needs_both_fields_or_none() {
        let some = |s: &str| Some(s.to_string());
        assert!(matches!(client(&None, &some(" ")), Ok(None)));
        assert!(matches!(
            client(&some("id"), &None),
            Err(Failure::NeedsBothClientFields)
        ));
        assert_eq!(
            client(&some(" id "), &some("s")).unwrap(),
            Some(("id".into(), "s".into()))
        );
    }

    #[test]
    fn the_trash_lists_its_batches_and_restores_without_overwriting() {
        let root = std::env::temp_dir().join(format!("fastsync-trash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let trash = engine::trash_dir(&root);
        fs::create_dir_all(trash.join("100/a")).unwrap();
        fs::create_dir_all(trash.join("set-aside")).unwrap();
        fs::create_dir_all(trash.join("abc")).unwrap();
        fs::write(trash.join("100/a/b.txt"), "bb").unwrap();
        fs::write(trash.join("set-aside/x"), "x").unwrap();
        fs::write(trash.join("abc/y"), "y").unwrap();
        fs::write(trash.join("200.txt"), "z").unwrap();

        let items = trash_items(&root);
        assert_eq!(items.len(), 1, "only numbered batches");
        assert_eq!(
            (items[0].batch, items[0].path.as_str(), items[0].size),
            (100, "a/b.txt", 2)
        );

        for bad in ["", "../x", "/etc/passwd", "a/../../x"] {
            assert!(restore(&root, 100, bad).is_err(), "{bad}");
        }
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/b.txt"), "newer").unwrap();
        assert!(matches!(restore(&root, 100, "a/b.txt"), Err(Failure::NameTaken)));
        assert_eq!(fs::read_to_string(root.join("a/b.txt")).unwrap(), "newer");
        assert!(
            trash.join("100/a/b.txt").exists(),
            "a refused restore keeps the trashed file"
        );

        fs::remove_file(root.join("a/b.txt")).unwrap();
        restore(&root, 100, "a/b.txt").unwrap();
        assert_eq!(fs::read_to_string(root.join("a/b.txt")).unwrap(), "bb");
        assert!(!trash.join("100").exists(), "the emptied batch goes");
        assert!(trash.exists() && trash.join("set-aside/x").exists());
        assert!(restore(&root, 100, "a/b.txt").is_err(), "already restored");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_pair_folder_stays_inside_shared_storage_and_apart_from_others() {
        let shared = SHARED.as_str();
        let taken = [Account {
            local: format!("{shared}/Docs"),
            ..Account::default()
        }];
        for bad in [
            shared.to_string(),
            "/data/data/x".into(),
            format!("{shared}/../x"),
            format!("{shared}/docs/inner"),
            format!("{shared}/Docs"),
        ] {
            assert!(check_local(&bad, &taken).is_err(), "{bad}");
        }
        assert!(check_local(&format!("{shared}/Other"), &taken).is_ok());
        assert_eq!(shared_of(10_234), "/storage/emulated/0");
        assert_eq!(shared_of(15_010_234), "/storage/emulated/150");
    }
}
