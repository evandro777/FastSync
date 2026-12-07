//! Single instance: the first process listens on a Unix socket, later ones send it a command and leave.
//! The same file is in every Fast app (FastHello holds the master): change it there and copy it to the others.
//! The module knows no command names; each app decides its own ("show" in the plain-window apps).
use std::{
    io::{ErrorKind, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

// Room for a path (PATH_MAX) after a command word.
const MAX_COMMAND: u64 = 4200;

/// `<crate name>.sock` in the runtime directory. None without `XDG_RUNTIME_DIR`: a shared directory such as `/tmp`
/// would let other users block the socket or send commands to it.
fn socket_path() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    let name = format!("{}.sock", env!("CARGO_PKG_NAME"));
    // Every `flatpak run` gets its own sandbox, and only this per-app directory is shared between them
    // (the rest of the runtime dir is a private tmpfs).
    Some(match std::env::var("FLATPAK_ID") {
        Ok(app) => dir.join("app").join(app).join(name),
        Err(_) => dir.join(name),
    })
}

/// Send `command` to a running instance. Returns false if none is listening.
pub fn send(command: &str) -> bool {
    socket_path().is_some_and(|path| send_to(&path, command))
}

fn send_to(path: &Path, command: &str) -> bool {
    match UnixStream::connect(path) {
        Ok(mut stream) => stream.write_all(format!("{command}\n").as_bytes()).is_ok(),
        Err(_) => false,
    }
}

/// Become the running instance. `on_command` is called on a background thread for each command.
/// Returns true when another instance already owns the socket (two starts can race past `send`): `command` has been
/// forwarded to it and the caller must just return. Any other failure is logged and false is returned, so the app
/// still starts (a second copy is then possible, but an app that works beats one that never shows).
pub fn claim(command: &str, on_command: impl Fn(String) + Send + 'static) -> bool {
    let started = socket_path()
        .ok_or_else(|| std::io::Error::other("XDG_RUNTIME_DIR is not set"))
        .and_then(|path| listen_at(&path, on_command));
    match started {
        Ok(()) => false,
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            send(command);
            true
        }
        Err(e) => {
            eprintln!("single-instance socket unavailable ({e}); running without single-instance mode");
            false
        }
    }
}

fn listen_at(path: &Path, on_command: impl Fn(String) + Send + 'static) -> std::io::Result<()> {
    // Held until the bind is settled: without it, a second start could delete the socket a first one just bound.
    let lock = std::fs::File::create(path.with_extension("lock"))?;
    lock.lock()?;
    let listener = match UnixListener::bind(path) {
        Err(e) if e.kind() == ErrorKind::AddrInUse => {
            if UnixStream::connect(path).is_ok() {
                return Err(e);
            }
            // Nobody answers: stale socket from a crashed run. If another start removes and binds
            // it first, this bind fails with AddrInUse too, and the caller forwards as above.
            let _ = std::fs::remove_file(path);
            UnixListener::bind(path)?
        }
        other => other?,
    };
    drop(lock);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // One slow or silent client must not block the others (a hung `--toggle` is useless);
            // commands are short (a word, maybe a path), so cap the length and the total time too: a timeout per
            // read alone lets a client that drips one byte at a time hold this thread for minutes.
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let end = Instant::now() + Duration::from_secs(1);
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 512]);
            let complete = loop {
                if buf.len() as u64 >= MAX_COMMAND || Instant::now() >= end {
                    break false;
                }
                match stream.read(&mut chunk) {
                    Ok(0) => break true,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.contains(&b'\n') {
                            break true;
                        }
                    }
                    Err(_) => break false,
                }
            };
            let line = String::from_utf8(buf).unwrap_or_default();
            // Not trimmed: the end of `share <path>` may be a space that belongs to the file's name.
            let command = line.lines().next().unwrap_or("");
            // A start's liveness probe connects and sends nothing: an empty command, dropped here.
            if complete && !command.is_empty() {
                on_command(command.to_string());
            }
        }
    });
    Ok(())
}

/// Before the first `show()`: the saved size, position (`None` lets the window manager choose) and maximized state.
/// shortcut: a position on a monitor that is gone goes to the WM as-is (most X11 WMs pull it back on screen);
/// clamp to the monitors if one does not. Wayland has no window positions, so there it is ignored.
#[allow(dead_code)]
pub fn place(window: &slint::Window, size: (u32, u32), pos: Option<(i32, i32)>, maximized: bool) {
    window.set_size(slint::LogicalSize::new(size.0 as f32, size.1 as f32));
    if let Some((x, y)) = pos {
        window.set_position(slint::PhysicalPosition::new(x, y));
    }
    window.set_maximized(maximized);
}

/// Size (logical) and position of the window as the user left it, or `None` while maximized or minimized
/// (then the last normal geometry stays), and while hidden. Call before the window is hidden or closed.
#[allow(dead_code)]
pub fn normal_geometry(window: &slint::Window) -> Option<(u32, u32, i32, i32)> {
    if !window.is_visible() || window.is_maximized() || window.is_minimized() {
        return None;
    }
    let size = window.size().to_logical(window.scale_factor());
    let pos = window.position();
    Some((size.width.round() as u32, size.height.round() as u32, pos.x, pos.y))
}

/// After `show()`: make the window the active one. winit's X11 focus request does nothing until the window is
/// mapped, which it is not right after `show()`, so ask once a moment later.
#[allow(dead_code)]
pub fn activate_when_mapped<T: slint::ComponentHandle + 'static>(ui: &T) {
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::from_millis(200), move || {
        weak.upgrade().iter().for_each(|ui| raise(ui.window()));
    });
}

/// Brings a plain window back in front of the others: un-minimize, show, and ask the window manager for focus.
/// On X11 it also switches to the window's workspace (needs the `x11rb` crate).
/// The popups (FastClipboard, FastMoji) have their own focus handling and never call it.
#[allow(dead_code)]
pub fn raise(window: &slint::Window) {
    use slint::winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    };
    // A hidden window (in the tray) comes up where the user is, not on the workspace it was hidden on.
    let was_shown = window.is_visible();
    window.set_minimized(false);
    let _ = window.show();
    let x11 = window.with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(h) => u32::try_from(h.window).ok(),
        RawWindowHandle::Xcb(h) => Some(h.window.get()),
        _ => None,
    });
    // winit asks as an ordinary application, which does nothing for a window on another workspace.
    if x11.flatten().filter(|_| was_shown).and_then(activate_x11).is_none() {
        window.with_winit_window(|w| w.focus_window());
    }
}

/// Asks the window manager what a pager (`wmctrl -a`) asks: go to the window's workspace, then focus it.
#[allow(dead_code)]
fn activate_x11(window: u32) -> Option<()> {
    use x11rb::{
        connection::Connection,
        protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask},
    };
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let atom = |name: &str| Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom);
    let ask = |target: u32, name: &str, value: u32| {
        let event = ClientMessageEvent::new(32, target, atom(name)?, [value, 0, 0, 0, 0]);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        conn.send_event(false, root, mask, event).ok()?.check().ok()
    };
    let desktop = conn
        .get_property(false, window, atom("_NET_WM_DESKTOP")?, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()
        .and_then(|mut v| v.next());
    // u32::MAX: the window is on every workspace.
    if let Some(desktop) = desktop.filter(|&d| d != u32::MAX) {
        ask(root, "_NET_CURRENT_DESKTOP", desktop)?;
    }
    // 2: the request comes from a pager, which window managers obey.
    ask(window, "_NET_ACTIVE_WINDOW", 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn temp_socket(name: &str) -> PathBuf {
        let app = env!("CARGO_PKG_NAME");
        let dir = std::env::temp_dir().join(format!("{app}-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{app}.sock"))
    }

    /// The file a crashed run leaves behind.
    fn make_stale(path: &Path) {
        drop(UnixListener::bind(path).unwrap());
        // A process another test is spawning holds a copy of the listener until it execs: wait for it to let go.
        let end = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(path).is_ok() {
            assert!(Instant::now() < end, "the dropped listener is still accepting");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn second_listener_is_refused_and_commands_reach_the_first() {
        let path = temp_socket("busy");
        let (tx, rx) = mpsc::channel();
        listen_at(&path, move |c| tx.send(c).unwrap()).unwrap();
        let second = listen_at(&path, |_| {});
        assert_eq!(second.unwrap_err().kind(), ErrorKind::AddrInUse);
        assert!(send_to(&path, "toggle"));
        // The second start's probe sent nothing, so the first command seen is the real one.
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "toggle");
    }

    #[test]
    fn simultaneous_starts_after_a_crash_leave_one_live_instance() {
        let path = temp_socket("race");
        make_stale(&path);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let starts: Vec<_> = (0..8)
            .map(|_| {
                let (path, barrier) = (path.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    listen_at(&path, |_| {})
                })
            })
            .collect();
        let results: Vec<_> = starts.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{results:?}");
        assert!(
            results.iter().flatten().count() == 1 && send_to(&path, "show"),
            "the winner must stay reachable"
        );
    }

    #[test]
    fn a_command_keeps_the_spaces_at_the_end_of_a_path() {
        let path = temp_socket("spaces");
        let (tx, rx) = mpsc::channel();
        listen_at(&path, move |c| tx.send(c).unwrap()).unwrap();
        assert!(send_to(&path, "share /x/a.txt "));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "share /x/a.txt ");
    }

    #[test]
    fn stale_socket_file_is_replaced() {
        let path = temp_socket("stale");
        make_stale(&path);
        assert!(!send_to(&path, "show"), "nobody listens on a stale socket");
        let (tx, rx) = mpsc::channel();
        listen_at(&path, move |c| tx.send(c).unwrap()).unwrap();
        assert!(send_to(&path, "show"));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "show");
    }
}
