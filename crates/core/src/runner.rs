//! One running account: a worker thread that owns the engine and the DB, fed by three sources through one channel:
//! inotify (local edits), the provider's delta feed (remote edits) and timers (safety nets, retries).
use std::{
    collections::BTreeSet,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    time::{Duration, Instant, SystemTime},
};

use notify::{EventKind, RecursiveMode, Watcher};

use crate::{
    accounts::{Account, account_dir},
    db::Db,
    delta::{self, Change, Poll},
    engine::{Engine, Phase, Progress, Remote, Report, ignored},
    ignore::{RULES, Rules},
    rclone::{Rclone, RcloneRemote, now_secs, scope_rules},
};

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// Epoch seconds of the last finished run.
    Idle(i64),
    /// What is being transferred and its speed in bytes per second; `Progress::default()` while nothing is planned yet.
    Syncing(Progress, f64),
    Paused,
    /// The delete guard stopped a run: (files to delete, files known, the first few of those paths). The account
    /// does nothing until `Runner::resolve`, also after a restart.
    Stopped(usize, usize, Vec<String>),
    /// A technical message from rclone, the OS or the provider.
    Error(String),
    /// A run with several problems: the first message and the count (the UI words the count, so it translates).
    Problems(String, usize),
}

enum Event {
    /// Local edits from inotify.
    Local(Vec<String>),
    /// A rename the watcher saw as one event: `(from, to)`, sent just before the `Local` for the same paths.
    Moved(String, String),
    /// The remote feed's changes and the cursor after them.
    Remote(Vec<Change>, String),
    /// The remote feed's cursor was (re)started: compare everything once.
    Reset(String),
    Root(Option<String>),
    /// Compare the local folder with the DB (offline edits, missed inotify events).
    Walk,
    /// A full comparison asked for (start-up, a rescan, a feed that was reset).
    Full,
    /// A retry came due (`Retry::take_due` says what it runs): only wakes the loop.
    Retry,
    /// The feed answers again after failing. Its cursor did not move meanwhile, so nothing was missed: no scan, just
    /// a walk that clears the old message.
    Recovered,
    /// rclone got a new access token for the feed (its expiry moved on): a row in the log, so a login that stops
    /// renewing shows as the rows ceasing.
    Renewed,
    /// The `SCAN_EVERY` timer of a provider without a feed. Ticks pile up while a long run works, so one is only
    /// taken when the last full scan ended long enough ago (`scan_due`): else a listing slower than the interval
    /// would start again the moment it ended, for ever.
    Tick,
    /// The user pressed "Sync now".
    SyncNow,
    /// The computer woke from suspend (`wake_watch`).
    Woke,
    /// The user's answer to a stopped run.
    Resolve(Decision),
    Pause(bool),
    Stop,
    Warn(String),
}

/// What to do with the deletes the guard stopped.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Decision {
    /// Carry them out (local files go to the trash), up to the count the card showed.
    Delete,
    /// Undo them: copy the files back to the side they vanished from.
    Restore,
}

/// A stopped run, kept in the DB (`meta` key `held`) until the user decides: the account runs nothing meanwhile,
/// and a restart must not forget it. JSON, because a file name can hold any character but `/`.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct Held {
    deletes: usize,
    known: usize,
    paths: Vec<String>,
    /// Every stopped delete, not only the sample on the card: "Delete them" may carry out only these. Empty in a hold
    /// saved by an older release, which keeps only the count.
    #[serde(default)]
    all: Vec<String>,
    /// The answer to this very hold, for `run_once` (a runner keeps it in memory). In here so a new hold starts
    /// unanswered.
    #[serde(default)]
    decision: Option<Decision>,
}

impl Held {
    fn status(&self) -> Status {
        Status::Stopped(self.deletes, self.known, self.paths.clone())
    }
    fn load(db: &Db) -> Option<Self> {
        // A value that does not parse still holds the account: ignoring it would release a stopped run.
        db.meta("held")
            .ok()
            .flatten()
            .map(|s| serde_json::from_str(&s).unwrap_or_default())
    }
    fn save(&self, db: &Db) {
        if let Ok(s) = serde_json::to_string(self) {
            let _ = db.set_meta("held", &s);
        }
    }
}

pub struct Runner {
    tx: Sender<Event>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// The engine's `cancel`: Pause and Stop set it at once, because the worker reads its events only between runs.
    cancel: Arc<AtomicBool>,
    /// Which files are moving or failed, for the file manager's emblems.
    files: Arc<crate::filestate::FileStates>,
}

impl Runner {
    pub fn files(&self) -> Arc<crate::filestate::FileStates> {
        self.files.clone()
    }
    /// Stops the worker and waits until it has let go of the DB, so a new runner can take over the account.
    /// A run in progress finishes first: call it off the UI thread.
    pub fn stop_and_wait(mut self) {
        self.stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
    /// The user's "Sync now" on one account. Does nothing while the delete guard holds the account.
    pub fn sync_now(&self) {
        let _ = self.tx.send(Event::SyncNow);
    }
    /// The user's answer to `Status::Stopped`: the only way to sync again after the delete guard tripped.
    pub fn resolve(&self, d: Decision) {
        let _ = self.tx.send(Event::Resolve(d));
    }
    /// What a wake from suspend does (see `wake_watch`), for the tests.
    #[doc(hidden)]
    pub fn woke(&self) {
        let _ = self.tx.send(Event::Woke);
    }
    /// A plain full comparison (the tray's "Sync now" for every account at once); held accounts ignore it.
    pub fn rescan(&self) {
        let _ = self.tx.send(Event::Full);
    }
    /// Pausing also ends the run in progress (it finishes the transfers under way); the worker clears the flag again
    /// when it reads the resume.
    pub fn pause(&self, on: bool) {
        if on {
            self.cancel.store(true, Ordering::Relaxed);
        }
        let _ = self.tx.send(Event::Pause(on));
    }
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.tx.send(Event::Stop);
    }
}

/// How often providers without a delta feed are listed in full.
const SCAN_EVERY: Duration = Duration::from_secs(300);
/// The walk event fires once a minute and a tick that finds no walk due costs nothing (no scan). How often the walk
/// itself runs (it stats every file and reads every DB row) is the user's setting, so a change applies at once:
/// `WALK_MINUTES` while inotify watches the folder, `WALK_FALLBACK_MINUTES` when it cannot (no watch left, or it
/// failed to start). Set by the app from the settings.
const WALK_TICK: Duration = Duration::from_secs(60);
pub static WALK_MINUTES: AtomicU32 = AtomicU32::new(5);
pub static WALK_FALLBACK_MINUTES: AtomicU32 = AtomicU32::new(2);

/// True when a walk is due: none yet (start-up finds what changed while the app was closed), or `minutes` have passed
/// since the last. Half a tick of slack, or a 1-minute setting would drift to 2 on a timer that ticks a hair late.
fn walk_due(since_last: Option<Duration>, minutes: u32) -> bool {
    since_last.is_none_or(|d| d + WALK_TICK / 2 >= Duration::from_secs(u64::from(minutes) * 60))
}
/// True when a timer tick should start a full scan: none yet, or the last one ended at least half the interval ago
/// (a tick that waited behind a long run reads as "just ended" and is dropped; the next one is due).
fn scan_due(since_end: Option<Duration>) -> bool {
    since_end.is_none_or(|d| d >= SCAN_EVERY / 2)
}
const RETRY_AFTER: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(1800);
/// The longest a failed full scan makes its retry wait for having run long (see `Retry::cool_down`).
const COOL_DOWN_MAX: Duration = Duration::from_secs(300);
/// How long syncing must stay quiet before the conflicts of a burst are announced (once, not per file).
const CONFLICT_QUIET: Duration = Duration::from_secs(10);

/// The wait before the retry after `fails` failed runs in a row: 1, 2, 4, 8, 16 minutes, then 30. A file that can
/// never sync (a name the provider refuses, a quota) would otherwise cost a full listing of the cloud every minute.
fn retry_after(fails: u32) -> Duration {
    (RETRY_AFTER * (1 << fails.saturating_sub(1).min(5))).min(RETRY_MAX)
}

/// More failed paths than this are as good as a full scan: the list is dropped and the retry becomes one.
const RETRY_PATHS_MAX: usize = 5000;

/// How long a batch of many cloud deletions waits for the rest of a possible folder rename: a long poll (30 s), the
/// pause after a batch and the run's own 3 s burst wait, with room to spare.
const MASS_DELETE_HOLD: Duration = Duration::from_secs(60);

/// How long a run waits after a synced file was removed here, for the same file to be written again (see `work`).
const LOCAL_DELETE_HOLD: Duration = Duration::from_secs(10);

/// What a change of the rules asks the engine to look at, as `(paths, cloud folders)`, or `None` when only a scan of
/// everything can say (`Rules::change`, or a DB that cannot be read). Synced files the new rules hide are paths (the
/// run turns them into cloud deletes, which the delete guard counts); names a removed rule used to hide are paths and
/// folders to list. The caller also walks the local folder.
fn rules_delta(old: &Rules, new: &Rules, db: &Db) -> Option<(Vec<String>, Vec<String>)> {
    let change = old.change(new)?;
    let mut paths: Vec<String> = db
        .all()
        .ok()?
        .into_iter()
        .map(|(p, _)| p)
        .filter(|p| new.matches(p) && !old.matches(p))
        .collect();
    let mut dirs = Vec::new();
    if let crate::ignore::Change::Unhides(names) = change {
        paths.extend(names.iter().cloned());
        dirs = names;
    }
    Some((paths, dirs))
}

/// `rules_delta` for the rules the last settled scan was made with (the `excluded` key keeps their text): `None` for a
/// first sync, a key from before the rules, or a changed list of unchecked folders, which need a full scan.
fn rules_since_last_scan(db: &Db, picker: &str, new: &Rules) -> Option<(Vec<String>, Vec<String>)> {
    let stored = db.meta("excluded").ok().flatten()?;
    let (old_picker, old_rules) = stored.split_once("\n\0\n")?;
    if old_picker != picker {
        return None;
    }
    rules_delta(&Rules::parse(old_rules), new, db)
}

/// True when one of the watcher's `paths` is a synced file or folder that is gone from the disk: the run then waits
/// `LOCAL_DELETE_HOLD` (a tool that removes a file and writes it again must not delete the cloud copy).
fn removes_synced(root: &Path, db: &Db, paths: &[String]) -> bool {
    paths.iter().any(|f| {
        std::fs::symlink_metadata(root.join(f)).is_err()
            && (db.base(f).ok().flatten().is_some() || db.dir_synced(f).is_ok_and(|s| s))
    })
}

/// True when a run may start despite a hold (`Impact::mass_delete`): no hold, or the next batch came, or a full scan
/// is due anyway, or the time is up.
fn hold_over(hold_until: Option<Instant>, released: bool, full: bool, now: Instant) -> bool {
    released || full || hold_until.is_none_or(|t| now >= t)
}

/// What a due retry runs.
#[derive(Debug, PartialEq)]
enum Due {
    /// Something only a whole comparison can retry went wrong (the cloud listing, the state DB).
    Full,
    /// The paths whose own action failed: one lookup and one transfer each, no cloud listing (minutes on a big cloud).
    Paths(Vec<String>),
}

/// What failed and when to try again. A failed cloud change leaves nothing to find it again (the feed's paths are
/// dropped, the local walk only sees local edits), so the failed paths are remembered here, and in the DB (`retry`)
/// so a restart still has them: that is what lets the feed's cursor be saved while a file keeps failing, and what
/// keeps one unreadable file from costing a listing of the whole cloud every time.
#[derive(Default)]
struct Retry {
    fails: u32,
    /// Back-off for files that changed under their transfer (`Report::later`), apart from real failures.
    later_fails: u32,
    at: Option<Instant>,
    /// Only a full scan retries this, until a clean one has run.
    full: bool,
    /// Paths to look at again by themselves (`Report::failed` and `Report::later`).
    paths: BTreeSet<String>,
    /// Cloud folders the feed reported that could not be listed (`Report::failed_dirs`): listed again by themselves.
    dirs: BTreeSet<String>,
    /// The text last written to the DB, so an idle loop writes nothing.
    saved: Option<String>,
}

impl Retry {
    /// What the last run left behind. Whatever is there is due at once: it was waiting when the app closed.
    fn load(db: &Db) -> Self {
        let mut r = Self::default();
        let Ok(Some(text)) = db.meta("retry") else {
            return r;
        };
        // A value that cannot be read is a full scan, the safe side. Without failed folders it is the 2-tuple of
        // before, so a retry saved by an older release still loads.
        match serde_json::from_str::<(bool, BTreeSet<String>, BTreeSet<String>)>(&text)
            .or_else(|_| serde_json::from_str::<(bool, BTreeSet<String>)>(&text).map(|(f, p)| (f, p, BTreeSet::new())))
        {
            Ok((full, paths, dirs)) => (r.full, r.paths, r.dirs) = (full, paths, dirs),
            Err(_) => r.full = true,
        }
        r.saved = Some(text);
        r.at = Some(Instant::now());
        r
    }
    /// Nothing to retry.
    fn idle(&self) -> bool {
        !self.full && self.paths.is_empty() && self.dirs.is_empty()
    }
    /// The folders a run listed are done (a failure is added again by `record`). Called before it.
    fn dirs_ran(&mut self, ran_dirs: &[String]) {
        for d in ran_dirs {
            self.dirs.remove(d);
        }
    }
    /// False when the DB could not take it: the caller then keeps the feed's cursor back, or a restart would lose the
    /// failed paths the cursor moved past.
    fn save(&mut self, db: &Db) -> bool {
        if self.idle() {
            if self.saved.is_none() {
                return true;
            }
            let ok = db.del_meta("retry").is_ok();
            if ok {
                self.saved = None;
            }
            return ok;
        }
        // The 2-tuple when no folder failed, so the stored text stays what older releases read and wrote.
        let text = if self.dirs.is_empty() {
            serde_json::to_string(&(self.full, &self.paths))
        } else {
            serde_json::to_string(&(self.full, &self.paths, &self.dirs))
        };
        let Ok(text) = text else {
            return false;
        };
        if self.saved.as_deref() == Some(&text) {
            return true;
        }
        let ok = db.set_meta("retry", &text).is_ok();
        if ok {
            self.saved = Some(text);
        }
        ok
    }
    fn wait(&self, now: Instant) -> Option<Duration> {
        self.at.map(|t| t.saturating_duration_since(now))
    }
    /// What is due now, once. The run's `record` sets it again if it fails.
    fn take_due(&mut self, now: Instant) -> Option<Due> {
        if !self.at.is_some_and(|t| now >= t) {
            return None;
        }
        self.at = None;
        Some(if self.full {
            Due::Full
        } else {
            Due::Paths(self.paths.iter().cloned().collect())
        })
    }
    /// Takes in a finished run: `ran` the paths it looked at, `did_full` a whole comparison. A clean full scan ends
    /// everything; a run of some paths only the failures among them, so a retry survives clean runs of other paths.
    fn record(&mut self, r: &Report, ran: &[String], did_full: bool, now: Instant) {
        let global = r.has_global_failure();
        if did_full && !global {
            // Everything was compared again: what failed is now exactly `r.failed`.
            (self.full, self.paths, self.dirs) = (false, BTreeSet::new(), BTreeSet::new());
        } else {
            for p in ran {
                self.paths.remove(p);
            }
        }
        self.full |= global;
        self.paths.extend(r.failed.iter().chain(&r.later).cloned());
        self.dirs.extend(r.failed_dirs.iter().cloned());
        if self.paths.len() + self.dirs.len() > RETRY_PATHS_MAX {
            (self.full, self.paths, self.dirs) = (true, BTreeSet::new(), BTreeSet::new());
        }
        let failed = global || !r.failed.is_empty() || !r.failed_dirs.is_empty();
        if self.idle() {
            (self.fails, self.later_fails, self.at) = (0, 0, None);
        } else if failed {
            self.fails = self.fails.saturating_add(1);
            self.at = Some(now + retry_after(self.fails));
        } else if !r.later.is_empty() {
            // A file that changed under its transfer is no failure, but one that keeps changing (a database, a VM
            // image) would otherwise be uploaded in part every minute for ever: 1, 2, 4 ... 30 minutes. Never later
            // than a retry already waiting for something that really failed.
            self.later_fails = self.later_fails.saturating_add(1);
            let t = now + retry_after(self.later_fails);
            self.at = Some(self.at.map_or(t, |a| a.min(t)));
        } else if self.at.is_none() {
            self.at = Some(now + RETRY_AFTER);
        }
    }
    /// A full scan that failed is not tried again sooner than it ran, up to `COOL_DOWN_MAX`: on a big Dropbox it takes
    /// ~10 min and fails at the end, so a 1-2 minute back-off meant one scan after another, all of them rate-limited.
    /// The cap is because the folders it did list are kept, so the retry only lists the rest.
    fn cool_down(&mut self, took: Duration, now: Instant) {
        if self.full {
            self.at = self.at.map(|t| t.max(now + took.min(COOL_DOWN_MAX)));
        }
    }
    /// What the loop does after a run: takes it in, and a stopped run's decision that is still unconfirmed makes the
    /// retry a full scan (the paths that failed in it do not carry the decision out).
    fn finish_run(&mut self, r: &Report, ran: &[String], did_full: bool, decision_pending: bool, now: Instant) {
        self.record(r, ran, did_full, now);
        if decision_pending {
            self.escalate(now);
        }
    }
    /// Makes the retry a full scan: for a stopped run's decision that is still pending (see `carried_out`).
    fn escalate(&mut self, now: Instant) {
        (self.full, self.paths, self.dirs) = (true, BTreeSet::new(), BTreeSet::new());
        if self.at.is_none() {
            self.fails = self.fails.max(1);
            self.at = Some(now + retry_after(self.fails));
        }
    }
    /// Writes what the run left (the failed paths) and then, only if that worked and the run may confirm it, the feed's
    /// cursor; true when the cursor was written. The order is the point: a failed change is in `retry` (and in the DB),
    /// so the cursor can move past it, and a crash between the two writes replays the feed from the old cursor instead
    /// of losing it. A `retry` the DB could not take keeps the cursor back: the failed paths would be safe nowhere.
    #[cfg(test)]
    fn persist(&mut self, db: &Db, r: &Report, cursor: Option<&str>) -> bool {
        self.persist_with(db, r, cursor, &[])
    }
    /// `persist`, also writing the folders the feed's batches created (Drive/OneDrive) between the two: after the failed
    /// paths (a listing of one that failed is kept), before the cursor (a replayed batch would find the folder known and
    /// not list it again). Written only when the cursor is, so a batch that is replayed finds the map as it was.
    fn persist_with(&mut self, db: &Db, r: &Report, cursor: Option<&str>, dirs: &[DirOp]) -> bool {
        let remembered = self.save(db);
        match cursor {
            Some(c) if remembered && self.may_confirm(r) => {
                save_dir_ops(db, dirs).is_ok() && db.set_meta("cursor", c).is_ok()
            }
            _ => false,
        }
    }
    /// True when the run may confirm the feed's cursor: nothing needs a full scan, and what failed is remembered (and
    /// saved before the cursor), so a restart need not read the whole cloud again to find it.
    fn may_confirm(&self, r: &Report) -> bool {
        r.aborted.is_none() && !r.cancelled && !r.has_global_failure() && !self.full
    }
}

/// What a feed batch says about a folder of the cloud (Drive/OneDrive report ids; the map is id -> path).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DirOp {
    /// Created: `(id, path)`.
    Add(String, String),
    /// Renamed or moved: the folder and every folder below it get the new path.
    Move(String, String),
    /// Deleted: the folder and every folder below it leave the map.
    Drop(String),
}

use crate::engine::is_within as inside;

/// The folder map (id -> path) as `ops` leave it, in order: what the next batch is resolved against while the ops are
/// not saved yet. The same rules as `save_dir_ops`, which does it to the DB.
fn apply_dir_ops(dirs: &mut std::collections::HashMap<String, String>, ops: &[DirOp]) {
    for op in ops {
        match op {
            // As the DB does it (`INSERT OR IGNORE`): a row from a full scan is never overwritten.
            DirOp::Add(id, p) => {
                dirs.entry(id.clone()).or_insert_with(|| p.clone());
            }
            DirOp::Move(old, new) => {
                for p in dirs.values_mut().filter(|p| inside(p, old)) {
                    *p = format!("{new}{}", &p[old.len()..]);
                }
            }
            DirOp::Drop(old) => dirs.retain(|_, p| !inside(p, old)),
        }
    }
}

/// Writes `ops` to the DB in order. A failure leaves the batch to be replayed (the cursor is not saved), which every
/// op survives: an add is `INSERT OR IGNORE`, a move or drop of a folder already moved or dropped finds nothing.
fn save_dir_ops(db: &Db, ops: &[DirOp]) -> Result<(), rusqlite::Error> {
    for op in ops {
        match op {
            DirOp::Add(id, p) => db.add_dirs(&[(id.clone(), p.clone())])?,
            DirOp::Move(old, new) => db.move_dir_ids(old, new)?,
            DirOp::Drop(old) => db.drop_dir_ids(old)?,
        }
    }
    Ok(())
}

/// Set when inotify ran out of watches (any account); Preferences then shows how to raise the limit. Only a restart
/// clears it: that is also when a raised limit takes effect.
pub static WATCH_LIMIT_HIT: AtomicBool = AtomicBool::new(false);

/// The system's `fs.inotify.max_user_watches` (0 when unreadable).
pub fn watch_limit() -> u64 {
    std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// The command that raises the limit: at least 524288, or double the current one.
pub fn watch_fix_command(current: u64) -> String {
    let n = current.saturating_mul(2).max(524_288);
    format!("echo fs.inotify.max_user_watches={n} | sudo tee /etc/sysctl.d/60-inotify.conf && sudo sysctl --system")
}

/// `on_conflicts(count, first path)` fires once `CONFLICT_QUIET` after the last run that kept a file twice, so a burst
/// of conflicts is one call. Not part of `Status`: the card, tray and emblem do not change for it.
pub fn spawn(
    acct: Account,
    rc: Arc<Rclone>,
    on_status: impl Fn(Status) + Send + Sync + 'static,
    on_conflicts: impl Fn(usize, String) + Send + Sync + 'static,
) -> Runner {
    spawn_with(acct, rc, rclone_remote, on_status, on_conflicts)
}

/// `spawn` with the cloud made by `make_remote` (in the worker thread), so a test can put a spy in its place.
pub fn spawn_with<R: Remote + 'static>(
    acct: Account,
    rc: Arc<Rclone>,
    make_remote: impl FnOnce(&Account, &Arc<Rclone>) -> R + Send + 'static,
    on_status: impl Fn(Status) + Send + Sync + 'static,
    on_conflicts: impl Fn(usize, String) + Send + Sync + 'static,
) -> Runner {
    spawn_with_feed(acct, rc, make_remote, delta::for_kind, on_status, on_conflicts)
}

/// `spawn` with the change feed made by `make_feed(kind, token)`, so a test can put a fake one in its place.
pub fn spawn_feed(
    acct: Account,
    rc: Arc<Rclone>,
    make_feed: impl Fn(&str, delta::Token) -> Option<Box<dyn delta::RemoteChanges>> + Send + 'static,
    on_status: impl Fn(Status) + Send + Sync + 'static,
    on_conflicts: impl Fn(usize, String) + Send + Sync + 'static,
) -> Runner {
    spawn_with_feed(acct, rc, rclone_remote, make_feed, on_status, on_conflicts)
}

fn spawn_with_feed<R: Remote + 'static>(
    acct: Account,
    rc: Arc<Rclone>,
    make_remote: impl FnOnce(&Account, &Arc<Rclone>) -> R + Send + 'static,
    make_feed: impl Fn(&str, delta::Token) -> Option<Box<dyn delta::RemoteChanges>> + Send + 'static,
    on_status: impl Fn(Status) + Send + Sync + 'static,
    on_conflicts: impl Fn(usize, String) + Send + Sync + 'static,
) -> Runner {
    let (tx, rx) = channel();
    let on_status = Arc::new(on_status);
    let cancel = Arc::new(AtomicBool::new(false));
    let files = Arc::new(crate::filestate::FileStates::default());
    let handle = std::thread::spawn({
        let (tx, cancel, files) = (tx.clone(), cancel.clone(), files.clone());
        move || {
            // A panic would end this thread silently and leave the card on its last status for ever.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                work(
                    acct,
                    rc,
                    make_remote,
                    make_feed,
                    tx,
                    rx,
                    cancel,
                    files,
                    on_status.clone(),
                    &on_conflicts,
                )
            }));
            match result {
                Ok(Err(e)) => on_status(Status::Error(e)),
                Err(_) => on_status(Status::Error(
                    "sync stopped after an internal error, restart FastSync".into(),
                )),
                Ok(Ok(())) => {}
            }
        }
    });
    Runner {
        tx,
        handle: Some(handle),
        cancel,
        files,
    }
}

/// What the cloud listings leave out for this account: the provider's own exclusions and its folder choice.
fn listing_rules(acct: &Account) -> Vec<String> {
    let (except, only) = acct.scope();
    scope_rules(&acct.kind, &except, only.as_deref())
}

/// The cloud of a real account: rclone's remote named by the account id.
fn rclone_remote(acct: &Account, rc: &Arc<Rclone>) -> RcloneRemote {
    let mut r = RcloneRemote::new(
        rc.clone(),
        format!("{}:", acct.id),
        listing_rules(acct),
        acct.kind == "dropbox",
    );
    // No feed to say what changed (MEGA): a kept folder is trusted only briefly.
    if !matches!(acct.kind.as_str(), "dropbox" | "drive" | "onedrive") {
        r.max_age = Duration::from_secs(600);
    }
    r
}

/// An exclusive lock on `<root>/.fastsync/lock`, for as long as the returned file is open (the OS drops it when the
/// process dies). Another process holding it means another FastSync is syncing this folder.
fn lock_folder(root: &Path) -> Result<std::fs::File, String> {
    let dir = root.join(crate::engine::HIDDEN);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("lock"))
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "{}: another FastSync is already syncing this folder",
            root.display()
        )),
        // Android's shared storage has no `flock` (ENOSYS).
        Err(std::fs::TryLockError::Error(e))
            if cfg!(target_os = "android") && e.kind() == std::io::ErrorKind::Unsupported =>
        {
            let locks = crate::settings::data_dir().ok_or("no data folder for the lock")?;
            lock_private(root, &locks.join("locks"))
        }
        Err(std::fs::TryLockError::Error(e)) => Err(format!("{}: {e}", dir.display())),
    }
}

/// The lock kept in `locks` (app-private storage) instead of in the folder, one file per folder, so two pairs on the
/// same folder still refuse each other. Lower case: shared storage takes two spellings for one folder.
fn lock_private(root: &Path, locks: &Path) -> Result<std::fs::File, String> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let real = std::fs::canonicalize(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let mut hasher = DefaultHasher::new();
    real.to_string_lossy().to_lowercase().hash(&mut hasher);
    std::fs::create_dir_all(locks).map_err(|e| format!("{}: {e}", locks.display()))?;
    let path = locks.join(format!("{:016x}", hasher.finish()));
    let file = std::fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "{}: another FastSync is already syncing this folder",
            root.display()
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
    }
}

/// What a worker does before it may touch the folder: takes the lock (a second FastSync, such as the Flatpak next to
/// a native install, would otherwise clear the temp folder under the first one's downloads) and then cleans up after
/// a run that was killed. The lock is held for as long as the returned file is open.
fn claim_folder(root: &Path, db: &Db) -> Result<std::fs::File, String> {
    let lock = lock_folder(root)?;
    // Half-downloaded files of a run that was killed: nothing else ever removes them.
    let _ = std::fs::remove_dir_all(root.join(crate::engine::HIDDEN).join("tmp"));
    // A user's file that sat aside while a download replaced it when the app quit: back into the trash, and said.
    let rescued = crate::trash::recover_set_aside(root);
    if rescued > 0 {
        db.log(
            "error",
            "",
            None,
            &format!("{rescued} file(s) set aside by an interrupted download are in .fastsync/trash"),
        );
    }
    Ok(lock)
}

/// The account's folder and state DB, for anything about to sync it.
fn open_account(acct: &Account) -> Result<(PathBuf, Db), String> {
    // An empty or relative folder would sync the working directory, often the home folder.
    if !acct.has_folder() {
        return Err("this account has no local folder".into());
    }
    let root = PathBuf::from(&acct.local);
    let db = open_db(&acct.id)?;
    // A folder that vanished after files were synced (an unmounted drive) must not be recreated empty: that looks
    // exactly like "the user deleted everything".
    if !root.exists() && db.count().is_ok_and(|n| n > 0) {
        return Err(format!("{}: folder not found (unmounted?)", root.display()));
    }
    std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    Ok((root, db))
}

fn open_db(id: &str) -> Result<Db, String> {
    let dir = account_dir(id).ok_or("no data folder")?;
    crate::files::create_private_dir(&dir).map_err(|e| e.to_string())?;
    Db::open(&dir.join("state.db")).map_err(|e| e.to_string())
}

/// What the account's settings and provider say about the engine.
fn configure<R: Remote>(engine: &mut Engine<R>, acct: &Account) {
    (engine.excluded, engine.only) = acct.scope();
    // The vault is kept out of full listings by a filter; the feed's folder listings have none (see `list_under`).
    if acct.kind == "onedrive" {
        engine.excluded.push("Personal Vault".into());
    }
    engine.case_blind = matches!(acct.kind.as_str(), "dropbox" | "onedrive");
    engine.purge_folders = matches!(acct.kind.as_str(), "dropbox" | "mega");
    engine.download_only = acct.download_only;
}

/// Hands the engine the answer to a stopped run, for its next run only. `None` clears it.
fn apply_decision<R: Remote>(engine: &mut Engine<R>, held: Option<&Held>, decision: Option<Decision>) {
    // "Delete them" covers the paths of the card; deletes found since are judged by the guard like any others.
    let confirmed = decision.filter(|d| *d == Decision::Delete).and(held);
    engine.confirmed_deletes = confirmed.map(|h| h.deletes);
    engine.confirmed_paths = confirmed
        .filter(|h| !h.all.is_empty())
        .map(|h| h.all.iter().cloned().collect());
    engine.restore = decision == Some(Decision::Restore);
}

/// One `run_once` or `resolve_held` at a time: an answer must not land between a run's report and the hold it saves.
static ONE_SHOT: Mutex<()> = Mutex::new(());

/// One full sync on the calling thread, for where no worker can stay running (Android): no watcher, feed or timers.
/// `progress` is the engine's, for another thread to read. A stopped run holds the account until `resolve_held`; until then nothing is listed or moved. The account's
/// rclone remote is `<id>:`, and it may be an `alias` of a cloud folder. `Status::Paused` means cancelled.
pub fn run_once(acct: &Account, rc: &Arc<Rclone>, cancel: Arc<AtomicBool>, progress: Arc<Mutex<Progress>>) -> Status {
    let _one = ONE_SHOT.lock().unwrap_or_else(|e| e.into_inner());
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sync_once(acct, rc, cancel, progress)));
    match run {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => Status::Error(e),
        Err(_) => Status::Error("sync stopped after an internal error".into()),
    }
}

fn sync_once(
    acct: &Account,
    rc: &Arc<Rclone>,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<Progress>>,
) -> Result<Status, String> {
    let (root, db) = open_account(acct)?;
    let _lock = claim_folder(&root, &db)?;
    let rules = read_rules(&root)?;
    let held = Held::load(&db);
    if let Some(h) = &held
        && h.decision.is_none()
    {
        return Ok(h.status());
    }
    // `dropbox: false`: reading a Dropbox symlink needs the login's token and a path from the cloud's root, and an
    // alias has neither. It arrives as the empty file the cloud holds.
    let remote = RcloneRemote::new(rc.clone(), format!("{}:", acct.id), listing_rules(acct), false);
    let mut engine = Engine::new(root, remote, db);
    configure(&mut engine, acct);
    engine.cancel = cancel;
    engine.progress = progress;
    engine.ignore = Rules::parse(&rules);
    let decision = held.as_ref().and_then(|h| h.decision);
    apply_decision(&mut engine, held.as_ref(), decision);
    let began = Instant::now();
    let key = format!("{}|{rules}|{}", acct.scope_text(), acct.download_only);
    let (report, cause, cursor, did_full) = scan_once(&mut engine, acct, rc, &key, decision.is_some());
    if report.cancelled {
        return Ok(Status::Paused);
    }
    // Only a clean run confirms the feed's cursor: a failed path is kept nowhere here, so the next run must see the same
    // changes again (comparing is safe to repeat).
    let clean = report.aborted.is_none()
        && report.failed.is_empty()
        && report.failed_dirs.is_empty()
        && !report.has_global_failure();
    if clean && let Some(c) = cursor {
        let saved = engine
            .db
            .set_meta(ONCE_CURSOR, &c)
            .and_then(|_| engine.db.set_meta(ONCE_KEY, &key))
            .and_then(|_| {
                if did_full {
                    engine.db.set_meta(ONCE_FULL, &now_secs().to_string())
                } else {
                    Ok(())
                }
            });
        // A cursor without its key or time would be read as a stale one: the worst case is one more full scan.
        if saved.is_err() {
            let _ = engine.db.del_meta(ONCE_CURSOR);
        }
    }
    engine.db.log(
        "scan",
        cause,
        Some(began.elapsed().as_millis() as u64),
        &format!("{} {}", report.transferred, report.errors.len()),
    );
    engine.db.trim_log();
    if let Some((deletes, known, paths)) = &report.aborted {
        let h = Held {
            deletes: *deletes,
            known: *known,
            paths: paths.clone(),
            all: report.aborted_paths.clone(),
            decision: None,
        };
        // Not `save`, which ignores a failure: a card whose hold was not written could not be answered.
        let text = serde_json::to_string(&h).map_err(|e| e.to_string())?;
        engine.db.set_meta("held", &text).map_err(|e| e.to_string())?;
    } else if decision.is_some_and(|d| carried_out(d, &report)) {
        engine.db.del_meta("held").map_err(|e| e.to_string())?;
    }
    Ok(summary(&report))
}

// A one-shot run's own meta keys (the desktop's `cursor` belongs to a running feed): the Dropbox cursor, what the
// settings were when it was taken, and when the cloud was last read in full.
const ONCE_CURSOR: &str = "once:cursor";
const ONCE_KEY: &str = "once:key";
const ONCE_FULL: &str = "once:full";
/// A full scan at least this often, however quiet the feed: the net under anything the feed missed.
const ONCE_FULL_EVERY: i64 = 24 * 3600;

/// Whether a one-shot run may ask the feed what changed instead of listing the cloud: there is a cursor, it was taken
/// under the same settings (an unticked folder or new rules need a full look), no stop answer is being carried out, and
/// the last full scan is recent.
fn use_feed(cursor: Option<&str>, key_same: bool, answering: bool, last_full: Option<i64>, now: i64) -> bool {
    cursor.is_some() && key_same && !answering && last_full.is_some_and(|t| (0..ONCE_FULL_EVERY).contains(&(now - t)))
}

/// `(login remote, folder inside it)` for an account that is an rclone alias of a Dropbox folder (`login:Photos/Sub`),
/// the only shape whose token and path can be found: anything else is read in full.
fn dropbox_alias(acct: &Account, rc: &Rclone) -> Option<(String, String)> {
    if acct.kind != "dropbox" {
        return None;
    }
    let cfg = rc.config_get(&acct.id).ok()?;
    let (login, dir) = cfg["remote"]
        .as_str()
        .filter(|_| cfg["type"] == "alias")?
        .split_once(':')?;
    Some((login.to_string(), dir.trim_matches('/').to_string()))
}

/// Who is signed in for this account (e-mail or name), asked of the provider; MEGA's is in its config. Empty when unknown.
pub fn user_name(acct: &Account, rc: &Arc<Rclone>) -> Result<String, String> {
    if acct.kind == "mega" {
        return Ok(rc.config_get(&acct.id)?["user"].as_str().unwrap_or("").to_string());
    }
    let login = dropbox_alias(acct, rc).map_or_else(|| acct.id.clone(), |(l, _)| l);
    let rc = rc.clone();
    delta::account_user(&acct.kind, Box::new(move || rc.token(&login).map(|t| t.0)))
}

/// The changes of a Dropbox feed for the folder `base` (from the Dropbox root), with paths relative to it. The folder's
/// own entry and anything outside it are dropped. Dropbox may spell the folder in another case than the alias does.
fn relative_to(changes: Vec<Change>, base: &str) -> Vec<Change> {
    let skip = base.split('/').filter(|c| !c.is_empty()).count();
    let base: Vec<String> = base
        .split('/')
        .filter(|c| !c.is_empty())
        .map(str::to_lowercase)
        .collect();
    changes
        .into_iter()
        .filter_map(|mut c| {
            let path = c.path.take()?;
            let parts: Vec<&str> = path.split('/').collect();
            let inside = parts.len() > skip && base.iter().zip(&parts).all(|(b, p)| *b == p.to_lowercase());
            inside.then(|| {
                c.path = Some(parts[skip..].join("/"));
                c
            })
        })
        .collect()
}

/// One feed run: only what the cloud reported plus what changed on the phone. The report of a run that could not finish
/// (`aborted_local_deletes`, `wants_full`) is for the caller to replace by a full scan.
fn feed_run<R: Remote>(engine: &mut Engine<R>, changes: Vec<Change>, base: &str) -> Report {
    let changes: Vec<Change> = relative_to(changes, base)
        .into_iter()
        .filter(|c| !engine.feed_echo(c))
        .collect();
    let mut i = delta::impact(&changes, &std::collections::HashMap::new(), None, |_| None);
    respell_dropbox(&engine.db, &mut i.paths);
    respell_dropbox(&engine.db, &mut i.dirs);
    let paths = engine.paths_to_sync(Vec::new(), i.paths, true);
    if paths.is_empty() && i.dirs.is_empty() {
        return Report::default();
    }
    engine.sync_paths_in(&paths, &i.dirs)
}

/// The scan of a one-shot run: `(report, log cause, cursor to save if the run is clean, was it a full scan)`. A Dropbox
/// alias with a usable cursor asks the feed; every failure of that falls back to the full scan, so the worst case is the
/// old behaviour. A new cursor is taken *before* a full scan, so what changes meanwhile is seen next time.
fn scan_once<R: Remote>(
    engine: &mut Engine<R>,
    acct: &Account,
    rc: &Arc<Rclone>,
    key: &str,
    answering: bool,
) -> (Report, &'static str, Option<String>, bool) {
    let Some((login, base)) = dropbox_alias(acct, rc) else {
        return (engine.full_scan(), "full:rescan", None, true);
    };
    let token = || -> delta::Token {
        let (rc, login) = (rc.clone(), login.clone());
        Box::new(move || rc.token(&login).map(|t| t.0))
    };
    let cursor = engine.db.meta(ONCE_CURSOR).ok().flatten();
    let last_full = engine.db.meta(ONCE_FULL).ok().flatten().and_then(|t| t.parse().ok());
    let key_same = engine.db.meta(ONCE_KEY).ok().flatten().as_deref() == Some(key);
    if use_feed(cursor.as_deref(), key_same, answering, last_full, now_secs())
        && let Some(old) = &cursor
        && let Ok(Poll::Changes(changes, next)) = delta::dropbox_since(token(), old)
    {
        let r = feed_run(engine, changes, &base);
        if !(r.aborted_local_deletes || r.wants_full) {
            return (r, "feed", Some(next), false);
        }
    }
    // Dropbox's own root is `""`, not `"/"`.
    let root = if base.is_empty() {
        String::new()
    } else {
        format!("/{base}")
    };
    let cursor = delta::dropbox_cursor(token(), &root).ok();
    (engine.full_scan(), "full:rescan", cursor, true)
}

/// Makes the next `run_once` of the account read the whole cloud folder, not only what the feed reports: the way out if
/// the feed ever misses something. Waits for a run under way.
pub fn force_full_scan(acct: &Account) -> Result<(), String> {
    let _one = ONE_SHOT.lock().unwrap_or_else(|e| e.into_inner());
    let db = open_db(&acct.id)?;
    for k in [ONCE_CURSOR, ONCE_FULL] {
        db.del_meta(k).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The unanswered stop of a one-shot account, as `Status::Stopped`, without syncing. Takes no lock and writes
/// nothing, so a screen may ask while a run is under way.
pub fn held_status(acct: &Account) -> Option<Status> {
    let db = Db::open_read(&account_dir(&acct.id)?.join("state.db"))?;
    Held::load(&db).filter(|h| h.decision.is_none()).map(|h| h.status())
}

/// The answer to a stopped `run_once`, carried out by the next one. Nothing to answer, or "Restore" on a download-only
/// account, changes nothing.
pub fn resolve_held(acct: &Account, decision: Decision) -> Result<(), String> {
    let _one = ONE_SHOT.lock().unwrap_or_else(|e| e.into_inner());
    let db = open_db(&acct.id)?;
    let Some(mut h) = Held::load(&db) else { return Ok(()) };
    if decision == Decision::Restore && acct.download_only {
        return Ok(());
    }
    h.decision = Some(decision);
    let text = serde_json::to_string(&h).map_err(|e| e.to_string())?;
    db.set_meta("held", &text).map_err(|e| e.to_string())
}

// The worker's whole environment, handed over once by `spawn_with`: a struct would only rename the arguments.
#[allow(clippy::too_many_arguments)]
fn work<R: Remote + 'static>(
    acct: Account,
    rc: Arc<Rclone>,
    make_remote: impl FnOnce(&Account, &Arc<Rclone>) -> R,
    make_feed: impl Fn(&str, delta::Token) -> Option<Box<dyn delta::RemoteChanges>> + 'static,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    cancel: Arc<AtomicBool>,
    files: Arc<crate::filestate::FileStates>,
    on_status: Arc<dyn Fn(Status) + Send + Sync>,
    on_conflicts: &(dyn Fn(usize, String) + Send + Sync),
) -> Result<(), String> {
    let (root, db) = open_account(&acct)?;
    // Held only while the account is not paused (a paused account may be the one another install is syncing).
    // A claim that fails (another install has the folder) must not end the worker: it starts paused with the error, and
    // Resume tries again once the other one lets go.
    let mut claim_error = None;
    let folder_lock = if acct.paused {
        None
    } else {
        claim_folder(&root, &db).map_err(|e| claim_error = Some(e)).ok()
    };
    // A login made before shortcuts were skipped: see `Rclone::skip_shortcuts`. Before anything is listed.
    if acct.kind == "drive" {
        rc.skip_shortcuts(&acct.id)?;
    }
    let cursor = db.meta("cursor").ok().flatten();
    let mut engine = Engine::new(root.clone(), make_remote(&acct, &rc), db);
    configure(&mut engine, &acct);
    engine.cancel = cancel.clone();
    engine.files = files.clone();
    // The unchecked list the last full scan was made with. When it differs (the user just saved the folder picker),
    // a full scan must run before anything else: it trashes what was unticked and brings back what was re-ticked.
    // A provider with a delta feed would otherwise wait for a cursor reset, and a re-ticked folder whose files the
    // user removed by hand meanwhile would read as "deleted locally" and be deleted in the cloud.
    // The ignore rules ride on the same mechanism: a changed rules file also needs a full scan first.
    // Unreadable rules (UTF-16 from a Windows editor, no permission) must not start as "no rules": the first scan
    // would upload everything they hide.
    // (This worker ends here: only a restart or saving the account starts it again.)
    let rules_text = read_rules(&root).map_err(|e| format!("{e} (fix it and restart FastSync)"))?;
    engine.ignore = Rules::parse(&rules_text);
    let excluded_key = format!("{}\n\0\n{rules_text}", acct.scope_text());
    let excluded_changed = engine.db.meta("excluded").ok().flatten().unwrap_or_default() != excluded_key;
    let stop = Arc::new(AtomicBool::new(false));
    // Also raised when this worker ends by a panic, or the feed's poller would keep polling the provider for good.
    let _stop_feed = StopOnDrop(stop.clone());

    // Local edits. If inotify cannot watch the tree (the watch limit), the walk timer runs more often.
    let watcher_tx = tx.clone();
    let watch_root = root.clone();
    // Not following symlinks: a link to `~` would otherwise put a watch on every folder of the home directory.
    let handler = move |res: notify::Result<notify::Event>| {
        let ev = match res {
            Ok(ev) => ev,
            // A folder created after start-up found no watch left: say so, the 2-minute walk covers it meanwhile.
            Err(e) if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) => {
                WATCH_LIMIT_HIT.store(true, Ordering::Relaxed);
                let _ = watcher_tx.send(Event::Warn(format!("inotify: {e}")));
                return;
            }
            Err(_) => return,
        };
        if matches!(ev.kind, EventKind::Access(_)) {
            return;
        }
        let paths: Vec<String> = ev.paths.iter().filter_map(|p| rel(&watch_root, p)).collect();
        // inotify's own pairing of a rename (both names, one event): the proof that this very file or folder moved.
        if let EventKind::Modify(notify::event::ModifyKind::Name(notify::event::RenameMode::Both)) = ev.kind
            && let [from, to] = paths.as_slice()
        {
            let _ = watcher_tx.send(Event::Moved(from.clone(), to.clone()));
        }
        if !paths.is_empty() {
            let _ = watcher_tx.send(Event::Local(paths));
        }
    };
    let mut watcher = notify::RecommendedWatcher::new(handler, notify::Config::default().with_follow_symlinks(false))
        .map_err(|e| e.to_string())?;
    let watching = watcher.watch(&root, RecursiveMode::Recursive);
    if let Err(e) = &watching {
        if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) {
            WATCH_LIMIT_HIT.store(true, Ordering::Relaxed);
        }
        // Not fatal: the folder is then compared every `walk_fallback_minutes` instead.
        engine.db.log("error", "", None, &format!("inotify: {e}"));
        on_status(Status::Error(format!("inotify: {e}")));
    }
    let watching_ok = watching.is_ok();
    timer(tx.clone(), WALK_TICK, || Event::Walk);

    // Remote edits: the provider's feed, or a periodic full scan.
    let restart_feed: RestartFeed = {
        let (kind, id, rc, tx, stop) = (acct.kind.clone(), acct.id.clone(), rc.clone(), tx.clone(), stop.clone());
        // Kept across feeds: a restarted feed must not log the same token as a new one.
        let last_expiry = Arc::new(AtomicI64::new(0));
        // A new feed each time: its HTTP agent has no connection left over from before a suspend.
        Box::new(move |cursor, need_root, woke| {
            let (rc, id, renewed, last_expiry) = (rc.clone(), id.clone(), tx.clone(), last_expiry.clone());
            let token = move || {
                let (tok, exp) = rc.token(&id)?;
                // The first token seen is only the starting point; a later expiry is a refresh.
                let before = last_expiry.swap(exp, Ordering::Relaxed);
                if before != 0 && exp > before {
                    let _ = renewed.send(Event::Renewed);
                }
                Ok(tok)
            };
            let feed = make_feed(&kind, Box::new(token))?;
            let link = Arc::new(Feeding {
                retired: AtomicBool::new(false),
                cursor: Mutex::new(cursor),
            });
            poller(feed, link.clone(), tx.clone(), stop.clone(), need_root, woke);
            Some(link)
        })
    };
    let feeding = restart_feed(cursor.clone(), true, false);
    let has_feed = feeding.is_some();
    // A feed with no saved cursor sends `Reset(first cursor)`, which makes the first full scan. Starting one on our own
    // too let the cursor arrive during it, and that late `Reset` ran a second scan right after (11 min on 100k files).
    let waits_cursor = has_feed && cursor.is_none();
    if !has_feed {
        timer(tx.clone(), SCAN_EVERY, || Event::Tick);
        let _ = tx.send(Event::Full);
    } else if cursor.is_some() {
        let _ = tx.send(Event::Walk);
    }
    wake_watch(tx.clone(), stop.clone());

    let paused = acct.paused || claim_error.is_some();
    let held = Held::load(&engine.db);
    if let Some(e) = claim_error {
        on_status(Status::Error(e));
    } else if paused {
        on_status(Status::Paused);
    } else if let Some(h) = &held {
        on_status(h.status());
    }
    let mut feed_paths = BTreeSet::new();
    let mut feed_dirs: BTreeSet<String> = BTreeSet::new();
    // Only the rules file changed since the last settled scan, and the feed covers the cloud: the files it concerns are
    // looked at by path (below), no scan of everything. Needs a saved cursor, or the first `Reset` scans anyway.
    let rules_start = (excluded_changed && has_feed && !waits_cursor)
        .then(|| rules_since_last_scan(&engine.db, &acct.scope_text(), &engine.ignore))
        .flatten();
    // Not yet while waiting for the first cursor: any event (the root id, a watch) would run the scan before it.
    let scan_at_start = excluded_changed && !waits_cursor && rules_start.is_none();
    let mut walk = false;
    // The first loop turn waits for an event: this one makes it run the scan.
    if scan_at_start {
        crate::debug::log(|| {
            "scan     full scan queued: the unchecked folders or the ignore rules differ from the last finished scan"
                .into()
        });
        let _ = tx.send(Event::Full);
    }
    let mut rules_run = false;
    if let Some((paths, dirs)) = rules_start {
        feed_paths.extend(paths);
        feed_dirs.extend(dirs);
        (walk, rules_run) = (true, true);
    }
    let retry = Retry::load(&engine.db);
    // What failed before the restart still shows as failed (it also holds the "changed under its transfer" ones).
    files.seed_failed(retry.paths.iter().cloned());
    let mut w = Worker {
        acct,
        rc,
        root,
        cancel,
        files,
        on_status,
        stop,
        engine,
        folder_lock,
        rules_text,
        rules_bad: false,
        last_error: None,
        excluded_key,
        excluded_pending: excluded_changed,
        has_feed,
        feeding,
        restart_feed,
        waits_cursor,
        watching_ok,
        last_walk: None,
        last_full_end: None,
        root_id: None,
        paused,
        held,
        resolution: None,
        held_rerun: None,
        pending: BTreeSet::new(),
        feed_paths,
        moves: Vec::new(),
        feed_dirs,
        rules_run,
        full: scan_at_start,
        walk,
        why: "rescan",
        new_cursor: None,
        retry,
        conflicts: Vec::new(),
        alert_at: Instant::now(),
        hold_until: None,
        dir_adds: Vec::new(),
    };
    loop {
        if !w.conflicts.is_empty() && Instant::now() >= w.alert_at {
            let all = std::mem::take(&mut w.conflicts);
            on_conflicts(all.len(), all[0].clone());
        }
        let wait = [
            w.retry.wait(Instant::now()),
            (!w.conflicts.is_empty()).then(|| w.alert_at.saturating_duration_since(Instant::now())),
            w.hold_until.map(|t| t.saturating_duration_since(Instant::now())),
        ]
        .into_iter()
        .flatten()
        .min();
        let first = match wait {
            Some(d) => rx.recv_timeout(d),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let mut events = match first {
            Ok(e) => vec![e],
            // The alert timer, not the retry one: nothing to scan, the top of the loop announces.
            Err(RecvTimeoutError::Timeout) if !w.conflicts.is_empty() && Instant::now() >= w.alert_at => continue,
            Err(RecvTimeoutError::Timeout) => vec![Event::Retry],
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // A burst (an editor saving, a folder copied in) is handled as one run: wait until it goes quiet.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(300)) {
                Ok(e) => events.push(e),
                Err(_) => break,
            }
        }
        let mut released = false;
        for ev in events {
            if w.on_event(ev, &mut released).is_break() {
                return Ok(());
            }
        }
        w.reload_rules();
        if w.ready(released) {
            w.run();
        }
    }
    Ok(())
}

/// What a running worker knows between events. Built by `work`, which keeps the watcher and the feed's stop guard.
struct Worker<R: Remote> {
    acct: Account,
    rc: Arc<Rclone>,
    root: PathBuf,
    cancel: Arc<AtomicBool>,
    files: Arc<crate::filestate::FileStates>,
    on_status: Arc<dyn Fn(Status) + Send + Sync>,
    /// Tells the feed's poller to end.
    stop: Arc<AtomicBool>,
    // Before `folder_lock`: fields drop in this order, and the DB must close before another install may take over.
    engine: Engine<R>,
    folder_lock: Option<std::fs::File>,
    rules_text: String,
    rules_bad: bool,
    /// The message of the last failed run, kept while its retry is pending (see `finish_run`).
    last_error: Option<String>,
    excluded_key: String,
    excluded_pending: bool,
    has_feed: bool,
    /// The running poller (`None` without a feed), and how to start its successor.
    feeding: Option<Arc<Feeding>>,
    restart_feed: RestartFeed,
    /// No saved cursor yet: the feed's first `Reset` is the start-up scan.
    waits_cursor: bool,
    watching_ok: bool,
    last_walk: Option<Instant>,
    /// When the last full scan ended (any cause), for `scan_due`.
    last_full_end: Option<Instant>,
    root_id: Option<String>,
    paused: bool,
    /// A stopped run waits here for the user, however long and across restarts: nothing runs until `resolution`.
    held: Option<Held>,
    resolution: Option<Decision>,
    /// The paths and cloud folders of the stopped run, run again when it is answered. `None` (a full scan stopped,
    /// a restart, or too much arrived meanwhile): the answer is a full scan.
    held_rerun: Option<(Vec<String>, Vec<String>)>,
    /// Paths from inotify; `feed_paths`: paths from the cloud's feed (see `Engine::paths_to_sync`).
    pending: BTreeSet<String>,
    feed_paths: BTreeSet<String>,
    /// Renames the watcher saw, for the next run of paths only (`Engine.local_moves`).
    moves: Vec<(String, String)>,
    /// Cloud folders the feed reported without their contents (a new or moved Dropbox folder): listed alone.
    feed_dirs: BTreeSet<String>,
    /// A run of paths (not a full scan) that carries out a change of the rules, and so may confirm the `excluded` key.
    rules_run: bool,
    full: bool,
    walk: bool,
    /// Why the next full scan runs (the first cause wins), written to the log as `full:<why>`.
    why: &'static str,
    new_cursor: Option<String>,
    /// What failed in the runs so far (and in the last session): retried by itself, each failing run waits longer.
    retry: Retry,
    /// Files kept twice since the last alert, and when the alert is due (checked on every turn, so a steady trickle of
    /// events cannot hold it back for ever).
    conflicts: Vec<String>,
    alert_at: Instant,
    /// Set by a feed batch of many deletions: no run before it (unless a scan is due), see `Impact::mass_delete`.
    hold_until: Option<Instant>,
    /// What the feed said about folders (Drive/OneDrive: created, renamed or moved, deleted), saved with the cursor
    /// that moves past it, in the order it came.
    dir_adds: Vec<DirOp>,
}

impl<R: Remote> Worker<R> {
    /// Takes in one event. `released`: the next feed batch arrived, which ends a hold. Break = the worker must end.
    fn on_event(&mut self, ev: Event, released: &mut bool) -> ControlFlow<()> {
        match ev {
            Event::Local(p) => {
                // A synced file removed here: an editor or tool that removes and writes it again a few seconds
                // later (past the burst wait in `work`) must not get its cloud copy deleted and sent again.
                if self.hold_until.is_none() && removes_synced(&self.root, &self.engine.db, &p) {
                    self.hold_until = Some(Instant::now() + LOCAL_DELETE_HOLD);
                }
                self.pending.extend(p);
            }
            Event::Moved(from, to) => self.moves.push((from, to)),
            Event::Remote(changes, cur) => self.on_remote(changes, cur, released),
            Event::Reset(cur) => {
                self.engine.remote.forget_listed(None);
                // The first cursor of a new account is the start-up scan, not a reset.
                let cause = if std::mem::take(&mut self.waits_cursor) {
                    "rescan"
                } else {
                    "reset"
                };
                mark(&mut self.full, &mut self.why, cause);
                self.new_cursor = Some(cur);
            }
            Event::Root(id) => self.root_id = id,
            Event::Woke => match self.feeding.clone() {
                // No feed to ask what changed (MEGA): the scan the timer would start later, now.
                None => {
                    self.engine.remote.forget_listed(None);
                    mark(&mut self.full, &mut self.why, "wake");
                }
                Some(old) => {
                    let cursor = old.cursor.lock().map(|c| c.clone()).unwrap_or_default();
                    // Without a cursor yet the old poller is still asking for the first one: leave it to it.
                    if cursor.is_some() {
                        crate::debug::log(|| "feed     woke from sleep: polling again".into());
                        old.retired.store(true, Ordering::Relaxed);
                        self.feeding = (self.restart_feed)(cursor, self.root_id.is_none(), true);
                    }
                }
            },
            Event::Walk => {
                // inotify covers the tree, so the walk is only a safety net, with its own (longer) interval.
                let covered = self.watching_ok && !WATCH_LIMIT_HIT.load(Ordering::Relaxed);
                let minutes = if covered { &WALK_MINUTES } else { &WALK_FALLBACK_MINUTES };
                if walk_due(self.last_walk.map(|t| t.elapsed()), minutes.load(Ordering::Relaxed)) {
                    self.walk = true;
                    self.last_walk = Some(Instant::now());
                }
            }
            Event::Full => mark(&mut self.full, &mut self.why, "rescan"),
            Event::Retry => {}
            Event::Recovered => self.walk = true,
            Event::Renewed => self.engine.db.log("login", "", None, ""),
            Event::Tick => {
                if scan_due(self.last_full_end.map(|t| t.elapsed())) {
                    mark(&mut self.full, &mut self.why, "tick");
                }
            }
            Event::SyncNow => {
                // The user asked for the truth: nothing kept from an earlier try.
                self.engine.remote.forget_listed(None);
                mark(&mut self.full, &mut self.why, "now");
            }
            Event::Resolve(d) => {
                // Only a held account has anything to resolve, and a mirror cannot put files back in the cloud.
                if self.held.is_some() && !(d == Decision::Restore && self.acct.download_only) {
                    // A second click before the run only changes the decision: what to run is already queued.
                    if self.resolution.replace(d).is_some() {
                        return ControlFlow::Continue(());
                    }
                    // The answer does not wait out a hold of deletions: it is about them.
                    self.hold_until = None;
                    match self.held_rerun.take() {
                        // With the feed's: never dropped as an echo of our own write.
                        Some((paths, dirs)) if self.held.as_ref().is_some_and(|h| !h.all.is_empty()) => {
                            self.feed_paths.extend(paths);
                            self.feed_dirs.extend(dirs);
                        }
                        _ => {
                            let cause = if d == Decision::Restore { "restore" } else { "delete" };
                            mark(&mut self.full, &mut self.why, cause);
                        }
                    }
                }
            }
            Event::Pause(p) => self.on_pause(p),
            Event::Stop => {
                self.stop.store(true, Ordering::Relaxed);
                return ControlFlow::Break(());
            }
            Event::Warn(w) => {
                self.engine.db.log("error", "", None, &w);
                // The stopped card carries the buttons the user needs: a warning must not replace it.
                if self.held.is_none() {
                    // Remembered, so the quiet run that clears the card logs `ok` (see `after_run`).
                    self.last_error = Some(w.clone());
                    (self.on_status)(Status::Error(w));
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// One batch of the cloud's feed.
    fn on_remote(&mut self, changes: Vec<Change>, cur: String, released: &mut bool) {
        let dropbox = self.acct.kind == "dropbox";
        // The saved folder map plus what earlier batches said and is not yet saved.
        let mut dirs: std::collections::HashMap<String, String> =
            self.engine.db.dirs().unwrap_or_default().into_iter().collect();
        apply_dir_ops(&mut dirs, &self.dir_adds);
        // The echo of our own uploads, moves and deletes is not looked at: 25 files moved here came back
        // as 58 paths and a lookup for each. Dropbox says path, size and time; Drive and OneDrive say the
        // id, size, time and content hash, which must equal what the row kept. The cursor moves on as usual.
        let changes = {
            let before = changes.len();
            let (dropped, kept): (Vec<Change>, Vec<Change>) = changes.into_iter().partition(|c| {
                if dropbox {
                    self.engine.feed_echo(c)
                } else {
                    self.engine.feed_echo_id(c, &dirs, self.root_id.as_deref())
                }
            });
            crate::debug::log(|| format!("feed     {} change(s), {} were our own echo", before, dropped.len()));
            // A listing an unfinished scan kept must still hear of them (a delete we have no row for is
            // not an action, but the kept folder may hold the file).
            let touched: Vec<String> = dropped.into_iter().filter_map(|c| c.path).collect();
            if !touched.is_empty() {
                self.engine.remote.forget_listed(Some(&touched));
            }
            kept
        };
        let db = &self.engine.db;
        let mut i = delta::impact(&changes, &dirs, self.root_id.as_deref(), |id| {
            db.path_of_id(id).ok().flatten()
        });
        if dropbox {
            respell_dropbox(db, &mut i.paths);
            respell_dropbox(db, &mut i.dirs);
        }
        // A new file or folder whose name rclone spells differently: the path built from the feed's raw
        // name would find nothing, so only a full listing can bring it. Likewise a known folder renamed or
        // moved to such a name.
        let respelled = changes.iter().any(|c| {
            c.path.is_none()
                && !c.removed
                && delta::rclone_encodes(&self.acct.kind, &c.name)
                && ((!dirs.contains_key(&c.id) && db.path_of_id(&c.id).ok().flatten().is_none())
                    || (c.is_dir
                        && i.dir_moves
                            .iter()
                            .any(|(_, new)| new.rsplit('/').next() == Some(&c.name))))
        });
        if i.full_scan || respelled {
            mark(&mut self.full, &mut self.why, "feed");
        } else {
            // The folder map follows the feed: created, renamed or moved, deleted. (A full scan replaces
            // the whole map, so nothing is kept for it.)
            self.dir_adds
                .extend(i.new_dirs.iter().map(|(id, p)| DirOp::Add(id.clone(), p.clone())));
            self.dir_adds
                .extend(i.dir_moves.iter().map(|(o, n)| DirOp::Move(o.clone(), n.clone())));
            self.dir_adds.extend(i.dir_gone.iter().map(|p| DirOp::Drop(p.clone())));
        }
        // A big batch of deletions waits one poll for the new name of a folder renamed in the cloud; the
        // next batch (any) ends the wait, and the guard still judges what is left.
        if self.hold_until.is_some() {
            *released = true;
        } else if i.mass_delete {
            self.hold_until = Some(Instant::now() + MASS_DELETE_HOLD);
        }
        // Folders an unfinished listing kept may be out of date now. Only Dropbox reports paths; the
        // others report ids, so they drop everything.
        self.engine
            .remote
            .forget_listed(feed_touched(dropbox, &i.paths, &i.dirs).as_deref());
        self.feed_paths.extend(i.paths);
        self.feed_dirs.extend(i.dirs);
        self.new_cursor = Some(cur);
    }

    fn on_pause(&mut self, p: bool) {
        self.paused = p;
        // No run is going (events are read between runs): a paused account lets another install have the
        // folder, and Resume must win it back before anything runs.
        if p {
            self.folder_lock = None;
        } else if self.folder_lock.is_none() {
            match claim_folder(&self.root, &self.engine.db) {
                Ok(l) => self.folder_lock = Some(l),
                Err(e) => {
                    self.paused = true;
                    (self.on_status)(Status::Error(e));
                    return;
                }
            }
        }
        // Only here, never before a run: a Pause pressed just as a run starts must still end it.
        if !p {
            self.cancel.store(false, Ordering::Relaxed);
        }
        (self.on_status)(match (&self.held, p) {
            (_, true) => Status::Paused,
            (Some(h), false) => h.status(),
            (None, false) => syncing(),
        });
        // What happened meanwhile is already queued: the feed's paths, inotify's, a due retry. A walk (local
        // only, no cloud call) covers an inotify queue that overflowed. A run Pause cut short set `full`.
        self.walk |= !p;
    }

    /// Edited here or arrived from the cloud: either way the rules file on disk is the truth.
    fn reload_rules(&mut self) {
        // A missing file means no rules, but a failed read (editor mid-save, permissions, UTF-16) keeps the old ones
        // and runs nothing until it reads again: empty rules would upload every file they hide.
        let now = match read_rules(&self.root) {
            Ok(t) => {
                // Readable again, maybe with the same text: nothing else would start a run to clear the error card.
                self.walk |= self.rules_bad;
                self.rules_bad = false;
                t
            }
            Err(e) => {
                if !self.rules_bad {
                    let e = format!("{e} (rules not applied, nothing is synced until it can be read)");
                    self.engine.db.log("error", RULES, None, &e);
                    (self.on_status)(Status::Error(e));
                    self.rules_bad = true;
                }
                self.rules_text.clone()
            }
        };
        if now != self.rules_text {
            let old = std::mem::replace(&mut self.engine.ignore, Rules::parse(&now));
            self.excluded_key = format!("{}\n\0\n{now}", self.acct.scope_text());
            self.rules_text = now;
            // What the change can show or hide is looked at by path; only a change that cannot be said that way (and a
            // provider without a feed, which scans every few minutes anyway) is a scan of everything.
            match self
                .has_feed
                .then(|| rules_delta(&old, &self.engine.ignore, &self.engine.db))
                .flatten()
            {
                Some((paths, dirs)) => {
                    self.feed_paths.extend(paths);
                    self.feed_dirs.extend(dirs);
                    (self.walk, self.rules_run) = (true, true);
                }
                None => mark(&mut self.full, &mut self.why, "rules"),
            }
            self.excluded_pending = true;
        }
    }

    /// Takes in a due retry, then says whether a run may start now and has something to do.
    fn ready(&mut self, released: bool) -> bool {
        // Taken here, not in the run: a paused or held account must not spin on a retry that is already due (the full
        // scan flag and the queued paths stay until it can run). The paths join the feed's: never dropped as an echo of
        // our own write, which a failed cloud change (the local copy untouched) would be.
        take_retry(
            &mut self.retry,
            Instant::now(),
            (&mut self.full, &mut self.why),
            &mut self.feed_paths,
            &mut self.feed_dirs,
        );
        if !hold_over(self.hold_until, released, self.full, Instant::now()) {
            return false;
        }
        self.hold_until = None;
        if self.paused || self.rules_bad {
            return false;
        }
        // Held: no run, so no "up to date" and no saved cursor for a change nobody approved. What arrives meanwhile
        // stays queued for the run after the decision.
        if self.held.is_some() && self.resolution.is_none() {
            if drop_overflow(
                &mut self.pending,
                &mut self.feed_paths,
                &mut self.feed_dirs,
                &mut self.moves,
            ) {
                self.held_rerun = None;
            }
            // A change of the rules is not left to its paths: the scan after the decision does it all.
            if std::mem::take(&mut self.rules_run) {
                mark(&mut self.full, &mut self.why, "rules");
                self.held_rerun = None;
            }
            return false;
        }
        run_wanted(self.full, self.walk, &self.pending, &self.feed_paths, &self.feed_dirs)
    }

    /// One run of the engine (a full scan, or the queued paths) and everything that follows from it.
    fn run(&mut self) {
        apply_decision(&mut self.engine, self.held.as_ref(), self.resolution);
        self.engine.local_moves = std::mem::take(&mut self.moves);
        let progress = self.engine.progress.clone();
        let over = AtomicBool::new(false);
        let began = Instant::now();
        // Why a full scan ran, for the log: the event that asked for one, or what a run of paths escalated for.
        let mut cause = if self.full { self.why } else { "moves" };
        // The report, the paths and cloud folders the run looked at (none for a full scan) and whether it compared
        // everything.
        let (report, ran, ran_dirs, did_full) = std::thread::scope(|s| {
            s.spawn(|| ticker(&self.rc, &self.acct.id, &progress, &*self.on_status, &over));
            // Raised when this closure ends, however it ends: `scope` joins the ticker before it lets a panic out.
            let _end = EndRun(&over);
            if self.full {
                let why = self.why;
                crate::debug::log(|| format!("scan     full scan, cause: {why}"));
                log_scan_start(&self.engine.db, why);
                (self.on_status)(syncing());
                (self.engine.full_scan(), Vec::new(), Vec::new(), true)
            } else {
                let paths = self.engine.paths_to_sync(
                    std::mem::take(&mut self.pending).into_iter().collect(),
                    std::mem::take(&mut self.feed_paths).into_iter().collect(),
                    self.walk,
                );
                let dirs: Vec<String> = std::mem::take(&mut self.feed_dirs).into_iter().collect();
                // Folders alone are a run too: their listing is what it is for.
                if paths.is_empty() && dirs.is_empty() {
                    // The 2-minute walk that finds nothing must not flash "Syncing".
                    (Report::default(), paths, dirs, false)
                } else {
                    (self.on_status)(syncing());
                    let r = self.engine.sync_paths_in(&paths, &dirs);
                    // A stop here may be a folder renamed in the cloud whose new name did not arrive within the hold
                    // (`MASS_DELETE_HOLD`): only a full scan, which pairs them, can see that.
                    if r.aborted_local_deletes || r.wants_full {
                        cause = if r.aborted_local_deletes { "guard" } else { "folders" };
                        crate::debug::log(|| {
                            format!("scan     full scan, cause: {cause} (a run of paths could not finish)")
                        });
                        log_scan_start(&self.engine.db, cause);
                        (self.engine.full_scan(), paths, dirs, true)
                    } else {
                        (r, paths, dirs, false)
                    }
                }
            }
        });
        self.after_run(report, ran, ran_dirs, did_full, began, cause);
    }

    /// Logs the run, keeps what it left to do, and confirms what it may.
    fn after_run(
        &mut self,
        report: Report,
        ran: Vec<String>,
        ran_dirs: Vec<String>,
        did_full: bool,
        began: Instant,
        cause: &str,
    ) {
        // Our own uploads, deletes and moves in a run of some paths are not in what an unfinished listing kept, and
        // the feed's echo of them may come later than the next scan: forgotten here, never left to the feed.
        // Only the folders around what it looked at: a busy machine runs paths every few minutes, and dropping
        // everything each time would leave nothing for a retry to resume.
        if run_changes_cloud(did_full, &ran, &ran_dirs) {
            let touched: Vec<String> = ran.iter().chain(&ran_dirs).cloned().collect();
            self.engine.remote.forget_listed(Some(&touched));
        }
        self.engine.local_moves.clear();
        self.pending.clear();
        self.feed_paths.clear();
        self.feed_dirs.clear();
        self.conflicts.extend(report.conflicts.iter().cloned());
        // Any run while an alert waits (more files arriving) pushes it back: one alert for the whole burst.
        if !self.conflicts.is_empty() {
            self.alert_at = Instant::now() + CONFLICT_QUIET;
        }
        // A run that did nothing (the 2-minute walk) leaves no trace, or it would flood the log. The `scan` row holds
        // values only (path = mode, size = milliseconds, msg = "transfers problems"); the dialog words it.
        // A full scan is always logged with its cause, except the quiet 5-minute tick of providers without a feed.
        if report.transferred > 0 || !report.errors.is_empty() || (did_full && cause != "tick") {
            self.engine.db.log(
                "scan",
                &if did_full {
                    format!("full:{cause}")
                } else {
                    "paths".to_string()
                },
                Some(began.elapsed().as_millis() as u64),
                &format!("{} {}", report.transferred, report.errors.len()),
            );
        }
        self.engine.db.trim_log();
        // Cut short by Pause or Stop: the event that did it is next in the queue. Nothing is confirmed (no cursor, no
        // "up to date", no decision carried out). A full scan is read again in full when the account goes on; a run of
        // some paths only needs those paths again, not a listing of the whole cloud.
        if report.cancelled {
            let (again_full, again) = after_cancel(did_full, ran);
            // `full` is still as the run found it (events are only read between runs).
            if again_full {
                mark(&mut self.full, &mut self.why, "resume");
            }
            if !again_full {
                self.feed_paths.extend(again);
                self.feed_dirs.extend(ran_dirs);
            }
            self.walk = false;
            let engine = &mut self.engine;
            (engine.confirmed_deletes, engine.confirmed_paths, engine.restore) = (None, None, false);
            return;
        }
        // Only a whole scan with nothing global wrong counts: after a stop, a cut or a failed listing the next start
        // must scan again. A file that failed does not hold it back: it is retried by its path.
        if (self.full || self.rules_run) && self.excluded_pending && settled(&report) {
            let _ = self.engine.db.set_meta("excluded", &self.excluded_key);
            self.excluded_pending = false;
        }
        // A stopped run of the rules confirms its key only as a whole, so it is answered by a full scan.
        let rerunnable = !did_full && !std::mem::take(&mut self.rules_run);
        (self.full, self.walk) = (false, false);
        if did_full {
            self.last_full_end = Some(Instant::now());
        }
        let engine = &mut self.engine;
        (engine.confirmed_deletes, engine.confirmed_paths, engine.restore) = (None, None, false);
        if let Some((deletes, known, paths)) = &report.aborted {
            // Written before the status goes out, so a quit right after the card shows it still finds it.
            let h = Held {
                deletes: *deletes,
                known: *known,
                paths: paths.clone(),
                all: report.aborted_paths.clone(),
                decision: None,
            };
            h.save(&self.engine.db);
            (self.held, self.resolution) = (Some(h), None);
            self.held_rerun = rerunnable.then(|| (ran.clone(), ran_dirs.clone()));
        } else if self.resolution.is_some_and(|d| carried_out(d, &report)) {
            self.resolution = None;
            let _ = self.engine.db.del_meta("held");
            self.held = None;
        }
        if report.aborted.is_none() {
            self.retry.dirs_ran(&ran_dirs);
            // A decision still pending (see `carried_out`) is not carried out by the paths that failed in it: its
            // retry is a full scan.
            let pending_decision = self.resolution.is_some();
            self.retry
                .finish_run(&report, &ran, did_full, pending_decision, Instant::now());
            // Like `Retry::record`: a whole comparison that worked says what failed; otherwise only the paths it ran.
            self.files
                .finish(&report.failed, &ran, did_full && !report.has_global_failure());
            if did_full {
                self.retry.cool_down(began.elapsed(), Instant::now());
            }
        }
        // A full scan replaced the folder map with the cloud's own listing, which includes these.
        if did_full && settled(&report) {
            self.dir_adds.clear();
        }
        if self
            .retry
            .persist_with(&self.engine.db, &report, self.new_cursor.as_deref(), &self.dir_adds)
        {
            (self.new_cursor, self.dir_adds) = (None, Vec::new());
        }
        let mut status = summary(&report);
        match &status {
            Status::Error(e) | Status::Problems(e, _) => self.last_error = Some(e.clone()),
            // A run with nothing to do (a walk, a feed batch) must not clear the error of a run that failed and is
            // still waiting for its retry: "Up to date" while files are not synced is a lie.
            Status::Idle(_) if !self.retry.idle() => {
                if let Some(e) = &self.last_error {
                    status = Status::Error(e.clone());
                }
            }
            Status::Idle(_) => {
                // The error card is replaced by a good one: the log says when, or a green card after errors is a riddle.
                if self.last_error.take().is_some() {
                    self.engine.db.log("ok", "", None, "");
                }
            }
            _ => self.last_error = None,
        }
        (self.on_status)(status);
        give_back_memory();
    }
}

/// glibc keeps the pages a scan freed, so the process stayed at its peak (58 -> 107 MB over a session).
fn give_back_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: plain glibc call, no pointers; safe from any thread.
        unsafe { malloc_trim(0) };
    }
}

/// The rules file's text: empty when there is none. Any other failure is an error, never "no rules".
fn read_rules(root: &Path) -> Result<String, String> {
    match std::fs::read_to_string(root.join(RULES)) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("{RULES}: {e}")),
    }
}

fn summary(r: &Report) -> Status {
    if let Some((deletes, known, paths)) = &r.aborted {
        return Status::Stopped(*deletes, *known, paths.clone());
    }
    let Some(e) = r.errors.first() else {
        return Status::Idle(now_secs());
    };
    let e = e.chars().take(140).collect::<String>();
    if r.errors.len() > 1 {
        Status::Problems(e, r.errors.len())
    } else {
        Status::Error(e)
    }
}

/// `abs` relative to the synced folder, as a `/` path; `None` for the folder itself and for ignored names.
fn rel(root: &Path, abs: &Path) -> Option<String> {
    let r = abs.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for c in r.components() {
        let c = c.as_os_str().to_str()?;
        if ignored(c) {
            return None;
        }
        parts.push(c);
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn syncing() -> Status {
    Status::Syncing(Progress::default(), 0.0)
}

/// While a run works: once a second, tell the UI which file is moving and how fast. Silent when nothing changed
/// (and while the run has not planned anything yet), so an idle account costs no rclone calls.
fn ticker(rc: &Rclone, group: &str, progress: &Mutex<Progress>, on_status: &dyn Fn(Status), over: &AtomicBool) {
    let (mut last, start) = (None, std::time::Instant::now());
    while !over.load(Ordering::Relaxed) {
        // Short naps, so a finished run is not held up for a whole second.
        for _ in 0..10 {
            if over.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let mut p = progress.lock().map(|g| g.clone()).unwrap_or_default();
        if p.total == 0 && p.phase == Phase::Transfer {
            continue;
        }
        // Listing and comparing move no bytes: the clock is what shows the card is alive, and no rclone call is needed.
        let speed = if p.phase == Phase::Transfer {
            rc.speed(group).unwrap_or(0.0)
        } else {
            p.secs = start.elapsed().as_secs();
            0.0
        };
        let now = Some((p.clone(), speed));
        if now != last {
            on_status(Status::Syncing(p, speed));
            last = now;
        }
    }
}

/// One sleep per interval, not one per second: an idle account costs no wake-ups in between. The thread ends at its
/// next tick after the worker is gone (the channel is closed), so a stopped account leaves one sleeping thread for at
/// most `every`.
fn timer(tx: Sender<Event>, every: Duration, make: fn() -> Event) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(every);
            if tx.send(make()).is_err() {
                return;
            }
        }
    });
}

/// Stops the feed's poller when the worker ends, however it ends.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Tells the ticker the run is over when dropped, also while unwinding from a panic.
struct EndRun<'a>(&'a AtomicBool);

impl Drop for EndRun<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// The row a full scan leaves when it *starts* (msg `start`; the finished one comes after it): a long scan, or one that
/// never ends, still shows why it began. The quiet 5-minute `tick` is left out, as at the end (it would add ~288 a day).
fn log_scan_start(db: &Db, cause: &str) {
    if cause != "tick" {
        db.log("scan", &format!("full:{cause}"), None, "start");
    }
}

/// Asks for a full scan; the first cause stays the one the log shows.
fn mark(full: &mut bool, why: &mut &'static str, cause: &'static str) {
    if !*full {
        *why = cause;
    }
    *full = true;
}

/// A due retry joins the queues: a full scan, or the failed paths (with the feed's, so never dropped as an echo of our
/// own write) and the failed cloud folders (listed alone). Once: `take_due` clears the timer, the run's `record`
/// sets it again if something failed.
fn take_retry(
    retry: &mut Retry,
    now: Instant,
    (full, why): (&mut bool, &mut &'static str),
    feed_paths: &mut BTreeSet<String>,
    feed_dirs: &mut BTreeSet<String>,
) {
    match retry.take_due(now) {
        Some(Due::Full) => mark(full, why, "retry"),
        Some(Due::Paths(p)) => {
            feed_paths.extend(p);
            feed_dirs.extend(retry.dirs.iter().cloned());
        }
        None => {}
    }
}

/// True when anything is queued that a run must look at. A cloud folder alone is enough: its listing is the run.
fn run_wanted(
    full: bool,
    walk: bool,
    pending: &BTreeSet<String>,
    feed_paths: &BTreeSet<String>,
    feed_dirs: &BTreeSet<String>,
) -> bool {
    full || walk || !pending.is_empty() || !feed_paths.is_empty() || !feed_dirs.is_empty()
}

/// What queued up on a held account is bounded: past `RETRY_PATHS_MAX` it is dropped (true) for a full scan.
fn drop_overflow(
    pending: &mut BTreeSet<String>,
    feed_paths: &mut BTreeSet<String>,
    feed_dirs: &mut BTreeSet<String>,
    moves: &mut Vec<(String, String)>,
) -> bool {
    let over = pending.len() + feed_paths.len() + feed_dirs.len() + moves.len() > RETRY_PATHS_MAX;
    if over {
        pending.clear();
        feed_paths.clear();
        feed_dirs.clear();
        moves.clear();
    }
    over
}

/// True when a run that was not stopped or cut short has carried out the held decision. "Delete them" survives a file
/// that failed: its retry is an ordinary delete, which the guard judges. "Restore" does not: without the decision a
/// file still missing reads as deleted, and the retry would delete the very copy to restore from.
fn carried_out(d: Decision, r: &Report) -> bool {
    match d {
        Decision::Delete => !r.has_global_failure() && r.aborted.is_none() && !r.cancelled,
        Decision::Restore => clean(r) && r.later.is_empty(),
    }
}

/// What a cut-short run leaves to do:`(scan everything, paths to look at again)`. A cut-off full scan starts over; a
/// run of some paths only needs those paths again, not a listing of the whole cloud.
fn after_cancel(did_full: bool, ran: Vec<String>) -> (bool, Vec<String>) {
    if did_full { (true, Vec::new()) } else { (false, ran) }
}

/// What an unfinished listing must forget after a feed event: `None` = everything. Only Dropbox reports paths; the
/// others report ids, so any change may be anywhere.
fn feed_touched(dropbox: bool, paths: &[String], dirs: &[String]) -> Option<Vec<String>> {
    dropbox.then(|| paths.iter().chain(dirs).cloned().collect())
}

/// True when a run of some paths may have changed the cloud, so the folders an unfinished listing kept are out of
/// date. A full scan is not one (its listing is the truth), nor is a walk that found no paths.
fn run_changes_cloud(did_full: bool, ran: &[String], ran_dirs: &[String]) -> bool {
    !did_full && !(ran.is_empty() && ran_dirs.is_empty())
}

/// True when a full scan may confirm the unchecked-folders key: it was whole (not stopped or cut short) and nothing
/// that is not about one file went wrong. A file that failed is retried by its path, and the failures that matter to
/// this key (a folder that could not be trashed) are not about one file, so one stuck file cannot keep it open and
/// cost a listing of the whole cloud at every restart.
fn settled(r: &Report) -> bool {
    !r.has_global_failure() && r.aborted.is_none() && !r.cancelled
}

/// True when a run finished with nothing wrong and nothing cut short: only then may it clear a held decision. After an error, a stop or a Pause, the next scan must read it all again. A skipped
/// path (two names that differ only by case) is a state of the tree, not a failure: it is looked at again by every
/// full scan, and counting it here would keep a permanent clash from ever confirming anything.
fn clean(r: &Report) -> bool {
    r.errors.len() <= r.skipped && r.aborted.is_none() && !r.cancelled
}

/// Dropbox's feed spells only the last part of a path reliably (`path_display`: its folders may be in the case of an
/// older name). The engine compares exact paths, so `docs/Work/b.txt` for the synced `Docs/Work/b.txt` would find no
/// row, and a new `docs/New` would be made beside `Docs/`. The folder part is put into the spelling the DB knows
/// (only when that is the one case-insensitive match); the last part stays as reported.
fn respell_dropbox(db: &Db, paths: &mut Vec<String>) {
    fn canon(db: &Db, dir: &str, cache: &mut std::collections::HashMap<String, String>) -> String {
        if let Some(c) = cache.get(dir) {
            return c.clone();
        }
        let given = match dir.rsplit_once('/') {
            Some((up, name)) => format!("{}/{name}", canon(db, up, cache)),
            None => dir.to_string(),
        };
        let known = db.dirs_ci(&given.to_ascii_lowercase()).unwrap_or_default();
        let same: Vec<&String> = known
            .iter()
            .filter(|k| k.to_lowercase() == given.to_lowercase())
            .collect();
        let c = match same.as_slice() {
            [one] => (*one).clone(),
            _ => given,
        };
        cache.insert(dir.to_string(), c.clone());
        c
    }
    let mut cache = std::collections::HashMap::new();
    for p in paths.iter_mut() {
        if let Some((dir, last)) = p.rsplit_once('/') {
            let c = canon(db, dir, &mut cache);
            if c != dir {
                *p = format!("{c}/{last}");
            }
        }
    }
    paths.sort();
    paths.dedup();
}

/// How often `wake_watch` looks at the clocks, and how far the wall clock must run ahead to mean "it slept".
const WAKE_CHECK: Duration = Duration::from_secs(20);
const SLEPT: Duration = Duration::from_secs(60);

/// On Linux `Instant` stops during a suspend and `SystemTime` does not. A clock set forward looks the same, which
/// costs one extra poll.
fn slept(wall: Duration, running: Duration) -> bool {
    wall > running + SLEPT
}

/// Sends `Woke` after a suspend: the connection a long poll waits on is then dead, and it would take up to its
/// timeout to notice.
fn wake_watch(tx: Sender<Event>, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let (wall, running) = (SystemTime::now(), Instant::now());
            std::thread::sleep(WAKE_CHECK);
            if slept(wall.elapsed().unwrap_or_default(), running.elapsed()) && tx.send(Event::Woke).is_err() {
                return;
            }
        }
    });
}

/// Starts a poller: `(cursor, need_root, woke)`. `None` for a provider without a feed.
type RestartFeed = Box<dyn Fn(Option<String>, bool, bool) -> Option<Arc<Feeding>>>;

/// What the worker shares with one poller.
struct Feeding {
    /// Another poller took over: this one ends and says nothing more.
    retired: AtomicBool,
    /// The cursor the poller has reached, where its successor starts.
    cursor: Mutex<Option<String>>,
}

/// After a wake the network takes a few seconds to come back: this many failed polls are retried quickly and quietly.
const QUICK_TRIES: u32 = 6;

/// `(wait, warn)` after failure number `n` (0 = the first). Exponential: 30 s, 60 s, ... 10 min, since quota errors
/// (rclone's shared Google client id) get worse if every client keeps retrying at a fixed pace; never sooner than the
/// service asked. Warns from the third failure in a row, not the first: a 429 or a network blip heals by itself, and
/// shown on the card and logged as a problem it stayed for hours after it had.
fn back_off(n: u32, quick: bool, asked: u64) -> (Duration, bool) {
    match n.checked_sub(if quick { QUICK_TRIES } else { 0 }) {
        None => (Duration::from_secs(asked.clamp(5, 600)), false),
        Some(n) => (Duration::from_secs((30u64 << n.min(5)).max(asked).min(600)), n >= 2),
    }
}

/// Runs the provider's feed: long polls (Dropbox) or polls every 30 s, and hands the changes to the worker.
/// `woke`: it replaces a poller after a suspend.
fn poller(
    mut feed: Box<dyn delta::RemoteChanges>,
    link: Arc<Feeding>,
    tx: Sender<Event>,
    stop: Arc<AtomicBool>,
    need_root: bool,
    woke: bool,
) {
    std::thread::spawn(move || {
        let over = || stop.load(Ordering::Relaxed) || link.retired.load(Ordering::Relaxed);
        let sleep = |d: Duration| {
            let end = Instant::now() + d;
            while Instant::now() < end && !over() {
                std::thread::sleep(Duration::from_millis(500).min(d));
            }
        };
        // Drive and OneDrive report parents by id: the id of the cloud's root tells the synced tree's files apart.
        let mut root_failures = 0u32;
        while need_root && !over() {
            match feed.root_id() {
                Ok(id) => {
                    let _ = tx.send(Event::Root(id));
                    break;
                }
                Err(e) => {
                    let asked = delta::retry_hint(&e).unwrap_or_default().as_secs();
                    let (wait, warn) = back_off(root_failures, woke, asked);
                    if warn && !over() {
                        let _ = tx.send(Event::Warn(format!("feed: {e}")));
                    }
                    sleep(wait);
                    root_failures += 1;
                }
            }
        }
        let mut cursor = link.cursor.lock().map(|c| c.clone()).unwrap_or_default();
        // Consecutive failures so far (`None` = the last step worked).
        let mut failures: Option<u32> = None;
        // The old poller may have left an error on the card: the first success clears it.
        let mut announce = woke;
        while !over() {
            let step = match &cursor {
                // No cursor yet: take one *before* the first full scan, so nothing that changes during it is missed.
                None => feed.start().map(|c| {
                    cursor = Some(c.clone());
                    Some(Event::Reset(c))
                }),
                Some(c) => feed.poll(c).and_then(|p| match p {
                    Poll::Changes(ch, next) => {
                        cursor = Some(next.clone());
                        Ok((!ch.is_empty()).then_some(Event::Remote(ch, next)))
                    }
                    Poll::Reset => feed.start().map(|c| {
                        cursor = Some(c.clone());
                        Some(Event::Reset(c))
                    }),
                }),
            };
            // The answer of a poll that was waiting while it was replaced.
            if over() {
                return;
            }
            match step {
                Ok(ev) => {
                    // Back after an error: the card still shows the old message. The cursor did not move while the
                    // feed failed, so nothing was missed and no scan is needed (a listing of the whole cloud takes
                    // minutes after any network blip): a local walk is enough to clear the message.
                    let healed = failures.take().is_some() | std::mem::take(&mut announce);
                    if let Some(ev) = ev.or_else(|| healed.then_some(Event::Recovered))
                        && tx.send(ev).is_err()
                    {
                        return;
                    }
                    // Only now: a successor must not start past changes that never reached the worker.
                    if let Ok(mut c) = link.cursor.lock() {
                        c.clone_from(&cursor);
                    }
                    sleep(feed.idle());
                }
                Err(e) => {
                    let n = failures.map_or(0, |n: u32| n + 1);
                    failures = Some(n);
                    let asked = delta::retry_hint(&e).unwrap_or_default().as_secs();
                    let (wait, warn) = back_off(n, woke && announce, asked);
                    if warn {
                        let _ = tx.send(Event::Warn(format!("feed: {e}")));
                    }
                    sleep(wait);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_one_shot_run_uses_the_feed_only_with_a_fresh_cursor_under_the_same_settings() {
        let now = 100_000;
        assert!(use_feed(Some("c"), true, false, Some(now - 60), now));
        assert!(!use_feed(None, true, false, Some(now - 60), now), "no cursor");
        assert!(
            !use_feed(Some("c"), false, false, Some(now - 60), now),
            "settings changed"
        );
        assert!(
            !use_feed(Some("c"), true, true, Some(now - 60), now),
            "a stop answer is carried out"
        );
        assert!(!use_feed(Some("c"), true, false, None, now), "no full scan yet");
        assert!(
            !use_feed(Some("c"), true, false, Some(now - ONCE_FULL_EVERY), now),
            "a day old"
        );
        assert!(
            !use_feed(Some("c"), true, false, Some(now + 5), now),
            "a clock set back"
        );
    }

    #[test]
    fn feed_paths_are_made_relative_to_the_pairs_folder() {
        let at = |p: &str, removed| Change {
            path: Some(p.into()),
            removed,
            ..Default::default()
        };
        let got = relative_to(
            vec![
                at("Photos/Sub", false),
                at("Photos/sub/a.txt", false),
                at("photos/SUB/x/b.txt", true),
                at("Photos/Other/c.txt", false),
                at("Photos", false),
            ],
            "Photos/Sub",
        );
        let paths: Vec<_> = got.iter().map(|c| c.path.clone().unwrap()).collect();
        assert_eq!(paths, ["a.txt", "x/b.txt"]);
        assert!(got[1].removed, "deletions are kept");
        let all = relative_to(vec![at("a/b.txt", false)], "");
        assert_eq!(all[0].path.as_deref(), Some("a/b.txt"));
    }

    #[test]
    fn only_a_wall_clock_far_ahead_means_it_slept() {
        let s = Duration::from_secs;
        assert!(slept(s(3600), s(20)));
        assert!(!slept(s(20), s(20)), "a normal wait");
        assert!(!slept(s(50), s(20)), "a small clock correction");
        assert!(!slept(s(0), s(20)), "a clock set back");
    }

    #[test]
    fn after_a_wake_the_first_failures_are_retried_quickly_and_quietly() {
        let s = Duration::from_secs;
        assert_eq!(back_off(0, true, 0), (s(5), false));
        assert_eq!(back_off(QUICK_TRIES - 1, true, 0), (s(5), false));
        assert_eq!(back_off(QUICK_TRIES, true, 0), (s(30), false));
        assert_eq!(back_off(QUICK_TRIES + 2, true, 0), (s(120), true));
        assert_eq!(
            back_off(0, true, 90),
            (s(90), false),
            "never sooner than the service asked"
        );
        assert_eq!(back_off(0, false, 0), (s(30), false));
        assert_eq!(back_off(9, false, 0), (s(600), true));
    }

    #[test]
    fn a_second_worker_on_the_same_folder_is_refused_until_the_first_lets_go() {
        let root = std::env::temp_dir().join(format!("fastsync-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let first = lock_folder(&root).unwrap();
        // A second open file description (what another process has) is refused, not waited for.
        let err = lock_folder(&root).unwrap_err();
        assert!(err.contains("another FastSync"), "{err}");
        drop(first);
        assert!(lock_folder(&root).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_private_lock_is_one_per_folder() {
        let base = std::env::temp_dir().join(format!("fastsync-plock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (a, b, locks) = (base.join("a"), base.join("b"), base.join("locks"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let first = lock_private(&a, &locks).unwrap();
        assert!(lock_private(&a, &locks).unwrap_err().contains("another FastSync"));
        assert!(lock_private(&b, &locks).is_ok());
        drop(first);
        assert!(lock_private(&a, &locks).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn claiming_the_folder_clears_the_temp_folder_only_while_holding_the_lock() {
        let root = std::env::temp_dir().join(format!("fastsync-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (db, tmp) = (Db::memory().unwrap(), root.join(crate::engine::HIDDEN).join("tmp"));
        let held = lock_folder(&root).unwrap();
        std::fs::create_dir_all(&tmp).unwrap();
        // Another install owns the folder: its downloads in `tmp` stay.
        assert!(claim_folder(&root, &db).is_err() && tmp.exists());
        drop(held);
        let _lock = claim_folder(&root, &db).unwrap();
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_synced_path_gone_from_the_disk_starts_the_local_delete_hold() {
        let root = std::env::temp_dir().join(format!("fastsync-removes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("here")).unwrap();
        std::fs::write(root.join("kept.txt"), "x").unwrap();
        let db = Db::memory().unwrap();
        let sig = crate::decide::Sig { size: 1, mtime: 1 };
        for p in ["kept.txt", "gone.txt"] {
            db.set(
                p,
                &crate::decide::Base {
                    local: sig,
                    remote: sig,
                },
                "",
            )
            .unwrap();
        }
        db.add_dir_row("here").unwrap();
        db.add_dir_row("gone-dir").unwrap();
        let s = |p: &str| vec![p.to_string()];
        assert!(removes_synced(&root, &db, &s("gone.txt")), "a synced file that is gone");
        assert!(
            removes_synced(&root, &db, &s("gone-dir")),
            "a synced folder that is gone"
        );
        assert!(!removes_synced(&root, &db, &s("kept.txt")), "still there");
        assert!(!removes_synced(&root, &db, &s("here")), "a folder still there");
        assert!(
            !removes_synced(&root, &db, &s("never-synced.txt")),
            "no row, nothing to protect"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dropbox_feed_paths_get_the_folder_spelling_the_db_knows() {
        let db = Db::memory().unwrap();
        db.add_dir_row("Docs").unwrap();
        db.add_dir_row("Docs/Work").unwrap();
        let mut p: Vec<String> = ["docs/work/b.txt", "docs/New", "other/x", "top.txt"]
            .map(String::from)
            .into();
        respell_dropbox(&db, &mut p);
        // The last part stays as reported; an unknown folder is left alone.
        assert_eq!(p, ["Docs/New", "Docs/Work/b.txt", "other/x", "top.txt"]);
        // Two known spellings: no guess.
        db.add_dir_row("docs").unwrap();
        let mut p = vec!["DOCS/a.txt".to_string()];
        respell_dropbox(&db, &mut p);
        assert_eq!(p, ["DOCS/a.txt"]);
    }

    #[test]
    fn a_change_of_rules_is_looked_at_by_path_unless_only_everything_can_say() {
        let db = Db::memory().unwrap();
        let sig = crate::decide::Sig { size: 1, mtime: 1 };
        for p in ["a.log", "keep.txt", "gen/api/x.rs"] {
            db.set(
                p,
                &crate::decide::Base {
                    local: sig,
                    remote: sig,
                },
                "",
            )
            .unwrap();
        }
        let rules = |t: &str| Rules::parse(t);
        // A rule added: the synced files it now hides are the paths (the run makes cloud deletes of them).
        let (paths, dirs) = rules_delta(&rules(""), &rules("*.log\n"), &db).unwrap();
        assert_eq!((paths, dirs), (vec!["a.log".to_string()], vec![]));
        // A literal rule removed: that name is looked at and its cloud folder listed.
        let (paths, dirs) = rules_delta(&rules("gen/api\n"), &rules(""), &db).unwrap();
        assert_eq!(
            (paths, dirs),
            (vec!["gen/api".to_string()], vec!["gen/api".to_string()])
        );
        // A wildcard removed: it could show anything.
        assert!(rules_delta(&rules("*.log\n"), &rules(""), &db).is_none());
        // The text saved with the last settled scan: a changed list of unchecked folders or no key is a full scan.
        db.set_meta("excluded", "x\n\0\n*.log\n").unwrap();
        assert!(rules_since_last_scan(&db, "x", &rules("*.log\n*.tmp\n")).is_some());
        assert!(rules_since_last_scan(&db, "y", &rules("*.log\n*.tmp\n")).is_none());
        db.set_meta("excluded", "").unwrap();
        assert!(rules_since_last_scan(&db, "", &rules("")).is_none());
    }

    #[test]
    fn a_hold_for_many_deletions_ends_with_the_next_batch_a_due_scan_or_the_time() {
        let now = Instant::now();
        let later = Some(now + Duration::from_secs(60));
        assert!(hold_over(None, false, false, now));
        assert!(!hold_over(later, false, false, now));
        assert!(hold_over(later, true, false, now), "the next batch");
        assert!(hold_over(later, false, true, now), "a full scan is due anyway");
        assert!(hold_over(later, false, false, now + Duration::from_secs(61)));
    }

    #[test]
    fn the_first_cause_of_a_full_scan_is_the_one_logged() {
        let (mut full, mut why) = (false, "rescan");
        mark(&mut full, &mut why, "now");
        mark(&mut full, &mut why, "feed");
        assert!(full);
        assert_eq!(why, "now");
        // A scan that ran resets `full`: the next cause counts again.
        full = false;
        mark(&mut full, &mut why, "feed");
        assert_eq!(why, "feed");
    }

    #[test]
    fn a_rules_file_that_cannot_be_read_is_an_error_not_no_rules() {
        let dir = std::env::temp_dir().join(format!("fastsync-rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_rules(&dir), Ok(String::new()));
        std::fs::write(dir.join(RULES), "node_modules\n").unwrap();
        assert_eq!(read_rules(&dir), Ok("node_modules\n".into()));
        // UTF-16 with a BOM, as a Windows editor can save it.
        std::fs::write(dir.join(RULES), [0xff, 0xfe, b'a', 0, b'\n', 0]).unwrap();
        assert!(read_rules(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_held_run_survives_the_db_and_a_bad_value_still_holds() {
        let db = Db::memory().unwrap();
        assert_eq!(Held::load(&db), None);
        let h = Held {
            deletes: 84,
            known: 92,
            paths: vec!["a/b.txt".into(), "odd\nname".into()],
            all: vec!["a/b.txt".into(), "odd\nname".into(), "c".into()],
            decision: Some(Decision::Restore),
        };
        h.save(&db);
        assert_eq!(Held::load(&db), Some(h));
        // A hold saved before `all` existed still loads, with only its count to go by.
        db.set_meta("held", r#"{"deletes":3,"known":9,"paths":["x"]}"#).unwrap();
        assert_eq!(Held::load(&db).map(|h| h.all), Some(Vec::new()));
        // A value that cannot be read must not release the account.
        db.set_meta("held", "not json").unwrap();
        assert_eq!(Held::load(&db), Some(Held::default()));
        db.del_meta("held").unwrap();
        assert_eq!(Held::load(&db), None);
    }

    #[test]
    fn watch_fix_raises_the_limit() {
        assert!(watch_fix_command(8192).contains("=524288 "));
        assert!(watch_fix_command(1_048_576).contains("=2097152 "));
    }

    #[test]
    fn watcher_paths_are_relative_and_skip_temp_files() {
        let root = Path::new("/home/u/Sync");
        assert_eq!(rel(root, Path::new("/home/u/Sync/a/b.txt")).as_deref(), Some("a/b.txt"));
        assert_eq!(rel(root, root), None);
        assert_eq!(rel(root, Path::new("/home/u/Sync/.fastsync/trash/x")), None);
        assert_eq!(rel(root, Path::new("/home/u/Sync/x.partial")), None);
        assert_eq!(rel(root, Path::new("/elsewhere/x")), None);
    }

    #[test]
    fn retries_back_off_up_to_half_an_hour() {
        let secs = |n| retry_after(n).as_secs();
        assert_eq!((secs(1), secs(2), secs(3), secs(5)), (60, 120, 240, 960));
        assert_eq!((secs(6), secs(7), secs(1000)), (1800, 1800, 1800));
    }

    /// A run whose given paths failed, and one that failed in a way only a full scan can retry (a listing).
    fn failed(paths: &[&str]) -> Report {
        let mut r = Report::default();
        for p in paths {
            r.fail(p, "boom");
        }
        r
    }
    fn global() -> Report {
        let mut r = Report::default();
        r.errors.push("listing the cloud failed".into());
        r
    }
    fn s(p: &[&str]) -> Vec<String> {
        p.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn a_failed_path_is_retried_alone_and_a_clean_run_of_other_paths_does_not_cancel_it() {
        let (mut r, t0) = (Retry::default(), Instant::now());
        let secs = Duration::from_secs;
        r.record(&failed(&["a"]), &s(&["a"]), false, t0);
        assert!(!r.full, "one failed file is no reason to list the cloud");
        assert!(
            r.may_confirm(&failed(&["a"])),
            "the cursor moves on: the path is remembered"
        );
        // Another change arrives and syncs fine before the retry is due.
        r.record(&Report::default(), &s(&["b"]), false, t0 + secs(10));
        assert_eq!(r.take_due(t0 + secs(30)), None);
        // Due: taken once, and it names just the failed path.
        assert_eq!(r.take_due(t0 + secs(61)), Some(Due::Paths(s(&["a"]))));
        assert_eq!(r.take_due(t0 + secs(62)), None);
        // It fails again: a longer wait, still no full scan.
        r.record(&failed(&["a"]), &s(&["a"]), false, t0 + secs(62));
        assert_eq!(r.wait(t0 + secs(62)), Some(secs(120)));
        assert!(!r.full);
        // It works: nothing is left.
        r.record(&Report::default(), &s(&["a"]), false, t0 + secs(200));
        assert!(r.wait(t0 + secs(200)).is_none() && r.paths.is_empty());
        assert_eq!(r.fails, 0);
    }

    #[test]
    fn what_only_a_full_scan_can_retry_holds_the_cursor_until_one_is_clean() {
        let (mut r, t0) = (Retry::default(), Instant::now());
        let secs = Duration::from_secs;
        r.record(&global(), &[], true, t0);
        assert!(r.full && !r.may_confirm(&global()));
        assert_eq!(r.take_due(t0 + secs(61)), Some(Due::Full));
        // A clean run of some paths in between ends nothing, and may not confirm the cursor.
        r.record(&Report::default(), &s(&["x"]), false, t0 + secs(70));
        assert!(r.full && !r.may_confirm(&Report::default()));
        // A clean full scan does, and forgets the paths it compared again.
        r.paths.insert("old".into());
        r.record(&failed(&["c"]), &[], true, t0 + secs(100));
        assert!(!r.full);
        assert_eq!(
            r.paths.iter().collect::<Vec<_>>(),
            ["c"],
            "what failed is what the scan says failed"
        );
        r.record(&Report::default(), &[], true, t0 + secs(200));
        assert!(r.paths.is_empty() && r.wait(t0 + secs(200)).is_none());
        assert!(r.may_confirm(&Report::default()));
    }

    #[test]
    fn a_file_that_changed_under_its_transfer_is_retried_soon_without_backing_off() {
        let (mut r, t0) = (Retry::default(), Instant::now());
        let mut rep = Report::default();
        rep.later.push("log.txt".into());
        r.record(&rep, &s(&["log.txt"]), false, t0);
        assert_eq!(r.fails, 0, "an edit is no failure");
        assert_eq!(r.wait(t0), Some(RETRY_AFTER));
        assert_eq!(r.take_due(t0 + RETRY_AFTER), Some(Due::Paths(s(&["log.txt"]))));
        // It changed again under the retry: a database or an image never stops, so the wait doubles, up to 30 minutes.
        let t1 = t0 + RETRY_AFTER;
        r.record(&rep, &s(&["log.txt"]), false, t1);
        assert_eq!(r.wait(t1), Some(RETRY_AFTER * 2));
        let mut t = t1;
        for _ in 0..10 {
            t += RETRY_MAX;
            assert!(r.take_due(t).is_some());
            r.record(&rep, &s(&["log.txt"]), false, t);
        }
        assert_eq!(r.wait(t), Some(RETRY_MAX));
        assert_eq!(r.fails, 0);
        // Another file that really failed is not held back by it.
        let mut both = failed(&["a"]);
        both.later.push("log.txt".into());
        r.record(&both, &s(&["a", "log.txt"]), false, t);
        assert_eq!(r.wait(t), Some(retry_after(1)));
        // Once it settles, the back-off starts over.
        r.record(&Report::default(), &s(&["a", "log.txt"]), false, t);
        assert!(r.wait(t).is_none() && r.later_fails == 0);
    }

    #[test]
    fn what_an_unfinished_listing_forgets() {
        let (p, d) = (s(&["A/x.txt"]), s(&["B"]));
        assert_eq!(
            feed_touched(true, &p, &d),
            Some(s(&["A/x.txt", "B"])),
            "Dropbox names the paths"
        );
        assert_eq!(feed_touched(false, &p, &d), None, "ids: everything goes");
        // A path run (an upload may be under way) forgets; a full scan and an idle walk do not.
        assert!(run_changes_cloud(false, &p, &[]) && run_changes_cloud(false, &[], &d));
        assert!(!run_changes_cloud(true, &p, &d) && !run_changes_cloud(false, &[], &[]));
    }

    #[test]
    fn a_failed_full_scan_waits_at_least_as_long_as_it_ran() {
        let (mut r, t0) = (Retry::default(), Instant::now());
        let mut rep = Report::default();
        rep.errors.push("listing the cloud failed".into());
        r.record(&rep, &[], true, t0);
        r.cool_down(Duration::from_secs(200), t0);
        assert_eq!(r.wait(t0), Some(Duration::from_secs(200)));
        r.cool_down(Duration::from_secs(600), t0);
        assert_eq!(
            r.wait(t0),
            Some(COOL_DOWN_MAX),
            "capped: the folders it listed are kept"
        );
        // A retry of paths is not stretched.
        let mut p = Retry::default();
        p.record(&failed(&["a"]), &s(&["a"]), false, t0);
        p.cool_down(Duration::from_secs(600), t0);
        assert_eq!(p.wait(t0), Some(retry_after(1)));
    }

    #[test]
    fn what_the_loop_does_after_a_run_follows_these_rules() {
        let (mut r, t0) = (Retry::default(), Instant::now());
        // A failed file: retried alone, the cursor may move on (it is remembered).
        r.finish_run(&failed(&["a"]), &s(&["a"]), false, false, t0);
        assert!(!r.full && r.may_confirm(&failed(&["a"])));
        // A decision still unconfirmed after errors: the retry is a full scan.
        r.finish_run(&failed(&["a"]), &[], true, true, t0);
        assert!(r.full && r.paths.is_empty());
        assert_eq!(r.take_due(t0 + Duration::from_secs(121)), Some(Due::Full));
        // A cut-off run: a full scan starts over, a run of some paths only looks at those again.
        assert_eq!(after_cancel(true, s(&["x"])), (true, vec![]));
        assert_eq!(after_cancel(false, s(&["x", "y"])), (false, s(&["x", "y"])));
        // The unchecked-folders key is confirmed by a whole scan whose failures are all about single files...
        assert!(settled(&failed(&["a"])));
        assert!(settled(&Report::default()));
        // ...never by one that stopped, was cut short, or failed in a way that is not about one file.
        assert!(!settled(&global()));
        let cut = Report {
            cancelled: true,
            ..Default::default()
        };
        assert!(!settled(&cut));
        let stopped = Report {
            aborted: Some((1, 10, Vec::new())),
            ..Default::default()
        };
        assert!(!settled(&stopped));
    }

    #[test]
    fn too_many_failed_paths_become_a_full_scan() {
        let (mut r, t0) = (Retry::default(), Instant::now());
        let mut rep = Report::default();
        for i in 0..=RETRY_PATHS_MAX {
            rep.fail(&format!("p{i}"), "x");
        }
        r.record(&rep, &[], false, t0);
        assert!(r.full && r.paths.is_empty());
    }

    #[test]
    fn one_failed_file_ends_a_delete_decision_but_not_a_restore() {
        let r = failed(&["a"]);
        assert!(carried_out(Decision::Delete, &r) && !carried_out(Decision::Restore, &r));
        for d in [Decision::Delete, Decision::Restore] {
            assert!(carried_out(d, &Report::default()) && !carried_out(d, &global()));
        }
    }

    #[test]
    fn what_queues_on_a_held_account_is_kept_until_it_is_too_much() {
        let (mut a, mut b, mut c, mut m) = (
            BTreeSet::from(["x".to_string()]),
            BTreeSet::new(),
            BTreeSet::new(),
            vec![],
        );
        assert!(!drop_overflow(&mut a, &mut b, &mut c, &mut m) && a.len() == 1);
        b.extend((0..RETRY_PATHS_MAX).map(|i| i.to_string()));
        assert!(drop_overflow(&mut a, &mut b, &mut c, &mut m) && a.is_empty() && b.is_empty());
    }

    #[test]
    fn a_decision_that_failed_is_carried_out_by_a_full_scan_not_by_paths() {
        // Also what a changed unchecked-folders list or rules file needs: its full scan failed on one file, and the key
        // is only confirmed by a clean full scan, so the retry must be one.
        let (mut r, t0) = (Retry::default(), Instant::now());
        r.record(&failed(&["a"]), &[], true, t0);
        assert!(
            !r.full,
            "without a decision or key to confirm a failed file is retried alone"
        );
        r.escalate(t0);
        assert!(r.full && r.paths.is_empty());
        assert_eq!(r.take_due(t0 + RETRY_AFTER), Some(Due::Full));
        r.record(&Report::default(), &[], true, t0 + RETRY_AFTER);
        assert!(!r.full && r.wait(t0 + RETRY_AFTER).is_none());
    }

    #[test]
    fn the_cursor_is_written_after_the_failed_paths_and_never_without_them() {
        let (t0, cur) = (Instant::now(), Some("cursor-2"));
        // A failed file: the list is saved, then the cursor moves on.
        let db = Db::memory().unwrap();
        let mut r = Retry::default();
        r.finish_run(&failed(&["a"]), &s(&["a"]), false, false, t0);
        assert!(r.persist(&db, &failed(&["a"]), cur));
        assert_eq!(db.meta("cursor").unwrap().as_deref(), Some("cursor-2"));
        assert!(db.meta("retry").unwrap().is_some_and(|t| t.contains("\"a\"")));
        // The DB takes the cursor but refuses the failed paths: the cursor must stay where it was.
        let db = Db::memory().unwrap();
        db.set_meta("cursor", "cursor-1").unwrap();
        db.refuse_meta_key("retry");
        let mut r = Retry::default();
        r.finish_run(&failed(&["a"]), &s(&["a"]), false, false, t0);
        let folder = [("id".to_string(), "docs".to_string())];
        let add = [DirOp::Add("id".into(), "docs".into())];
        assert!(!r.persist_with(&db, &failed(&["a"]), cur, &add));
        assert_eq!(db.meta("cursor").unwrap().as_deref(), Some("cursor-1"));
        assert!(db.dirs().unwrap().is_empty(), "the folders wait with the cursor");
        // The folders a feed batch created are saved with the cursor that moves past them, and never over a row a full
        // scan wrote.
        let db = Db::memory().unwrap();
        let mut r = Retry::default();
        r.finish_run(&Report::default(), &[], false, false, t0);
        assert!(r.persist_with(&db, &Report::default(), cur, &add));
        assert_eq!(db.dirs().unwrap(), folder);
        db.add_dirs(&[("id".to_string(), "elsewhere".to_string())]).unwrap();
        assert_eq!(db.dirs().unwrap(), folder);
        // A failed listing needs a full scan: the cursor stays back whatever was saved.
        let db = Db::memory().unwrap();
        let mut r = Retry::default();
        r.finish_run(&global(), &[], true, false, t0);
        assert!(!r.persist(&db, &global(), cur) && db.meta("cursor").unwrap().is_none());
        // Nothing to remember and a clean run: the cursor moves.
        let db = Db::memory().unwrap();
        let mut r = Retry::default();
        r.finish_run(&Report::default(), &[], false, false, t0);
        assert!(r.persist(&db, &Report::default(), cur));
        // No cursor to confirm (the feed had nothing): nothing is written.
        assert!(!r.persist(&db, &Report::default(), None));
    }

    #[test]
    fn folder_ops_give_the_same_map_in_memory_and_in_the_db() {
        let ops = [
            DirOp::Add("A".into(), "docs".into()),
            DirOp::Add("B".into(), "docs/sub".into()),
            DirOp::Add("C".into(), "docs2".into()),
            DirOp::Move("docs".into(), "papers".into()),
            DirOp::Add("D".into(), "papers/sub/deep".into()),
            DirOp::Drop("papers/sub".into()),
        ];
        let mut mem = std::collections::HashMap::new();
        apply_dir_ops(&mut mem, &ops);
        let db = Db::memory().unwrap();
        save_dir_ops(&db, &ops).unwrap();
        let mut saved = db.dirs().unwrap();
        saved.sort();
        let mut want: Vec<_> = mem.into_iter().collect();
        want.sort();
        assert_eq!(saved, want);
        // `docs2` is not inside `docs`, and the dropped folder took what was below it.
        assert_eq!(
            saved,
            [
                ("A".to_string(), "papers".to_string()),
                ("C".to_string(), "docs2".to_string())
            ]
        );
        // Replayed after a failed batch: the same map.
        save_dir_ops(&db, &ops[3..]).unwrap();
        let mut again = db.dirs().unwrap();
        again.sort();
        assert_eq!(again[0], ("A".to_string(), "papers".to_string()));
    }

    #[test]
    fn a_db_that_cannot_take_the_failed_paths_keeps_the_cursor_back() {
        let db = Db::memory().unwrap();
        let (mut r, t0) = (Retry::default(), Instant::now());
        r.record(&failed(&["a"]), &[], false, t0);
        assert!(r.save(&db));
        // A DB that refuses the write: the meta table is gone.
        db.break_meta();
        r.record(&failed(&["a", "b"]), &[], false, t0);
        assert!(!r.save(&db), "the caller must not save the cursor then");
    }

    fn failed_dir(d: &str) -> Report {
        let mut r = Report::default();
        r.fail_dir(d, "boom");
        r
    }

    #[test]
    fn a_folder_that_could_not_be_listed_is_retried_alone_and_does_not_hold_the_cursor() {
        let (mut r, t0) = (Retry::default(), Instant::now());
        let rep = failed_dir("a/b");
        assert!(!rep.has_global_failure(), "one folder is no reason to list the cloud");
        r.record(&rep, &[], false, t0);
        assert!(!r.full && r.dirs.contains("a/b") && r.may_confirm(&rep));
        assert_eq!(r.take_due(t0 + RETRY_AFTER), Some(Due::Paths(vec![])));
        // Listed again and fine: gone from the retry.
        r.dirs_ran(&s(&["a/b"]));
        r.record(&Report::default(), &[], false, t0 + RETRY_AFTER);
        assert!(r.idle());
        // A clean full scan ends it too.
        r.record(&failed_dir("c"), &[], false, t0);
        r.record(&Report::default(), &[], true, t0 + RETRY_AFTER);
        assert!(r.idle());
    }

    #[test]
    fn failed_folders_survive_a_restart_and_a_retry_saved_by_an_older_release_still_loads() {
        let db = Db::memory().unwrap();
        let (mut r, t0) = (Retry::default(), Instant::now());
        r.record(&failed_dir("a/b"), &[], false, t0);
        assert!(r.save(&db));
        let back = Retry::load(&db);
        assert_eq!(back.dirs.iter().collect::<Vec<_>>(), ["a/b"]);
        // Without folders the text is the old two-part one, and that loads as before.
        db.set_meta("retry", r#"[false,["x.txt"]]"#).unwrap();
        let old = Retry::load(&db);
        assert!(!old.full && old.paths.contains("x.txt") && old.dirs.is_empty());
    }

    #[test]
    fn a_due_retry_queues_its_failed_folders_and_a_folder_alone_starts_a_run() {
        let (mut r, t0) = (Retry::default(), Instant::now());
        r.record(&failed_dir("a/b"), &[], false, t0);
        let (mut full, mut why) = (false, "rescan");
        let (mut paths, mut dirs) = (BTreeSet::new(), BTreeSet::new());
        // Not due yet: nothing queued, nothing to run.
        take_retry(&mut r, t0, (&mut full, &mut why), &mut paths, &mut dirs);
        assert!(!run_wanted(full, false, &BTreeSet::new(), &paths, &dirs));
        take_retry(&mut r, t0 + RETRY_AFTER, (&mut full, &mut why), &mut paths, &mut dirs);
        assert!(!full && paths.is_empty(), "no full scan for one folder");
        assert!(dirs.contains("a/b"));
        assert!(run_wanted(full, false, &BTreeSet::new(), &paths, &dirs));
    }

    #[test]
    fn a_due_full_retry_marks_a_full_scan() {
        let (mut r, t0) = (Retry::default(), Instant::now());
        r.record(&global(), &[], true, t0);
        let (mut full, mut why) = (false, "rescan");
        take_retry(
            &mut r,
            t0 + RETRY_AFTER,
            (&mut full, &mut why),
            &mut BTreeSet::new(),
            &mut BTreeSet::new(),
        );
        assert!(full);
        assert_eq!(why, "retry");
    }

    #[test]
    fn a_db_that_cannot_take_a_failed_folder_keeps_the_cursor_back() {
        let db = Db::memory().unwrap();
        let (mut r, t0) = (Retry::default(), Instant::now());
        db.break_meta();
        let rep = failed_dir("a/b");
        r.record(&rep, &[], false, t0);
        assert!(!r.persist(&db, &rep, Some("cursor")));
    }

    #[test]
    fn the_failed_paths_survive_a_restart_and_an_unreadable_value_means_a_full_scan() {
        let db = Db::memory().unwrap();
        let (mut r, t0) = (Retry::default(), Instant::now());
        r.save(&db);
        assert!(
            db.meta("retry").unwrap().is_none(),
            "nothing to remember, nothing written"
        );
        r.record(&failed(&["a/b.txt", "odd\nname"]), &[], false, t0);
        r.save(&db);
        let mut back = Retry::load(&db);
        assert!(!back.full);
        assert_eq!(
            back.take_due(Instant::now()),
            Some(Due::Paths(s(&["a/b.txt", "odd\nname"])))
        );
        // Healed: the value goes away.
        back.record(&Report::default(), &s(&["a/b.txt", "odd\nname"]), false, t0);
        back.save(&db);
        assert!(db.meta("retry").unwrap().is_none());
        db.set_meta("retry", "not json").unwrap();
        assert_eq!(Retry::load(&db).take_due(Instant::now()), Some(Due::Full));
    }

    #[test]
    fn a_panic_inside_the_run_still_ends_the_ticker() {
        // `scope` joins the ticker before it lets a panic out: without the guard this test would never return.
        let over = AtomicBool::new(false);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::thread::scope(|s| {
                s.spawn(|| {
                    while !over.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                });
                let _end = EndRun(&over);
                panic!("an engine bug");
            })
        }));
        assert!(r.is_err() && over.load(Ordering::Relaxed));
    }

    #[test]
    fn only_a_clean_run_confirms_anything() {
        assert!(clean(&Report::default()));
        let with = |f: fn(&mut Report)| {
            let mut r = Report::default();
            f(&mut r);
            clean(&r)
        };
        assert!(!with(|r| r.errors.push("x".into())));
        assert!(
            !with(|r| r.fail("a", "boom")),
            "a failed file leaves the key and a decision unconfirmed"
        );
        assert!(!with(|r| r.aborted = Some((1, 10, Vec::new()))));
        assert!(!with(|r| r.cancelled = true), "a Pause must never save the cursor");
        // A permanent name clash must not keep a rules change or a held decision from ever being confirmed.
        assert!(with(|r| r.skip("A.txt", "clash")));
        assert!(!with(|r| {
            r.skip("A.txt", "clash");
            r.errors.push("listing".into());
        }));
        let mut only_skips = Report::default();
        only_skips.skip("A.txt", "clash");
        assert!(Retry::default().may_confirm(&only_skips), "and the cursor moves on");
    }

    #[test]
    fn a_timer_tick_behind_a_long_scan_is_dropped_the_next_one_is_taken() {
        let secs = Duration::from_secs;
        assert!(scan_due(None), "no scan yet");
        // A listing slower than the interval: the ticks queued meanwhile are read right after it ended.
        assert!(!scan_due(Some(secs(0))));
        assert!(!scan_due(Some(secs(149))));
        assert!(scan_due(Some(secs(150))));
        assert!(scan_due(Some(secs(300))));
    }

    #[test]
    fn pause_and_stop_raise_the_cancel_flag_and_only_the_resume_lowers_it() {
        // `spawn` needs rclone and an account: the handle alone shows what the buttons do.
        let (tx, rx) = channel();
        let r = Runner {
            tx,
            handle: None,
            cancel: Arc::new(AtomicBool::new(false)),
            files: Default::default(),
        };
        r.pause(false);
        assert!(!r.cancel.load(Ordering::Relaxed), "resume never cancels");
        r.pause(true);
        assert!(r.cancel.load(Ordering::Relaxed));
        r.cancel.store(false, Ordering::Relaxed);
        r.stop();
        assert!(r.cancel.load(Ordering::Relaxed));
        assert_eq!(rx.try_iter().count(), 3);
    }

    #[test]
    fn the_walk_runs_first_at_once_then_when_the_setting_says() {
        let secs = Duration::from_secs;
        assert!(walk_due(None, 5), "start-up always walks");
        assert!(walk_due(Some(secs(59)), 1), "a 1-minute setting must not slip to 2");
        assert!(!walk_due(Some(secs(240)), 5));
        assert!(walk_due(Some(secs(300)), 5));
        assert!(
            !walk_due(Some(secs(60)), 2),
            "one tick after a walk is too soon for 2 minutes"
        );
    }

    #[test]
    fn summaries() {
        assert!(matches!(summary(&Report::default()), Status::Idle(_)));
        let aborted = Report {
            aborted: Some((5, 9, vec!["a".into()])),
            ..Default::default()
        };
        assert_eq!(summary(&aborted), Status::Stopped(5, 9, vec!["a".into()]));
    }
}
