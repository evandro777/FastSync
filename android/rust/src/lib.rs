//! What Kotlin calls. Every function blocks: call it off the main thread.
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, atomic::AtomicBool},
};

use fastsync_core::{
    accounts::{self, Account},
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
}

#[derive(uniffi::Enum)]
pub enum SyncResult {
    Done,
    Cancelled,
    Stopped {
        deletes: u64,
        known: u64,
        paths: Vec<String>,
    },
    Failed {
        message: String,
    },
}

static RCLONE: OnceLock<Arc<Rclone>> = OnceLock::new();

fn rclone() -> Result<&'static Arc<Rclone>, Failure> {
    RCLONE.get().ok_or_else(|| Failure::Message("not started".into()))
}

/// Starts rclone. The caller has already set `FASTSYNC_RCLONE`, `HOME`, `TMPDIR` and the XDG folders.
#[uniffi::export]
pub fn init(files_dir: String) -> Result<(), Failure> {
    settings::set_data_dir(PathBuf::from(files_dir));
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
pub fn pairs() -> Vec<Pair> {
    accounts::load()
        .into_iter()
        .map(|a| Pair {
            id: a.id,
            local: a.local,
        })
        .collect()
}

/// Syncs the cloud folder `cloud_dir` with the phone folder `local`, which must be new or empty.
#[uniffi::export]
pub fn add_pair(cloud_dir: String, local: String) -> Result<(), Failure> {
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
    let status = runner::run_once(&pair(&id)?, rclone()?, Arc::new(AtomicBool::new(false)));
    Ok(match status {
        Status::Idle(_) => SyncResult::Done,
        Status::Paused => SyncResult::Cancelled,
        Status::Stopped(deletes, known, paths) => SyncResult::Stopped {
            deletes: deletes as u64,
            known: known as u64,
            paths,
        },
        Status::Error(message) => SyncResult::Failed { message },
        Status::Problems(first, n) => SyncResult::Failed {
            message: format!("{n} problems, first: {first}"),
        },
        Status::Syncing(..) => SyncResult::Failed {
            message: "unfinished".into(),
        },
    })
}

/// Answers a stopped sync: delete the files (`true`) or restore them. The next `sync` carries it out.
#[uniffi::export]
pub fn resolve(id: String, delete: bool) -> Result<(), Failure> {
    let decision = if delete { Decision::Delete } else { Decision::Restore };
    runner::resolve_held(&pair(&id)?, decision)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
