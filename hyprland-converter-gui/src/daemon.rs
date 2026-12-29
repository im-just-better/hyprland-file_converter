//! The background process that keeps the app warm.
//!
//! It holds the AppImage mount open, owns the tray icon, watches for the Alt
//! gestures where the compositor cannot, and opens wheels in child processes.
//! A Unix socket shows that it runs, and `quit` written to it ends it. A saved
//! clipboard written to it is offered again, for as long as the daemon lives.

use crate::access;
use crate::clipboard::{self, Contents};
use crate::input::{self, Gesture};
use crate::{desktop, job, tray};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CHILD_VAR: &str = "HYPR_CONVERTER_DAEMON_CHILD";

pub fn run() {
    let socket = socket_path();
    // Autostart and a compositor start hook can both fire; only keep one. The
    // lock decides who binds the socket, which two daemons could both do.
    let Some(_lock) = start_exclusive(&socket) else {
        return;
    };
    let _ = std::fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!(
                "hyprland-converter daemon: cannot bind {}: {err}",
                socket.display()
            );
            return;
        }
    };
    let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
    // Logout and `pkill` end the daemon the same way as the tray menu.
    job::on_termination(quit);

    // The launcher script runs this link while it works, which skips mounting the
    // AppImage again for every gesture.
    let link = runtime_dir().join("hyprland-converter.run");
    let _ = std::fs::remove_file(&link);
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::os::unix::fs::symlink(exe, &link);
    }

    // Keep the tray handle alive for the whole daemon lifetime.
    let _tray = tray::spawn();

    if !desktop::has_compositor_gestures() {
        input::watch_gestures(
            |gesture| match gesture {
                Gesture::Hold => spawn_self(["--trigger"]),
                Gesture::DoubleTap => spawn_self(["--links"]),
            },
            access::report,
        );
    }

    for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
            // A lasting error such as too many open files must not spin.
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        // A stuck client must not block the daemon.
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let mut request = Vec::new();
        if stream.read_to_end(&mut request).is_err() {
            continue;
        }
        if request == b"quit" {
            break;
        }
        // Wayland data lives only as long as its owner, and the process that
        // saved the clipboard ends soon: this one owns it from now on.
        if let Some(rest) = request.strip_prefix(clipboard::REQUEST_PREFIX)
            && let Some(contents) = Contents::from_bytes(rest)
        {
            std::thread::spawn(|| clipboard::serve(contents));
        }
    }

    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_file(&socket);
    hold_mount_for_wheels();
}

/// Wheels run from the AppImage mount, which goes away with the last process
/// that holds the runtime's keep-alive pipe, and they would die with SIGBUS.
/// The pipe survives `exec`, so become a process that only waits for them. It
/// ends the tray, the lock and the clipboard offers, so a new daemon may start.
fn hold_mount_for_wheels() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let in_appimage = std::env::var_os("APPDIR").is_some_and(|dir| exe.starts_with(dir));
    if in_appimage && others_run_from(&exe) {
        let err = Command::new(exe)
            .arg("--hold-mount")
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .exec();
        eprintln!("hyprland-converter daemon: cannot hold the mount: {err}");
    }
}

/// Waits until no other process runs from this program.
pub fn hold_mount() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    while others_run_from(&exe) {
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Whether a process other than this one runs from the file `exe`.
fn others_run_from(exe: &Path) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    let own = std::process::id().to_string();
    processes.flatten().any(|entry| {
        let name = entry.file_name();
        name.to_string_lossy()
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            && name != *own
            && std::fs::read_link(entry.path().join("exe")).is_ok_and(|other| other == exe)
    })
}

/// Waits until this process may be the daemon. `None` when it may not; the
/// lock itself is `Some(None)` when its file cannot be made, which is no reason
/// to stay away.
fn start_exclusive(socket: &Path) -> Option<Option<Flock<File>>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let lock = try_lock(&runtime_dir(), "hyprland-converter.lock");
        if UnixStream::connect(socket).is_ok() {
            eprintln!("hyprland-converter is already running in the tray");
            return None;
        }
        if !matches!(lock, Some(Err(_))) {
            return Some(lock.and_then(Result::ok));
        }
        // The other daemon holds the lock and may not listen yet.
        if Instant::now() >= deadline {
            eprintln!("hyprland-converter daemon: another one holds the lock but does not answer");
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The right to show a wheel, until it is dropped or the process ends in any way.
pub struct OnlyWheel {
    /// `None` when the lock file cannot be made, which is no reason to open nothing.
    _lock: Option<Flock<File>>,
}

/// `None` while another process shows a wheel: every gesture starts a process, and
/// without this each of them would put one more wheel on the screen.
pub fn only_wheel() -> Option<OnlyWheel> {
    only_wheel_in(&runtime_dir())
}

fn only_wheel_in(dir: &Path) -> Option<OnlyWheel> {
    match try_lock(dir, "hyprland-converter.wheel") {
        Some(Err(Errno::EWOULDBLOCK)) => None,
        lock => Some(OnlyWheel {
            _lock: lock.and_then(Result::ok),
        }),
    }
}

/// Takes a lock without waiting. `None` when the lock file cannot
/// be made. The file stays: removing it would let two processes lock two files.
fn try_lock(dir: &Path, name: &str) -> Option<Result<Flock<File>, Errno>> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(name))
        .ok()?;
    Some(Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, err)| err))
}

/// Starts the daemon when it is not running, so that the next wheel opens fast.
pub fn keep_warm() {
    // The daemon started this process.
    if std::env::var_os(CHILD_VAR).is_some() || UnixStream::connect(socket_path()).is_ok() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // Its own group, so Ctrl+C in the terminal that opened a wheel does not end
    // it, and a folder of its own, so it does not keep a disk busy.
    let _ = Command::new(exe)
        .arg("--daemon")
        .process_group(0)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Asks the running daemon to exit.
pub fn quit() {
    if let Ok(mut stream) = UnixStream::connect(socket_path()) {
        let _ = stream.write_all(b"quit");
    }
}

/// Hands the clipboard back to the user through the daemon. Returns false when
/// the daemon does not answer.
pub fn restore_clipboard(contents: &Contents) -> bool {
    // The daemon may just have been started by `keep_warm`.
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        if let Ok(mut stream) = UnixStream::connect(socket_path()) {
            let mut request = clipboard::REQUEST_PREFIX.to_vec();
            request.extend(contents.to_bytes());
            return stream.write_all(&request).is_ok();
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn spawn_self<I, S>(args: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // A group of its own: a wheel may go on working in the background, and must
    // not end with a signal that goes to the daemon's group. When the daemon
    // quits, `hold_mount` keeps the AppImage mount for it.
    let child = Command::new(exe)
        .args(args)
        .env(CHILD_VAR, "1")
        .process_group(0)
        .spawn();
    match child {
        Ok(mut child) => {
            // Reap the child so the daemon does not collect zombies.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => eprintln!("hyprland-converter daemon: cannot spawn child: {err}"),
    }
}

fn socket_path() -> PathBuf {
    runtime_dir().join("hyprland-converter.sock")
}

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_process_holds_the_lock() {
        let dir =
            std::env::temp_dir().join(format!("hyprland-converter-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let lock = |dir: &Path| try_lock(dir, "test.lock");
        let first = lock(&dir).unwrap();
        assert!(first.is_ok());
        assert_eq!(lock(&dir).unwrap().err(), Some(Errno::EWOULDBLOCK));
        drop(first);
        assert!(lock(&dir).unwrap().is_ok());
        // No folder, no lock file: the daemon goes on without.
        assert!(lock(&dir.join("missing")).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_one_wheel_is_open() {
        let dir =
            std::env::temp_dir().join(format!("hyprland-converter-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let first = only_wheel_in(&dir);
        assert!(first.is_some());
        assert!(only_wheel_in(&dir).is_none());
        // The daemon has a lock of its own.
        assert!(try_lock(&dir, "hyprland-converter.lock").unwrap().is_ok());
        drop(first);
        assert!(only_wheel_in(&dir).is_some());
        // Without a lock file a wheel still opens.
        assert!(only_wheel_in(&dir.join("missing")).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_other_processes_that_run_from_a_program() {
        let dir =
            std::env::temp_dir().join(format!("hyprland-converter-exe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("sleep");
        std::fs::copy("/bin/sleep", &exe).unwrap();
        let exe = exe.canonicalize().unwrap();

        assert!(!others_run_from(&exe));
        // A program that another test forks at this moment still holds the
        // copy open for writing, which makes the start fail for a moment.
        let mut child = (0..100)
            .find_map(|_| {
                Command::new(&exe).arg("20").spawn().ok().or_else(|| {
                    std::thread::sleep(Duration::from_millis(20));
                    None
                })
            })
            .expect("the copy of sleep starts");
        // In the first moment after the start the kernel does not say what runs.
        assert!((0..100).any(|_| {
            others_run_from(&exe) || {
                std::thread::sleep(Duration::from_millis(20));
                false
            }
        }));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!others_run_from(&exe));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
