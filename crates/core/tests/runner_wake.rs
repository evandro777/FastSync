//! After a wake the feed is polled again by a new poller, from where the old one was, and the old one's late answer
//! is dropped. Through a real runner (rclone's `alias` backend as the cloud; skipped without rclone). Its own test
//! binary: it sets `XDG_DATA_HOME`.
use std::{
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    time::{Duration, Instant},
};

use fastsync_core::{
    accounts::{Account, account_dir},
    db::read_log,
    delta::{Poll, RemoteChanges, Result},
    rclone::{Rclone, available},
    runner::spawn_feed,
};

/// Each `poll` says which feed it is and the cursor it got. The first feed's then blocks, as a long poll on a dead
/// connection does, and finally answers "the cursor expired", which would scan everything again.
struct Fake {
    nth: usize,
    polled: Sender<(usize, String)>,
    release: Arc<Mutex<Receiver<()>>>,
}

impl RemoteChanges for Fake {
    fn start(&mut self) -> Result<String> {
        Ok("c1".into())
    }
    fn poll(&mut self, cursor: &str) -> Result<Poll> {
        let _ = self.polled.send((self.nth, cursor.into()));
        if self.nth == 0 {
            let _ = self.release.lock().unwrap().recv();
            return Ok(Poll::Reset);
        }
        Ok(Poll::Changes(Vec::new(), cursor.into()))
    }
    fn idle(&self) -> Duration {
        Duration::from_secs(1)
    }
}

#[test]
fn a_wake_polls_again_and_drops_the_old_pollers_answer() {
    if !available() {
        eprintln!("skipped: rclone not found");
        return;
    }
    let base = std::env::temp_dir().join(format!("fastsync-wake-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let (local, remote) = (base.join("local"), base.join("remote"));
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&remote).unwrap();
    // SAFETY: the only test of this binary, and nothing else runs yet that reads the environment.
    unsafe { std::env::set_var("XDG_DATA_HOME", base.join("data")) };
    let conf = base.join("rclone.conf");
    fs::write(&conf, format!("[a1]\ntype = alias\nremote = {}\n", remote.display())).unwrap();
    let rc = Arc::new(Rclone::start(&conf).expect("rclone rcd starts"));
    let acct = Account {
        id: "a1".into(),
        kind: "local".into(),
        local: local.to_string_lossy().into_owned(),
        ..Account::default()
    };
    let (polled, polls) = channel();
    let (release, released) = channel();
    let released = Arc::new(Mutex::new(released));
    let made = AtomicUsize::new(0);
    let make = move |_: &str, _| -> Option<Box<dyn RemoteChanges>> {
        Some(Box::new(Fake {
            nth: made.fetch_add(1, Ordering::SeqCst),
            polled: polled.clone(),
            release: released.clone(),
        }))
    };
    let runner = spawn_feed(acct, rc, make, |_| {}, |_, _| {});
    let db = account_dir("a1").unwrap().join("state.db");
    let scans = || {
        read_log(&db, 50)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e.kind == "scan" && e.msg != "start")
            .count()
    };
    let wait = Duration::from_secs(60);
    assert_eq!(polls.recv_timeout(wait).unwrap(), (0, "c1".into()));
    let end = Instant::now() + wait;
    while scans() == 0 {
        assert!(Instant::now() < end, "the first scan never ran");
        std::thread::sleep(Duration::from_millis(200));
    }
    runner.woke();
    assert_eq!(
        polls.recv_timeout(wait).unwrap(),
        (1, "c1".into()),
        "polled again, same cursor"
    );
    release.send(()).unwrap();
    // Long enough for the scan a late `Reset` would start.
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(scans(), 1, "the old poller's answer started a scan");
    runner.stop_and_wait();
}
