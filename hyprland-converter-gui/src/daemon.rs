//! The background process that keeps the app warm.
//!
//! It holds the AppImage mount open, owns the tray icon, watches for the Alt
//! gestures where the compositor cannot, and opens wheels in child processes.
//! Other instances ask for a wheel over a Unix socket, one request per
//! connection: `links`, `quit`, or `wheel <path>`.

use crate::input::{self, Gesture};
use crate::{desktop, tray};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const CHILD_VAR: &str = "HYPR_CONVERTER_DAEMON_CHILD";

pub fn run() {
    let socket = socket_path();
    // Autostart and a compositor start hook can both fire; only keep one.
    if UnixStream::connect(&socket).is_ok() {
        return;
    }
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

    // The launcher script runs this link while it works, which skips mounting the
    // AppImage again for every gesture.
    let link = runtime_dir().join("hyprland-converter.run");
    let _ = std::fs::remove_file(&link);
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::os::unix::fs::symlink(exe, &link);
    }

    // Keep the tray handle alive for the whole daemon lifetime.
    let _tray = tray::spawn();

    if !desktop::has_compositor_gestures()
        && let Err(err) = input::watch_gestures(|gesture| match gesture {
            Gesture::Hold => spawn_self(["--trigger"]),
            Gesture::DoubleTap => spawn_self(["--links"]),
        })
    {
        eprintln!("hyprland-converter daemon: {err}");
    }

    for mut stream in listener.incoming().flatten() {
        // A stuck client must not block the daemon.
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let mut request = Vec::new();
        if stream.read_to_end(&mut request).is_err() {
            continue;
        }
        match request.as_slice() {
            b"quit" => break,
            b"links" => spawn_self(["--links"]),
            request => {
                if let Some(path) = request.strip_prefix(b"wheel ") {
                    spawn_self([OsStr::new("--wheel"), OsStr::from_bytes(path)]);
                }
            }
        }
    }

    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_file(&socket);
}

/// True in processes the daemon started to show a window.
pub fn is_child() -> bool {
    std::env::var_os(CHILD_VAR).is_some()
}

/// Asks the daemon to open the link wheel.
pub fn open_links() -> bool {
    request(b"links")
}

/// Asks the daemon to open the format wheel for a file.
pub fn open_wheel(path: &Path) -> bool {
    let mut message = OsString::from("wheel ");
    message.push(path);
    request(&message.into_vec())
}

pub fn quit() {
    send(b"quit");
}

/// Sends a request, starting the daemon first when it is not running. The
/// AppImage start-up cost is then paid once instead of on every gesture.
fn request(message: &[u8]) -> bool {
    if send(message) {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let started = Command::new(exe)
        .arg("--daemon")
        .env_remove(CHILD_VAR)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok();
    started
        && (0..60).any(|_| {
            std::thread::sleep(Duration::from_millis(25));
            send(message)
        })
}

fn send(message: &[u8]) -> bool {
    UnixStream::connect(socket_path()).is_ok_and(|mut stream| stream.write_all(message).is_ok())
}

pub fn spawn_self<I, S>(args: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    match Command::new(exe).args(args).env(CHILD_VAR, "1").spawn() {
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
