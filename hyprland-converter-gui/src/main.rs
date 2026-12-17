//! A radial file converter that lives in the system tray.
//!
//! Without arguments the app becomes the background daemon. Alt gestures, the
//! tray menu and the command line open the wheels.

use std::path::PathBuf;
use std::process::Command;

mod capture;
mod convert;
mod daemon;
mod desktop;
mod filemanager;
mod input;
mod job;
mod kwin;
mod mesh;
mod ring;
mod tray;
mod wayland;
mod wheel;
mod youtube;

/// Returns true when the X11 backend was forced.
///
/// winit only implements file drag-and-drop on X11, so on Wayland we route the
/// window through XWayland, which nearly every compositor provides. Without
/// this, files dropped onto the wheel are silently ignored.
fn force_x11_for_drag_and_drop() -> bool {
    let on_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let have_xwayland = std::env::var_os("DISPLAY").is_some();
    let opted_out = std::env::var_os("HYPR_CONVERTER_NATIVE_WAYLAND").is_some();
    let already_set = std::env::var_os("WINIT_UNIX_BACKEND").is_some();

    if on_wayland && have_xwayland && !opted_out && !already_set {
        // SAFETY: called from `main` before any threads or GUI state exist.
        unsafe { std::env::set_var("WINIT_UNIX_BACKEND", "x11") };
        return true;
    }
    false
}

#[derive(Clone)]
enum Mode {
    /// Radial format wheel for one file (also used for file arguments).
    Wheel(Option<PathBuf>),
    /// Hotkey entry point: capture the selection, then open the wheel.
    Trigger,
    /// Hotkey entry point: open the YouTube link downloader wheel.
    Links,
    /// Pick a file, then open the wheel for it.
    Pick,
    /// Background process started at login; owns the tray icon.
    Daemon,
    Help,
}

fn parse_mode() -> Mode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    match args.first().and_then(|arg| arg.to_str()) {
        Some("--wheel") => Mode::Wheel(args.get(1).map(PathBuf::from)),
        Some("--trigger") => Mode::Trigger,
        Some("--links") => Mode::Links,
        Some("--pick") => Mode::Pick,
        Some("--daemon") => Mode::Daemon,
        Some("--help") | Some("-h") => Mode::Help,
        Some(arg) if arg.starts_with('-') => Mode::Help,
        _ => match args
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file())
        {
            Some(path) => Mode::Wheel(Some(path)),
            None => Mode::Daemon,
        },
    }
}

fn print_help() {
    println!(
        "Hyprland Converter\n\nUsage:\n  hyprland-converter [FILE]          Open the wheel for FILE\n  hyprland-converter --wheel [FILE]  Open the radial format wheel\n  hyprland-converter --trigger       Capture the selected file and open the wheel\n  hyprland-converter --links         Open the YouTube link downloader wheel\n  hyprland-converter --pick          Choose a file, then open the wheel\n  hyprland-converter --daemon        Run in the background with a tray icon\n\nWithout arguments the app starts in the background and adds a tray icon."
    );
}

fn run_mode(mode: Mode) -> eframe::Result<()> {
    match mode {
        Mode::Wheel(file) => wheel::run_wheel(file),
        Mode::Trigger => wheel::run_trigger(),
        Mode::Links => wheel::run_links(),
        Mode::Pick => {
            pick_and_spawn_wheel();
            Ok(())
        }
        Mode::Daemon => {
            daemon::run();
            Ok(())
        }
        Mode::Help => {
            print_help();
            Ok(())
        }
    }
}

/// Tray menu entry point: ask for a file and open the wheel in a fresh
/// process so the picker's GTK state never mixes with the wheel's winit loop.
fn pick_and_spawn_wheel() {
    let Some(path) = rfd::FileDialog::new()
        .set_title("Choose a file to convert")
        .pick_file()
    else {
        return;
    };
    daemon::spawn_self(["--wheel".as_ref(), path.as_os_str()]);
}

fn main() -> eframe::Result<()> {
    // A file argument opens the wheel directly, which also makes the app
    // usable as a file manager custom action: `hyprland_converter_gui %f`.
    // Without arguments the app becomes the tray daemon.
    let mode = parse_mode();
    if matches!(mode, Mode::Help | Mode::Daemon | Mode::Pick) {
        return run_mode(mode);
    }

    let forced_x11 = force_x11_for_drag_and_drop();

    match run_mode(mode.clone()) {
        Ok(()) => Ok(()),
        // If XWayland/X11 cannot create a GL surface, fall back to native
        // Wayland (without drag-and-drop). winit cannot build a second event
        // loop in the same process, so restart ourselves instead.
        Err(err) if forced_x11 => {
            eprintln!("X11 backend failed ({err}); restarting with native Wayland.");
            if restart_on_wayland() {
                Ok(())
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

/// Retry in a fresh process with the native Wayland backend. A retry loop is
/// prevented by the guard variable plus `WINIT_UNIX_BACKEND` being set.
fn restart_on_wayland() -> bool {
    if std::env::var_os("HYPR_CONVERTER_WAYLAND_RETRY").is_some() {
        return false;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match Command::new(exe)
        .args(args)
        .env("WINIT_UNIX_BACKEND", "wayland")
        .env("HYPR_CONVERTER_WAYLAND_RETRY", "1")
        .status()
    {
        Ok(status) => status.success(),
        Err(err) => {
            eprintln!("hyprland-converter: cannot restart on Wayland: {err}");
            false
        }
    }
}
