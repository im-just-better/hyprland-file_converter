//! A radial file converter that lives in the system tray.
//!
//! Without arguments the app becomes the background daemon. Alt gestures, the
//! tray menu and the command line open the wheels.

use std::path::PathBuf;

mod capture;
mod convert;
mod daemon;
mod desktop;
mod filemanager;
mod gif;
mod input;
mod job;
mod kwin;
mod mesh;
mod picker;
mod ply;
mod raster;
mod ring;
mod tray;
mod wayland;
mod wheel;
mod window;
mod youtube;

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

fn run_mode(mode: Mode) -> anyhow::Result<()> {
    match mode {
        Mode::Wheel(file) => wheel::run_wheel(file),
        Mode::Trigger => wheel::run_trigger(),
        Mode::Links => wheel::run_links(),
        Mode::Pick => pick_and_open_wheel(),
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

/// Tray menu entry point: ask for a file and open the wheel for it.
fn pick_and_open_wheel() -> anyhow::Result<()> {
    match picker::pick_file() {
        Some(path) => wheel::run_wheel(Some(path)),
        None => Ok(()),
    }
}

fn main() -> anyhow::Result<()> {
    // A file argument opens the wheel directly, which also makes the app
    // usable as a file manager custom action: `hyprland_converter_gui %f`.
    // Without arguments the app becomes the tray daemon.
    let mode = parse_mode();
    if !matches!(mode, Mode::Daemon | Mode::Help) {
        // Xlib reads thousands of accent combinations at startup, which takes as
        // long as everything else. Links are the only text typed into a wheel.
        // SAFETY: no other threads exist yet.
        unsafe { std::env::set_var("XCOMPOSEFILE", "/dev/null") };
    }
    run_mode(mode)
}
