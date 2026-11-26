//! A pane beside the list that shows the session chosen in it: `skiff panel` runs in a pane split
//! off by hand and listens on a socket of its own; `skiff ui` sends a session's name to every panel
//! running, here or over ssh, and each swaps its zmx client for one attached to that session. The
//! panel on the computer the session was chosen on takes the session's size. A panel starts on the
//! first session of the list, goes to the first one left when its session ends, and ends with
//! ctrl+\.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use crate::{desktop, session, store, zmx};

const WAITING: &str =
    "\x1b[2J\x1b[H\x1b[38;2;108;112;134mskiff panel: choose a session in skiff ui\x1b[0m\r\n";

/// Ctrl+\ while waiting: the terminal sends SIGQUIT, which would end the panel with a core dump.
static QUIT: AtomicBool = AtomicBool::new(false);

extern "C" fn on_quit(_: libc::c_int) {
    QUIT.store(true, Ordering::SeqCst);
}

/// One socket per running panel.
fn panels_dir() -> PathBuf {
    store::runtime_dir().join("panels")
}

/// The computer this runs for: the address an ssh connection comes from, or this one.
fn origin() -> String {
    std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|connection| connection.split_whitespace().next().map(str::to_owned))
        .unwrap_or_else(|| "local".to_owned())
}

/// The session chosen last for the panels, for every `skiff master` to follow.
fn chosen_path() -> PathBuf {
    store::runtime_dir().join("chosen")
}

/// The session chosen last for the panels and when, if chosen since [last].
pub fn chosen_since(last: Option<SystemTime>) -> Option<(SystemTime, String)> {
    let path = chosen_path();
    let when = std::fs::metadata(&path).and_then(|m| m.modified()).ok()?;
    if last == Some(when) {
        return None;
    }
    let name = std::fs::read_to_string(&path).ok()?;
    Some((when, name.trim().to_owned()))
}

/// Shows [session] in every running panel; the one on this computer takes its size. False when
/// there is none.
pub fn show(session: &str) -> io::Result<bool> {
    let entries = match std::fs::read_dir(panels_dir()) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let message = format!("{session}\t{}\n", origin());
    let mut shown = false;
    for entry in entries {
        let path = entry?.path();
        match UnixStream::connect(&path) {
            // a panel ending right now is as good as gone
            Ok(mut stream) => shown |= stream.write_all(message.as_bytes()).is_ok(),
            // a panel that ended without taking its socket away
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                let _ = std::fs::remove_file(&path);
            }
            Err(err) => return Err(err),
        }
    }
    if shown {
        // through a temporary file, so a master never reads half a name
        let path = chosen_path();
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, session)?;
        std::fs::rename(temporary, path)?;
    }
    Ok(shown)
}

/// Takes the panel's socket away when the panel ends.
struct Socket(PathBuf);

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn panel() -> io::Result<()> {
    // zmx would move this terminal to the chosen session instead of attaching inside it
    if std::env::var_os("ZMX_SESSION").is_some_and(|current| !current.is_empty()) {
        return Err(io::Error::other("skiff panel runs outside a session"));
    }
    let dir = panels_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.sock", std::process::id()));
    // left by an earlier panel with the same pid
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let _socket = Socket(path);
    let here = origin();

    let (requests, chosen) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut line = String::new();
            if BufReader::new(stream).read_line(&mut line).is_ok() {
                let (name, from) = line
                    .trim_end()
                    .split_once('\t')
                    .unwrap_or((line.trim(), ""));
                if !name.is_empty() && requests.send((name.to_owned(), from.to_owned())).is_err() {
                    return;
                }
            }
        }
    });

    // attached, zmx reads ctrl+\ itself (raw mode) and detaches; waiting, it ends the panel
    unsafe { libc::signal(libc::SIGQUIT, on_quit as *const () as libc::sighandler_t) };
    let mut out = io::stdout();
    // whether the session was last chosen on this computer, as when the panel has just been started
    let mut chosen_here = true;
    // the first session of the list right away, so the panel is never empty while there is one
    let mut client = first_session()?
        .map(|name| attach(&name, chosen_here))
        .transpose()?;
    if client.is_none() {
        out.write_all(WAITING.as_bytes())?;
        out.flush()?;
    }
    loop {
        match chosen.recv_timeout(Duration::from_millis(100)) {
            Ok((name, from)) => {
                chosen_here = from == here;
                match &client {
                    // already on it: only the size, chosen on this computer
                    Some((current, child)) if *current == name => {
                        if chosen_here {
                            desktop::lead_client(child.id(), Duration::ZERO);
                        }
                    }
                    _ => {
                        if let Some((_, mut old)) = client.take() {
                            // zmx restores the terminal on its way out
                            unsafe { libc::kill(old.id() as libc::pid_t, libc::SIGTERM) };
                            old.wait()?;
                        }
                        client = Some(attach(&name, chosen_here)?);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if QUIT.swap(false, Ordering::SeqCst) && client.is_none() {
                    return Ok(());
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
        if let Some((name, child)) = &mut client
            && child.try_wait()?.is_some()
        {
            // the session still there: detached with ctrl+\, which ends the panel
            if zmx::list()?.iter().any(|s| s.name == *name) {
                return Ok(());
            }
            // it ended: the first one left, or wait for one
            client = first_session()?
                .map(|name| attach(&name, chosen_here))
                .transpose()?;
            if client.is_none() {
                out.write_all(WAITING.as_bytes())?;
                out.flush()?;
            }
        }
    }
}

/// The first session as skiff ui lists them: those without a space first.
fn first_session() -> io::Result<Option<String>> {
    let mut sessions = session::sessions()?;
    sessions.sort_by_key(|s| s.space.is_some());
    Ok(sessions.into_iter().next().map(|s| s.name))
}

/// A zmx client attached to [name] in this terminal, the session marked as seen; it takes the
/// session's size when [lead].
fn attach(name: &str, lead: bool) -> io::Result<(String, Child)> {
    session::mark_seen(name)?;
    let child = Command::new("zmx").args(["attach", name]).spawn()?;
    if lead {
        let pid = child.id();
        std::thread::spawn(move || desktop::lead_client(pid, Duration::from_secs(5)));
    }
    Ok((name.to_owned(), child))
}
